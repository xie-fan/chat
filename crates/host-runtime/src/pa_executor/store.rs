//! SQLite persistence for Personal Agent durable operations (`pa_operations`) and
//! transactional event delivery outbox (`pa_event_outbox`).

use crate::pa_executor::{
    is_terminal_pa_status, now_rfc3339, PaCancelOutcome, PaCancelScopeFilter, PaOperationRow,
    PaOutboxEvent, PaSubmitOutcome, RevocationCancelReport,
};
use crate::personal_agent::{
    normalized_dir_key, normalize_server_url, PersonalAgentLocalSettings, PersonalAgentScope,
};
use crate::store::HostStore;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde_json::json;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const OP_SELECT_COLS: &str = "\
    server_url, host_id, account_user_id, operation_id, task_id, kind, task_kind, executor, \
    request_hash, request_json, status, receipt_id, approval_id, approval_status, \
    cancel_requested, native_session_id, result_summary, result_json, error_code, error_message, \
    side_effect_risk, exec_started, created_at, updated_at, finished_at";

const OUTBOX_SELECT_COLS: &str = "\
    event_id, server_url, host_id, account_user_id, task_id, operation_id, kind, \
    native_session_id, native_turn_id, summary, content, artifacts_json, payload_json, \
    occurred_at, acked_at, attempts, last_sent_at, created_at";

fn read_op_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PaOperationRow> {
    Ok(PaOperationRow {
        server_url: r.get(0)?,
        host_id: r.get(1)?,
        account_user_id: r.get(2)?,
        operation_id: r.get(3)?,
        task_id: r.get(4)?,
        kind: r.get(5)?,
        task_kind: r.get(6)?,
        executor: r.get(7)?,
        request_hash: r.get(8)?,
        request_json: r.get(9)?,
        status: r.get(10)?,
        receipt_id: r.get(11)?,
        approval_id: r.get(12)?,
        approval_status: r.get(13)?,
        cancel_requested: r.get::<_, i64>(14)? != 0,
        native_session_id: r.get(15)?,
        result_summary: r.get(16)?,
        result_json: r.get(17)?,
        error_code: r.get(18)?,
        error_message: r.get(19)?,
        side_effect_risk: r.get::<_, i64>(20)? != 0,
        exec_started: r.get::<_, i64>(21)? != 0,
        created_at: r.get(22)?,
        updated_at: r.get(23)?,
        finished_at: r.get(24)?,
    })
}

fn read_outbox_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PaOutboxEvent> {
    Ok(PaOutboxEvent {
        event_id: r.get(0)?,
        server_url: r.get(1)?,
        host_id: r.get(2)?,
        account_user_id: r.get(3)?,
        task_id: r.get(4)?,
        operation_id: r.get(5)?,
        kind: r.get(6)?,
        native_session_id: r.get(7)?,
        native_turn_id: r.get(8)?,
        summary: r.get(9)?,
        content: r.get(10)?,
        artifacts_json: r.get(11)?,
        payload_json: r.get(12)?,
        occurred_at: r.get(13)?,
        acked_at: r.get(14)?,
        attempts: r.get(15)?,
        last_sent_at: r.get(16)?,
        created_at: r.get(17)?,
    })
}

impl HostStore {
    pub fn pa_get_operation(
        &self,
        scope: &PersonalAgentScope,
        operation_id: &str,
    ) -> Result<Option<(PaOperationRow, Option<PaOutboxEvent>)>, String> {
        let conn = self.conn.lock().unwrap();
        let sql = format!(
            "SELECT {OP_SELECT_COLS} FROM pa_operations
              WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3 AND operation_id = ?4"
        );
        let op = conn
            .query_row(
                &sql,
                params![
                    scope.server_url,
                    scope.host_id,
                    scope.account_user_id,
                    operation_id
                ],
                read_op_row,
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some(op) = op else {
            return Ok(None);
        };
        let ev_sql = format!(
            "SELECT {OUTBOX_SELECT_COLS} FROM pa_event_outbox
              WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3 AND operation_id = ?4
              ORDER BY CASE WHEN kind IN ('completed', 'failed', 'canceled') THEN 1 ELSE 0 END DESC,
                       created_at DESC, rowid DESC
              LIMIT 1"
        );
        let ev = conn
            .query_row(
                &ev_sql,
                params![
                    scope.server_url,
                    scope.host_id,
                    scope.account_user_id,
                    operation_id
                ],
                read_outbox_row,
            )
            .optional()
            .map_err(|e| e.to_string())?;
        Ok(Some((op, ev)))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn pa_submit_operation(
        &self,
        scope: &PersonalAgentScope,
        operation_id: &str,
        task_id: &str,
        kind: &str,
        task_kind: &str,
        executor: &str,
        request_hash: &str,
        request_json: &str,
        native_session_id: Option<&str>,
        approval_id: Option<&str>,
        approval_status: Option<&str>,
        side_effect_risk: bool,
    ) -> Result<PaSubmitOutcome, String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let select_sql = format!(
            "SELECT {OP_SELECT_COLS} FROM pa_operations
              WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3 AND operation_id = ?4"
        );
        if let Some(existing) = tx
            .query_row(
                &select_sql,
                params![
                    scope.server_url,
                    scope.host_id,
                    scope.account_user_id,
                    operation_id
                ],
                read_op_row,
            )
            .optional()
            .map_err(|e| e.to_string())?
        {
            tx.commit().map_err(|e| e.to_string())?;
            if existing.request_hash == request_hash && existing.task_id == task_id {
                return Ok(PaSubmitOutcome::Replayed(existing));
            }
            return Ok(PaSubmitOutcome::Conflict);
        }

        let receipt_id = format!("rcpt_{}", Uuid::new_v4().simple());
        let ts = now_rfc3339();
        tx.execute(
            "INSERT INTO pa_operations (
                 server_url, host_id, account_user_id, operation_id, task_id, kind, task_kind,
                 executor, request_hash, request_json, status, receipt_id, approval_id,
                 approval_status, cancel_requested, native_session_id, side_effect_risk,
                 exec_started, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'accepted', ?11, ?12, ?13, 0, ?14, ?15, 0, ?16, ?16)",
            params![
                scope.server_url,
                scope.host_id,
                scope.account_user_id,
                operation_id,
                task_id,
                kind,
                task_kind,
                executor,
                request_hash,
                request_json,
                receipt_id,
                approval_id,
                approval_status,
                native_session_id,
                if side_effect_risk { 1i64 } else { 0i64 },
                ts,
            ],
        )
        .map_err(|e| e.to_string())?;
        let inserted = tx
            .query_row(
                &select_sql,
                params![
                    scope.server_url,
                    scope.host_id,
                    scope.account_user_id,
                    operation_id
                ],
                read_op_row,
            )
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(PaSubmitOutcome::Accepted(inserted))
    }

    pub fn pa_claim_for_execution(
        &self,
        scope: &PersonalAgentScope,
        operation_id: &str,
    ) -> Result<Option<PaOperationRow>, String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let ts = now_rfc3339();
        let changed = tx
            .execute(
                "UPDATE pa_operations
                    SET status = 'running', exec_started = 1, updated_at = ?5
                  WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3
                    AND operation_id = ?4 AND status = 'accepted' AND cancel_requested = 0",
                params![
                    scope.server_url,
                    scope.host_id,
                    scope.account_user_id,
                    operation_id,
                    ts,
                ],
            )
            .map_err(|e| e.to_string())?;
        if changed == 0 {
            tx.commit().map_err(|e| e.to_string())?;
            return Ok(None);
        }
        let sql = format!(
            "SELECT {OP_SELECT_COLS} FROM pa_operations
              WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3 AND operation_id = ?4"
        );
        let row = tx
            .query_row(
                &sql,
                params![
                    scope.server_url,
                    scope.host_id,
                    scope.account_user_id,
                    operation_id
                ],
                read_op_row,
            )
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(Some(row))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn pa_finish_operation_with_event(
        &self,
        scope: &PersonalAgentScope,
        operation_id: &str,
        final_status: &str,
        result_summary: Option<&str>,
        result_json: Option<&str>,
        error_code: Option<&str>,
        error_message: Option<&str>,
        event: &PaOutboxEvent,
    ) -> Result<bool, String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let ts = now_rfc3339();
        let finished_at = is_terminal_pa_status(final_status).then_some(ts.as_str());
        let changed = tx
            .execute(
                "UPDATE pa_operations
                    SET status = ?5,
                        result_summary = ?6,
                        result_json = ?7,
                        error_code = ?8,
                        error_message = ?9,
                        updated_at = ?10,
                        finished_at = COALESCE(?11, finished_at),
                        native_session_id = COALESCE(native_session_id, ?12)
                  WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3
                    AND operation_id = ?4
                    AND status NOT IN ('completed', 'failed', 'canceled')",
                params![
                    scope.server_url,
                    scope.host_id,
                    scope.account_user_id,
                    operation_id,
                    final_status,
                    result_summary,
                    result_json,
                    error_code,
                    error_message,
                    ts,
                    finished_at,
                    event.native_session_id,
                ],
            )
            .map_err(|e| e.to_string())?;
        if changed == 0 {
            tx.commit().map_err(|e| e.to_string())?;
            return Ok(false);
        }
        tx.execute(
            "INSERT OR IGNORE INTO pa_event_outbox (
                 event_id, server_url, host_id, account_user_id, task_id, operation_id, kind,
                 native_session_id, native_turn_id, summary, content, artifacts_json, payload_json,
                 occurred_at, acked_at, attempts, last_sent_at, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, NULL, 0, NULL, ?15)",
            params![
                event.event_id,
                event.server_url,
                event.host_id,
                event.account_user_id,
                event.task_id,
                event.operation_id,
                event.kind,
                event.native_session_id,
                event.native_turn_id,
                event.summary,
                event.content,
                event.artifacts_json,
                event.payload_json,
                event.occurred_at,
                ts,
            ],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(true)
    }

    pub fn pa_cancel_operation(
        &self,
        scope: &PersonalAgentScope,
        operation_id: &str,
        reason: Option<&str>,
    ) -> Result<PaCancelOutcome, String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let select_sql = format!(
            "SELECT {OP_SELECT_COLS} FROM pa_operations
              WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3 AND operation_id = ?4"
        );
        let Some(mut row) = tx
            .query_row(
                &select_sql,
                params![
                    scope.server_url,
                    scope.host_id,
                    scope.account_user_id,
                    operation_id
                ],
                read_op_row,
            )
            .optional()
            .map_err(|e| e.to_string())?
        else {
            tx.commit().map_err(|e| e.to_string())?;
            return Ok(PaCancelOutcome::NotFound);
        };

        if is_terminal_pa_status(&row.status) {
            tx.commit().map_err(|e| e.to_string())?;
            return Ok(PaCancelOutcome::AlreadyTerminal(row));
        }

        let ts = now_rfc3339();
        if row.status == "accepted" && !row.exec_started {
            let summary = reason
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|r| format!("操作在执行前已取消：{r}"))
                .unwrap_or_else(|| "操作在执行前已取消".to_string());
            let payload_json = json!({
                "stopped": true,
                "canceled_before_start": true,
                "reason": reason,
            })
            .to_string();
            tx.execute(
                "UPDATE pa_operations
                    SET status = 'canceled', cancel_requested = 1, result_summary = ?5,
                        updated_at = ?6, finished_at = ?6
                  WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3 AND operation_id = ?4",
                params![
                    scope.server_url,
                    scope.host_id,
                    scope.account_user_id,
                    operation_id,
                    summary,
                    ts,
                ],
            )
            .map_err(|e| e.to_string())?;
            tx.execute(
                "INSERT OR IGNORE INTO pa_event_outbox (
                     event_id, server_url, host_id, account_user_id, task_id, operation_id, kind,
                     native_session_id, native_turn_id, summary, content, artifacts_json, payload_json,
                     occurred_at, acked_at, attempts, last_sent_at, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'canceled', ?7, NULL, ?8, '', '[]', ?9, ?10, NULL, 0, NULL, ?10)",
                params![
                    format!("pa:{operation_id}:final"),
                    scope.server_url,
                    scope.host_id,
                    scope.account_user_id,
                    row.task_id,
                    operation_id,
                    row.native_session_id,
                    summary,
                    payload_json,
                    ts,
                ],
            )
            .map_err(|e| e.to_string())?;
            row.status = "canceled".into();
            row.cancel_requested = true;
            row.result_summary = Some(summary);
            row.updated_at = ts.clone();
            row.finished_at = Some(ts);
            tx.commit().map_err(|e| e.to_string())?;
            return Ok(PaCancelOutcome::CanceledImmediately(row));
        }

        // Running or uncertain: never report canceled/stopped before actual stop confirmation.
        tx.execute(
            "UPDATE pa_operations
                SET cancel_requested = 1, updated_at = ?5
              WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3 AND operation_id = ?4",
            params![
                scope.server_url,
                scope.host_id,
                scope.account_user_id,
                operation_id,
                ts,
            ],
        )
        .map_err(|e| e.to_string())?;
        row.cancel_requested = true;
        row.updated_at = ts;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(PaCancelOutcome::CancelRequested(row))
    }

    /// Reconciles in-flight operations left behind by a previous host process exit/crash:
    /// - Side-effecting operations (`write_file`, `run_command`, `harness`) never auto-re-execute;
    ///   they atomically transition to `uncertain` with a `waiting` outbox event informing the owner.
    /// - Unstarted canceled operations finalize as `canceled` with an outbox event.
    /// - Pure read-only operations (`list_dir`, `read_file`) reset `exec_started = 0` so they can
    ///   safely resume only after fresh grant and local-switch verification on reconnect.
    pub fn pa_recover_interrupted_operations(&self) -> Result<usize, String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let select_sql = format!(
            "SELECT {OP_SELECT_COLS} FROM pa_operations WHERE status IN ('accepted', 'running')"
        );
        let rows: Vec<PaOperationRow> = {
            let mut stmt = tx.prepare(&select_sql).map_err(|e| e.to_string())?;
            let iter = stmt.query_map([], read_op_row).map_err(|e| e.to_string())?;
            iter.filter_map(Result::ok).collect()
        };
        let ts = now_rfc3339();
        let mut recovered = 0usize;

        for row in rows {
            if row.cancel_requested && !row.exec_started {
                let summary = "宿主重启前已请求取消，操作未执行".to_string();
                let payload = json!({
                    "stopped": true,
                    "canceled_before_start": true,
                    "recovered_on_boot": true,
                })
                .to_string();
                tx.execute(
                    "UPDATE pa_operations
                        SET status = 'canceled', result_summary = ?5, updated_at = ?6, finished_at = ?6
                      WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3 AND operation_id = ?4",
                    params![
                        row.server_url,
                        row.host_id,
                        row.account_user_id,
                        row.operation_id,
                        summary,
                        ts,
                    ],
                )
                .map_err(|e| e.to_string())?;
                tx.execute(
                    "INSERT OR IGNORE INTO pa_event_outbox (
                         event_id, server_url, host_id, account_user_id, task_id, operation_id, kind,
                         native_session_id, native_turn_id, summary, content, artifacts_json, payload_json,
                         occurred_at, acked_at, attempts, last_sent_at, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'canceled', ?7, NULL, ?8, '', '[]', ?9, ?10, NULL, 0, NULL, ?10)",
                    params![
                        format!("pa:{}:final", row.operation_id),
                        row.server_url,
                        row.host_id,
                        row.account_user_id,
                        row.task_id,
                        row.operation_id,
                        row.native_session_id,
                        summary,
                        payload,
                        ts,
                    ],
                )
                .map_err(|e| e.to_string())?;
                recovered += 1;
            } else if row.side_effect_risk {
                let summary = format!(
                    "宿主机在执行 {} 期间发生重启，无法确认外部改动是否已生效，已停止自动重做，请核对后告知是否继续",
                    row.executor
                );
                let payload = json!({
                    "uncertain": true,
                    "reconcile_required": true,
                    "reconcile_reason": "host_restarted_uncertain",
                    "side_effect_risk": true,
                    "exec_started": row.exec_started,
                    "executor": row.executor,
                })
                .to_string();
                tx.execute(
                    "UPDATE pa_operations
                        SET status = 'uncertain',
                            error_code = 'host_restarted_uncertain',
                            error_message = ?5,
                            result_summary = ?5,
                            updated_at = ?6
                      WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3 AND operation_id = ?4",
                    params![
                        row.server_url,
                        row.host_id,
                        row.account_user_id,
                        row.operation_id,
                        summary,
                        ts,
                    ],
                )
                .map_err(|e| e.to_string())?;
                tx.execute(
                    "INSERT OR IGNORE INTO pa_event_outbox (
                         event_id, server_url, host_id, account_user_id, task_id, operation_id, kind,
                         native_session_id, native_turn_id, summary, content, artifacts_json, payload_json,
                         occurred_at, acked_at, attempts, last_sent_at, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'waiting', ?7, NULL, ?8, ?8, '[]', ?9, ?10, NULL, 0, NULL, ?10)",
                    params![
                        format!("pa:{}:uncertain", row.operation_id),
                        row.server_url,
                        row.host_id,
                        row.account_user_id,
                        row.task_id,
                        row.operation_id,
                        row.native_session_id,
                        summary,
                        payload,
                        ts,
                    ],
                )
                .map_err(|e| e.to_string())?;
                recovered += 1;
            } else if row.exec_started {
                // Pure read-only query interrupted mid-read: reset to accepted for post-sync resume.
                tx.execute(
                    "UPDATE pa_operations
                        SET status = 'accepted', exec_started = 0, updated_at = ?5
                      WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3 AND operation_id = ?4",
                    params![
                        row.server_url,
                        row.host_id,
                        row.account_user_id,
                        row.operation_id,
                        ts,
                    ],
                )
                .map_err(|e| e.to_string())?;
                recovered += 1;
            }
        }

        tx.commit().map_err(|e| e.to_string())?;
        Ok(recovered)
    }

    pub fn pa_list_readonly_accepted_ops(
        &self,
        server_url: &str,
        host_id: &str,
    ) -> Result<Vec<PaOperationRow>, String> {
        let norm_url = normalize_server_url(server_url);
        let conn = self.conn.lock().unwrap();
        let sql = format!(
            "SELECT {OP_SELECT_COLS} FROM pa_operations
              WHERE server_url = ?1 AND host_id = ?2
                AND status = 'accepted' AND side_effect_risk = 0
                AND exec_started = 0 AND cancel_requested = 0
              ORDER BY created_at ASC"
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let iter = stmt
            .query_map(params![norm_url, host_id.trim()], read_op_row)
            .map_err(|e| e.to_string())?;
        Ok(iter.filter_map(Result::ok).collect())
    }

    pub fn pa_list_pending_outbox(
        &self,
        server_url: &str,
        host_id: &str,
        limit: usize,
    ) -> Result<Vec<PaOutboxEvent>, String> {
        let norm_url = normalize_server_url(server_url);
        let conn = self.conn.lock().unwrap();
        let sql = format!(
            "SELECT {OUTBOX_SELECT_COLS} FROM pa_event_outbox
              WHERE server_url = ?1 AND host_id = ?2 AND acked_at IS NULL
              ORDER BY created_at ASC
              LIMIT ?3"
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let iter = stmt
            .query_map(
                params![norm_url, host_id.trim(), limit as i64],
                read_outbox_row,
            )
            .map_err(|e| e.to_string())?;
        Ok(iter.filter_map(Result::ok).collect())
    }

    pub fn pa_list_pending_outbox_prioritized(
        &self,
        server_url: &str,
        host_id: &str,
        limit: usize,
    ) -> Result<Vec<PaOutboxEvent>, String> {
        let norm_url = normalize_server_url(server_url);
        let conn = self.conn.lock().unwrap();
        let sql = format!(
            "SELECT {OUTBOX_SELECT_COLS} FROM pa_event_outbox
              WHERE server_url = ?1 AND host_id = ?2 AND acked_at IS NULL
              ORDER BY attempts ASC, created_at ASC
              LIMIT ?3"
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let iter = stmt
            .query_map(
                params![norm_url, host_id.trim(), limit as i64],
                read_outbox_row,
            )
            .map_err(|e| e.to_string())?;
        Ok(iter.filter_map(Result::ok).collect())
    }

    pub fn pa_list_due_outbox(
        &self,
        server_url: &str,
        host_id: &str,
        limit: usize,
    ) -> Result<Vec<PaOutboxEvent>, String> {
        let norm_url = normalize_server_url(server_url);
        let conn = self.conn.lock().unwrap();
        let sql = format!(
            "SELECT {OUTBOX_SELECT_COLS} FROM pa_event_outbox
              WHERE server_url = ?1 AND host_id = ?2 AND acked_at IS NULL
              ORDER BY attempts ASC, created_at ASC"
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let iter = stmt
            .query_map(params![norm_url, host_id.trim()], read_outbox_row)
            .map_err(|e| e.to_string())?;
        let now = Utc::now();
        Ok(iter
            .filter_map(Result::ok)
            .filter(|ev| is_outbox_event_due(ev, now))
            .take(limit)
            .collect())
    }

    pub fn pa_reset_outbox_backoff(&self, server_url: &str, host_id: &str) -> Result<(), String> {
        let norm_url = normalize_server_url(server_url);
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE pa_event_outbox
                SET last_sent_at = NULL
              WHERE server_url = ?1 AND host_id = ?2 AND acked_at IS NULL",
            params![norm_url, host_id.trim()],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn pa_mark_outbox_sent(&self, event_id: &str) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE pa_event_outbox
                SET attempts = attempts + 1, last_sent_at = ?2
              WHERE event_id = ?1 AND acked_at IS NULL",
            params![event_id, now_rfc3339()],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn pa_ack_outbox_event(
        &self,
        server_url: &str,
        host_id: &str,
        event_id: &str,
        task_id: &str,
        operation_id: Option<&str>,
    ) -> Result<bool, String> {
        let norm_url = normalize_server_url(server_url);
        let conn = self.conn.lock().unwrap();
        let changed = conn
            .execute(
                "UPDATE pa_event_outbox
                    SET acked_at = ?6
                  WHERE event_id = ?1
                    AND server_url = ?2
                    AND host_id = ?3
                    AND task_id = ?4
                    AND (?5 IS NULL OR operation_id = ?5)
                    AND acked_at IS NULL",
                params![
                    event_id.trim(),
                    norm_url,
                    host_id.trim(),
                    task_id.trim(),
                    operation_id.map(str::trim).filter(|s| !s.is_empty()),
                    now_rfc3339(),
                ],
            )
            .map_err(|e| e.to_string())?;
        Ok(changed > 0)
    }

    pub fn pa_mark_operation_dispatched(
        &self,
        scope: &PersonalAgentScope,
        operation_id: &str,
        result_summary: Option<&str>,
        result_json: Option<&str>,
        event: &PaOutboxEvent,
    ) -> Result<bool, String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let ts = now_rfc3339();
        let changed = tx
            .execute(
                "UPDATE pa_operations
                    SET status = 'running',
                        result_summary = COALESCE(?5, result_summary),
                        result_json = COALESCE(?6, result_json),
                        updated_at = ?7
                  WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3
                    AND operation_id = ?4
                    AND status NOT IN ('completed', 'failed', 'canceled')",
                params![
                    scope.server_url,
                    scope.host_id,
                    scope.account_user_id,
                    operation_id,
                    result_summary,
                    result_json,
                    ts,
                ],
            )
            .map_err(|e| e.to_string())?;
        if changed == 0 {
            tx.commit().map_err(|e| e.to_string())?;
            return Ok(false);
        }
        tx.execute(
            "INSERT OR IGNORE INTO pa_event_outbox (
                 event_id, server_url, host_id, account_user_id, task_id, operation_id, kind,
                 native_session_id, native_turn_id, summary, content, artifacts_json, payload_json,
                 occurred_at, acked_at, attempts, last_sent_at, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, NULL, 0, NULL, ?15)",
            params![
                event.event_id,
                event.server_url,
                event.host_id,
                event.account_user_id,
                event.task_id,
                event.operation_id,
                event.kind,
                event.native_session_id,
                event.native_turn_id,
                event.summary,
                event.content,
                event.artifacts_json,
                event.payload_json,
                event.occurred_at,
                ts,
            ],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(true)
    }

    pub fn pa_settle_operation_from_server(
        &self,
        server_url: &str,
        host_id: &str,
        task_id: &str,
        operation_id: &str,
        final_status: &str,
        summary: Option<&str>,
    ) -> Result<bool, String> {
        if !is_terminal_pa_status(final_status) {
            return Ok(false);
        }
        let norm_url = normalize_server_url(server_url);
        let ts = now_rfc3339();
        let conn = self.conn.lock().unwrap();
        let changed = conn
            .execute(
                "UPDATE pa_operations
                    SET status = ?5,
                        result_summary = COALESCE(?6, result_summary),
                        updated_at = ?7,
                        finished_at = COALESCE(finished_at, ?7)
                  WHERE server_url = ?1 AND host_id = ?2 AND task_id = ?3 AND operation_id = ?4
                    AND status NOT IN ('completed', 'failed', 'canceled')",
                params![
                    norm_url,
                    host_id.trim(),
                    task_id.trim(),
                    operation_id.trim(),
                    final_status,
                    summary,
                    ts,
                ],
            )
            .map_err(|e| e.to_string())?;
        Ok(changed > 0)
    }

    pub fn pa_record_staged_dir(
        &self,
        operation_id: &str,
        staging_dir: &str,
    ) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO pa_staged_attachments(operation_id, staging_dir, created_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(operation_id) DO UPDATE SET staging_dir = excluded.staging_dir",
            params![operation_id.trim(), staging_dir, now_rfc3339()],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn pa_take_staged_dir(&self, operation_id: &str) -> Result<Option<String>, String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let dir: Option<String> = tx
            .query_row(
                "SELECT staging_dir FROM pa_staged_attachments WHERE operation_id = ?1",
                [operation_id.trim()],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if dir.is_some() {
            tx.execute(
                "DELETE FROM pa_staged_attachments WHERE operation_id = ?1",
                [operation_id.trim()],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(dir)
    }

    pub fn pa_list_terminal_staged_ops(&self) -> Result<Vec<String>, String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT s.operation_id
                   FROM pa_staged_attachments s
                   LEFT JOIN pa_operations o ON o.operation_id = s.operation_id
                  WHERE o.operation_id IS NULL
                     OR o.status IN ('completed', 'failed', 'canceled')",
            )
            .map_err(|e| e.to_string())?;
        let iter = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        Ok(iter.filter_map(Result::ok).collect())
    }

    pub fn pa_list_active_staged_op_ids(&self) -> Result<Vec<String>, String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT operation_id
                   FROM pa_operations
                  WHERE status IN ('accepted', 'running')",
            )
            .map_err(|e| e.to_string())?;
        let iter = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        Ok(iter.filter_map(Result::ok).collect())
    }

    pub fn pa_list_staged_tmp_roots(&self) -> Result<Vec<PathBuf>, String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT DISTINCT staging_dir FROM pa_staged_attachments")
            .map_err(|e| e.to_string())?;
        let iter = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for raw in iter.flatten() {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(parent) = Path::new(trimmed).parent() {
                let clean = crate::dirs::clean_path_str(parent);
                let key = normalized_dir_key(&clean);
                if !key.is_empty() && seen.insert(key) {
                    out.push(PathBuf::from(clean));
                }
            }
        }
        Ok(out)
    }

    pub fn pa_list_known_staging_base_roots(&self) -> Result<Vec<PathBuf>, String> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut push_candidate = |path: PathBuf| {
            if path.as_os_str().is_empty() {
                return;
            }
            let resolved = path.canonicalize().unwrap_or(path);
            if crate::dirs::is_sensitive_path(&resolved) {
                return;
            }
            let clean = crate::dirs::clean_path_str(&resolved);
            let key = normalized_dir_key(&clean);
            if !key.is_empty() && seen.insert(key) {
                out.push(PathBuf::from(clean));
            }
        };

        {
            let mut stmt = conn
                .prepare("SELECT settings_json FROM personal_agent_settings")
                .map_err(|e| e.to_string())?;
            let iter = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            for raw in iter.flatten() {
                if let Ok(mut settings) = serde_json::from_str::<PersonalAgentLocalSettings>(&raw) {
                    settings.ensure_canonical();
                    for root in settings.authorized_roots() {
                        push_candidate(root);
                    }
                    for raw_root in settings
                        .allowed_roots
                        .iter()
                        .chain(settings.projects.iter().flat_map(|p| p.directories.iter()))
                    {
                        let p = crate::pa_attachments::resolve_harness_work_dir(raw_root);
                        push_candidate(p);
                    }
                }
            }
        }

        {
            let mut stmt = conn
                .prepare("SELECT candidate_json FROM pa_discovered_projects")
                .map_err(|e| e.to_string())?;
            let iter = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            for raw in iter.flatten() {
                if let Ok(proj) =
                    serde_json::from_str::<crate::pa_discovery::StoredDiscoveredProject>(&raw)
                {
                    for dir in proj.directories {
                        let p = crate::pa_attachments::resolve_harness_work_dir(&dir);
                        push_candidate(p);
                    }
                }
            }
        }

        {
            let mut stmt = conn
                .prepare("SELECT DISTINCT staging_dir FROM pa_staged_attachments")
                .map_err(|e| e.to_string())?;
            let iter = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            for raw in iter.flatten() {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(base) = Path::new(trimmed).parent().and_then(|p| p.parent()) {
                    push_candidate(base.to_path_buf());
                }
            }
        }

        Ok(out)
    }

    pub fn pa_prune_staged_dir(&self, op_dir_name: &str, op_dir_path: &str) -> Result<usize, String> {
        let raw_name = op_dir_name.trim();
        let raw_path = op_dir_path.trim();
        let clean_path = crate::dirs::clean_path_str(Path::new(raw_path));
        let conn = self.conn.lock().unwrap();
        let deleted = if let Ok(uuid) = Uuid::parse_str(raw_name) {
            let hyphenated = uuid.hyphenated().to_string();
            let simple = uuid.simple().to_string();
            conn.execute(
                "DELETE FROM pa_staged_attachments
                  WHERE operation_id IN (?1, ?2, ?3)
                     OR staging_dir IN (?4, ?5)",
                params![hyphenated, simple, raw_name, raw_path, clean_path],
            )
            .map_err(|e| e.to_string())?
        } else {
            conn.execute(
                "DELETE FROM pa_staged_attachments
                  WHERE operation_id = ?1
                     OR staging_dir IN (?2, ?3)",
                params![raw_name, raw_path, clean_path],
            )
            .map_err(|e| e.to_string())?
        };
        Ok(deleted)
    }

    pub fn pa_list_active_operation_users(
        &self,
        server_url: &str,
        host_id: &str,
    ) -> Result<Vec<String>, String> {
        let norm_url = normalize_server_url(server_url);
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT account_user_id FROM pa_operations
                  WHERE server_url = ?1 AND host_id = ?2 AND status IN ('accepted', 'running')",
            )
            .map_err(|e| e.to_string())?;
        let iter = stmt
            .query_map(params![norm_url, host_id.trim()], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        Ok(iter.filter_map(Result::ok).collect())
    }

    pub fn pa_cancel_active_operations_for_revocation(
        &self,
        filter: &PaCancelScopeFilter,
        reason: &str,
        is_handed_off: impl Fn(&str) -> bool,
    ) -> Result<RevocationCancelReport, String> {
        if let PaCancelScopeFilter::Accounts { user_ids, .. } = filter {
            if user_ids.is_empty() {
                return Ok(RevocationCancelReport::default());
            }
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let select_sql = format!(
            "SELECT {OP_SELECT_COLS} FROM pa_operations WHERE status IN ('accepted', 'running')"
        );
        let rows: Vec<PaOperationRow> = {
            let mut stmt = tx.prepare(&select_sql).map_err(|e| e.to_string())?;
            let iter = stmt.query_map([], read_op_row).map_err(|e| e.to_string())?;
            iter.filter_map(Result::ok)
                .filter(|r| filter.matches(&r.server_url, &r.host_id, &r.account_user_id))
                .collect()
        };

        let ts = now_rfc3339();
        let clean_reason = reason.trim();
        let mut report = RevocationCancelReport::default();

        for row in rows {
            if row.status == "accepted" && !row.exec_started {
                let summary = if clean_reason.is_empty() {
                    "操作在执行前已取消".to_string()
                } else {
                    format!("操作在执行前已取消：{clean_reason}")
                };
                let payload_json = json!({
                    "stopped": true,
                    "canceled_before_start": true,
                    "reason": (!clean_reason.is_empty()).then_some(clean_reason),
                })
                .to_string();
                let changed = tx
                    .execute(
                        "UPDATE pa_operations
                            SET status = 'canceled', cancel_requested = 1, result_summary = ?5,
                                updated_at = ?6, finished_at = ?6
                          WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3
                            AND operation_id = ?4 AND status = 'accepted' AND exec_started = 0",
                        params![
                            row.server_url,
                            row.host_id,
                            row.account_user_id,
                            row.operation_id,
                            summary,
                            ts,
                        ],
                    )
                    .map_err(|e| e.to_string())?;
                if changed > 0 {
                    tx.execute(
                        "INSERT OR IGNORE INTO pa_event_outbox (
                             event_id, server_url, host_id, account_user_id, task_id, operation_id, kind,
                             native_session_id, native_turn_id, summary, content, artifacts_json, payload_json,
                             occurred_at, acked_at, attempts, last_sent_at, created_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'canceled', ?7, NULL, ?8, '', '[]', ?9, ?10, NULL, 0, NULL, ?10)",
                        params![
                            format!("pa:{}:final", row.operation_id),
                            row.server_url,
                            row.host_id,
                            row.account_user_id,
                            row.task_id,
                            row.operation_id,
                            row.native_session_id,
                            summary,
                            payload_json,
                            ts,
                        ],
                    )
                    .map_err(|e| e.to_string())?;
                    report.canceled_immediately.push(row.operation_id);
                }
            } else {
                tx.execute(
                    "UPDATE pa_operations
                        SET cancel_requested = 1, updated_at = ?5
                      WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3
                        AND operation_id = ?4 AND status IN ('accepted', 'running')",
                    params![
                        row.server_url,
                        row.host_id,
                        row.account_user_id,
                        row.operation_id,
                        ts,
                    ],
                )
                .map_err(|e| e.to_string())?;
                if row.executor == "antigravity" {
                    let dispatched_in_db = row
                        .result_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                        .and_then(|v| v.get("dispatched_to_native").and_then(|b| b.as_bool()))
                        == Some(true);
                    if is_handed_off(&row.operation_id) || dispatched_in_db {
                        report.unstoppable_handed_off.push(row.operation_id);
                    } else {
                        report.stopping_local.push(row.operation_id);
                    }
                } else {
                    report.stopping_local.push(row.operation_id);
                }
            }
        }

        tx.commit().map_err(|e| e.to_string())?;
        Ok(report)
    }
}

fn is_outbox_event_due(ev: &PaOutboxEvent, now: DateTime<Utc>) -> bool {
    if ev.attempts <= 0 {
        return true;
    }
    let Some(ref last_sent) = ev.last_sent_at else {
        return true;
    };
    let Ok(sent_at) = DateTime::parse_from_rfc3339(last_sent) else {
        return true;
    };
    let shift = ((ev.attempts - 1) as u32).min(4);
    let backoff_secs = (2u64 << shift).min(30);
    now >= sent_at.with_timezone(&Utc) + ChronoDuration::seconds(backoff_secs as i64)
}
