//! 个人 Agent 私聊消息按需详情、列表轻量状态水合与状态变化 WS 轻量推送：
//! - `GET /v1/personal-agent/messages/{id}/detail`：按消息精确取当轮操作、实际发出的指令（verbatim）、
//!   附件、原文 Markdown、截断标志、精准目标、允许动作与产物；同一任务追加后续轮次后旧消息绝不串写。
//! - `hydrate_message_statuses`：仅在个人 Agent 私聊内为未撤回消息附加轻量状态标志（绝不带长指令/正文/本机路径）。
//! - `emit_task_updated`：任务/操作/审批/产物变化时仅向主人本人推送轻量 `personal_agent_task_updated` WS 帧。

use super::artifacts::{self, TaskArtifactView};
use super::tasks::{
    is_terminal_status, is_verbatim_params, load_visible_attachments_map, EventRow, OpRow,
    TaskAttachmentView, OP_ROW_COLUMNS,
};
use super::visibility;
use crate::error::{AppError, AppResult};
use crate::model::{MessageView, WsOut};
use crate::state::SharedState;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

/// 随 `WsOut::PersonalAgentTaskUpdated` 推送的单条消息轻量状态补丁（仅含状态/动作/产物计数，绝不含正文/路径）。
#[derive(Debug, Clone, Serialize)]
pub struct PersonalAgentMessageStatusUpdate {
    pub message_id: Uuid,
    pub status: String,
    pub approval_pending: bool,
    pub can_cancel: bool,
    pub can_approve: bool,
    pub can_reject: bool,
    pub artifact_count: i64,
}

/// 附着在 `MessageView.personal_agent_task` 上的轻量状态标志（仅个人 Agent 私聊未撤回消息可见，
/// 不含长指令、长 Markdown 原文、本机路径或产物正文，供列表与折叠态按需加载详情）。
#[derive(Debug, Clone, Serialize)]
pub struct PersonalAgentMessageStatusView {
    pub task_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_id: Option<Uuid>,
    pub link_source: String,
    pub task_kind: String,
    pub executor: String,
    pub status: String,
    pub task_status: String,
    pub cancel_requested: bool,
    pub has_detail: bool,
    pub has_instruction: bool,
    pub has_result: bool,
    pub artifact_count: i64,
    pub approval_pending: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<Uuid>,
    pub approval_callback_supported: bool,
    pub can_cancel: bool,
    pub can_approve: bool,
    pub can_reject: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageDetailTargetView {
    pub host_id: Uuid,
    pub host_name: String,
    pub host_online: bool,
    pub host_authorized: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_project_id: Option<String>,
    pub work_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_child_session: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_conversation_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageDetailApprovalView {
    pub required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<DateTime<Utc>>,
    pub callback_supported: bool,
    pub native_ui_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub advice: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageDetailOperationView {
    pub id: Uuid,
    pub seq: i64,
    pub kind: String,
    pub tool_name: String,
    pub status: String,
    pub dispatch_state: String,
    pub queued_while_offline: bool,
    pub verbatim: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_message_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_message_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub source_recalled: bool,
    pub instruction: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivered_instruction: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delivered_instruction_truncated: bool,
    pub delivered_attachments: Value,
    pub params: Value,
    pub attachments: Vec<TaskAttachmentView>,
    pub approval: MessageDetailApprovalView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconcile_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconcile_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_summary: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageDetailEventView {
    pub id: Uuid,
    pub external_event_id: String,
    pub kind: String,
    pub summary: String,
    pub content: String,
    pub text_status: String, // full | truncated | summary_only
    pub content_truncated: bool,
    pub content_chars: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub not_started: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    pub occurred_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageDetailActionsView {
    pub can_cancel: bool,
    pub can_approve: bool,
    pub can_reject: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel_target_op_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_op_id: Option<Uuid>,
    pub approval_callback_supported: bool,
    pub native_ui_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageTaskDetailView {
    pub message_id: Uuid,
    pub conversation_id: Uuid,
    pub link_source: String,
    pub task_id: Uuid,
    pub task_kind: String,
    pub executor: String,
    pub title: String,
    pub status: String,
    pub task_status: String,
    pub approval_pending: bool,
    pub cancel_requested: bool,
    pub target: MessageDetailTargetView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<MessageDetailOperationView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<MessageDetailEventView>,
    pub artifacts: Vec<TaskArtifactView>,
    pub task_artifact_count: i64,
    pub actions: MessageDetailActionsView,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct ExactLinkRow {
    link_source: String,
    task_id: Uuid,
    operation_id: Option<Uuid>,
    event_id: Option<Uuid>,
    artifact_id: Option<Uuid>,
}

#[derive(sqlx::FromRow)]
struct DetailTaskRow {
    id: Uuid,
    host_id: Uuid,
    host_name: String,
    live_host_name: Option<String>,
    db_host_online: Option<bool>,
    task_kind: String,
    executor: String,
    project_id: Option<String>,
    project_name: Option<String>,
    native_project_id: Option<String>,
    work_dir: String,
    native_session_id: Option<String>,
    title: String,
    status: String,
    cancel_requested: bool,
    source_message_id: Option<Uuid>,
    last_event_id: Option<Uuid>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

struct TurnStateInput<'a> {
    pa_active: bool,
    host_authorized: bool,
    task_kind: &'a str,
    executor: &'a str,
    task_status: &'a str,
    cancel_requested: bool,
    has_op: bool,
    op_id: Option<Uuid>,
    op_status: Option<&'a str>,
    op_unsent: bool,
    op_dispatched_to_native: bool,
    op_approval_id: Option<Uuid>,
    op_approval_status: Option<&'a str>,
    ev_kind: Option<&'a str>,
    ev_approval_required: bool,
    ev_native_ui_required: bool,
    ev_approval_callback_supported: bool,
    ev_settled_kind: Option<&'a str>,
}

struct ComputedTurnState {
    status: String,
    approval_pending: bool,
    approval_id: Option<Uuid>,
    approval_op_id: Option<Uuid>,
    approval_callback_supported: bool,
    native_ui_required: bool,
    can_cancel: bool,
    can_approve: bool,
    can_reject: bool,
    cancel_target_op_id: Option<Uuid>,
    disabled_reason: Option<String>,
}

/// 详情、批量消息列表与 WS 增量更新共用的单一当轮状态与动作判定：
/// - 有可控 `operation`（Chat 发起的 CLI / local_tool / 离线排队）按该 op 状态与审批协议判定，旧轮终态永不复活；
/// - 无可控 `operation`（桌面手动原生会话提醒）禁止 Chat 取消/审批，并结合同 turn / 后续终态 / 替代 / 显式失效事件收敛旧消息。
fn compute_turn_state_and_actions(input: TurnStateInput<'_>) -> ComputedTurnState {
    let is_antigravity = input.task_kind == "harness" && input.executor == "antigravity";

    if input.has_op {
        let status = input.op_status.unwrap_or(input.task_status).to_string();
        let turn_terminal = is_terminal_status(&status);
        let native_ui_required = is_antigravity || input.ev_native_ui_required;
        let approval_callback_supported =
            !native_ui_required && input.ev_approval_callback_supported;
        let op_cb_pending = !turn_terminal
            && input.op_status == Some("waiting")
            && input.op_approval_status == Some("pending")
            && input.op_approval_id.is_some();
        let ev_native_pending = !turn_terminal
            && input.op_status == Some("waiting")
            && input.ev_approval_required
            && input.ev_settled_kind.is_none();
        let approval_pending = op_cb_pending || ev_native_pending;
        let (approval_id, approval_op_id) = if op_cb_pending {
            (input.op_approval_id, input.op_id)
        } else {
            (None, None)
        };
        let can_approve = input.pa_active
            && input.host_authorized
            && op_cb_pending
            && approval_callback_supported;
        let can_reject = op_cb_pending && approval_callback_supported;
        let native_dispatched_uncancelable = is_antigravity && input.op_dispatched_to_native;
        let can_cancel = !turn_terminal
            && !input.cancel_requested
            && !native_dispatched_uncancelable
            && (input.op_unsent || (input.pa_active && input.host_authorized));
        let cancel_target_op_id = if can_cancel { input.op_id } else { None };
        let disabled_reason = if !input.pa_active {
            Some("personal_agent_disabled".to_string())
        } else if !input.host_authorized {
            Some("host_unauthorized".to_string())
        } else if approval_pending && !approval_callback_supported {
            Some("approval_callback_unsupported".to_string())
        } else if native_dispatched_uncancelable && !turn_terminal {
            Some("native_ui_only".to_string())
        } else {
            None
        };

        return ComputedTurnState {
            status,
            approval_pending,
            approval_id,
            approval_op_id,
            approval_callback_supported,
            native_ui_required,
            can_cancel,
            can_approve,
            can_reject,
            cancel_target_op_id,
            disabled_reason,
        };
    }

    let status = match input.ev_kind {
        Some(ek) if is_terminal_status(ek) => ek.to_string(),
        Some(ek) => {
            if let Some(sk) = input.ev_settled_kind {
                if is_terminal_status(sk) {
                    sk.to_string()
                } else if is_terminal_status(input.task_status) {
                    input.task_status.to_string()
                } else {
                    "superseded".to_string()
                }
            } else if is_terminal_status(input.task_status) {
                input.task_status.to_string()
            } else {
                ek.to_string()
            }
        }
        None => input.task_status.to_string(),
    };
    let settled = is_terminal_status(&status) || status == "superseded";
    let approval_pending = !settled
        && status == "waiting"
        && input.ev_approval_required
        && input.ev_settled_kind.is_none();
    let native_ui_required = is_antigravity || input.ev_native_ui_required || approval_pending;
    let disabled_reason = if !input.pa_active {
        Some("personal_agent_disabled".to_string())
    } else if !input.host_authorized {
        Some("host_unauthorized".to_string())
    } else if approval_pending {
        Some("approval_callback_unsupported".to_string())
    } else if !settled {
        Some("native_ui_only".to_string())
    } else {
        None
    };

    ComputedTurnState {
        status,
        approval_pending,
        approval_id: None,
        approval_op_id: None,
        approval_callback_supported: false,
        native_ui_required,
        can_cancel: false,
        can_approve: false,
        can_reject: false,
        cancel_target_op_id: None,
        disabled_reason,
    }
}

fn event_self_invalidated(payload: &Value) -> bool {
    payload
        .get("approval_resolved")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || payload
            .get("approval_expired")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || payload
            .get("invalidated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || payload
            .get("superseded")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

/// 查询某条非终态事件是否已被同 turn 终态、后续终态、后续新轮 waiting/running 或原生显式失效收敛。
async fn load_event_settlement_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    task_id: Uuid,
    task_last_event_id: Option<Uuid>,
    ev: &EventRow,
) -> AppResult<Option<String>> {
    if is_terminal_status(&ev.kind) {
        return Ok(None);
    }

    let later_kind = sqlx::query_scalar::<_, String>(
        "SELECT CASE
                    WHEN e2.kind IN ('completed', 'failed', 'canceled') THEN e2.kind
                    ELSE 'superseded'
                END AS settled_kind
           FROM agent_events e2
          WHERE e2.owner_id = $1
            AND e2.task_id = $2
            AND e2.id <> $3
            AND NOT (e2.kind = 'running' AND COALESCE((e2.payload_json->>'dispatched_to_native')::boolean, false))
            AND ($4::uuid IS NULL OR e2.operation_id = $4)
            AND (
                ($5::text IS NOT NULL AND e2.native_turn_id = $5 AND e2.kind IN ('completed', 'failed', 'canceled'))
                OR e2.payload_json->>'invalidated_event_id' IN ($3::text, $6)
                OR (
                    $7::text IS NOT NULL AND (
                        e2.payload_json->>'invalidated_approval_id' = $7
                        OR (
                            e2.payload_json->>'approval_id' = $7
                            AND (
                                COALESCE((e2.payload_json->>'approval_resolved')::boolean, false)
                                OR COALESCE((e2.payload_json->>'approval_expired')::boolean, false)
                            )
                        )
                    )
                )
                OR (
                    $5::text IS NOT NULL AND e2.native_turn_id = $5 AND (
                        COALESCE((e2.payload_json->>'approval_resolved')::boolean, false)
                        OR COALESCE((e2.payload_json->>'approval_expired')::boolean, false)
                        OR COALESCE((e2.payload_json->>'turn_ended')::boolean, false)
                    )
                )
                OR (
                    e2.kind IN ('completed', 'failed', 'canceled', 'waiting', 'running')
                    AND (
                        e2.created_at > $8
                        OR e2.occurred_at > $9
                        OR (
                            $10::uuid IS NOT NULL
                            AND e2.id = $10
                            AND $3 <> $10
                            AND e2.created_at >= $8
                        )
                    )
                )
            )
          ORDER BY
            CASE
                WHEN $5::text IS NOT NULL AND e2.native_turn_id = $5 AND e2.kind IN ('completed', 'failed', 'canceled') THEN 1
                WHEN e2.kind IN ('completed', 'failed', 'canceled') THEN 2
                ELSE 3
            END ASC,
            e2.created_at ASC,
            e2.occurred_at ASC
          LIMIT 1",
    )
    .bind(owner_id)
    .bind(task_id)
    .bind(ev.id)
    .bind(ev.operation_id)
    .bind(&ev.native_turn_id)
    .bind(&ev.external_event_id)
    .bind(ev.payload_json.get("approval_id").and_then(Value::as_str))
    .bind(ev.created_at)
    .bind(ev.occurred_at)
    .bind(task_last_event_id)
    .fetch_optional(&mut **tx)
    .await?;

    if later_kind.is_some() {
        return Ok(later_kind);
    }
    if event_self_invalidated(&ev.payload_json) {
        return Ok(Some("superseded".to_string()));
    }
    Ok(None)
}

fn is_unsent_op(op: &OpRow) -> bool {
    matches!(op.status.as_str(), "queued" | "waiting")
        && op.receipt_at.is_none()
        && (op.dispatch_state == "idle"
            || (op.dispatch_state == "awaiting_reconcile"
                && op.reconcile_reason.as_deref() == Some("offline_reconnect")))
}

fn derive_event_text_status(ev: &EventRow) -> (String, bool) {
    let explicit_status = ev
        .payload_json
        .get("text_status")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let flag_truncated = ev
        .payload_json
        .get("content_truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || ev
            .payload_json
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || ev
            .payload_json
            .get("stdout_truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || ev
            .payload_json
            .get("stderr_truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);

    if let Some(ts) = explicit_status {
        let trunc = ts == "truncated" || flag_truncated;
        return (ts.to_string(), trunc);
    }
    if ev.content.is_empty() && !ev.summary.trim().is_empty() {
        return ("summary_only".to_string(), flag_truncated);
    }
    if flag_truncated {
        return ("truncated".to_string(), true);
    }
    ("full".to_string(), false)
}

async fn check_host_authorized_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    host_id: Uuid,
) -> AppResult<bool> {
    let ok = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1
               FROM acp_hosts h
               JOIN acp_host_grants g ON g.host_id = h.id AND g.user_id = $2
              WHERE h.id = $1
                AND g.role IN ('owner', 'operator')
                AND EXISTS (
                    SELECT 1 FROM acp_host_grants og
                      JOIN users ou ON ou.id = og.user_id
                     WHERE og.host_id = h.id
                       AND og.role = 'owner'
                       AND ou.disabled_at IS NULL
                )
                AND EXISTS (
                    SELECT 1 FROM acp_host_tokens ht
                     WHERE ht.host_id = h.id
                       AND ht.revoked_at IS NULL
                       AND (ht.expires_at IS NULL OR ht.expires_at > now())
                )
         )",
    )
    .bind(host_id)
    .bind(owner_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(ok)
}

async fn is_message_recalled_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    message_id: Option<Uuid>,
) -> AppResult<bool> {
    let Some(mid) = message_id else {
        return Ok(false);
    };
    let recalled =
        sqlx::query_scalar::<_, bool>("SELECT deleted_at IS NOT NULL FROM messages WHERE id = $1")
            .bind(mid)
            .fetch_optional(&mut **tx)
            .await?
            .unwrap_or(false);
    Ok(recalled)
}

/// 定位某条具体消息对应的精确任务/当轮操作/当轮事件（绝不盲目取任务最新轮次）。
async fn resolve_exact_message_link_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    message_id: Uuid,
) -> AppResult<Option<ExactLinkRow>> {
    let row = sqlx::query_as::<_, ExactLinkRow>(
        "SELECT link_source, task_id, operation_id, event_id, artifact_id
           FROM (
               SELECT 'artifact_message'::text AS link_source,
                      aa.task_id, aa.operation_id, aa.event_id, aa.id AS artifact_id,
                      1 AS prio, aa.created_at
                 FROM agent_artifacts aa
                 JOIN attachments a ON a.id = aa.attachment_id
                WHERE aa.owner_id = $1 AND aa.message_id = $2 AND a.recalled_at IS NULL
               UNION ALL
               SELECT 'event_reply'::text AS link_source,
                      e.task_id, e.operation_id, e.id AS event_id, NULL::uuid AS artifact_id,
                      2 AS prio, e.created_at
                 FROM agent_events e
                WHERE e.owner_id = $1 AND e.reply_message_id = $2
               UNION ALL
               SELECT 'operation_reply'::text AS link_source,
                      o.task_id, o.id AS operation_id, NULL::uuid AS event_id, NULL::uuid AS artifact_id,
                      3 AS prio, o.created_at
                 FROM agent_operations o
                WHERE o.owner_id = $1 AND o.reply_message_id = $2
               UNION ALL
               SELECT 'operation_source'::text AS link_source,
                      o.task_id, o.id AS operation_id, NULL::uuid AS event_id, NULL::uuid AS artifact_id,
                      4 AS prio, o.created_at
                 FROM agent_operations o
                WHERE o.owner_id = $1 AND o.source_message_id = $2
               UNION ALL
               SELECT 'task_reply'::text AS link_source,
                      t.id AS task_id, NULL::uuid AS operation_id, NULL::uuid AS event_id, NULL::uuid AS artifact_id,
                      5 AS prio, t.created_at
                 FROM agent_tasks t
                WHERE t.owner_id = $1 AND t.reply_message_id = $2
               UNION ALL
               SELECT 'task_source'::text AS link_source,
                      t.id AS task_id, NULL::uuid AS operation_id, NULL::uuid AS event_id, NULL::uuid AS artifact_id,
                      6 AS prio, t.created_at
                 FROM agent_tasks t
                WHERE t.owner_id = $1 AND t.source_message_id = $2
           ) links
          ORDER BY prio ASC, created_at ASC
          LIMIT 1",
    )
    .bind(owner_id)
    .bind(message_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row)
}

async fn load_best_event_for_operation_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    task_id: Uuid,
    operation_id: Uuid,
) -> AppResult<Option<EventRow>> {
    // 优先取该操作的终态或等待事件，避免取到内部 dispatched 事件冒充结果正文；绝不跨到其他操作。
    let row = sqlx::query_as::<_, EventRow>(
        "SELECT id, owner_id, task_id, operation_id, host_id, external_event_id,
                kind, native_session_id, native_turn_id, summary, content,
                artifacts_json, payload_json, content_hash, input_id,
                reply_message_id, occurred_at, created_at
           FROM agent_events
          WHERE owner_id = $1
            AND task_id = $2
            AND operation_id = $3
            AND NOT (kind = 'running' AND COALESCE((payload_json->>'dispatched_to_native')::boolean, false))
          ORDER BY
            CASE
                WHEN kind IN ('completed', 'failed', 'canceled') THEN 1
                WHEN kind = 'waiting' THEN 2
                WHEN kind = 'progress' THEN 3
                ELSE 4
            END ASC,
            created_at DESC
          LIMIT 1",
    )
    .bind(owner_id)
    .bind(task_id)
    .bind(operation_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row)
}

/// `GET /v1/personal-agent/messages/{message_id}/detail`：
/// 仅允许主人本人读取个人 Agent 私聊中未撤回消息对应的当轮任务详情；跨用户、非成员、
/// 非任务消息或已撤回消息一律返回 404。
pub(crate) async fn get_message_detail_for_owner(
    st: &SharedState,
    owner_id: Uuid,
    message_id: Uuid,
) -> AppResult<MessageTaskDetailView> {
    let mut tx = st.pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;

    let pa_row = sqlx::query_as::<_, (Uuid, bool, bool, bool)>(
        "SELECT pa.dm_id, pa.enabled,
                (ou.disabled_at IS NOT NULL), (au.disabled_at IS NOT NULL)
           FROM personal_agents pa
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
          WHERE pa.owner_id = $1",
    )
    .bind(owner_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((dm_id, pa_enabled, owner_disabled, agent_disabled)) = pa_row else {
        return Err(AppError::not_found("message detail not found"));
    };

    // 严格校验消息位于主人的个人 Agent 私聊、主人是有效成员且该消息未被撤回（否则统一 404）。
    let msg_visible = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1
               FROM messages m
               JOIN memberships mb ON mb.conversation_id = m.conversation_id AND mb.user_id = $2
              WHERE m.id = $1
                AND m.conversation_id = $3
                AND m.deleted_at IS NULL
         )",
    )
    .bind(message_id)
    .bind(owner_id)
    .bind(dm_id)
    .fetch_one(&mut *tx)
    .await?;
    if !msg_visible {
        return Err(AppError::not_found("message detail not found"));
    }

    let Some(link) = resolve_exact_message_link_in_tx(&mut tx, owner_id, message_id).await? else {
        return Err(AppError::not_found("message detail not found"));
    };

    let task_row = sqlx::query_as::<_, DetailTaskRow>(
        "SELECT t.id, t.host_id, t.host_name,
                h.name AS live_host_name, h.online AS db_host_online,
                t.task_kind, t.executor, t.project_id, t.project_name,
                t.native_project_id, t.work_dir, t.native_session_id,
                t.title, t.status, t.cancel_requested, t.source_message_id, t.last_event_id,
                t.created_at, t.updated_at
           FROM agent_tasks t
           LEFT JOIN acp_hosts h ON h.id = t.host_id
          WHERE t.id = $1 AND t.owner_id = $2",
    )
    .bind(link.task_id)
    .bind(owner_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("message detail not found"))?;

    // 按精确链接加载当轮事件与当轮操作（不串后续轮次）。
    let mut event_row: Option<EventRow> = if let Some(eid) = link.event_id {
        sqlx::query_as::<_, EventRow>(
            "SELECT id, owner_id, task_id, operation_id, host_id, external_event_id,
                    kind, native_session_id, native_turn_id, summary, content,
                    artifacts_json, payload_json, content_hash, input_id,
                    reply_message_id, occurred_at, created_at
               FROM agent_events
              WHERE id = $1 AND owner_id = $2 AND task_id = $3",
        )
        .bind(eid)
        .bind(owner_id)
        .bind(task_row.id)
        .fetch_optional(&mut *tx)
        .await?
    } else {
        None
    };

    let effective_op_id = link
        .operation_id
        .or_else(|| event_row.as_ref().and_then(|e| e.operation_id));

    let op_row: Option<OpRow> = if let Some(oid) = effective_op_id {
        let sql = format!(
            "SELECT {OP_ROW_COLUMNS}
               FROM agent_operations
              WHERE id = $1 AND owner_id = $2 AND task_id = $3"
        );
        sqlx::query_as::<_, OpRow>(&sql)
            .bind(oid)
            .bind(owner_id)
            .bind(task_row.id)
            .fetch_optional(&mut *tx)
            .await?
    } else {
        None
    };

    if event_row.is_none() {
        if let Some(ref op) = op_row {
            event_row =
                load_best_event_for_operation_in_tx(&mut tx, owner_id, task_row.id, op.id).await?;
        } else if matches!(link.link_source.as_str(), "task_reply" | "task_source") {
            event_row = sqlx::query_as::<_, EventRow>(
                "SELECT id, owner_id, task_id, operation_id, host_id, external_event_id,
                        kind, native_session_id, native_turn_id, summary, content,
                        artifacts_json, payload_json, content_hash, input_id,
                        reply_message_id, occurred_at, created_at
                   FROM agent_events
                  WHERE owner_id = $1
                    AND task_id = $2
                    AND (reply_message_id = $3 OR operation_id IS NULL)
                    AND NOT (kind = 'running' AND COALESCE((payload_json->>'dispatched_to_native')::boolean, false))
                  ORDER BY (reply_message_id = $3) DESC, created_at ASC
                  LIMIT 1",
            )
            .bind(owner_id)
            .bind(task_row.id)
            .bind(message_id)
            .fetch_optional(&mut *tx)
            .await?;
        }
    }

    let task_source_recalled =
        is_message_recalled_in_tx(&mut tx, task_row.source_message_id).await?;
    let op_source_recalled = match op_row.as_ref() {
        Some(op) => is_message_recalled_in_tx(&mut tx, op.source_message_id).await?,
        None => false,
    };

    let host_authorized = check_host_authorized_in_tx(&mut tx, owner_id, task_row.host_id).await?;
    let live_online = st.acp_hosts.get(&task_row.host_id).is_some_and(|c| {
        !c.desktop_account_scoped || c.active_account_user_id == Some(owner_id)
    });
    let host_online = task_row.db_host_online.unwrap_or(false) && live_online;
    let host_name = task_row
        .live_host_name
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| task_row.host_name.clone());

    let pa_active = pa_enabled && !owner_disabled && !agent_disabled;

    // 加载本轮可见产物与任务总可见产物计数（同时覆盖绑定到本轮 event 与绑定到本轮 operation 的按需产物，绝不串到其他轮次）。
    let mut turn_artifacts = match (event_row.as_ref(), op_row.as_ref()) {
        (Some(ev), Some(op)) => {
            artifacts::load_turn_artifacts(&mut *tx, owner_id, Some(ev.id), Some(op.id), true)
                .await?
        }
        (Some(ev), None) => {
            artifacts::load_event_artifacts(&mut *tx, owner_id, ev.id, true).await?
        }
        (None, Some(op)) => {
            artifacts::load_operation_artifacts(&mut *tx, owner_id, op.id, true).await?
        }
        (None, None) => {
            if link.artifact_id.is_some() {
                match artifacts::load_artifact_by_message_id(&mut *tx, owner_id, message_id, true)
                    .await?
                {
                    Some(a) => vec![a],
                    None => Vec::new(),
                }
            } else {
                artifacts::load_task_artifacts(&mut *tx, owner_id, task_row.id, true).await?
            }
        }
    };
    if link.artifact_id.is_some() {
        if let Some(cur) =
            artifacts::load_artifact_by_message_id(&mut *tx, owner_id, message_id, true).await?
        {
            if !turn_artifacts
                .iter()
                .any(|a| a.artifact_id == cur.artifact_id)
            {
                turn_artifacts.insert(0, cur);
            }
        }
    }
    // `turn_artifacts` 为当轮可见产物（按本轮 event / operation 隔离）；
    // `task_artifact_count` 为整项任务的可见产物总数（供详情弹窗「共 N 个产物」与徽标对比展示）。
    let task_artifact_count =
        artifacts::count_visible_task_artifacts(&mut *tx, owner_id, task_row.id).await?;

    // 统一读时可见性脱敏（与 GET /tasks/{id} 共用 visibility 模块，绝不泄露已撤回指令/附件 ID/本机路径）。
    let op_slice: Vec<OpRow> = op_row.iter().cloned().collect();
    let ev_slice: Vec<EventRow> = event_row.iter().cloned().collect();
    let all_att_ids = visibility::collect_attachment_ids_from_rows(&op_slice, &ev_slice);
    let visible_atts = load_visible_attachments_map(&mut *tx, owner_id, &all_att_ids).await?;
    let visible_artifact_att_ids: HashSet<Uuid> = turn_artifacts
        .iter()
        .filter(|a| a.available)
        .map(|a| a.attachment_id)
        .collect();

    let (reconcile_msg_ids, reconcile_seqs) =
        visibility::collect_offline_reconcile_refs(&ev_slice);
    let (recalled_dm_ids, recalled_dm_seqs) = visibility::load_recalled_dm_messages(
        &mut *tx,
        dm_id,
        &reconcile_msg_ids,
        &reconcile_seqs,
    )
    .await?;
    let op_src_missing = op_row.as_ref().is_none_or(|o| o.source_message_id.is_none());
    let effective_op_source_recalled =
        op_source_recalled || (op_src_missing && task_source_recalled);

    let (sanitized_op, op_vis_ctx) = match op_row.as_ref() {
        Some(op) => {
            let (v, ctx) = visibility::sanitize_operation_view(
                op.clone(),
                effective_op_source_recalled,
                &visible_atts,
            );
            (Some(v), Some(ctx))
        }
        None => (None, None),
    };
    let sanitized_ev = event_row.as_ref().map(|ev| {
        visibility::sanitize_event_view_with_recalled_excerpts(
            ev.clone(),
            op_vis_ctx.as_ref(),
            effective_op_source_recalled,
            &visible_atts,
            &visible_artifact_att_ids,
            &recalled_dm_ids,
            &recalled_dm_seqs,
        )
    });

    let ev_settled_kind = match event_row.as_ref() {
        Some(ev) => {
            load_event_settlement_in_tx(&mut tx, owner_id, task_row.id, task_row.last_event_id, ev)
                .await?
        }
        None => None,
    };

    let ev_payload = sanitized_ev.as_ref().map(|e| &e.payload);
    let ev_approval_required = ev_payload
        .and_then(|p| p.get("approval_required"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ev_native_ui_required = ev_payload
        .and_then(|p| p.get("native_ui_required"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ev_approval_callback_supported = ev_payload
        .and_then(|p| p.get("approval_callback_supported"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let is_child_session = ev_payload
        .and_then(|p| p.get("is_child_session"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let child_conversation_id = ev_payload
        .and_then(|p| p.get("child_conversation_id"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let advice = ev_payload
        .and_then(|p| p.get("advice"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let op_unsent = op_row.as_ref().is_some_and(is_unsent_op);
    let op_dispatched_to_native = op_row
        .as_ref()
        .is_some_and(|o| o.receipt_status.as_deref() == Some("dispatched"));

    let turn_state = compute_turn_state_and_actions(TurnStateInput {
        pa_active,
        host_authorized,
        task_kind: &task_row.task_kind,
        executor: &task_row.executor,
        task_status: &task_row.status,
        cancel_requested: task_row.cancel_requested,
        has_op: op_row.is_some(),
        op_id: op_row.as_ref().map(|o| o.id),
        op_status: op_row.as_ref().map(|o| o.status.as_str()),
        op_unsent,
        op_dispatched_to_native,
        op_approval_id: op_row.as_ref().and_then(|o| o.approval_id),
        op_approval_status: op_row.as_ref().and_then(|o| o.approval_status.as_deref()),
        ev_kind: event_row.as_ref().map(|e| e.kind.as_str()),
        ev_approval_required,
        ev_native_ui_required,
        ev_approval_callback_supported,
        ev_settled_kind: ev_settled_kind.as_deref(),
    });

    let operation_view = match (op_row.as_ref(), sanitized_op) {
        (Some(op), Some(clean_op)) => Some(MessageDetailOperationView {
            id: op.id,
            seq: op.seq,
            kind: op.kind.clone(),
            tool_name: op.tool_name.clone(),
            status: op.status.clone(),
            dispatch_state: op.dispatch_state.clone(),
            queued_while_offline: op.queued_while_offline,
            verbatim: is_verbatim_params(&op.params_json),
            source_message_id: op.source_message_id,
            reply_message_id: op.reply_message_id,
            source_recalled: clean_op.source_recalled,
            instruction: clean_op.instruction,
            delivered_instruction: clean_op.delivered_instruction,
            delivered_instruction_truncated: clean_op.delivered_instruction_truncated,
            delivered_attachments: clean_op.delivered_attachments,
            params: clean_op.params,
            attachments: clean_op.attachments,
            approval: MessageDetailApprovalView {
                required: op.approval_required || ev_approval_required,
                id: op.approval_id,
                status: op.approval_status.clone(),
                decided_at: op.approval_decided_at,
                callback_supported: turn_state.approval_callback_supported,
                native_ui_required: turn_state.native_ui_required,
                advice,
            },
            reconcile_status: op.reconcile_status.clone(),
            reconcile_reason: op.reconcile_reason.clone(),
            receipt_status: op.receipt_status.clone(),
            receipt_at: op.receipt_at,
            result_summary: op.result_summary.clone(),
            created_at: op.created_at,
            updated_at: op.updated_at,
        }),
        _ => None,
    };

    // 构造当轮事件视图（正常结果正文逐字保留不 trim；派发事件按统一可见性脱敏）。
    let event_view = match (event_row.as_ref(), sanitized_ev) {
        (Some(raw_ev), Some(clean_ev)) => {
            let (text_status, content_truncated) = derive_event_text_status(raw_ev);
            let not_started = clean_ev
                .payload
                .get("not_started")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let reason_code = clean_ev
                .payload
                .get("reason_code")
                .or_else(|| clean_ev.payload.get("error_code"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let content_chars = clean_ev.content.chars().count();
            Some(MessageDetailEventView {
                id: clean_ev.id,
                external_event_id: clean_ev.external_event_id,
                kind: clean_ev.kind,
                summary: clean_ev.summary,
                content: clean_ev.content,
                text_status,
                content_truncated,
                content_chars,
                not_started,
                reason_code,
                occurred_at: clean_ev.occurred_at,
            })
        }
        _ => None,
    };

    let target = MessageDetailTargetView {
        host_id: task_row.host_id,
        host_name,
        host_online,
        host_authorized,
        project_id: task_row.project_id,
        project_name: task_row.project_name,
        native_project_id: task_row.native_project_id,
        work_dir: task_row.work_dir,
        native_session_id: event_row
            .as_ref()
            .and_then(|e| e.native_session_id.clone())
            .or(task_row.native_session_id),
        native_turn_id: event_row.as_ref().and_then(|e| e.native_turn_id.clone()),
        is_child_session,
        child_conversation_id,
    };

    let title = if task_source_recalled {
        visibility::RECALLED_SOURCE_TITLE.to_string()
    } else {
        task_row.title
    };

    tx.commit().await?;

    Ok(MessageTaskDetailView {
        message_id,
        conversation_id: dm_id,
        link_source: link.link_source,
        task_id: task_row.id,
        task_kind: task_row.task_kind,
        executor: task_row.executor,
        title,
        status: turn_state.status,
        task_status: task_row.status,
        approval_pending: turn_state.approval_pending,
        cancel_requested: task_row.cancel_requested,
        target,
        operation: operation_view,
        event: event_view,
        artifacts: turn_artifacts,
        task_artifact_count,
        actions: MessageDetailActionsView {
            can_cancel: turn_state.can_cancel,
            can_approve: turn_state.can_approve,
            can_reject: turn_state.can_reject,
            cancel_target_op_id: turn_state.cancel_target_op_id,
            approval_id: turn_state.approval_id,
            approval_op_id: turn_state.approval_op_id,
            approval_callback_supported: turn_state.approval_callback_supported,
            native_ui_required: turn_state.native_ui_required,
            disabled_reason: turn_state.disabled_reason,
        },
        created_at: task_row.created_at,
        updated_at: task_row.updated_at,
    })
}

#[derive(sqlx::FromRow)]
struct HydrateLinkRow {
    message_id: Uuid,
    link_source: String,
    task_id: Uuid,
    task_kind: String,
    executor: String,
    task_status: String,
    cancel_requested: bool,
    host_authorized: bool,
    operation_id: Option<Uuid>,
    op_status: Option<String>,
    op_receipt_status: Option<String>,
    op_receipt_at: Option<DateTime<Utc>>,
    op_dispatch_state: Option<String>,
    op_reconcile_reason: Option<String>,
    op_approval_id: Option<Uuid>,
    op_approval_status: Option<String>,
    op_has_instruction: bool,
    op_source_recalled: bool,
    event_id: Option<Uuid>,
    ev_kind: Option<String>,
    ev_has_result: bool,
    ev_approval_required: bool,
    ev_native_ui_required: bool,
    ev_approval_callback_supported: bool,
    ev_settled_kind: Option<String>,
    artifact_count: i64,
}

/// 批量计算给定消息 ID 集合的轻量任务状态视图（供列表水合与 WS 增量更新共同复用）。
async fn compute_message_statuses_for_ids(
    pool: &PgPool,
    owner_id: Uuid,
    pa_active: bool,
    candidate_ids: &[Uuid],
) -> HashMap<Uuid, PersonalAgentMessageStatusView> {
    if candidate_ids.is_empty() {
        return HashMap::new();
    }

    let Ok(rows) = sqlx::query_as::<_, HydrateLinkRow>(
        "WITH raw_links AS (
             SELECT aa.message_id, 'artifact_message'::text AS link_source,
                    aa.task_id, aa.operation_id, aa.event_id, 1 AS prio, aa.created_at
               FROM agent_artifacts aa
               JOIN attachments a ON a.id = aa.attachment_id
              WHERE aa.owner_id = $1 AND aa.message_id = ANY($2) AND a.recalled_at IS NULL
             UNION ALL
             SELECT e.reply_message_id AS message_id, 'event_reply'::text AS link_source,
                    e.task_id, e.operation_id, e.id AS event_id, 2 AS prio, e.created_at
               FROM agent_events e
              WHERE e.owner_id = $1 AND e.reply_message_id = ANY($2)
             UNION ALL
             SELECT o.reply_message_id AS message_id, 'operation_reply'::text AS link_source,
                    o.task_id, o.id AS operation_id, NULL::uuid AS event_id, 3 AS prio, o.created_at
               FROM agent_operations o
              WHERE o.owner_id = $1 AND o.reply_message_id = ANY($2)
             UNION ALL
             SELECT o.source_message_id AS message_id, 'operation_source'::text AS link_source,
                    o.task_id, o.id AS operation_id, NULL::uuid AS event_id, 4 AS prio, o.created_at
               FROM agent_operations o
              WHERE o.owner_id = $1 AND o.source_message_id = ANY($2)
             UNION ALL
             SELECT t.reply_message_id AS message_id, 'task_reply'::text AS link_source,
                    t.id AS task_id, NULL::uuid AS operation_id, NULL::uuid AS event_id, 5 AS prio, t.created_at
               FROM agent_tasks t
              WHERE t.owner_id = $1 AND t.reply_message_id = ANY($2)
             UNION ALL
             SELECT t.source_message_id AS message_id, 'task_source'::text AS link_source,
                    t.id AS task_id, NULL::uuid AS operation_id, NULL::uuid AS event_id, 6 AS prio, t.created_at
               FROM agent_tasks t
              WHERE t.owner_id = $1 AND t.source_message_id = ANY($2)
         ),
         best_links AS (
             SELECT DISTINCT ON (message_id)
                    message_id, link_source, task_id, operation_id, event_id
               FROM raw_links
              ORDER BY message_id, prio ASC, created_at ASC
         )
         SELECT b.message_id,
                b.link_source,
                t.id AS task_id,
                t.task_kind,
                t.executor,
                t.status AS task_status,
                t.cancel_requested,
                EXISTS(
                    SELECT 1
                      FROM acp_hosts h
                      JOIN acp_host_grants g ON g.host_id = h.id AND g.user_id = $1
                     WHERE h.id = t.host_id
                       AND g.role IN ('owner', 'operator')
                       AND EXISTS (
                           SELECT 1 FROM acp_host_grants og
                             JOIN users ou ON ou.id = og.user_id
                            WHERE og.host_id = h.id AND og.role = 'owner' AND ou.disabled_at IS NULL
                       )
                       AND EXISTS (
                           SELECT 1 FROM acp_host_tokens ht
                            WHERE ht.host_id = h.id AND ht.revoked_at IS NULL
                              AND (ht.expires_at IS NULL OR ht.expires_at > now())
                       )
                ) AS host_authorized,
                COALESCE(b.operation_id, ev.operation_id) AS operation_id,
                op.status AS op_status,
                op.receipt_status AS op_receipt_status,
                op.receipt_at AS op_receipt_at,
                op.dispatch_state AS op_dispatch_state,
                op.reconcile_reason AS op_reconcile_reason,
                op.approval_id AS op_approval_id,
                op.approval_status AS op_approval_status,
                (op.id IS NOT NULL AND (op.instruction <> '' OR op.delivered_instruction IS NOT NULL)) AS op_has_instruction,
                COALESCE(src_m.deleted_at IS NOT NULL, false) AS op_source_recalled,
                ev.id AS event_id,
                ev.kind AS ev_kind,
                (ev.id IS NOT NULL AND (ev.content <> '' OR ev.summary <> '')) AS ev_has_result,
                COALESCE((ev.payload_json->>'approval_required')::boolean, false) AS ev_approval_required,
                COALESCE((ev.payload_json->>'native_ui_required')::boolean, false) AS ev_native_ui_required,
                COALESCE((ev.payload_json->>'approval_callback_supported')::boolean, true) AS ev_approval_callback_supported,
                CASE
                    WHEN ev.id IS NULL OR ev.kind IN ('completed', 'failed', 'canceled') THEN NULL
                    ELSE COALESCE(
                        ev_settle.settled_kind,
                        CASE
                            WHEN COALESCE((ev.payload_json->>'approval_resolved')::boolean, false)
                                 OR COALESCE((ev.payload_json->>'approval_expired')::boolean, false)
                                 OR COALESCE((ev.payload_json->>'invalidated')::boolean, false)
                                 OR COALESCE((ev.payload_json->>'superseded')::boolean, false)
                            THEN 'superseded'
                            ELSE NULL
                        END
                    )
                END AS ev_settled_kind,
                -- 列表气泡徽标 `artifact_count` 保持当轮维度（对应 `turn_artifacts.len()`），
                -- 与详情中的任务总数 `task_artifact_count` 区分。
                (
                    SELECT count(*)
                      FROM agent_artifacts aa
                      JOIN attachments a ON a.id = aa.attachment_id
                      LEFT JOIN messages am ON am.id = aa.message_id
                     WHERE aa.owner_id = $1
                       AND aa.task_id = t.id
                       AND a.recalled_at IS NULL
                       AND (aa.message_id IS NULL OR am.deleted_at IS NULL)
                       AND (
                           (ev.id IS NOT NULL AND aa.event_id = ev.id)
                           OR (op.id IS NOT NULL AND aa.operation_id = op.id AND (ev.id IS NULL OR aa.event_id IS NULL))
                           OR (ev.id IS NULL AND op.id IS NULL)
                       )
                ) AS artifact_count
           FROM best_links b
           JOIN agent_tasks t ON t.id = b.task_id AND t.owner_id = $1
           LEFT JOIN LATERAL (
               SELECT e.id, e.operation_id, e.external_event_id, e.kind, e.native_turn_id,
                      e.content, e.summary, e.payload_json, e.occurred_at, e.created_at
                 FROM agent_events e
                WHERE e.owner_id = $1
                  AND e.task_id = t.id
                  AND (
                      (b.event_id IS NOT NULL AND e.id = b.event_id)
                      OR (
                          b.event_id IS NULL
                          AND b.operation_id IS NOT NULL
                          AND e.operation_id = b.operation_id
                          AND NOT (e.kind = 'running' AND COALESCE((e.payload_json->>'dispatched_to_native')::boolean, false))
                      )
                  )
                ORDER BY
                  CASE
                      WHEN e.kind IN ('completed', 'failed', 'canceled') THEN 1
                      WHEN e.kind = 'waiting' THEN 2
                      WHEN e.kind = 'progress' THEN 3
                      ELSE 4
                  END ASC,
                  e.created_at DESC
                LIMIT 1
           ) ev ON true
           LEFT JOIN LATERAL (
               SELECT CASE
                          WHEN e2.kind IN ('completed', 'failed', 'canceled') THEN e2.kind
                          ELSE 'superseded'
                      END AS settled_kind
                 FROM agent_events e2
                WHERE ev.id IS NOT NULL
                  AND ev.kind NOT IN ('completed', 'failed', 'canceled')
                  AND e2.owner_id = $1
                  AND e2.task_id = t.id
                  AND e2.id <> ev.id
                  AND NOT (e2.kind = 'running' AND COALESCE((e2.payload_json->>'dispatched_to_native')::boolean, false))
                  AND (ev.operation_id IS NULL OR e2.operation_id = ev.operation_id)
                  AND (
                      (ev.native_turn_id IS NOT NULL AND e2.native_turn_id = ev.native_turn_id AND e2.kind IN ('completed', 'failed', 'canceled'))
                      OR e2.payload_json->>'invalidated_event_id' IN (ev.id::text, ev.external_event_id)
                      OR (
                          ev.payload_json->>'approval_id' IS NOT NULL AND (
                              e2.payload_json->>'invalidated_approval_id' = ev.payload_json->>'approval_id'
                              OR (
                                  e2.payload_json->>'approval_id' = ev.payload_json->>'approval_id'
                                  AND (
                                      COALESCE((e2.payload_json->>'approval_resolved')::boolean, false)
                                      OR COALESCE((e2.payload_json->>'approval_expired')::boolean, false)
                                  )
                              )
                          )
                      )
                      OR (
                          ev.native_turn_id IS NOT NULL AND e2.native_turn_id = ev.native_turn_id AND (
                              COALESCE((e2.payload_json->>'approval_resolved')::boolean, false)
                              OR COALESCE((e2.payload_json->>'approval_expired')::boolean, false)
                              OR COALESCE((e2.payload_json->>'turn_ended')::boolean, false)
                          )
                      )
                      OR (
                          e2.kind IN ('completed', 'failed', 'canceled', 'waiting', 'running')
                          AND (
                              e2.created_at > ev.created_at
                              OR e2.occurred_at > ev.occurred_at
                              OR (
                                  t.last_event_id IS NOT NULL
                                  AND e2.id = t.last_event_id
                                  AND ev.id <> t.last_event_id
                                  AND e2.created_at >= ev.created_at
                              )
                          )
                      )
                  )
                ORDER BY
                  CASE
                      WHEN ev.native_turn_id IS NOT NULL AND e2.native_turn_id = ev.native_turn_id AND e2.kind IN ('completed', 'failed', 'canceled') THEN 1
                      WHEN e2.kind IN ('completed', 'failed', 'canceled') THEN 2
                      ELSE 3
                  END ASC,
                  e2.created_at ASC,
                  e2.occurred_at ASC
                LIMIT 1
           ) ev_settle ON true
           LEFT JOIN agent_operations op
             ON op.id = COALESCE(b.operation_id, ev.operation_id) AND op.owner_id = $1
           LEFT JOIN messages src_m ON src_m.id = op.source_message_id",
    )
    .bind(owner_id)
    .bind(candidate_ids)
    .fetch_all(pool)
    .await
    else {
        return HashMap::new();
    };

    let mut by_msg = HashMap::<Uuid, PersonalAgentMessageStatusView>::with_capacity(rows.len());
    for r in rows {
        let op_unsent = r
            .op_status
            .as_deref()
            .is_some_and(|s| matches!(s, "queued" | "waiting"))
            && r.op_receipt_at.is_none()
            && (r.op_dispatch_state.as_deref() == Some("idle")
                || (r.op_dispatch_state.as_deref() == Some("awaiting_reconcile")
                    && r.op_reconcile_reason.as_deref() == Some("offline_reconnect")));
        let op_dispatched_to_native = r.op_receipt_status.as_deref() == Some("dispatched");
        let computed = compute_turn_state_and_actions(TurnStateInput {
            pa_active,
            host_authorized: r.host_authorized,
            task_kind: &r.task_kind,
            executor: &r.executor,
            task_status: &r.task_status,
            cancel_requested: r.cancel_requested,
            has_op: r.operation_id.is_some() && r.op_status.is_some(),
            op_id: r.operation_id,
            op_status: r.op_status.as_deref(),
            op_unsent,
            op_dispatched_to_native,
            op_approval_id: r.op_approval_id,
            op_approval_status: r.op_approval_status.as_deref(),
            ev_kind: r.ev_kind.as_deref(),
            ev_approval_required: r.ev_approval_required,
            ev_native_ui_required: r.ev_native_ui_required,
            ev_approval_callback_supported: r.ev_approval_callback_supported,
            ev_settled_kind: r.ev_settled_kind.as_deref(),
        });

        by_msg.insert(
            r.message_id,
            PersonalAgentMessageStatusView {
                task_id: r.task_id,
                operation_id: r.operation_id,
                event_id: r.event_id,
                link_source: r.link_source,
                task_kind: r.task_kind,
                executor: r.executor,
                status: computed.status,
                task_status: r.task_status,
                cancel_requested: r.cancel_requested,
                has_detail: true,
                has_instruction: r.op_has_instruction && !r.op_source_recalled,
                has_result: r.ev_has_result,
                artifact_count: r.artifact_count,
                approval_pending: computed.approval_pending,
                approval_id: computed.approval_id,
                approval_callback_supported: computed.approval_callback_supported,
                can_cancel: computed.can_cancel,
                can_approve: computed.can_approve,
                can_reject: computed.can_reject,
            },
        );
    }
    by_msg
}

/// 批量查询可重试失败提示消息对应的输入 ID（仅主人唯一 DM、未撤回、未禁用、非显式 retryable=false 且源消息/批次项均未撤回）。
async fn compute_retry_inputs_for_notices(
    pool: &PgPool,
    owner_id: Uuid,
    dm_id: Uuid,
    notice_ids: &[Uuid],
) -> HashMap<Uuid, Uuid> {
    if notice_ids.is_empty() {
        return HashMap::new();
    }
    let notice_strs: Vec<String> = notice_ids.iter().map(Uuid::to_string).collect();
    let Ok(rows) = sqlx::query_as::<_, (String, Uuid)>(
        "SELECT i.result_summary->>'notice_message_id' AS notice_id,
                i.id AS input_id
           FROM agent_inputs i
          WHERE i.owner_id = $1
            AND i.dm_id = $2
            AND i.status = 'failed'
            AND i.reply_message_id IS NULL
            AND i.last_error IS DISTINCT FROM 'personal_agent_disabled'
            AND COALESCE(i.result_summary->'retryable', 'true'::jsonb) IS DISTINCT FROM 'false'::jsonb
            AND i.result_summary->>'notice_message_id' = ANY($3)
            AND (
                i.message_id IS NULL
                OR EXISTS(
                    SELECT 1 FROM messages sm
                     WHERE sm.id = i.message_id AND sm.deleted_at IS NULL
                )
            )
            AND (
                i.batch_id IS NULL
                OR (
                    EXISTS(
                        SELECT 1 FROM agent_input_batch_items bi
                         WHERE bi.batch_id = i.batch_id
                    )
                    AND NOT EXISTS(
                        SELECT 1
                          FROM agent_input_batch_items bi
                          JOIN messages bm ON bm.id = bi.message_id
                         WHERE bi.batch_id = i.batch_id
                           AND bm.deleted_at IS NOT NULL
                    )
                )
            )
          ORDER BY i.updated_at DESC",
    )
    .bind(owner_id)
    .bind(dm_id)
    .bind(&notice_strs)
    .fetch_all(pool)
    .await
    else {
        return HashMap::new();
    };
    let mut by_notice = HashMap::with_capacity(rows.len());
    for (raw_notice_id, input_id) in rows {
        if let Ok(nid) = Uuid::parse_str(raw_notice_id.trim()) {
            by_notice.entry(nid).or_insert(input_id);
        }
    }
    by_notice
}

/// 批量为个人 Agent 私聊的未撤回消息水合轻量 `personal_agent_task` 状态徽标与可重试输入 ID。
/// 非个人 Agent 私聊或非主人视角直接零开销跳过；不携带长正文/长指令/本机路径。
pub async fn hydrate_message_statuses(pool: &PgPool, viewer: Uuid, messages: &mut [MessageView]) {
    if messages.is_empty() {
        return;
    }

    let Ok(Some((dm_id, agent_user_id, pa_enabled, owner_disabled, agent_disabled))) =
        sqlx::query_as::<_, (Uuid, Uuid, bool, bool, bool)>(
            "SELECT pa.dm_id, pa.agent_user_id, pa.enabled,
                    (ou.disabled_at IS NOT NULL), (au.disabled_at IS NOT NULL)
               FROM personal_agents pa
               JOIN users ou ON ou.id = pa.owner_id
               JOIN users au ON au.id = pa.agent_user_id
              WHERE pa.owner_id = $1",
        )
        .bind(viewer)
        .fetch_optional(pool)
        .await
    else {
        return;
    };

    let candidate_ids: Vec<Uuid> = messages
        .iter()
        .filter(|m| m.conversation_id == dm_id && m.deleted_at.is_none())
        .map(|m| m.id)
        .collect();
    if candidate_ids.is_empty() {
        return;
    }

    let pa_active = pa_enabled && !owner_disabled && !agent_disabled;
    let mut by_msg =
        compute_message_statuses_for_ids(pool, viewer, pa_active, &candidate_ids).await;
    let mut retry_by_notice = if pa_active {
        let notice_ids: Vec<Uuid> = messages
            .iter()
            .filter(|m| {
                m.conversation_id == dm_id
                    && m.deleted_at.is_none()
                    && m.sender_id == agent_user_id
            })
            .map(|m| m.id)
            .collect();
        compute_retry_inputs_for_notices(pool, viewer, dm_id, &notice_ids).await
    } else {
        HashMap::new()
    };

    for msg in messages.iter_mut() {
        if msg.deleted_at.is_none() {
            if let Some(status) = by_msg.remove(&msg.id) {
                msg.personal_agent_task = Some(status);
            }
            if let Some(input_id) = retry_by_notice.remove(&msg.id) {
                msg.personal_agent_retry_input_id = Some(input_id);
            }
        }
    }
}

/// 失败输入重试、停用或源消息撤回后，向在线主人全端推送对应提示消息的最新视图以同步撤下重试入口。
pub(crate) async fn emit_retry_notice_updates(
    st: &SharedState,
    owner_id: Uuid,
    dm_id: Uuid,
    notice_ids: &[Uuid],
) {
    if notice_ids.is_empty() || !st.is_online(owner_id) {
        return;
    }
    let mut seen = HashSet::new();
    let deduped: Vec<Uuid> = notice_ids
        .iter()
        .copied()
        .filter(|id| seen.insert(*id))
        .collect();
    let Ok(msgs) = crate::domain::messages_by_ids(&st.pool, dm_id, owner_id, &deduped).await
    else {
        return;
    };
    for msg in msgs {
        let edit_version = msg.edit_version;
        if let Ok(text) = serde_json::to_string(&WsOut::MessageUpdated {
            conversation_id: dm_id,
            message: msg,
            edit_version,
        }) {
            st.send_to_user(owner_id, &text);
        }
    }
}

/// 在任务/操作/审批/产物状态变化后，仅向主人本人推送一条轻量 `personal_agent_task_updated` WS 帧
/// （携带各受影响消息的最新轻量状态补丁 `message_updates`，让旧轮待审批/可取消立即失效，不含任何正文/路径）。
/// 返回 `true` 表示已成功向在线主人发出定向更新帧；若无已渲染关联消息或主人离线则返回 `false`。
pub(crate) async fn emit_task_updated(
    st: &SharedState,
    owner_id: Uuid,
    dm_id: Uuid,
    task_id: Uuid,
    focus_op_id: Option<Uuid>,
) -> bool {
    if !st.is_online(owner_id) {
        return false;
    }

    let Ok(Some((
        task_status,
        cancel_requested,
        updated_at,
        pa_enabled,
        owner_disabled,
        agent_disabled,
    ))) = sqlx::query_as::<_, (String, bool, DateTime<Utc>, bool, bool, bool)>(
        "SELECT t.status, t.cancel_requested, t.updated_at,
                    pa.enabled, (ou.disabled_at IS NOT NULL), (au.disabled_at IS NOT NULL)
               FROM agent_tasks t
               JOIN personal_agents pa ON pa.owner_id = t.owner_id
               JOIN users ou ON ou.id = pa.owner_id
               JOIN users au ON au.id = pa.agent_user_id
              WHERE t.id = $1 AND t.owner_id = $2",
    )
    .bind(task_id)
    .bind(owner_id)
    .fetch_optional(&st.pool)
    .await
    else {
        return false;
    };
    let pa_active = pa_enabled && !owner_disabled && !agent_disabled;

    let (operation_status, approval_status) = if let Some(oid) = focus_op_id {
        sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT status, approval_status
               FROM agent_operations
              WHERE id = $1 AND task_id = $2 AND owner_id = $3",
        )
        .bind(oid)
        .bind(task_id)
        .bind(owner_id)
        .fetch_optional(&st.pool)
        .await
        .ok()
        .flatten()
        .map(|(s, a)| (Some(s), a))
        .unwrap_or((None, None))
    } else {
        (None, None)
    };

    let Ok(raw_msg_ids) = sqlx::query_scalar::<_, Uuid>(
        "SELECT m.id
           FROM messages m
          WHERE m.conversation_id = $2
            AND m.deleted_at IS NULL
            AND m.id IN (
                SELECT source_message_id FROM agent_tasks WHERE id = $1 AND owner_id = $3 AND source_message_id IS NOT NULL
                UNION
                SELECT reply_message_id FROM agent_tasks WHERE id = $1 AND owner_id = $3 AND reply_message_id IS NOT NULL
                UNION
                SELECT source_message_id FROM agent_operations WHERE task_id = $1 AND owner_id = $3 AND source_message_id IS NOT NULL
                UNION
                SELECT reply_message_id FROM agent_operations WHERE task_id = $1 AND owner_id = $3 AND reply_message_id IS NOT NULL
                UNION
                SELECT reply_message_id FROM agent_events WHERE task_id = $1 AND owner_id = $3 AND reply_message_id IS NOT NULL
                UNION
                SELECT aa.message_id
                  FROM agent_artifacts aa
                  JOIN attachments a ON a.id = aa.attachment_id
                 WHERE aa.task_id = $1 AND aa.owner_id = $3 AND aa.message_id IS NOT NULL AND a.recalled_at IS NULL
            )
          ORDER BY m.seq DESC
          LIMIT 50",
    )
    .bind(task_id)
    .bind(dm_id)
    .bind(owner_id)
    .fetch_all(&st.pool)
    .await
    else {
        return false;
    };

    let mut seen = HashSet::new();
    let message_ids: Vec<Uuid> = raw_msg_ids
        .into_iter()
        .filter(|id| seen.insert(*id))
        .collect();
    if message_ids.is_empty() {
        return false;
    }

    let status_map =
        compute_message_statuses_for_ids(&st.pool, owner_id, pa_active, &message_ids).await;
    let message_updates: Vec<PersonalAgentMessageStatusUpdate> = message_ids
        .iter()
        .filter_map(|mid| {
            status_map
                .get(mid)
                .map(|s| PersonalAgentMessageStatusUpdate {
                    message_id: *mid,
                    status: s.status.clone(),
                    approval_pending: s.approval_pending,
                    can_cancel: s.can_cancel,
                    can_approve: s.can_approve,
                    can_reject: s.can_reject,
                    artifact_count: s.artifact_count,
                })
        })
        .collect();

    let artifact_count = artifacts::count_visible_task_artifacts(&st.pool, owner_id, task_id)
        .await
        .unwrap_or(0);

    let frame = WsOut::PersonalAgentTaskUpdated {
        conversation_id: dm_id,
        task_id,
        task_status,
        cancel_requested,
        message_ids,
        message_updates,
        operation_id: focus_op_id,
        operation_status,
        approval_status,
        artifact_count,
        updated_at,
    };
    if let Ok(text) = serde_json::to_string(&frame) {
        st.send_to_user(owner_id, &text);
        return true;
    }
    false
}

/// 当主人在个人 Agent 私聊中撤回某条源消息或附件消息时，推送受影响任务的轻量 WS 失效帧，
/// 促使客户端刷新对应回复消息的列表标志或已展开详情（避免保留已撤回的指令/附件线索）。
pub async fn emit_task_updates_for_recalled_message(
    st: &SharedState,
    user_id: Uuid,
    conversation_id: Uuid,
    recalled_message_id: Uuid,
    recalled_attachment_id: Option<Uuid>,
) {
    if !st.is_online(user_id) {
        return;
    }
    let Ok(Some(dm_id)) =
        sqlx::query_scalar::<_, Uuid>("SELECT dm_id FROM personal_agents WHERE owner_id = $1")
            .bind(user_id)
            .fetch_optional(&st.pool)
            .await
    else {
        return;
    };
    // 仅处理个人 Agent 私聊内的撤回事件；非个人 Agent 私聊（普通私聊/群聊）无任务状态视图，直接早退。
    if dm_id != conversation_id {
        return;
    }

    if let Ok(raw_notice_ids) = sqlx::query_scalar::<_, String>(
        "SELECT i.result_summary->>'notice_message_id'
           FROM agent_inputs i
          WHERE i.owner_id = $1
            AND i.dm_id = $2
            AND i.status = 'failed'
            AND i.result_summary->>'notice_message_id' IS NOT NULL
            AND (
                i.message_id = $3
                OR (
                    i.batch_id IS NOT NULL
                    AND EXISTS(
                        SELECT 1 FROM agent_input_batch_items bi
                         WHERE bi.batch_id = i.batch_id AND bi.message_id = $3
                    )
                )
            )",
    )
    .bind(user_id)
    .bind(dm_id)
    .bind(recalled_message_id)
    .fetch_all(&st.pool)
    .await
    {
        let retry_notice_ids: Vec<Uuid> = raw_notice_ids
            .iter()
            .filter_map(|raw| Uuid::parse_str(raw.trim()).ok())
            .collect();
        emit_retry_notice_updates(st, user_id, dm_id, &retry_notice_ids).await;
    }

    let recalled_seq = sqlx::query_scalar::<_, i64>(
        "SELECT seq FROM messages WHERE id = $1 AND conversation_id = $2",
    )
    .bind(recalled_message_id)
    .bind(dm_id)
    .fetch_optional(&st.pool)
    .await
    .ok()
    .flatten();

    let Ok(task_ids) = sqlx::query_scalar::<_, Uuid>(
        "SELECT DISTINCT task_id
           FROM (
               SELECT id AS task_id
                 FROM agent_tasks
                WHERE owner_id = $1 AND source_message_id = $2
               UNION
               SELECT task_id
                 FROM agent_operations
                WHERE owner_id = $1
                  AND (
                      source_message_id = $2
                      OR ($3::uuid IS NOT NULL AND $3 = ANY(attachment_ids))
                  )
               UNION
               SELECT task_id
                 FROM agent_artifacts
                WHERE owner_id = $1
                  AND (
                      message_id = $2
                      OR ($3::uuid IS NOT NULL AND attachment_id = $3)
                  )
               UNION
               SELECT e.task_id
                 FROM agent_events e
                 JOIN agent_tasks t ON t.id = e.task_id AND t.owner_id = $1 AND t.dm_id = $4
                WHERE e.owner_id = $1
                  AND e.kind = 'waiting'
                  AND (
                      e.external_event_id LIKE 'srv:offline_reconcile:%'
                      OR e.payload_json->>'reconcile_reason' = 'offline_reconnect'
                  )
                  AND (
                      (
                          jsonb_typeof(e.payload_json->'reconcile_owner_messages') = 'array'
                          AND EXISTS (
                              SELECT 1
                                FROM jsonb_array_elements(e.payload_json->'reconcile_owner_messages') AS elem
                               WHERE elem->>'message_id' = $2::text
                                  OR ($5::bigint IS NOT NULL AND elem->>'seq' = $5::text)
                          )
                      )
                      OR (
                          $5::bigint IS NOT NULL
                          AND e.content LIKE ('%- [seq=' || $5::text || ' | %')
                      )
                  )
           ) affected",
    )
    .bind(user_id)
    .bind(recalled_message_id)
    .bind(recalled_attachment_id)
    .bind(dm_id)
    .bind(recalled_seq)
    .fetch_all(&st.pool)
    .await
    else {
        return;
    };

    for tid in task_ids {
        emit_task_updated(st, user_id, dm_id, tid, None).await;
    }
}
