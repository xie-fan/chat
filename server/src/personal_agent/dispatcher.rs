//! 个人 Agent 后台异步派发器与离线重连核对器：
//! - 面向已授权的在线 `personal_agent_v1` 宿主按任务顺序派发 `pa_op_submit` / `pa_op_cancel`（15s 仅等持久接单）
//! - 每次派发均核对桌面当前登录账号、owner/operator 授权、grants_version、能力快照与连接 ID，并由服务端注入权威身份与主人审批凭据
//! - 严格保证 `backup::storage_operation` 只覆盖短时 DB 写与非阻塞入队，绝不跨网络等待持锁；拒收旧连接或跨 restore_epoch 的滞后回复
//! - 重连时先核对 `accepted`/`running`/`uncertain` 操作回执（`pa_op_status`），再处理离线排队项（只读直续、写/Harness 转可验证待核对事件）

use super::detail;
use super::devices::{self, PERSONAL_AGENT_PROTOCOL};
use super::input;
use super::task_events::{
    ingest_host_task_event, record_host_operation_receipt, HostOperationReceiptIn, HostTaskEventIn,
};
use super::tasks::{
    derive_task_status_from_work_ops, harness_enabled_in_snapshot,
    has_pending_cancel_on_active_ops, is_terminal_status, is_verbatim_params, is_work_op_kind,
    load_owner_snapshot_in_tx, normalize_host_path_key, op_has_pending_cancel,
    path_within_any_root, sha256_hex_json, validate_local_tool_request, OpRow, SnapshotRow,
    OP_ROW_COLUMNS,
};
use crate::api;
use crate::backup;
use crate::error::AppError;
use crate::state::{ConnMsg, SharedState};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use uuid::Uuid;

const ACCEPT_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const DISPATCH_SWEEP_INTERVAL: Duration = Duration::from_secs(2);
const MAX_OFFLINE_RECONCILE_REPROMPTS: i64 = 3;
const AUTH_BACKOFF_TTL: Duration = Duration::from_secs(300);
const AUTH_BACKOFF_BASE_SECS: u64 = 2;
const AUTH_BACKOFF_CAP_SECS: u64 = 30;
const AUTH_BACKOFF_MAX_ENTRIES: usize = 4096;
const RECONCILE_RETRY_DELAYS_MS: &[u64] = &[200, 500, 1000, 2000];
const MAX_RECONCILE_RETRY_ATTEMPTS: usize = 20;

#[derive(Clone, Copy, Debug)]
struct AuthRetryState {
    attempts: u32,
    next_retry_at: Instant,
    updated_at: Instant,
}

fn auth_retry_backoff_map() -> &'static DashMap<(Uuid, Uuid), AuthRetryState> {
    static MAP: OnceLock<DashMap<(Uuid, Uuid), AuthRetryState>> = OnceLock::new();
    MAP.get_or_init(DashMap::new)
}

fn prune_expired_auth_backoffs(now: Instant) {
    let map = auth_retry_backoff_map();
    map.retain(|_, v| now.saturating_duration_since(v.updated_at) <= AUTH_BACKOFF_TTL);
    if map.len() >= AUTH_BACKOFF_MAX_ENTRIES {
        map.retain(|_, v| v.next_retry_at > now);
    }
    if map.len() >= AUTH_BACKOFF_MAX_ENTRIES {
        let excess = map.len() - AUTH_BACKOFF_MAX_ENTRIES + 1;
        let oldest: Vec<(Uuid, Uuid)> = map
            .iter()
            .take(excess)
            .map(|r| *r.key())
            .collect();
        for k in oldest {
            map.remove(&k);
        }
    }
}

fn record_auth_retry_backoff(conn_id: Uuid, op_id: Uuid) -> Duration {
    let now = Instant::now();
    prune_expired_auth_backoffs(now);
    let map = auth_retry_backoff_map();
    let mut entry = map.entry((conn_id, op_id)).or_insert(AuthRetryState {
        attempts: 0,
        next_retry_at: now,
        updated_at: now,
    });
    let shift = entry.attempts.min(10);
    let secs = AUTH_BACKOFF_BASE_SECS
        .saturating_mul(1u64 << shift)
        .min(AUTH_BACKOFF_CAP_SECS);
    let delay = Duration::from_secs(secs);
    entry.attempts = entry.attempts.saturating_add(1);
    entry.next_retry_at = now + delay;
    entry.updated_at = now;
    delay
}

fn is_op_backed_off(conn_id: Uuid, op_id: Uuid) -> bool {
    let now = Instant::now();
    let map = auth_retry_backoff_map();
    if let Some(entry) = map.get(&(conn_id, op_id)) {
        if now.saturating_duration_since(entry.updated_at) > AUTH_BACKOFF_TTL {
            drop(entry);
            map.remove(&(conn_id, op_id));
            return false;
        }
        return entry.next_retry_at > now;
    }
    false
}

fn active_backed_off_op_ids<'a>(ready_hosts: impl IntoIterator<Item = &'a ReadyHostInfo>) -> Vec<Uuid> {
    let now = Instant::now();
    prune_expired_auth_backoffs(now);
    let conn_ids: HashSet<Uuid> = ready_hosts.into_iter().map(|h| h.conn_id).collect();
    let mut out = Vec::new();
    for r in auth_retry_backoff_map().iter() {
        let ((cid, oid), state) = (r.key(), r.value());
        if conn_ids.contains(cid) && state.next_retry_at > now {
            out.push(*oid);
        }
    }
    out
}

fn clear_auth_retry_backoff(conn_id: Uuid, op_id: Uuid) {
    auth_retry_backoff_map().remove(&(conn_id, op_id));
}

fn clear_auth_backoffs_for_conn(conn_id: Uuid) {
    auth_retry_backoff_map().retain(|(cid, _), _| *cid != conn_id);
}

fn clear_auth_backoffs_for_op(op_id: Uuid) {
    auth_retry_backoff_map().retain(|(_, oid), _| *oid != op_id);
}

fn has_later_started_work_op(ops: &[OpRow], idx: usize) -> bool {
    ops.iter().skip(idx + 1).any(|o| {
        is_work_op_kind(&o.kind)
            && (o.has_event
                || o.receipt_at.is_some()
                || matches!(o.status.as_str(), "running" | "completed" | "failed"))
    })
}

fn has_earlier_non_terminal_work_op(ops: &[OpRow], idx: usize) -> bool {
    ops.iter()
        .take(idx)
        .any(|o| is_work_op_kind(&o.kind) && !is_terminal_status(&o.status))
}

/// 提取紧凑的回执元字段，禁止把巨型 `latest_event` 或工具输出正文塞进 `receipt_json`。
fn extract_compact_receipt_payload(data: &Value) -> Value {
    let mut m = Map::new();
    for key in [
        "ok",
        "found",
        "replayed",
        "receipt_id",
        "status",
        "task_id",
        "operation_id",
        "host_id",
        "requester_user_id",
        "kind",
        "task_kind",
        "executor",
        "cancel_requested",
        "approval_id",
        "approval_status",
        "native_session_id",
        "error_code",
        "latest_event_id",
        "latest_event_kind",
        "latest_event_acked",
        "verified_role",
        "grants_version",
    ] {
        if let Some(v) = data.get(key) {
            if !v.is_null() {
                m.insert(key.to_string(), v.clone());
            }
        }
    }
    Value::Object(m)
}

fn build_owner_approval_json(
    op: &OpRow,
    owner_id: Uuid,
    task_id: Uuid,
    executor: &str,
) -> Option<Value> {
    if op.approval_status.as_deref() != Some("approved") || op.approval_decided_by != Some(owner_id)
    {
        return None;
    }
    let (Some(aid), Some(decided_at)) = (op.approval_id, op.approval_decided_at) else {
        return None;
    };
    Some(json!({
        "approval_id": aid,
        "task_id": task_id,
        "operation_id": op.id,
        "approved_by_user_id": owner_id,
        "approved_at": decided_at.to_rfc3339(),
        "executor": executor,
        "instruction": op.instruction,
    }))
}

/// 当来自该任务所属宿主的终态/等待事件因格式或体积限制被永久拒收时，
/// 写入一条紧凑的兜底 `failed` 事件，防止 `agent_tasks` 与 `agent_operations` 永久卡在 `running`。
/// 返回 `true` 表示可安全向宿主回发 rejected ACK（已收敛或不属于当前运行中操作）；返回 `false` 表示瞬态故障应保留重传。
async fn fallback_on_rejected_event(
    st: &SharedState,
    authenticated_host_id: Uuid,
    task_id: Uuid,
    operation_id: Option<Uuid>,
    external_event_id: &str,
    kind: &str,
    err: &AppError,
) -> bool {
    let (status, code, msg) = app_err_parts(err);
    let recoverable_rejection = status == StatusCode::BAD_REQUEST
        || (status == StatusCode::CONFLICT && code == Some("native_session_conflict"));
    if !recoverable_rejection || !matches!(kind, "completed" | "failed" | "canceled" | "waiting") {
        return true;
    }

    let target_op_id = match operation_id {
        Some(oid) => {
            let owned_active = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(
                     SELECT 1
                       FROM agent_operations o
                       JOIN agent_tasks t ON t.id = o.task_id
                      WHERE o.id = $1
                        AND o.task_id = $2
                        AND t.host_id = $3
                        AND o.kind IN ('create', 'append')
                        AND o.status NOT IN ('completed', 'failed', 'canceled')
                 )",
            )
            .bind(oid)
            .bind(task_id)
            .bind(authenticated_host_id)
            .fetch_one(&st.pool)
            .await;
            match owned_active {
                Ok(true) => oid,
                Ok(false) => return true,
                Err(_) => return false,
            }
        }
        None => {
            let found = sqlx::query_scalar::<_, Uuid>(
                "SELECT o.id
                   FROM agent_operations o
                   JOIN agent_tasks t ON t.id = o.task_id
                  WHERE o.task_id = $1
                    AND t.host_id = $2
                    AND o.kind IN ('create', 'append')
                    AND o.status NOT IN ('completed', 'failed', 'canceled')
                  ORDER BY o.seq ASC
                  LIMIT 1",
            )
            .bind(task_id)
            .bind(authenticated_host_id)
            .fetch_optional(&st.pool)
            .await;
            match found {
                Ok(Some(oid)) => oid,
                Ok(None) => return true,
                Err(_) => return false,
            }
        }
    };

    let err_code = code.unwrap_or("event_rejected_by_server");
    let short_msg: String = msg.chars().take(300).collect();
    let short_ext: String = external_event_id.chars().take(128).collect();
    let digest = sha256_hex_json(&json!({ "op": target_op_id, "ext": short_ext }));
    let fallback_ext_id = format!("srv:rej:{target_op_id}:{}", &digest[..16]);
    let summary = format!("宿主回报事件（kind={kind}）被服务端拒收（{short_msg}），任务已转为失败");
    let fallback_ev = HostTaskEventIn {
        task_id,
        operation_id: Some(target_op_id),
        external_event_id: fallback_ext_id,
        kind: "failed".to_string(),
        native_session_id: None,
        native_turn_id: None,
        summary: summary.clone(),
        content: summary,
        artifacts: json!([]),
        payload: json!({
            "error_code": err_code,
            "error": short_msg,
            "rejected_event_id": short_ext,
            "rejected_kind": kind,
            "server_enforced": true,
        }),
        occurred_at: Some(Utc::now()),
    };

    match ingest_host_task_event(st, authenticated_host_id, fallback_ev).await {
        Ok(_) => true,
        Err(fb_err) => {
            let (fb_status, _, fb_msg) = app_err_parts(&fb_err);
            tracing::warn!(
                %authenticated_host_id,
                %task_id,
                %target_op_id,
                error = %fb_msg,
                "fallback event after permanent rejection failed"
            );
            matches!(
                fb_status,
                StatusCode::BAD_REQUEST
                    | StatusCode::FORBIDDEN
                    | StatusCode::NOT_FOUND
                    | StatusCode::CONFLICT
            )
        }
    }
}

struct TaskDispatchGuard {
    st: SharedState,
    task_id: Uuid,
}

impl TaskDispatchGuard {
    fn try_acquire(st: &SharedState, task_id: Uuid) -> Option<Self> {
        if st.pa_dispatching_tasks.insert(task_id) {
            Some(Self {
                st: st.clone(),
                task_id,
            })
        } else {
            None
        }
    }
}

impl Drop for TaskDispatchGuard {
    fn drop(&mut self) {
        self.st.pa_dispatching_tasks.remove(&self.task_id);
    }
}

#[derive(Clone, Copy)]
struct ReadyHostInfo {
    host_id: Uuid,
    conn_id: Uuid,
    desktop_account_scoped: bool,
    active_account_user_id: Option<Uuid>,
}

/// 在服务端实际启动路径中启动后台派发器（对同一 `AppState` 幂等，不会重复启动）。
pub fn spawn_task_dispatcher(st: SharedState) {
    if st
        .pa_dispatcher_started
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    tokio::spawn(async move {
        // 服务重启后，将上一实例遗留的在途 dispatching 操作收敛为 uncertain，
        // 迫使宿主重连后先通过 pa_op_status 核对回执，避免永久卡在 dispatching 或盲目重发。
        if let Some(_storage) = backup::storage_operation(&st) {
            let _ = sqlx::query(
                "UPDATE agent_operations
                    SET dispatch_state = 'uncertain', updated_at = now()
                  WHERE dispatch_state = 'dispatching'
                    AND (dispatch_instance_id IS NULL OR dispatch_instance_id <> $1)",
            )
            .bind(st.instance_id)
            .execute(&st.pool)
            .await;
        }
        let mut ticker = tokio::time::interval(DISPATCH_SWEEP_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = st.pa_dispatch_wake.notified() => {}
                _ = ticker.tick() => {}
            }
            if st.maintenance.load(Ordering::Acquire) {
                continue;
            }
            dispatch_ready_work(&st).await;
        }
    });
}

fn conn_and_epoch_valid(st: &SharedState, host_id: Uuid, conn_id: Uuid, epoch: u64) -> bool {
    !st.maintenance.load(Ordering::Acquire)
        && st.restore_epoch.load(Ordering::Acquire) == epoch
        && st
            .acp_hosts
            .get(&host_id)
            .is_some_and(|c| c.conn_id == conn_id && c.personal_agent_v1)
}

fn app_err_parts(err: &AppError) -> (StatusCode, Option<&'static str>, &str) {
    match err {
        AppError::BadRequest(m) => (StatusCode::BAD_REQUEST, None, m),
        AppError::Unauthorized(m) => (StatusCode::UNAUTHORIZED, None, m),
        AppError::Forbidden(m) => (StatusCode::FORBIDDEN, None, m),
        AppError::NotFound(m) => (StatusCode::NOT_FOUND, None, m),
        AppError::Conflict(m) => (StatusCode::CONFLICT, None, m),
        AppError::PayloadTooLarge(m) => (StatusCode::PAYLOAD_TOO_LARGE, None, m),
        AppError::BadGateway(m) => (StatusCode::SERVICE_UNAVAILABLE, None, m),
        AppError::Coded {
            status,
            code,
            message,
        } => (*status, Some(*code), message),
        AppError::Internal(m) => (StatusCode::INTERNAL_SERVER_ERROR, None, m),
    }
}

fn send_frame_on_conn(st: &SharedState, host_id: Uuid, conn_id: Uuid, frame: Value) -> bool {
    let payload = frame.to_string();
    st.acp_hosts
        .get(&host_id)
        .filter(|c| c.conn_id == conn_id)
        .is_some_and(|c| c.tx.try_send(ConnMsg::Frame(payload)).is_ok())
}

/// 当服务端经由受控 Hook 将某条在途操作收敛至终态时，通知在线宿主同步收敛并清理该操作的临时附件。
pub(crate) fn notify_host_operation_settled(
    st: &SharedState,
    host_id: Uuid,
    task_id: Uuid,
    operation_id: Uuid,
    status: &str,
    summary: Option<&str>,
) {
    let frame = json!({
        "type": "pa_op_settled",
        "host_id": host_id,
        "task_id": task_id,
        "operation_id": operation_id,
        "status": status,
        "summary": summary,
    })
    .to_string();
    if let Some(conn) = st.acp_hosts.get(&host_id) {
        if conn.personal_agent_v1 {
            let _ = conn.tx.try_send(ConnMsg::Frame(frame));
        }
    }
}

/// 新连接顶替旧连接时，将旧连接仍处于 `dispatching` 的操作转为 `uncertain`，
/// 避免重连后盲目重发或被误判为尚未下发。
pub(crate) async fn mark_other_conn_dispatching_uncertain(
    st: &SharedState,
    host_id: Uuid,
    new_conn_id: Uuid,
) {
    let _ = sqlx::query(
        "UPDATE agent_operations o
            SET dispatch_state = 'uncertain', updated_at = now()
           FROM agent_tasks t
          WHERE o.task_id = t.id
            AND t.host_id = $1
            AND o.dispatch_state = 'dispatching'
            AND (o.dispatch_conn_id IS NULL OR o.dispatch_conn_id <> $2)",
    )
    .bind(host_id)
    .bind(new_conn_id)
    .execute(&st.pool)
    .await;
}

/// 宿主断线时保留既有接单回执事实：
/// 1) 将在途 `dispatching` 标记为 `uncertain`（重连先查 `pa_op_status`）
/// 2) 将尚未发出的空闲工作项标记为 `queued_while_offline = true`（重连进入离线核对）
pub(crate) async fn on_host_disconnected(st: &SharedState, host_id: Uuid, conn_id: Uuid) {
    clear_auth_backoffs_for_conn(conn_id);
    let _ = sqlx::query(
        "UPDATE agent_operations o
            SET dispatch_state = 'uncertain', updated_at = now()
           FROM agent_tasks t
          WHERE o.task_id = t.id
            AND t.host_id = $1
            AND o.dispatch_state = 'dispatching'
            AND (o.dispatch_conn_id = $2 OR o.dispatch_conn_id IS NULL)",
    )
    .bind(host_id)
    .bind(conn_id)
    .execute(&st.pool)
    .await;

    let _ = sqlx::query(
        "UPDATE agent_operations o
            SET queued_while_offline = true, updated_at = now()
           FROM agent_tasks t
          WHERE o.task_id = t.id
            AND t.host_id = $1
            AND o.kind IN ('create', 'append')
            AND o.status IN ('queued', 'waiting')
            AND o.receipt_at IS NULL
            AND o.dispatch_state = 'idle'",
    )
    .bind(host_id)
    .execute(&st.pool)
    .await;
}

/// `personal_agent_v1` 宿主刚连上时异步触发核对流程；核对完成后置位 `pa_reconciled` 并唤醒派发器。
pub(crate) fn on_host_connected(st: &SharedState, host_id: Uuid, conn_id: Uuid) {
    let st = st.clone();
    tokio::spawn(async move {
        reconcile_host_on_connect(&st, host_id, conn_id).await;
    });
}

/// 处理来自已鉴权 `personal_agent_v1` 宿主的 `pa_task_event` 帧并在持久化成功后回发 `pa_task_event_ack`。
/// 瞬态失败不发 ACK，宿主保留 outbox 继续重传；永久性无效/已不存在（如旧备份或临时调用）回发 rejected ACK 防止宿主死循环重传。
pub async fn handle_host_task_event_frame(
    st: &SharedState,
    host_id: Uuid,
    conn_id: Uuid,
    v: &Value,
) {
    if let Some(reported_hid) = v
        .get("host_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s.trim()).ok())
    {
        if reported_hid != host_id {
            return;
        }
    }
    let Some(event_id) = v
        .get("event_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let Some(task_id_raw) = v
        .get("task_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let Ok(task_id) = Uuid::parse_str(task_id_raw) else {
        return;
    };
    let op_id_raw = v
        .get("operation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let operation_id = match op_id_raw {
        Some(raw) => match Uuid::parse_str(raw) {
            Ok(id) => Some(id),
            Err(_) => return,
        },
        None => None,
    };
    let Some(kind) = v
        .get("kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return;
    };

    let req = HostTaskEventIn {
        task_id,
        operation_id,
        external_event_id: event_id.to_string(),
        kind: kind.to_string(),
        native_session_id: v
            .get("native_session_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        native_turn_id: v
            .get("native_turn_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        summary: v
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        content: v
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        artifacts: v.get("artifacts").cloned().unwrap_or_else(|| json!([])),
        payload: v.get("payload").cloned().unwrap_or_else(|| json!({})),
        occurred_at: v
            .get("occurred_at")
            .and_then(Value::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
            .map(|dt| dt.with_timezone(&Utc)),
    };

    let epoch = st.restore_epoch.load(Ordering::Acquire);
    match ingest_host_task_event(st, host_id, req).await {
        Ok(res) => {
            if conn_and_epoch_valid(st, host_id, conn_id, epoch) {
                let _ = send_frame_on_conn(
                    st,
                    host_id,
                    conn_id,
                    json!({
                        "type": "pa_task_event_ack",
                        "host_id": host_id,
                        "event_id": event_id,
                        "task_id": task_id,
                        "operation_id": operation_id,
                        "status": "persisted",
                        "duplicate": res.duplicate,
                    }),
                );
            }
        }
        Err(err) => {
            let (status, code, msg) = app_err_parts(&err);
            let permanent = matches!(
                status,
                StatusCode::BAD_REQUEST
                    | StatusCode::FORBIDDEN
                    | StatusCode::NOT_FOUND
                    | StatusCode::CONFLICT
            );
            if permanent {
                let ack_safe = fallback_on_rejected_event(
                    st,
                    host_id,
                    task_id,
                    operation_id,
                    event_id,
                    kind,
                    &err,
                )
                .await;
                if ack_safe && conn_and_epoch_valid(st, host_id, conn_id, epoch) {
                    let _ = send_frame_on_conn(
                        st,
                        host_id,
                        conn_id,
                        json!({
                            "type": "pa_task_event_ack",
                            "host_id": host_id,
                            "event_id": event_id,
                            "task_id": task_id,
                            "operation_id": operation_id,
                            "status": "rejected",
                            "code": code,
                        }),
                    );
                }
            } else {
                tracing::warn!(
                    %host_id,
                    %task_id,
                    event_id,
                    error = %msg,
                    "transient error persisting pa_task_event; withholding ack for host retry"
                );
            }
        }
    }
}

/// 通过指定 `conn_id` 调用 `personal_agent_v1` RPC（含 `stale_grants_cache` 自动补推重试一次），
/// 严格保证只在入队与校验期间短时持有 `storage_operation`，等待网络回执期间绝不持锁。
async fn call_pa_rpc_on_conn<F>(
    st: &SharedState,
    owner_id: Uuid,
    host_id: Uuid,
    conn_id: Uuid,
    epoch: u64,
    method: &str,
    mut build_params: F,
) -> Result<Result<Value, String>, AppError>
where
    F: FnMut(i64) -> Value,
{
    for attempt in 0..2 {
        let inflight = {
            let Some(_storage) = backup::storage_operation(st) else {
                return Err(AppError::coded(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "maintenance",
                    "服务维护中",
                ));
            };
            if !conn_and_epoch_valid(st, host_id, conn_id, epoch) {
                return Err(AppError::coded(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "host_offline",
                    "宿主连接已断开或切换",
                ));
            }
            let mut tx = st.pool.begin().await?;
            let (_role, _host_name, grants_version) =
                devices::require_paired_host_operator_in_tx(&mut tx, owner_id, host_id).await?;
            tx.rollback().await?;
            let params = build_params(grants_version);
            crate::acp::start_personal_agent_host_rpc_on_conn(st, host_id, conn_id, method, params)?
        };
        match inflight.wait(ACCEPT_RPC_TIMEOUT).await? {
            Ok(data) => return Ok(Ok(data)),
            Err(host_err) => {
                let retryable = host_err.trim_start().starts_with("stale_grants_cache:")
                    || host_err
                        .trim_start()
                        .starts_with("stale_request_grants_version:");
                if retryable && attempt == 0 && conn_and_epoch_valid(st, host_id, conn_id, epoch) {
                    if let Some(_storage) = backup::storage_operation(st) {
                        crate::supervisor::relay::push_host_grants_sync(st, host_id, false).await;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
                return Ok(Err(host_err));
            }
        }
    }
    Ok(Err("stale_grants_cache: 宿主授权缓存重试失败".to_string()))
}

fn parse_host_rpc_error_code(raw: &str) -> (&str, &str) {
    match raw.split_once(':') {
        Some((code, msg)) => {
            let c = code.trim();
            let m = msg.trim();
            (c, if m.is_empty() { raw.trim() } else { m })
        }
        None => ("host_rejected", raw.trim()),
    }
}

/// 逐次派发与离线重连核对共用：重新校验 Harness 开关、授权项目与工作目录是否仍有效。
pub(crate) fn validate_harness_snapshot_access(
    snapshot: &SnapshotRow,
    executor: &str,
    project_id: Option<&str>,
    work_dir: &str,
) -> Result<(), (&'static str, String)> {
    if !harness_enabled_in_snapshot(&snapshot.harnesses_json, executor) {
        return Err((
            "harness_disabled",
            format!("目标宿主已关闭 Harness：{executor}"),
        ));
    }
    let mut allowed_dirs = devices::extract_allowed_roots(&snapshot.capabilities_json);
    let mut matched_project_dirs: Option<Vec<String>> = None;
    if let Some(arr) = snapshot.projects_json.as_array() {
        for p in arr {
            if p.get("source").and_then(Value::as_str) == Some("hook") {
                continue;
            }
            let dirs: Vec<String> = p
                .get("directories")
                .and_then(Value::as_array)
                .map(|ds| {
                    ds.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if let Some(pid) = project_id.map(str::trim).filter(|s| !s.is_empty()) {
                let p_id = p.get("id").and_then(Value::as_str).map(str::trim);
                let n_id = p
                    .get("native_project_id")
                    .and_then(Value::as_str)
                    .map(str::trim);
                if p_id == Some(pid) || n_id == Some(pid) {
                    matched_project_dirs = Some(dirs.clone());
                }
            }
            allowed_dirs.extend(dirs);
        }
    }
    if let Some(pid) = project_id.map(str::trim).filter(|s| !s.is_empty()) {
        if matched_project_dirs.is_none() {
            return Err((
                "project_not_found",
                format!("目标宿主上已不再授权项目 {pid}"),
            ));
        }
    }
    if !work_dir.trim().is_empty() {
        let candidate_roots = match matched_project_dirs {
            Some(ref dirs) if !dirs.is_empty() => dirs.as_slice(),
            _ => allowed_dirs.as_slice(),
        };
        let dir_ok = normalize_host_path_key(work_dir)
            .map(|(_, key)| path_within_any_root(&key, candidate_roots))
            .unwrap_or(false);
        if !dir_ok {
            return Err((
                "path_outside_authorized_dirs",
                "目标工作目录已不在宿主已授权项目或目录范围内".to_string(),
            ));
        }
    }
    Ok(())
}

/// 服务端直接将某工作操作收敛为终态失败（如撤权、关开关、越界目录、不可恢复拒绝），
/// 同事务写入可去重事件并登记 `device_event` 主动通知主人。
async fn record_server_side_op_failure(
    st: &SharedState,
    host_id: Uuid,
    task_id: Uuid,
    op_id: Uuid,
    error_code: &str,
    summary: &str,
) {
    clear_auth_backoffs_for_op(op_id);
    let ev = HostTaskEventIn {
        task_id,
        operation_id: Some(op_id),
        external_event_id: format!("srv:fail:{op_id}:{error_code}"),
        kind: "failed".to_string(),
        native_session_id: None,
        native_turn_id: None,
        summary: summary.to_string(),
        content: summary.to_string(),
        artifacts: json!([]),
        payload: json!({
            "error_code": error_code,
            "error": summary,
            "not_started": true,
            "server_enforced": true,
        }),
        occurred_at: Some(Utc::now()),
    };
    let _ = ingest_host_task_event(st, host_id, ev).await;
}

/// 当宿主或最新快照要求主人审批时，将操作置为 `waiting` + `approval_id` + `approval_status='pending'`，
/// 同事务插入 `waiting` 事件并登记 `device_event` 通知主人确认。
async fn transition_op_to_pending_approval(
    st: &SharedState,
    owner_id: Uuid,
    host_id: Uuid,
    task_id: Uuid,
    op_id: Uuid,
    summary: &str,
) {
    let dm_id = match sqlx::query_scalar::<_, Uuid>(
        "SELECT dm_id FROM agent_tasks WHERE id = $1 AND owner_id = $2",
    )
    .bind(task_id)
    .bind(owner_id)
    .fetch_optional(&st.pool)
    .await
    {
        Ok(Some(d)) => d,
        _ => return,
    };

    let Ok(mut tx) = st.pool.begin().await else {
        return;
    };
    if sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await
        .is_err()
    {
        return;
    }
    let pa_state = sqlx::query_as::<_, (bool, bool, bool)>(
        "SELECT pa.enabled, (ou.disabled_at IS NOT NULL), (au.disabled_at IS NOT NULL)
           FROM personal_agents pa
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
          WHERE pa.owner_id = $1
          FOR UPDATE OF pa",
    )
    .bind(owner_id)
    .fetch_optional(&mut *tx)
    .await
    .ok()
    .flatten();
    let Some((pa_enabled, owner_disabled, agent_disabled)) = pa_state else {
        return;
    };

    let _ = sqlx::query("SELECT 1 FROM agent_tasks WHERE id = $1 AND owner_id = $2 FOR UPDATE")
        .bind(task_id)
        .bind(owner_id)
        .execute(&mut *tx)
        .await;

    let op_sql = format!(
        "SELECT {OP_ROW_COLUMNS}
           FROM agent_operations
          WHERE task_id = $1 AND owner_id = $2
          ORDER BY seq ASC
          FOR UPDATE"
    );
    let Ok(mut ops) = sqlx::query_as::<_, OpRow>(&op_sql)
        .bind(task_id)
        .bind(owner_id)
        .fetch_all(&mut *tx)
        .await
    else {
        return;
    };
    let Some(idx) = ops.iter().position(|o| o.id == op_id) else {
        return;
    };
    if is_terminal_status(&ops[idx].status) || ops[idx].receipt_at.is_some() {
        return;
    }

    let approval_id = ops[idx].approval_id.unwrap_or_else(Uuid::new_v4);
    let updated = sqlx::query(
        "UPDATE agent_operations
            SET status = 'waiting',
                dispatch_state = 'idle',
                dispatch_conn_id = NULL,
                queued_while_offline = false,
                approval_required = true,
                approval_id = $2,
                approval_status = 'pending',
                result_summary = $3,
                updated_at = now()
          WHERE id = $1 AND receipt_at IS NULL AND status NOT IN ('completed', 'failed', 'canceled')",
    )
    .bind(op_id)
    .bind(approval_id)
    .bind(summary)
    .execute(&mut *tx)
    .await;
    if !matches!(updated, Ok(r) if r.rows_affected() == 1) {
        return;
    }
    ops[idx].status = "waiting".to_string();
    let (next_task_status, _) = derive_task_status_from_work_ops(&ops);

    let ext_id = format!("srv:approval:{op_id}:{approval_id}");
    let payload = json!({
        "approval_required": true,
        "approval_id": approval_id,
        "operation_id": op_id,
        "task_id": task_id,
    });
    let content_hash = sha256_hex_json(&json!({
        "task_id": task_id,
        "operation_id": op_id,
        "kind": "waiting",
        "summary": summary,
        "payload": payload,
    }));

    let ev_id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO agent_events
             (owner_id, task_id, operation_id, host_id, external_event_id, kind,
              summary, content, artifacts_json, payload_json, content_hash, occurred_at)
         VALUES ($1, $2, $3, $4, $5, 'waiting', $6, $6, '[]'::jsonb, $7, $8, now())
         ON CONFLICT (host_id, external_event_id) DO NOTHING
         RETURNING id",
    )
    .bind(owner_id)
    .bind(task_id)
    .bind(op_id)
    .bind(host_id)
    .bind(&ext_id)
    .bind(summary)
    .bind(&payload)
    .bind(&content_hash)
    .fetch_optional(&mut *tx)
    .await
    .ok()
    .flatten();

    if let Some(event_row_id) = ev_id {
        let _ = sqlx::query(
            "UPDATE agent_tasks
                SET status = $2, last_event_id = $3, updated_at = now()
              WHERE id = $1",
        )
        .bind(task_id)
        .bind(next_task_status)
        .bind(event_row_id)
        .execute(&mut *tx)
        .await;

        if pa_enabled && !owner_disabled && !agent_disabled {
            if let Ok(seq) = input::next_input_seq(&mut tx, owner_id).await {
                if let Ok(new_input_id) = sqlx::query_scalar::<_, Uuid>(
                    "INSERT INTO agent_inputs
                         (owner_id, dm_id, seq, source_kind, source_key, message_id, batch_id, status)
                     VALUES ($1, $2, $3, 'device_event', $4, NULL, NULL, 'pending')
                     RETURNING id",
                )
                .bind(owner_id)
                .bind(dm_id)
                .bind(seq)
                .bind(event_row_id.to_string())
                .fetch_one(&mut *tx)
                .await
                {
                    let _ = sqlx::query("UPDATE agent_events SET input_id = $2 WHERE id = $1")
                        .bind(event_row_id)
                        .bind(new_input_id)
                        .execute(&mut *tx)
                        .await;
                }
            }
        }
    } else {
        let _ = sqlx::query("UPDATE agent_tasks SET status = $2, updated_at = now() WHERE id = $1")
            .bind(task_id)
            .bind(next_task_status)
            .execute(&mut *tx)
            .await;
    }

    if tx.commit().await.is_ok() {
        if !detail::emit_task_updated(st, owner_id, dm_id, task_id, Some(op_id)).await {
            api::notify(st, &[owner_id], "personal_agent");
        }
    }
}

/// 将离线排队期间的工作操作转为可验证的 `offline_reconnect` 待核对状态：
/// 在单事务内插入 `waiting` 事件、绑定 `reconcile_event_id` 并登记一条 `device_event` 交由主代理做一次性决定。
async fn transition_op_to_offline_reconcile(
    st: &SharedState,
    owner_id: Uuid,
    host_id: Uuid,
    task_id: Uuid,
    op_id: Uuid,
) {
    let dm_id = match sqlx::query_scalar::<_, Uuid>(
        "SELECT dm_id FROM agent_tasks WHERE id = $1 AND owner_id = $2",
    )
    .bind(task_id)
    .bind(owner_id)
    .fetch_optional(&st.pool)
    .await
    {
        Ok(Some(d)) => d,
        _ => return,
    };

    let Ok(mut tx) = st.pool.begin().await else {
        return;
    };
    if sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await
        .is_err()
    {
        return;
    }
    let pa_state = sqlx::query_as::<_, (bool, bool, bool)>(
        "SELECT pa.enabled, (ou.disabled_at IS NOT NULL), (au.disabled_at IS NOT NULL)
           FROM personal_agents pa
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
          WHERE pa.owner_id = $1
          FOR UPDATE OF pa",
    )
    .bind(owner_id)
    .fetch_optional(&mut *tx)
    .await
    .ok()
    .flatten();
    let Some((pa_enabled, owner_disabled, agent_disabled)) = pa_state else {
        return;
    };

    let task_meta = sqlx::query_as::<_, (String, String, String, Option<String>, Option<Uuid>)>(
        "SELECT task_kind, executor, work_dir, native_session_id, source_message_id
           FROM agent_tasks
          WHERE id = $1 AND owner_id = $2
          FOR UPDATE",
    )
    .bind(task_id)
    .bind(owner_id)
    .fetch_optional(&mut *tx)
    .await
    .ok()
    .flatten();
    let Some((task_kind, executor, work_dir, native_session_id, task_source_message_id)) = task_meta
    else {
        return;
    };

    let op_sql = format!(
        "SELECT {OP_ROW_COLUMNS}
           FROM agent_operations
          WHERE task_id = $1 AND owner_id = $2
          ORDER BY seq ASC
          FOR UPDATE"
    );
    let Ok(mut ops) = sqlx::query_as::<_, OpRow>(&op_sql)
        .bind(task_id)
        .bind(owner_id)
        .fetch_all(&mut *tx)
        .await
    else {
        return;
    };
    let Some(idx) = ops.iter().position(|o| o.id == op_id) else {
        return;
    };
    let is_fresh_offline = ops[idx].status == "queued"
        && ops[idx].dispatch_state == "idle"
        && ops[idx].receipt_at.is_none()
        && ops[idx].queued_while_offline;
    let is_orphaned_reconcile = ops[idx].status == "waiting"
        && ops[idx].dispatch_state == "awaiting_reconcile"
        && ops[idx].reconcile_reason.as_deref() == Some("offline_reconnect")
        && ops[idx].reconcile_status.as_deref() == Some("pending")
        && ops[idx].receipt_at.is_none();
    if !is_fresh_offline && !is_orphaned_reconcile {
        return;
    }

    if is_orphaned_reconcile {
        if let Some(prev_ev_id) = ops[idx].reconcile_event_id {
            let has_live_input = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(
                     SELECT 1 FROM agent_events e
                     JOIN agent_inputs i ON i.id = e.input_id
                    WHERE e.id = $1 AND i.status IN ('pending', 'claimed')
                 )",
            )
            .bind(prev_ev_id)
            .fetch_one(&mut *tx)
            .await
            .unwrap_or(true);
            if has_live_input {
                return;
            }
        }
    }

    let prior_reconcile_count = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*)
           FROM agent_events
          WHERE host_id = $1
            AND operation_id = $2
            AND external_event_id LIKE 'srv:offline_reconcile:%'",
    )
    .bind(host_id)
    .bind(op_id)
    .fetch_one(&mut *tx)
    .await
    .unwrap_or(0);
    if prior_reconcile_count >= MAX_OFFLINE_RECONCILE_REPROMPTS {
        return;
    }

    let recent_events = sqlx::query_as::<_, (String, String, DateTime<Utc>)>(
        "SELECT kind, summary, occurred_at
           FROM agent_events
          WHERE owner_id = $1
            AND task_id = $2
            AND external_event_id NOT LIKE 'srv:offline_reconcile:%'
          ORDER BY created_at DESC
          LIMIT 3",
    )
    .bind(owner_id)
    .bind(task_id)
    .fetch_all(&mut *tx)
    .await
    .unwrap_or_default();

    let recent_owner_msgs = sqlx::query_as::<_, (Uuid, i64, String, DateTime<Utc>)>(
        "SELECT id, seq, content, created_at
           FROM messages
          WHERE conversation_id = $1
            AND sender_id = $2
            AND deleted_at IS NULL
            AND created_at > $3
          ORDER BY seq DESC
          LIMIT 5",
    )
    .bind(dm_id)
    .bind(owner_id)
    .bind(ops[idx].created_at)
    .fetch_all(&mut *tx)
    .await
    .unwrap_or_default();

    let effective_source_message_id = ops[idx].source_message_id.or(task_source_message_id);
    let source_recalled_at_creation = if let Some(src_mid) = effective_source_message_id {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE id = $1 AND deleted_at IS NOT NULL)",
        )
        .bind(src_mid)
        .fetch_one(&mut *tx)
        .await
        .unwrap_or(false)
    } else {
        false
    };

    let completed_count = ops
        .iter()
        .filter(|o| is_work_op_kind(&o.kind) && o.status == "completed")
        .count();
    let remaining_count = ops
        .iter()
        .filter(|o| is_work_op_kind(&o.kind) && !is_terminal_status(&o.status))
        .count();
    let is_verbatim = is_verbatim_params(&ops[idx].params_json);

    let summary = format!(
        "宿主已重新上线，离线排队的操作（{executor}，seq={}）待核对后再决定是否继续（已完成 {completed_count} 步，剩余 {remaining_count} 步）",
        ops[idx].seq
    );
    let display_instruction = if source_recalled_at_creation {
        "[原消息已撤回]"
    } else {
        ops[idx].instruction.as_str()
    };
    let mut content = format!(
        "任务类型：{task_kind}\n执行器：{executor}\n工作目录：{work_dir}\n待核对操作 ID：{op_id}\n原样指令：{is_verbatim}\n原指令：{display_instruction}\n已完成步骤数：{completed_count}\n剩余未完成步骤数：{remaining_count}"
    );
    if recent_events.is_empty() {
        content.push_str("\n最新可见任务事件：尚无已落库的执行结果事件");
    } else {
        content.push_str("\n最新可见任务事件：");
        for (ev_kind, ev_sum, ev_at) in recent_events.iter().rev() {
            let short: String = ev_sum
                .replace(['\r', '\n'], " ")
                .trim()
                .chars()
                .take(200)
                .collect();
            content.push_str(&format!(
                "\n- [{} | {}] {}",
                ev_at.format("%Y-%m-%dT%H:%M:%SZ"),
                ev_kind,
                short
            ));
        }
    }
    let mut reconcile_owner_messages = Vec::with_capacity(recent_owner_msgs.len());
    if recent_owner_msgs.is_empty() {
        content.push_str("\n操作登记后的主人新消息：无");
    } else {
        content.push_str("\n操作登记后的主人新消息：");
        for (m_id, m_seq, m_text, m_at) in recent_owner_msgs.iter().rev() {
            let short: String = m_text
                .replace(['\r', '\n'], " ")
                .trim()
                .chars()
                .take(200)
                .collect();
            content.push_str(&format!(
                "\n- [seq={} | {}] {}",
                m_seq,
                m_at.format("%Y-%m-%dT%H:%M:%SZ"),
                short
            ));
            reconcile_owner_messages.push(json!({
                "message_id": m_id,
                "seq": m_seq,
            }));
        }
    }
    if is_verbatim {
        content.push_str(
            "\n约束：该操作为主人要求原样发送的指令（verbatim=true），禁止通过 adjust 改写原文。",
        );
    }

    let mut payload_map = serde_json::Map::new();
    payload_map.insert("reconcile_required".into(), json!(true));
    payload_map.insert("reconcile_reason".into(), json!("offline_reconnect"));
    payload_map.insert("task_id".into(), json!(task_id));
    payload_map.insert("operation_id".into(), json!(op_id));
    payload_map.insert("task_kind".into(), json!(task_kind));
    payload_map.insert("executor".into(), json!(executor));
    payload_map.insert("verbatim".into(), json!(is_verbatim));
    payload_map.insert("completed_work_ops".into(), json!(completed_count));
    payload_map.insert("remaining_work_ops".into(), json!(remaining_count));
    payload_map.insert(
        "has_newer_owner_messages".into(),
        json!(!recent_owner_msgs.is_empty()),
    );
    payload_map.insert("recent_event_count".into(), json!(recent_events.len()));
    payload_map.insert(
        "reconcile_owner_messages".into(),
        Value::Array(reconcile_owner_messages),
    );
    if let Some(src_mid) = effective_source_message_id {
        payload_map.insert("source_message_id".into(), json!(src_mid));
    }
    let payload = Value::Object(payload_map);
    let ext_id = if prior_reconcile_count == 0 {
        format!("srv:offline_reconcile:{op_id}")
    } else {
        format!("srv:offline_reconcile:{op_id}:r{prior_reconcile_count}")
    };
    let content_hash = sha256_hex_json(&json!({
        "task_id": task_id,
        "operation_id": op_id,
        "kind": "waiting",
        "native_session_id": native_session_id,
        "summary": summary,
        "content": content,
        "payload": payload,
    }));

    let ev_id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO agent_events
             (owner_id, task_id, operation_id, host_id, external_event_id, kind,
              native_session_id, summary, content, artifacts_json, payload_json,
              content_hash, occurred_at)
         VALUES ($1, $2, $3, $4, $5, 'waiting', $6, $7, $8, '[]'::jsonb, $9, $10, now())
         ON CONFLICT (host_id, external_event_id) DO NOTHING
         RETURNING id",
    )
    .bind(owner_id)
    .bind(task_id)
    .bind(op_id)
    .bind(host_id)
    .bind(&ext_id)
    .bind(&native_session_id)
    .bind(&summary)
    .bind(&content)
    .bind(&payload)
    .bind(&content_hash)
    .fetch_optional(&mut *tx)
    .await
    .ok()
    .flatten();

    let Some(event_row_id) = ev_id else {
        return;
    };

    let updated = sqlx::query(
        "UPDATE agent_operations
            SET status = 'waiting',
                dispatch_state = 'awaiting_reconcile',
                queued_while_offline = false,
                reconcile_status = 'pending',
                reconcile_reason = 'offline_reconnect',
                reconcile_event_id = $2,
                result_summary = $3,
                updated_at = now()
          WHERE id = $1
            AND receipt_at IS NULL
            AND (
                (status = 'queued' AND dispatch_state = 'idle')
                OR (
                    status = 'waiting'
                    AND dispatch_state = 'awaiting_reconcile'
                    AND reconcile_reason = 'offline_reconnect'
                    AND reconcile_status = 'pending'
                )
            )",
    )
    .bind(op_id)
    .bind(event_row_id)
    .bind(&summary)
    .execute(&mut *tx)
    .await;
    if !matches!(updated, Ok(r) if r.rows_affected() == 1) {
        return;
    }

    ops[idx].status = "waiting".to_string();
    let (next_task_status, _) = derive_task_status_from_work_ops(&ops);
    let _ = sqlx::query(
        "UPDATE agent_tasks
            SET status = $2, last_event_id = $3, updated_at = now()
          WHERE id = $1",
    )
    .bind(task_id)
    .bind(next_task_status)
    .bind(event_row_id)
    .execute(&mut *tx)
    .await;

    if pa_enabled && !owner_disabled && !agent_disabled {
        if let Ok(seq) = input::next_input_seq(&mut tx, owner_id).await {
            if let Ok(new_input_id) = sqlx::query_scalar::<_, Uuid>(
                "INSERT INTO agent_inputs
                     (owner_id, dm_id, seq, source_kind, source_key, message_id, batch_id, status)
                 VALUES ($1, $2, $3, 'device_event', $4, NULL, NULL, 'pending')
                 RETURNING id",
            )
            .bind(owner_id)
            .bind(dm_id)
            .bind(seq)
            .bind(event_row_id.to_string())
            .fetch_one(&mut *tx)
            .await
            {
                let _ = sqlx::query("UPDATE agent_events SET input_id = $2 WHERE id = $1")
                    .bind(event_row_id)
                    .bind(new_input_id)
                    .execute(&mut *tx)
                    .await;
            }
        }
    }

    if tx.commit().await.is_ok() {
        if !detail::emit_task_updated(st, owner_id, dm_id, task_id, Some(op_id)).await {
            api::notify(st, &[owner_id], "personal_agent");
        }
    }
}

/// 从宿主的 `pa_op_status` / `pa_op_submit` 返回体中提取标准事件载荷，
/// 与宿主 `pa_event_outbox` 保持完全一致的 `event_id` 与字段，实现 100% 幂等去重。
fn build_event_from_host_status(
    task_id: Uuid,
    op_id: Uuid,
    data: &Value,
) -> Option<HostTaskEventIn> {
    if let Some(ev) = data.get("latest_event").and_then(Value::as_object) {
        let ext_id = ev
            .get("event_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let kind = ev
            .get("kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        return Some(HostTaskEventIn {
            task_id,
            operation_id: Some(op_id),
            external_event_id: ext_id.to_string(),
            kind: kind.to_string(),
            native_session_id: ev
                .get("native_session_id")
                .and_then(Value::as_str)
                .map(str::to_string),
            native_turn_id: ev
                .get("native_turn_id")
                .and_then(Value::as_str)
                .map(str::to_string),
            summary: ev
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            content: ev
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            artifacts: ev.get("artifacts").cloned().unwrap_or_else(|| json!([])),
            payload: ev.get("payload").cloned().unwrap_or_else(|| json!({})),
            occurred_at: ev
                .get("occurred_at")
                .and_then(Value::as_str)
                .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
                .map(|dt| dt.with_timezone(&Utc)),
        });
    }

    let status = data.get("status").and_then(Value::as_str)?;
    let (kind, default_ext_id, payload) = match status {
        "completed" => {
            let compact_res = data.get("result").filter(|v| {
                serde_json::to_vec(v).map(|b| b.len()).unwrap_or(usize::MAX) <= 32 * 1024
            });
            (
                "completed",
                format!("pa:{op_id}:final"),
                json!({
                    "tool": data.get("executor"),
                    "result": compact_res.cloned().unwrap_or(Value::Null),
                }),
            )
        }
        "failed" => (
            "failed",
            format!("pa:{op_id}:final"),
            json!({
                "tool": data.get("executor"),
                "error_code": data.get("error_code"),
                "error": data.get("error_message"),
            }),
        ),
        "canceled" => (
            "canceled",
            format!("pa:{op_id}:final"),
            json!({ "stopped": true }),
        ),
        "uncertain" => (
            "waiting",
            format!("pa:{op_id}:uncertain"),
            json!({
                "uncertain": true,
                "reconcile_required": true,
                "reconcile_reason": "host_restarted_uncertain",
            }),
        ),
        _ => return None,
    };
    let ext_id = data
        .get("latest_event_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(default_ext_id);
    let summary = data
        .get("result_summary")
        .and_then(Value::as_str)
        .or_else(|| data.get("error_message").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    Some(HostTaskEventIn {
        task_id,
        operation_id: Some(op_id),
        external_event_id: ext_id,
        kind: kind.to_string(),
        native_session_id: data
            .get("native_session_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        native_turn_id: None,
        summary: summary.clone(),
        content: summary,
        artifacts: json!([]),
        payload,
        occurred_at: Some(Utc::now()),
    })
}

/// 在标准锁序事务内条件推进已接单/运行中操作及其所属任务状态：
/// 仅当操作仍非终态且处于 `dispatching`/`accepted`/`uncertain` 时更新（`rows_affected() == 1`），
/// 并仅在不存在更早未终态或更晚已启动工作操作时更新 `agent_tasks.status`，防止迟到回执回退后续操作状态。
async fn mark_op_running_accepted_tx(
    st: &SharedState,
    owner_id: Uuid,
    task_id: Uuid,
    op_id: Uuid,
) {
    let dm_id = match sqlx::query_scalar::<_, Uuid>(
        "SELECT dm_id FROM agent_tasks WHERE id = $1 AND owner_id = $2",
    )
    .bind(task_id)
    .bind(owner_id)
    .fetch_optional(&st.pool)
    .await
    {
        Ok(Some(d)) => d,
        _ => return,
    };
    let Ok(mut tx) = st.pool.begin().await else {
        return;
    };
    if sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await
        .is_err()
    {
        return;
    }
    if sqlx::query("SELECT 1 FROM personal_agents WHERE owner_id = $1 FOR UPDATE")
        .bind(owner_id)
        .execute(&mut *tx)
        .await
        .is_err()
    {
        return;
    }
    if sqlx::query("SELECT 1 FROM agent_tasks WHERE id = $1 AND owner_id = $2 FOR UPDATE")
        .bind(task_id)
        .bind(owner_id)
        .execute(&mut *tx)
        .await
        .is_err()
    {
        return;
    }
    let op_sql = format!(
        "SELECT {OP_ROW_COLUMNS}
           FROM agent_operations
          WHERE task_id = $1 AND owner_id = $2
          ORDER BY seq ASC
          FOR UPDATE"
    );
    let Ok(mut ops) = sqlx::query_as::<_, OpRow>(&op_sql)
        .bind(task_id)
        .bind(owner_id)
        .fetch_all(&mut *tx)
        .await
    else {
        return;
    };
    let Some(idx) = ops.iter().position(|o| o.id == op_id) else {
        return;
    };
    let res = sqlx::query(
        "UPDATE agent_operations
            SET status = CASE WHEN status = 'queued' THEN 'running' ELSE status END,
                dispatch_state = 'accepted',
                queued_while_offline = false,
                updated_at = now()
          WHERE id = $1
            AND status NOT IN ('completed', 'failed', 'canceled')
            AND dispatch_state IN ('dispatching', 'accepted', 'uncertain')",
    )
    .bind(op_id)
    .execute(&mut *tx)
    .await;
    if !matches!(res, Ok(r) if r.rows_affected() == 1) {
        let _ = tx.rollback().await;
        return;
    }
    if ops[idx].status == "queued" {
        ops[idx].status = "running".to_string();
    }
    ops[idx].dispatch_state = "accepted".to_string();
    ops[idx].queued_while_offline = false;

    if !has_later_started_work_op(&ops, idx) && !has_earlier_non_terminal_work_op(&ops, idx) {
        let (next_task_status, all_terminal) = derive_task_status_from_work_ops(&ops);
        if !all_terminal {
            let _ = sqlx::query(
                "UPDATE agent_tasks
                    SET status = $2,
                        updated_at = now()
                  WHERE id = $1 AND status NOT IN ('completed', 'failed', 'canceled')",
            )
            .bind(task_id)
            .bind(next_task_status)
            .execute(&mut *tx)
            .await;
        }
    }
    let _ = tx.commit().await;
}

/// 根据宿主 `pa_op_status` 响应收敛单条已派发/已接单/状态不明的工作操作。
async fn apply_host_op_status_probe(
    st: &SharedState,
    host_id: Uuid,
    conn_id: Uuid,
    epoch: u64,
    owner_id: Uuid,
    task_id: Uuid,
    op_id: Uuid,
    had_receipt: bool,
    data: &Value,
) {
    let Some(_storage) = backup::storage_operation(st) else {
        return;
    };
    if !conn_and_epoch_valid(st, host_id, conn_id, epoch) {
        return;
    }

    let found = data.get("found").and_then(Value::as_bool).unwrap_or(false);
    if !found {
        // 宿主未曾接单：按操作级取消关系判定是否取消，绝不盲目继承陈旧的 agent_tasks.cancel_requested。
        let dm_id = match sqlx::query_scalar::<_, Uuid>(
            "SELECT dm_id FROM agent_tasks WHERE id = $1 AND owner_id = $2",
        )
        .bind(task_id)
        .bind(owner_id)
        .fetch_optional(&st.pool)
        .await
        {
            Ok(Some(d)) => d,
            _ => return,
        };
        let Ok(mut tx) = st.pool.begin().await else {
            return;
        };
        if sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
            .bind(dm_id)
            .execute(&mut *tx)
            .await
            .is_err()
        {
            return;
        }
        let _ = sqlx::query("SELECT 1 FROM personal_agents WHERE owner_id = $1 FOR UPDATE")
            .bind(owner_id)
            .execute(&mut *tx)
            .await;
        let _ = sqlx::query("SELECT 1 FROM agent_tasks WHERE id = $1 AND owner_id = $2 FOR UPDATE")
            .bind(task_id)
            .bind(owner_id)
            .execute(&mut *tx)
            .await;

        let op_sql = format!(
            "SELECT {OP_ROW_COLUMNS}
               FROM agent_operations
              WHERE task_id = $1 AND owner_id = $2
              ORDER BY seq ASC
              FOR UPDATE"
        );
        let Ok(mut ops) = sqlx::query_as::<_, OpRow>(&op_sql)
            .bind(task_id)
            .bind(owner_id)
            .fetch_all(&mut *tx)
            .await
        else {
            return;
        };
        let Some(idx) = ops.iter().position(|o| o.id == op_id) else {
            return;
        };
        if is_terminal_status(&ops[idx].status) {
            return;
        }

        let has_pending_cancel = op_has_pending_cancel(&ops, op_id);
        if has_pending_cancel {
            let res_op = sqlx::query(
                "UPDATE agent_operations
                    SET status = 'canceled',
                        dispatch_state = 'idle',
                        dispatch_conn_id = NULL,
                        queued_while_offline = false,
                        result_summary = COALESCE(result_summary, '操作尚未被宿主接单，已取消'),
                        updated_at = now()
                  WHERE id = $1 AND status NOT IN ('completed', 'failed', 'canceled')",
            )
            .bind(op_id)
            .execute(&mut *tx)
            .await;
            if !matches!(res_op, Ok(r) if r.rows_affected() == 1) {
                let _ = tx.rollback().await;
                return;
            }
            let mut matched_cancel_ids = Vec::new();
            for (ci, o) in ops.iter_mut().enumerate() {
                if o.kind == "cancel"
                    && !is_terminal_status(&o.status)
                    && (o.target_op_id == Some(op_id) || (o.target_op_id.is_none() && ci > idx))
                {
                    o.status = "canceled".to_string();
                    matched_cancel_ids.push(o.id);
                }
            }
            if !matched_cancel_ids.is_empty() {
                let _ = sqlx::query(
                    "UPDATE agent_operations
                        SET status = 'canceled', dispatch_state = 'accepted', updated_at = now()
                      WHERE id = ANY($1) AND status NOT IN ('completed', 'failed', 'canceled')",
                )
                .bind(&matched_cancel_ids)
                .execute(&mut *tx)
                .await;
            }
            ops[idx].status = "canceled".to_string();
            ops[idx].dispatch_state = "idle".to_string();
            let (next_status, _all_terminal) = derive_task_status_from_work_ops(&ops);
            let next_cancel_requested = has_pending_cancel_on_active_ops(&ops);
            let _ = sqlx::query(
                "UPDATE agent_tasks
                    SET status = $2,
                        cancel_requested = $3,
                        updated_at = now()
                  WHERE id = $1",
            )
            .bind(task_id)
            .bind(next_status)
            .bind(next_cancel_requested)
            .execute(&mut *tx)
            .await;
        } else {
            let _ = sqlx::query(
                "UPDATE agent_operations
                    SET dispatch_state = 'idle',
                        dispatch_conn_id = NULL,
                        queued_while_offline = true,
                        updated_at = now()
                  WHERE id = $1 AND status IN ('queued', 'waiting') AND receipt_at IS NULL",
            )
            .bind(op_id)
            .execute(&mut *tx)
            .await;
            let next_cancel_requested = has_pending_cancel_on_active_ops(&ops);
            let _ = sqlx::query(
                "UPDATE agent_tasks
                    SET cancel_requested = $2,
                        updated_at = now()
                  WHERE id = $1",
            )
            .bind(task_id)
            .bind(next_cancel_requested)
            .execute(&mut *tx)
            .await;
        }
        clear_auth_retry_backoff(conn_id, op_id);
        let _ = tx.commit().await;
        api::notify(st, &[owner_id], "personal_agent");
        return;
    }

    // 宿主已持久化该操作：先补全接单回执（不丢已接单事实）。
    let host_status = data
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("accepted");
    if !had_receipt {
        let receipt_id = data
            .get("receipt_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let native_session_id = data
            .get("native_session_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let _ = record_host_operation_receipt(
            st,
            host_id,
            HostOperationReceiptIn {
                task_id,
                operation_id: op_id,
                receipt_id,
                status: host_status.to_string(),
                native_session_id,
                payload: extract_compact_receipt_payload(data),
                received_at: Some(Utc::now()),
            },
        )
        .await;
    }

    match host_status {
        "completed" | "failed" | "canceled" | "uncertain" => {
            clear_auth_retry_backoff(conn_id, op_id);
            if let Some(ev) = build_event_from_host_status(task_id, op_id, data) {
                let ext_id = ev.external_event_id.clone();
                let ev_kind = ev.kind.clone();
                if let Err(err) = ingest_host_task_event(st, host_id, ev).await {
                    let _ = fallback_on_rejected_event(
                        st,
                        host_id,
                        task_id,
                        Some(op_id),
                        &ext_id,
                        &ev_kind,
                        &err,
                    )
                    .await;
                }
            }
        }
        "running" => {
            clear_auth_retry_backoff(conn_id, op_id);
            mark_op_running_accepted_tx(st, owner_id, task_id, op_id).await;
        }
        _ => {
            let _ = sqlx::query(
                "UPDATE agent_operations
                    SET dispatch_state = 'accepted',
                        queued_while_offline = false,
                        updated_at = now()
                  WHERE id = $1
                    AND status NOT IN ('completed', 'failed', 'canceled')
                    AND dispatch_state IN ('dispatching', 'uncertain')",
            )
            .bind(op_id)
            .execute(&st.pool)
            .await;
        }
    }
}

/// 宿主重新上线时的核对流程：
/// 1) 刷新有活跃任务主人的实时本机能力与授权快照
/// 2) 对所有已接单/运行中/在途/状态不明的操作先用原 `operation_id` 查回执 `pa_op_status`
/// 3) 核对离线排队项：校验实时授权/开关/目录，只读查询直续，写操作/Harness 转可验证待核对事件
/// 4) 若有任务因锁冲突或瞬态授权缓存被跳过，按有界退避重试 Phase 2+3，全部收敛后再发送 Phase 3.5 并置位 `pa_reconciled = true`
async fn reconcile_host_on_connect(st: &SharedState, host_id: Uuid, conn_id: Uuid) {
    let epoch = st.restore_epoch.load(Ordering::Acquire);
    // 给宿主 WS 首包处理 host_ready / host_grants_sync 一点时间窗口，减少首查 stale_grants_cache 重试。
    tokio::time::sleep(Duration::from_millis(30)).await;
    if !conn_and_epoch_valid(st, host_id, conn_id, epoch) {
        return;
    }

    let Some((desktop_scoped, active_account)) = st
        .acp_hosts
        .get(&host_id)
        .filter(|c| c.conn_id == conn_id && c.personal_agent_v1)
        .map(|c| (c.desktop_account_scoped, c.active_account_user_id))
    else {
        return;
    };

    // Phase 1: 找出该宿主上有活跃任务的 owner 并刷新实时本机能力快照。
    let active_owners: Vec<Uuid> = {
        let Some(_storage) = backup::storage_operation(st) else {
            return;
        };
        if !conn_and_epoch_valid(st, host_id, conn_id, epoch) {
            return;
        }
        sqlx::query_scalar::<_, Uuid>(
            "SELECT DISTINCT owner_id
               FROM agent_tasks
              WHERE host_id = $1 AND status IN ('queued', 'running', 'waiting')",
        )
        .bind(host_id)
        .fetch_all(&st.pool)
        .await
        .unwrap_or_default()
    };

    for owner_id in active_owners {
        if !conn_and_epoch_valid(st, host_id, conn_id, epoch) {
            return;
        }
        if desktop_scoped && active_account != Some(owner_id) {
            continue;
        }
        match devices::query_host_capabilities_on_conn(st, owner_id, host_id, conn_id).await {
            Ok(_) => {}
            Err(err) if app_err_parts(&err).0 == StatusCode::SERVICE_UNAVAILABLE => return,
            Err(_) => {}
        }
    }

    // Phase 2 + Phase 3 有界重试循环：存在因 TaskDispatchGuard 冲突或 stale_grants_* 跳过的任务时绝不提前置位 pa_reconciled。
    let mut completed_phase2_ops: HashSet<Uuid> = HashSet::new();
    let mut completed_phase3_tasks: HashSet<Uuid> = HashSet::new();
    let mut reconciled_cleanly = false;

    for attempt in 0..MAX_RECONCILE_RETRY_ATTEMPTS {
        if !conn_and_epoch_valid(st, host_id, conn_id, epoch) {
            return;
        }
        let mut skipped_due_to_retryable = false;

        // Phase 2: 先对所有已派发/已接单/状态不明的操作用原 operation_id 核对回执。
        let inflight_ops: Vec<(Uuid, Uuid, Uuid, bool)> = {
            let Some(_storage) = backup::storage_operation(st) else {
                return;
            };
            if !conn_and_epoch_valid(st, host_id, conn_id, epoch) {
                return;
            }
            sqlx::query_as::<_, (Uuid, Uuid, Uuid, bool)>(
                "SELECT o.id, o.task_id, o.owner_id, (o.receipt_at IS NOT NULL) AS had_receipt
                   FROM agent_operations o
                   JOIN agent_tasks t ON t.id = o.task_id
                  WHERE t.host_id = $1
                    AND o.kind IN ('create', 'append')
                    AND o.status IN ('queued', 'running', 'waiting')
                    AND (
                        o.dispatch_state IN ('dispatching', 'accepted', 'uncertain')
                        OR (o.receipt_at IS NOT NULL AND o.dispatch_state <> 'awaiting_reconcile')
                    )
                  ORDER BY o.task_id ASC, o.seq ASC",
            )
            .bind(host_id)
            .fetch_all(&st.pool)
            .await
            .unwrap_or_default()
        };

        for (op_id, task_id, owner_id, had_receipt) in inflight_ops {
            if completed_phase2_ops.contains(&op_id) {
                continue;
            }
            if !conn_and_epoch_valid(st, host_id, conn_id, epoch) {
                return;
            }
            if desktop_scoped && active_account != Some(owner_id) {
                continue;
            }
            let Some(_task_guard) = TaskDispatchGuard::try_acquire(st, task_id) else {
                skipped_due_to_retryable = true;
                continue;
            };
            let res = call_pa_rpc_on_conn(
                st,
                owner_id,
                host_id,
                conn_id,
                epoch,
                "pa_op_status",
                |grants_version| {
                    json!({
                        "protocol": PERSONAL_AGENT_PROTOCOL,
                        "host_id": host_id,
                        "requester_user_id": owner_id,
                        "grants_version": grants_version,
                        "task_id": task_id,
                        "operation_id": op_id,
                    })
                },
            )
            .await;
            match res {
                Ok(Ok(data)) => {
                    apply_host_op_status_probe(
                        st,
                        host_id,
                        conn_id,
                        epoch,
                        owner_id,
                        task_id,
                        op_id,
                        had_receipt,
                        &data,
                    )
                    .await;
                    completed_phase2_ops.insert(op_id);
                }
                Ok(Err(host_err)) => {
                    let (code, msg) = parse_host_rpc_error_code(&host_err);
                    if matches!(code, "stale_grants_cache" | "stale_request_grants_version") {
                        skipped_due_to_retryable = true;
                    } else if matches!(code, "unauthorized_host_role" | "cloud_control_disabled") {
                        if let Some(_storage) = backup::storage_operation(st) {
                            if conn_and_epoch_valid(st, host_id, conn_id, epoch) {
                                record_server_side_op_failure(
                                    st, host_id, task_id, op_id, code, msg,
                                )
                                .await;
                                completed_phase2_ops.insert(op_id);
                            }
                        }
                    } else {
                        completed_phase2_ops.insert(op_id);
                    }
                }
                Err(err) => {
                    let (status, code, msg) = app_err_parts(&err);
                    if status == StatusCode::SERVICE_UNAVAILABLE {
                        return;
                    }
                    if matches!(status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND) {
                        if let Some(_storage) = backup::storage_operation(st) {
                            if conn_and_epoch_valid(st, host_id, conn_id, epoch) {
                                record_server_side_op_failure(
                                    st,
                                    host_id,
                                    task_id,
                                    op_id,
                                    code.unwrap_or("unauthorized_host_role"),
                                    msg,
                                )
                                .await;
                                completed_phase2_ops.insert(op_id);
                            }
                        }
                    }
                }
            }
        }

        // Phase 3: 核对离线排队期间的新建/追加项，以及因上一轮模型失败或遗漏工具而孤立的 offline_reconnect 待核对项。
        let offline_tasks: Vec<(Uuid, Uuid)> = {
            let Some(_storage) = backup::storage_operation(st) else {
                return;
            };
            if !conn_and_epoch_valid(st, host_id, conn_id, epoch) {
                return;
            }
            sqlx::query_as::<_, (Uuid, Uuid)>(
                "SELECT DISTINCT t.id, t.owner_id
                   FROM agent_tasks t
                   JOIN agent_operations o ON o.task_id = t.id
                  WHERE t.host_id = $1
                    AND o.kind IN ('create', 'append')
                    AND o.receipt_at IS NULL
                    AND (
                        (
                            o.status IN ('queued', 'waiting')
                            AND o.dispatch_state = 'idle'
                            AND o.queued_while_offline = true
                        )
                        OR (
                            o.status = 'waiting'
                            AND o.dispatch_state = 'awaiting_reconcile'
                            AND o.reconcile_reason = 'offline_reconnect'
                            AND o.reconcile_status = 'pending'
                            AND NOT EXISTS (
                                SELECT 1 FROM agent_events e
                                JOIN agent_inputs i ON i.id = e.input_id
                               WHERE e.id = o.reconcile_event_id
                                 AND i.status IN ('pending', 'claimed')
                            )
                        )
                    )",
            )
            .bind(host_id)
            .fetch_all(&st.pool)
            .await
            .unwrap_or_default()
        };

        for (task_id, owner_id) in offline_tasks {
            if completed_phase3_tasks.contains(&task_id) {
                continue;
            }
            if !conn_and_epoch_valid(st, host_id, conn_id, epoch) {
                return;
            }
            if desktop_scoped && active_account != Some(owner_id) {
                continue;
            }
            let Some(_task_guard) = TaskDispatchGuard::try_acquire(st, task_id) else {
                skipped_due_to_retryable = true;
                continue;
            };
            reconcile_offline_task_head(st, host_id, conn_id, epoch, owner_id, task_id).await;
            completed_phase3_tasks.insert(task_id);
        }

        if !skipped_due_to_retryable {
            reconciled_cleanly = true;
            break;
        }
        if attempt + 1 >= MAX_RECONCILE_RETRY_ATTEMPTS {
            break;
        }
        let delay_ms = RECONCILE_RETRY_DELAYS_MS[attempt.min(RECONCILE_RETRY_DELAYS_MS.len() - 1)];
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }

    if !reconciled_cleanly || !conn_and_epoch_valid(st, host_id, conn_id, epoch) {
        if !reconciled_cleanly && conn_and_epoch_valid(st, host_id, conn_id, epoch) {
            tracing::warn!(
                %host_id,
                %conn_id,
                "reconcile_host_on_connect exhausted bounded retries; keeping pa_reconciled=false"
            );
        }
        return;
    }

    // Phase 3.5: 同步近期在宿主离线期间已由 Hook 收口的含附件操作，确保宿主及时清理临时附件。
    let settled_with_atts: Vec<(Uuid, Uuid, String, Option<String>)> = {
        let Some(_storage) = backup::storage_operation(st) else {
            return;
        };
        if !conn_and_epoch_valid(st, host_id, conn_id, epoch) {
            return;
        }
        sqlx::query_as::<_, (Uuid, Uuid, String, Option<String>)>(
            "SELECT o.id, o.task_id, o.status, o.result_summary
               FROM agent_operations o
               JOIN agent_tasks t ON t.id = o.task_id
              WHERE t.host_id = $1
                AND t.task_kind = 'harness'
                AND o.status IN ('completed', 'failed', 'canceled')
                AND cardinality(o.attachment_ids) > 0
                AND o.updated_at >= now() - interval '7 days'
              ORDER BY o.updated_at DESC
              LIMIT 32",
        )
        .bind(host_id)
        .fetch_all(&st.pool)
        .await
        .unwrap_or_default()
    };
    for (op_id, task_id, status, summary) in settled_with_atts {
        let _ = send_frame_on_conn(
            st,
            host_id,
            conn_id,
            json!({
                "type": "pa_op_settled",
                "host_id": host_id,
                "task_id": task_id,
                "operation_id": op_id,
                "status": status,
                "summary": summary,
            }),
        );
    }

    // Phase 4: 标记该连接核对完成，释放稳态派发。
    if conn_and_epoch_valid(st, host_id, conn_id, epoch) {
        if let Some(mut conn) = st.acp_hosts.get_mut(&host_id) {
            if conn.conn_id == conn_id {
                conn.pa_reconciled = true;
            }
        }
        st.pa_dispatch_wake.notify_one();
    }
}

enum OfflineHeadAction {
    None,
    ResumeDirect(Uuid),
    FailOp(Uuid, String, String),
    RequireApproval(Uuid, String),
    VerifyWriteBeforeReconcile {
        op_id: Uuid,
        path: String,
        expected_sha256: String,
        expected_bytes: u64,
        instruction: String,
        owner_approval: Option<Value>,
    },
    EnterOfflineReconcile(Uuid),
}

async fn reconcile_offline_task_head(
    st: &SharedState,
    host_id: Uuid,
    conn_id: Uuid,
    epoch: u64,
    owner_id: Uuid,
    task_id: Uuid,
) {
    let action = {
        let Some(_storage) = backup::storage_operation(st) else {
            return;
        };
        if !conn_and_epoch_valid(st, host_id, conn_id, epoch) {
            return;
        }
        let Ok(mut tx) = st.pool.begin().await else {
            return;
        };
        let task_meta =
            sqlx::query_as::<_, (String, String, Option<String>, String, Option<String>)>(
                "SELECT task_kind, executor, project_id, work_dir, native_session_id
               FROM agent_tasks
              WHERE id = $1 AND owner_id = $2",
            )
            .bind(task_id)
            .bind(owner_id)
            .fetch_optional(&mut *tx)
            .await
            .ok()
            .flatten();
        let Some((task_kind, executor, project_id, work_dir, native_session_id)) = task_meta else {
            return;
        };

        let op_sql = format!(
            "SELECT {OP_ROW_COLUMNS}
               FROM agent_operations
              WHERE task_id = $1 AND owner_id = $2
              ORDER BY seq ASC"
        );
        let Ok(ops) = sqlx::query_as::<_, OpRow>(&op_sql)
            .bind(task_id)
            .bind(owner_id)
            .fetch_all(&mut *tx)
            .await
        else {
            return;
        };

        // 严格取队首未终态工作项。
        let Some(head) = ops
            .iter()
            .find(|o| is_work_op_kind(&o.kind) && !is_terminal_status(&o.status))
        else {
            return;
        };
        let is_fresh_offline =
            head.dispatch_state == "idle" && head.receipt_at.is_none() && head.queued_while_offline;
        let is_orphaned_reconcile = head.status == "waiting"
            && head.dispatch_state == "awaiting_reconcile"
            && head.reconcile_reason.as_deref() == Some("offline_reconnect")
            && head.reconcile_status.as_deref() == Some("pending")
            && head.receipt_at.is_none();
        if !is_fresh_offline && !is_orphaned_reconcile {
            return;
        }
        // Harness 的 append 若仍无 native_session_id 则无法建立会话，直接收敛失败避免无限自旋。
        if task_kind == "harness"
            && head.kind == "append"
            && native_session_id.as_deref().is_none_or(|s| s.trim().is_empty())
        {
            OfflineHeadAction::FailOp(
                head.id,
                "missing_native_session_id".to_string(),
                "任务缺少原生会话 ID，无法继续追加执行，请新建任务".to_string(),
            )
        } else if let Err(err) =
            devices::require_paired_host_operator_in_tx(&mut tx, owner_id, host_id).await
        {
            let (_status, code, msg) = app_err_parts(&err);
            OfflineHeadAction::FailOp(
                head.id,
                code.unwrap_or("unauthorized_host_role").to_string(),
                msg.to_string(),
            )
        } else {
            let Ok(snapshot) = load_owner_snapshot_in_tx(&mut tx, host_id, owner_id).await else {
                return;
            };
            if task_kind == "local_tool" {
                match validate_local_tool_request(
                    &snapshot,
                    &executor,
                    Some(head.params_json.clone()),
                    false,
                ) {
                    Err(err) => {
                        let (_status, code, msg) = app_err_parts(&err);
                        OfflineHeadAction::FailOp(
                            head.id,
                            code.unwrap_or("local_tools_disabled").to_string(),
                            msg.to_string(),
                        )
                    }
                    Ok(validated) => {
                        if head.status == "waiting"
                            && head.approval_status.as_deref() == Some("pending")
                        {
                            // 本来就在等主人审批，且权限仍有效：清除离线标记，继续等主人审批。
                            let _ = sqlx::query(
                                "UPDATE agent_operations SET queued_while_offline = false, updated_at = now() WHERE id = $1",
                            )
                            .bind(head.id)
                            .execute(&mut *tx)
                            .await;
                            let _ = tx.commit().await;
                            OfflineHeadAction::None
                        } else if validated.approval_required
                            && head.approval_status.as_deref() != Some("approved")
                        {
                            OfflineHeadAction::RequireApproval(
                                head.id,
                                format!("宿主机已上线，但 {executor} 当前策略需要主人审批确认后才能执行"),
                            )
                        } else if matches!(executor.as_str(), "list_dir" | "read_file") {
                            // 普通只读查询可直接续做。
                            OfflineHeadAction::ResumeDirect(head.id)
                        } else if executor == "write_file" {
                            if let (Some(path), Some(content)) = (
                                head.params_json.get("path").and_then(Value::as_str),
                                head.params_json.get("content").and_then(Value::as_str),
                            ) {
                                OfflineHeadAction::VerifyWriteBeforeReconcile {
                                    op_id: head.id,
                                    path: path.to_string(),
                                    expected_sha256: hex::encode(Sha256::digest(
                                        content.as_bytes(),
                                    )),
                                    expected_bytes: content.len() as u64,
                                    instruction: head.instruction.clone(),
                                    owner_approval: build_owner_approval_json(
                                        head, owner_id, task_id, &executor,
                                    ),
                                }
                            } else {
                                OfflineHeadAction::EnterOfflineReconcile(head.id)
                            }
                        } else {
                            // 命令执行离线排队后上线：交由主代理通过可验证待核对事件做一次决定。
                            OfflineHeadAction::EnterOfflineReconcile(head.id)
                        }
                    }
                }
            } else {
                // Harness 任务核对实时开关、项目与目录范围。
                match validate_harness_snapshot_access(
                    &snapshot,
                    &executor,
                    project_id.as_deref(),
                    &work_dir,
                ) {
                    Err((code, msg)) => OfflineHeadAction::FailOp(head.id, code.to_string(), msg),
                    Ok(()) => OfflineHeadAction::EnterOfflineReconcile(head.id),
                }
            }
        }
    };

    if let OfflineHeadAction::VerifyWriteBeforeReconcile {
        op_id,
        path,
        expected_sha256,
        expected_bytes,
        instruction,
        owner_approval,
    } = action
    {
        let verify_res = call_pa_rpc_on_conn(
            st,
            owner_id,
            host_id,
            conn_id,
            epoch,
            "pa_op_verify_write",
            |grants_version| {
                let mut m = Map::new();
                m.insert("protocol".into(), json!(PERSONAL_AGENT_PROTOCOL));
                m.insert("host_id".into(), json!(host_id));
                m.insert("requester_user_id".into(), json!(owner_id));
                m.insert("grants_version".into(), json!(grants_version));
                m.insert("task_id".into(), json!(task_id));
                m.insert("operation_id".into(), json!(op_id));
                m.insert("path".into(), json!(path));
                m.insert("expected_sha256".into(), json!(expected_sha256));
                m.insert("expected_bytes".into(), json!(expected_bytes));
                m.insert("instruction".into(), json!(instruction));
                if let Some(ref appr) = owner_approval {
                    m.insert("owner_approval".into(), appr.clone());
                }
                Value::Object(m)
            },
        )
        .await;

        let Some(_storage) = backup::storage_operation(st) else {
            return;
        };
        if !conn_and_epoch_valid(st, host_id, conn_id, epoch) {
            return;
        }
        if let Ok(Ok(data)) = verify_res {
            if data.get("matched").and_then(Value::as_bool) == Some(true) {
                let resolved_path = data.get("path").and_then(Value::as_str).unwrap_or(&path);
                let summary = format!(
                    "宿主重连核验：目标文件 {resolved_path} 内容已与授权内容一致，跳过写入（保留原文件时间）"
                );
                let ev = HostTaskEventIn {
                    task_id,
                    operation_id: Some(op_id),
                    external_event_id: format!("srv:write_verified_unchanged:{op_id}"),
                    kind: "completed".to_string(),
                    native_session_id: None,
                    native_turn_id: None,
                    summary: summary.clone(),
                    content: summary,
                    artifacts: json!([]),
                    payload: json!({
                        "tool": "write_file",
                        "ok": true,
                        "path": resolved_path,
                        "bytes_written": 0,
                        "skipped_unchanged": true,
                        "verified_on_reconnect": true,
                    }),
                    occurred_at: Some(Utc::now()),
                };
                if ingest_host_task_event(st, host_id, ev).await.is_ok() {
                    return;
                }
            }
        }
        transition_op_to_offline_reconcile(st, owner_id, host_id, task_id, op_id).await;
        return;
    }

    let Some(_storage) = backup::storage_operation(st) else {
        return;
    };
    if !conn_and_epoch_valid(st, host_id, conn_id, epoch) {
        return;
    }

    match action {
        OfflineHeadAction::None | OfflineHeadAction::VerifyWriteBeforeReconcile { .. } => {}
        OfflineHeadAction::ResumeDirect(op_id) => {
            let _ = sqlx::query(
                "UPDATE agent_operations
                    SET queued_while_offline = false, updated_at = now()
                  WHERE id = $1 AND status = 'queued' AND dispatch_state = 'idle' AND receipt_at IS NULL",
            )
            .bind(op_id)
            .execute(&st.pool)
            .await;
        }
        OfflineHeadAction::FailOp(op_id, code, msg) => {
            record_server_side_op_failure(st, host_id, task_id, op_id, &code, &msg).await;
        }
        OfflineHeadAction::RequireApproval(op_id, summary) => {
            transition_op_to_pending_approval(st, owner_id, host_id, task_id, op_id, &summary)
                .await;
        }
        OfflineHeadAction::EnterOfflineReconcile(op_id) => {
            transition_op_to_offline_reconcile(st, owner_id, host_id, task_id, op_id).await;
        }
    }
}

/// 稳态派发主扫描：
/// 1) 探查在线已核对宿主上的 `uncertain` 操作（覆盖在线 15s 超时未断线场景）
/// 2) 派发待执行的 `cancel` 操作（`pa_op_cancel`）
/// 3) 为每个任务按顺序派发队首可执行工作操作（`pa_op_submit`）
async fn dispatch_ready_work(st: &SharedState) {
    let ready_hosts: Vec<ReadyHostInfo> = st
        .acp_hosts
        .iter()
        .filter(|e| e.value().personal_agent_v1 && e.value().pa_reconciled)
        .map(|e| ReadyHostInfo {
            host_id: *e.key(),
            conn_id: e.value().conn_id,
            desktop_account_scoped: e.value().desktop_account_scoped,
            active_account_user_id: e.value().active_account_user_id,
        })
        .collect();
    if ready_hosts.is_empty() {
        return;
    }
    let host_ids: Vec<Uuid> = ready_hosts.iter().map(|h| h.host_id).collect();
    let host_map: std::collections::HashMap<Uuid, ReadyHostInfo> =
        ready_hosts.into_iter().map(|h| (h.host_id, h)).collect();

    // 1. 探测在线已核对宿主上的 uncertain 操作。
    let uncertain_ops: Vec<(Uuid, Uuid, Uuid, Uuid, bool)> = {
        let Some(_storage) = backup::storage_operation(st) else {
            return;
        };
        sqlx::query_as::<_, (Uuid, Uuid, Uuid, Uuid, bool)>(
            "SELECT o.id, o.task_id, o.owner_id, t.host_id, (o.receipt_at IS NOT NULL)
               FROM agent_operations o
               JOIN agent_tasks t ON t.id = o.task_id
              WHERE t.host_id = ANY($1)
                AND o.kind IN ('create', 'append')
                AND o.status IN ('queued', 'running', 'waiting')
                AND o.dispatch_state = 'uncertain'
                AND o.updated_at <= now() - interval '1 second'
              ORDER BY o.updated_at ASC
              LIMIT 32",
        )
        .bind(&host_ids)
        .fetch_all(&st.pool)
        .await
        .unwrap_or_default()
    };

    for (op_id, task_id, owner_id, host_id, had_receipt) in uncertain_ops {
        let Some(hi) = host_map.get(&host_id).copied() else {
            continue;
        };
        if hi.desktop_account_scoped && hi.active_account_user_id != Some(owner_id) {
            continue;
        }
        let Some(guard) = TaskDispatchGuard::try_acquire(st, task_id) else {
            continue;
        };
        let st2 = st.clone();
        let epoch = st.restore_epoch.load(Ordering::Acquire);
        tokio::spawn(async move {
            let _guard = guard;
            if let Ok(Ok(data)) = call_pa_rpc_on_conn(
                &st2,
                owner_id,
                host_id,
                hi.conn_id,
                epoch,
                "pa_op_status",
                |grants_version| {
                    json!({
                        "protocol": PERSONAL_AGENT_PROTOCOL,
                        "host_id": host_id,
                        "requester_user_id": owner_id,
                        "grants_version": grants_version,
                        "task_id": task_id,
                        "operation_id": op_id,
                    })
                },
            )
            .await
            {
                apply_host_op_status_probe(
                    &st2,
                    host_id,
                    hi.conn_id,
                    epoch,
                    owner_id,
                    task_id,
                    op_id,
                    had_receipt,
                    &data,
                )
                .await;
                st2.pa_dispatch_wake.notify_one();
            }
        });
    }

    // 2. 派发待执行的 cancel 操作。
    let pending_cancels: Vec<(Uuid, Uuid, Uuid, Uuid)> = {
        let Some(_storage) = backup::storage_operation(st) else {
            return;
        };
        sqlx::query_as::<_, (Uuid, Uuid, Uuid, Uuid)>(
            "SELECT o.id, o.task_id, o.owner_id, t.host_id
               FROM agent_operations o
               JOIN agent_tasks t ON t.id = o.task_id
              WHERE t.host_id = ANY($1)
                AND o.kind = 'cancel'
                AND o.status = 'queued'
              ORDER BY o.created_at ASC
              LIMIT 32",
        )
        .bind(&host_ids)
        .fetch_all(&st.pool)
        .await
        .unwrap_or_default()
    };

    for (cancel_op_id, task_id, owner_id, host_id) in pending_cancels {
        let Some(hi) = host_map.get(&host_id).copied() else {
            continue;
        };
        if hi.desktop_account_scoped && hi.active_account_user_id != Some(owner_id) {
            continue;
        }
        let Some(guard) = TaskDispatchGuard::try_acquire(st, task_id) else {
            continue;
        };
        let st2 = st.clone();
        tokio::spawn(async move {
            let _guard = guard;
            dispatch_cancel_op(&st2, cancel_op_id, task_id, owner_id, hi).await;
        });
    }

    // 3. 派发有可执行队首工作项的任务（先过滤退避中的 op_id 再 LIMIT 64，防止饥饿）。
    let excluded_op_ids = active_backed_off_op_ids(host_map.values());
    let candidate_tasks: Vec<(Uuid, Uuid, Uuid)> = {
        let Some(_storage) = backup::storage_operation(st) else {
            return;
        };
        sqlx::query_as::<_, (Uuid, Uuid, Uuid)>(
            "SELECT DISTINCT t.id, t.owner_id, t.host_id
               FROM agent_tasks t
               JOIN agent_operations o ON o.task_id = t.id
              WHERE t.host_id = ANY($1)
                AND t.status IN ('queued', 'running', 'waiting')
                AND o.kind IN ('create', 'append')
                AND o.status = 'queued'
                AND o.dispatch_state = 'idle'
                AND o.receipt_at IS NULL
                AND o.queued_while_offline = false
                AND o.id <> ALL($2)
              LIMIT 64",
        )
        .bind(&host_ids)
        .bind(&excluded_op_ids)
        .fetch_all(&st.pool)
        .await
        .unwrap_or_default()
    };

    let mut dispatched_tasks = HashSet::new();
    for (task_id, owner_id, host_id) in candidate_tasks {
        if !dispatched_tasks.insert(task_id) {
            continue;
        }
        let Some(hi) = host_map.get(&host_id).copied() else {
            continue;
        };
        if hi.desktop_account_scoped && hi.active_account_user_id != Some(owner_id) {
            continue;
        }
        let Some(guard) = TaskDispatchGuard::try_acquire(st, task_id) else {
            continue;
        };
        let st2 = st.clone();
        tokio::spawn(async move {
            let _guard = guard;
            dispatch_single_task_head(&st2, task_id, owner_id, hi).await;
        });
    }
}

enum CancelDispatchPrep {
    Done,
    SendRpc {
        dm_id: Uuid,
        target_op_id: Uuid,
        reason: String,
    },
}

async fn dispatch_cancel_op(
    st: &SharedState,
    cancel_op_id: Uuid,
    task_id: Uuid,
    owner_id: Uuid,
    hi: ReadyHostInfo,
) {
    let epoch = st.restore_epoch.load(Ordering::Acquire);
    let prep = {
        let Some(_storage) = backup::storage_operation(st) else {
            return;
        };
        if !conn_and_epoch_valid(st, hi.host_id, hi.conn_id, epoch) {
            return;
        }
        let dm_id = match sqlx::query_scalar::<_, Uuid>(
            "SELECT dm_id FROM agent_tasks WHERE id = $1 AND owner_id = $2",
        )
        .bind(task_id)
        .bind(owner_id)
        .fetch_optional(&st.pool)
        .await
        {
            Ok(Some(d)) => d,
            _ => return,
        };
        let Ok(mut tx) = st.pool.begin().await else {
            return;
        };
        if sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
            .bind(dm_id)
            .execute(&mut *tx)
            .await
            .is_err()
        {
            return;
        }
        if sqlx::query("SELECT 1 FROM personal_agents WHERE owner_id = $1 FOR UPDATE")
            .bind(owner_id)
            .execute(&mut *tx)
            .await
            .is_err()
        {
            return;
        }
        if sqlx::query("SELECT 1 FROM agent_tasks WHERE id = $1 AND owner_id = $2 FOR UPDATE")
            .bind(task_id)
            .bind(owner_id)
            .execute(&mut *tx)
            .await
            .is_err()
        {
            return;
        }
        let op_sql = format!(
            "SELECT {OP_ROW_COLUMNS}
               FROM agent_operations
              WHERE task_id = $1 AND owner_id = $2
              ORDER BY seq ASC
              FOR UPDATE"
        );
        let Ok(mut ops) = sqlx::query_as::<_, OpRow>(&op_sql)
            .bind(task_id)
            .bind(owner_id)
            .fetch_all(&mut *tx)
            .await
        else {
            return;
        };
        let Some(cancel_idx) = ops
            .iter()
            .position(|o| o.id == cancel_op_id && o.status == "queued")
        else {
            return;
        };
        let target_idx = if let Some(tid) = ops[cancel_idx].target_op_id {
            ops.iter()
                .position(|o| o.id == tid && is_work_op_kind(&o.kind))
        } else {
            ops.iter()
                .enumerate()
                .rev()
                .find(|(_, o)| o.seq < ops[cancel_idx].seq && is_work_op_kind(&o.kind))
                .map(|(i, _)| i)
        };
        let Some(t_idx) = target_idx else {
            let res_c = sqlx::query(
                "UPDATE agent_operations
                    SET status = 'canceled', dispatch_state = 'accepted', updated_at = now()
                  WHERE id = $1 AND status = 'queued'",
            )
            .bind(cancel_op_id)
            .execute(&mut *tx)
            .await;
            if !matches!(res_c, Ok(r) if r.rows_affected() == 1) {
                let _ = tx.rollback().await;
                return;
            }
            ops[cancel_idx].status = "canceled".to_string();
            let next_cancel = has_pending_cancel_on_active_ops(&ops);
            let _ = sqlx::query(
                "UPDATE agent_tasks SET cancel_requested = $2, updated_at = now() WHERE id = $1",
            )
            .bind(task_id)
            .bind(next_cancel)
            .execute(&mut *tx)
            .await;
            if tx.commit().await.is_ok() {
                api::notify(st, &[owner_id], "personal_agent");
            }
            return;
        };
        if is_terminal_status(&ops[t_idx].status) {
            let target_status = ops[t_idx].status.clone();
            let res_c = sqlx::query(
                "UPDATE agent_operations
                    SET status = $2, dispatch_state = 'accepted', updated_at = now()
                  WHERE id = $1 AND status = 'queued'",
            )
            .bind(cancel_op_id)
            .bind(&target_status)
            .execute(&mut *tx)
            .await;
            if !matches!(res_c, Ok(r) if r.rows_affected() == 1) {
                let _ = tx.rollback().await;
                return;
            }
            ops[cancel_idx].status = target_status;
            let next_cancel = has_pending_cancel_on_active_ops(&ops);
            let _ = sqlx::query(
                "UPDATE agent_tasks SET cancel_requested = $2, updated_at = now() WHERE id = $1",
            )
            .bind(task_id)
            .bind(next_cancel)
            .execute(&mut *tx)
            .await;
            if tx.commit().await.is_ok() {
                api::notify(st, &[owner_id], "personal_agent");
            }
            return;
        }
        if ops[t_idx].dispatch_state == "dispatching" {
            // 目标操作正在派发接单中，等接单结果落库后再决定原子取消还是向宿主发 pa_op_cancel。
            let _ = tx.rollback().await;
            return;
        }
        if ops[t_idx].dispatch_state == "idle"
            && matches!(ops[t_idx].status.as_str(), "queued" | "waiting")
            && ops[t_idx].receipt_at.is_none()
            && !ops[t_idx].has_event
        {
            // 目标操作尚未发送给宿主，事务内原子取消并更新任务状态与 cancel_requested。
            let target_op_id = ops[t_idx].id;
            let res_t = sqlx::query(
                "UPDATE agent_operations
                    SET status = 'canceled',
                        dispatch_state = 'idle',
                        queued_while_offline = false,
                        approval_status = CASE WHEN approval_status = 'pending' THEN 'rejected' ELSE approval_status END,
                        updated_at = now()
                  WHERE id = $1 AND status IN ('queued', 'waiting') AND dispatch_state = 'idle' AND receipt_at IS NULL",
            )
            .bind(target_op_id)
            .execute(&mut *tx)
            .await;
            if !matches!(res_t, Ok(r) if r.rows_affected() == 1) {
                let _ = tx.rollback().await;
                return;
            }
            let res_c = sqlx::query(
                "UPDATE agent_operations
                    SET status = 'canceled', dispatch_state = 'accepted', updated_at = now()
                  WHERE id = $1 AND status = 'queued'",
            )
            .bind(cancel_op_id)
            .execute(&mut *tx)
            .await;
            if !matches!(res_c, Ok(r) if r.rows_affected() == 1) {
                let _ = tx.rollback().await;
                return;
            }
            ops[t_idx].status = "canceled".to_string();
            ops[t_idx].dispatch_state = "idle".to_string();
            ops[cancel_idx].status = "canceled".to_string();
            clear_auth_backoffs_for_op(target_op_id);
            let (next_status, all_terminal) = derive_task_status_from_work_ops(&ops);
            let next_cancel = has_pending_cancel_on_active_ops(&ops);
            let task_next_status = if all_terminal { "canceled" } else { next_status };
            let _ = sqlx::query(
                "UPDATE agent_tasks
                    SET status = $2,
                        cancel_requested = $3,
                        updated_at = now()
                  WHERE id = $1",
            )
            .bind(task_id)
            .bind(task_next_status)
            .bind(next_cancel)
            .execute(&mut *tx)
            .await;
            if tx.commit().await.is_ok() {
                api::notify(st, &[owner_id], "personal_agent");
                if !all_terminal {
                    st.pa_dispatch_wake.notify_one();
                }
            }
            CancelDispatchPrep::Done
        } else {
            let target_op_id = ops[t_idx].id;
            let reason = ops[cancel_idx].instruction.clone();
            let _ = tx.rollback().await;
            CancelDispatchPrep::SendRpc {
                dm_id,
                target_op_id,
                reason,
            }
        }
    };

    let (dm_id, target_op_id, reason) = match prep {
        CancelDispatchPrep::SendRpc {
            dm_id,
            target_op_id,
            reason,
        } => (dm_id, target_op_id, reason),
        CancelDispatchPrep::Done => return,
    };

    let res = call_pa_rpc_on_conn(
        st,
        owner_id,
        hi.host_id,
        hi.conn_id,
        epoch,
        "pa_op_cancel",
        |grants_version| {
            let mut m = Map::new();
            m.insert("protocol".into(), json!(PERSONAL_AGENT_PROTOCOL));
            m.insert("host_id".into(), json!(hi.host_id));
            m.insert("requester_user_id".into(), json!(owner_id));
            m.insert("grants_version".into(), json!(grants_version));
            m.insert("task_id".into(), json!(task_id));
            m.insert("operation_id".into(), json!(target_op_id));
            if !reason.trim().is_empty() {
                m.insert("reason".into(), json!(reason.trim()));
            }
            Value::Object(m)
        },
    )
    .await;

    let Some(_storage) = backup::storage_operation(st) else {
        return;
    };
    if !conn_and_epoch_valid(st, hi.host_id, hi.conn_id, epoch) {
        return;
    }

    match res {
        Ok(Ok(data)) => {
            let found = data.get("found").and_then(Value::as_bool).unwrap_or(false);
            if !found {
                // 宿主未曾接单：在标准锁序事务内重读校验目标与取消操作，避免覆盖已终态任务。
                let Ok(mut tx) = st.pool.begin().await else {
                    return;
                };
                if sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
                    .bind(dm_id)
                    .execute(&mut *tx)
                    .await
                    .is_err()
                {
                    return;
                }
                if sqlx::query("SELECT 1 FROM personal_agents WHERE owner_id = $1 FOR UPDATE")
                    .bind(owner_id)
                    .execute(&mut *tx)
                    .await
                    .is_err()
                {
                    return;
                }
                if sqlx::query(
                    "SELECT 1 FROM agent_tasks WHERE id = $1 AND owner_id = $2 FOR UPDATE",
                )
                .bind(task_id)
                .bind(owner_id)
                .execute(&mut *tx)
                .await
                .is_err()
                {
                    return;
                }
                let op_sql = format!(
                    "SELECT {OP_ROW_COLUMNS}
                       FROM agent_operations
                      WHERE task_id = $1 AND owner_id = $2
                      ORDER BY seq ASC
                      FOR UPDATE"
                );
                let Ok(mut ops) = sqlx::query_as::<_, OpRow>(&op_sql)
                    .bind(task_id)
                    .bind(owner_id)
                    .fetch_all(&mut *tx)
                    .await
                else {
                    return;
                };
                let (Some(cancel_idx), Some(t_idx)) = (
                    ops.iter().position(|o| o.id == cancel_op_id),
                    ops.iter().position(|o| o.id == target_op_id),
                ) else {
                    let _ = tx.rollback().await;
                    return;
                };
                if is_terminal_status(&ops[cancel_idx].status) {
                    let _ = tx.rollback().await;
                    return;
                }

                if is_terminal_status(&ops[t_idx].status) {
                    let target_status = ops[t_idx].status.clone();
                    let res_c = sqlx::query(
                        "UPDATE agent_operations
                            SET status = $2, dispatch_state = 'accepted', updated_at = now()
                          WHERE id = $1 AND status NOT IN ('completed', 'failed', 'canceled')",
                    )
                    .bind(cancel_op_id)
                    .bind(&target_status)
                    .execute(&mut *tx)
                    .await;
                    if !matches!(res_c, Ok(r) if r.rows_affected() == 1) {
                        let _ = tx.rollback().await;
                        return;
                    }
                    ops[cancel_idx].status = target_status;
                    let (next_status, all_terminal) = derive_task_status_from_work_ops(&ops);
                    let next_cancel = has_pending_cancel_on_active_ops(&ops);
                    if !all_terminal {
                        let _ = sqlx::query(
                            "UPDATE agent_tasks
                                SET status = $2,
                                    cancel_requested = $3,
                                    updated_at = now()
                              WHERE id = $1 AND status NOT IN ('completed', 'failed', 'canceled')",
                        )
                        .bind(task_id)
                        .bind(next_status)
                        .bind(next_cancel)
                        .execute(&mut *tx)
                        .await;
                    } else {
                        let _ = sqlx::query(
                            "UPDATE agent_tasks
                                SET cancel_requested = $2,
                                    updated_at = now()
                              WHERE id = $1",
                        )
                        .bind(task_id)
                        .bind(next_cancel)
                        .execute(&mut *tx)
                        .await;
                    }
                    if tx.commit().await.is_ok() {
                        api::notify(st, &[owner_id], "personal_agent");
                    }
                } else {
                    let res_t = sqlx::query(
                        "UPDATE agent_operations
                            SET status = 'canceled',
                                dispatch_state = 'idle',
                                queued_while_offline = false,
                                approval_status = CASE WHEN approval_status = 'pending' THEN 'rejected' ELSE approval_status END,
                                updated_at = now()
                          WHERE id = $1 AND status NOT IN ('completed', 'failed', 'canceled')",
                    )
                    .bind(target_op_id)
                    .execute(&mut *tx)
                    .await;
                    if !matches!(res_t, Ok(r) if r.rows_affected() == 1) {
                        let _ = tx.rollback().await;
                        return;
                    }
                    let res_c = sqlx::query(
                        "UPDATE agent_operations
                            SET status = 'canceled', dispatch_state = 'accepted', updated_at = now()
                          WHERE id = $1 AND status NOT IN ('completed', 'failed', 'canceled')",
                    )
                    .bind(cancel_op_id)
                    .execute(&mut *tx)
                    .await;
                    if !matches!(res_c, Ok(r) if r.rows_affected() == 1) {
                        let _ = tx.rollback().await;
                        return;
                    }
                    ops[t_idx].status = "canceled".to_string();
                    ops[t_idx].dispatch_state = "idle".to_string();
                    ops[cancel_idx].status = "canceled".to_string();
                    clear_auth_backoffs_for_op(target_op_id);
                    let (next_status, all_terminal) = derive_task_status_from_work_ops(&ops);
                    let next_cancel = has_pending_cancel_on_active_ops(&ops);
                    let _ = sqlx::query(
                        "UPDATE agent_tasks
                            SET status = $2,
                                cancel_requested = $3,
                                updated_at = now()
                          WHERE id = $1",
                    )
                    .bind(task_id)
                    .bind(next_status)
                    .bind(next_cancel)
                    .execute(&mut *tx)
                    .await;
                    if tx.commit().await.is_ok() {
                        api::notify(st, &[owner_id], "personal_agent");
                        if !all_terminal {
                            st.pa_dispatch_wake.notify_one();
                        }
                    }
                }
            } else {
                // 宿主已受理取消（无论 stopped=false 正在终止进程，还是 stopped=true 已入 outbox）：
                // 绝不伪造工作操作已停止，只将 cancel_op 推进为 running/accepted 等待宿主真实的终态 pa_task_event。
                let _ = sqlx::query(
                    "UPDATE agent_operations
                        SET status = CASE WHEN status = 'queued' THEN 'running' ELSE status END,
                            dispatch_state = 'accepted',
                            receipt_status = $2,
                            receipt_json = $3,
                            receipt_at = COALESCE(receipt_at, now()),
                            updated_at = now()
                      WHERE id = $1 AND status NOT IN ('completed', 'failed', 'canceled')",
                )
                .bind(cancel_op_id)
                .bind(
                    data.get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("cancel_requested"),
                )
                .bind(&data)
                .execute(&st.pool)
                .await;
            }
        }
        Ok(Err(host_err)) => {
            let (code, msg) = parse_host_rpc_error_code(&host_err);
            if matches!(code, "unauthorized_host_role" | "cloud_control_disabled") {
                let Ok(mut tx) = st.pool.begin().await else {
                    return;
                };
                if sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
                    .bind(dm_id)
                    .execute(&mut *tx)
                    .await
                    .is_err()
                {
                    return;
                }
                if sqlx::query("SELECT 1 FROM personal_agents WHERE owner_id = $1 FOR UPDATE")
                    .bind(owner_id)
                    .execute(&mut *tx)
                    .await
                    .is_err()
                {
                    return;
                }
                if sqlx::query(
                    "SELECT 1 FROM agent_tasks WHERE id = $1 AND owner_id = $2 FOR UPDATE",
                )
                .bind(task_id)
                .bind(owner_id)
                .execute(&mut *tx)
                .await
                .is_err()
                {
                    return;
                }
                let op_sql = format!(
                    "SELECT {OP_ROW_COLUMNS}
                       FROM agent_operations
                      WHERE task_id = $1 AND owner_id = $2
                      ORDER BY seq ASC
                      FOR UPDATE"
                );
                let Ok(mut ops) = sqlx::query_as::<_, OpRow>(&op_sql)
                    .bind(task_id)
                    .bind(owner_id)
                    .fetch_all(&mut *tx)
                    .await
                else {
                    return;
                };
                let Some(cancel_idx) = ops.iter().position(|o| o.id == cancel_op_id) else {
                    let _ = tx.rollback().await;
                    return;
                };
                if is_terminal_status(&ops[cancel_idx].status) {
                    let _ = tx.rollback().await;
                    return;
                }
                let res_c = sqlx::query(
                    "UPDATE agent_operations
                        SET status = 'failed', dispatch_state = 'accepted', result_summary = $2, updated_at = now()
                      WHERE id = $1 AND status NOT IN ('completed', 'failed', 'canceled')",
                )
                .bind(cancel_op_id)
                .bind(msg)
                .execute(&mut *tx)
                .await;
                if !matches!(res_c, Ok(r) if r.rows_affected() == 1) {
                    let _ = tx.rollback().await;
                    return;
                }
                ops[cancel_idx].status = "failed".to_string();
                let next_cancel = has_pending_cancel_on_active_ops(&ops);
                let _ = sqlx::query(
                    "UPDATE agent_tasks
                        SET cancel_requested = $2,
                            updated_at = now()
                      WHERE id = $1",
                )
                .bind(task_id)
                .bind(next_cancel)
                .execute(&mut *tx)
                .await;
                if tx.commit().await.is_ok() {
                    api::notify(st, &[owner_id], "personal_agent");
                }
            }
        }
        Err(_) => {}
    }
}

enum DispatchPrep {
    Nothing,
    InFlight {
        op_id: Uuid,
        inflight: crate::acp::InFlightHostRpc,
    },
}

async fn dispatch_single_task_head(
    st: &SharedState,
    task_id: Uuid,
    owner_id: Uuid,
    hi: ReadyHostInfo,
) {
    let epoch = st.restore_epoch.load(Ordering::Acquire);

    // Phase A: 短时持有 storage_operation 完成授权校验、原子抢占 dispatching 与非阻塞发送 WS 帧。
    let prep = {
        let Some(_storage) = backup::storage_operation(st) else {
            return;
        };
        if !conn_and_epoch_valid(st, hi.host_id, hi.conn_id, epoch) {
            return;
        }
        let conn_ok = st.acp_hosts.get(&hi.host_id).is_some_and(|c| {
            c.conn_id == hi.conn_id
                && c.personal_agent_v1
                && c.pa_reconciled
                && (!c.desktop_account_scoped || c.active_account_user_id == Some(owner_id))
        });
        if !conn_ok {
            return;
        }

        let dm_id = match sqlx::query_scalar::<_, Uuid>(
            "SELECT dm_id FROM agent_tasks WHERE id = $1 AND owner_id = $2",
        )
        .bind(task_id)
        .bind(owner_id)
        .fetch_optional(&st.pool)
        .await
        {
            Ok(Some(d)) => d,
            _ => return,
        };

        let Ok(mut tx) = st.pool.begin().await else {
            return;
        };
        // 统一锁序：conversations(dm_id) -> personal_agents(owner_id) -> agent_tasks -> agent_operations
        if sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
            .bind(dm_id)
            .execute(&mut *tx)
            .await
            .is_err()
        {
            return;
        }
        let pa_ok = sqlx::query_scalar::<_, bool>(
            "SELECT (pa.enabled AND ou.disabled_at IS NULL AND au.disabled_at IS NULL)
               FROM personal_agents pa
               JOIN users ou ON ou.id = pa.owner_id
               JOIN users au ON au.id = pa.agent_user_id
              WHERE pa.owner_id = $1
              FOR UPDATE OF pa",
        )
        .bind(owner_id)
        .fetch_optional(&mut *tx)
        .await
        .ok()
        .flatten()
        .unwrap_or(false);
        if !pa_ok {
            return;
        }

        let task_row = sqlx::query_as::<
            _,
            (
                Uuid,
                String,
                String,
                Option<String>,
                Option<String>,
                String,
                Option<String>,
            ),
        >(
            "SELECT host_id, task_kind, executor, project_id, native_project_id,
                    work_dir, native_session_id
               FROM agent_tasks
              WHERE id = $1 AND owner_id = $2
              FOR UPDATE",
        )
        .bind(task_id)
        .bind(owner_id)
        .fetch_optional(&mut *tx)
        .await
        .ok()
        .flatten();
        let Some((
            task_host_id,
            task_kind,
            executor,
            project_id,
            native_project_id,
            work_dir,
            native_session_id,
        )) = task_row
        else {
            return;
        };
        if task_host_id != hi.host_id {
            return;
        }

        let op_sql = format!(
            "SELECT {OP_ROW_COLUMNS}
               FROM agent_operations
              WHERE task_id = $1 AND owner_id = $2
              ORDER BY seq ASC
              FOR UPDATE"
        );
        let Ok(ops) = sqlx::query_as::<_, OpRow>(&op_sql)
            .bind(task_id)
            .bind(owner_id)
            .fetch_all(&mut *tx)
            .await
        else {
            return;
        };

        // 严格按 seq 顺序取队首未终态工作操作；后续 append 绝不越过前序操作并发下发。
        let Some(head) = ops
            .iter()
            .find(|o| is_work_op_kind(&o.kind) && !is_terminal_status(&o.status))
        else {
            return;
        };
        if head.status != "queued"
            || head.dispatch_state != "idle"
            || head.receipt_at.is_some()
            || head.queued_while_offline
        {
            return;
        }
        // 刚创建还没有主会话 ID 的 Harness 任务绝不并发错投 append；
        // 若队首已是 append 且任务仍无 native_session_id，说明前序操作未建立会话，直接收敛失败避免 2s 轮询死循环。
        if task_kind == "harness"
            && head.kind == "append"
            && native_session_id.as_deref().is_none_or(|s| s.trim().is_empty())
        {
            let head_id = head.id;
            let _ = tx.rollback().await;
            return record_server_side_op_failure(
                st,
                hi.host_id,
                task_id,
                head_id,
                "missing_native_session_id",
                "任务缺少原生会话 ID，无法继续追加执行，请新建任务",
            )
            .await;
        }
        // 退避中的操作绝不在退避窗口内重复下发。
        if is_op_backed_off(hi.conn_id, head.id) {
            let _ = tx.rollback().await;
            return;
        }
        // 未经主人明确审批的操作绝不下发。
        if head.approval_required && head.approval_status.as_deref() != Some("approved") {
            return;
        }

        // 逐次校验 owner/operator 授权与最新 grants_version。
        let grants_version = match devices::require_paired_host_operator_in_tx(
            &mut tx, owner_id, hi.host_id,
        )
        .await
        {
            Ok((_role, _name, gv)) => gv,
            Err(err) => {
                let _ = tx.rollback().await;
                let (_status, code, msg) = app_err_parts(&err);
                return record_server_side_op_failure(
                    st,
                    hi.host_id,
                    task_id,
                    head.id,
                    code.unwrap_or("unauthorized_host_role"),
                    msg,
                )
                .await;
            }
        };

        // 逐次校验实时快照中的开关、项目/入口与审批策略。
        let Ok(snapshot) = load_owner_snapshot_in_tx(&mut tx, hi.host_id, owner_id).await else {
            return;
        };
        if task_kind == "local_tool" {
            match validate_local_tool_request(
                &snapshot,
                &executor,
                Some(head.params_json.clone()),
                false,
            ) {
                Err(err) => {
                    let _ = tx.rollback().await;
                    let (_status, code, msg) = app_err_parts(&err);
                    return record_server_side_op_failure(
                        st,
                        hi.host_id,
                        task_id,
                        head.id,
                        code.unwrap_or("local_tools_disabled"),
                        msg,
                    )
                    .await;
                }
                Ok(validated) => {
                    if validated.approval_required
                        && head.approval_status.as_deref() != Some("approved")
                    {
                        let _ = tx.rollback().await;
                        return transition_op_to_pending_approval(
                            st,
                            owner_id,
                            hi.host_id,
                            task_id,
                            head.id,
                            &format!("操作 {executor} 需要主人明确审批确认后方可执行"),
                        )
                        .await;
                    }
                }
            }
        } else if let Err((code, msg)) =
            validate_harness_snapshot_access(&snapshot, &executor, project_id.as_deref(), &work_dir)
        {
            let _ = tx.rollback().await;
            return record_server_side_op_failure(st, hi.host_id, task_id, head.id, code, &msg)
                .await;
        }

        // 原子将操作标记为 dispatching，防止与并发 cancel 或重复扫描竞争。
        let claimed = sqlx::query(
            "UPDATE agent_operations
                SET dispatch_state = 'dispatching',
                    dispatch_conn_id = $2,
                    dispatch_instance_id = $3,
                    dispatch_restore_epoch = $4,
                    dispatch_started_at = now(),
                    updated_at = now()
              WHERE id = $1
                AND status = 'queued'
                AND dispatch_state = 'idle'
                AND receipt_at IS NULL
                AND queued_while_offline = false",
        )
        .bind(head.id)
        .bind(hi.conn_id)
        .bind(st.instance_id)
        .bind(epoch as i64)
        .execute(&mut *tx)
        .await;
        if !matches!(claimed, Ok(r) if r.rows_affected() == 1) {
            return;
        }

        // 组装服务端权威注入的 pa_op_submit 参数（身份与审批凭据均仅来自服务端数据库）。
        let mut rpc_params = Map::new();
        rpc_params.insert("protocol".into(), json!(PERSONAL_AGENT_PROTOCOL));
        rpc_params.insert("host_id".into(), json!(hi.host_id));
        rpc_params.insert("requester_user_id".into(), json!(owner_id));
        rpc_params.insert("grants_version".into(), json!(grants_version));
        rpc_params.insert("task_id".into(), json!(task_id));
        rpc_params.insert("operation_id".into(), json!(head.id));
        rpc_params.insert("kind".into(), json!(head.kind));
        rpc_params.insert("task_kind".into(), json!(task_kind));
        rpc_params.insert("executor".into(), json!(executor));
        if let Some(ref pid) = project_id {
            rpc_params.insert("project_id".into(), json!(pid));
        }
        if let Some(ref npid) = native_project_id {
            rpc_params.insert("native_project_id".into(), json!(npid));
        }
        if !work_dir.trim().is_empty() {
            rpc_params.insert("work_dir".into(), json!(work_dir));
        }
        if let Some(ref nsid) = native_session_id {
            rpc_params.insert("native_session_id".into(), json!(nsid));
        }
        rpc_params.insert("instruction".into(), json!(head.instruction));
        rpc_params.insert("params".into(), head.params_json.clone());
        rpc_params.insert("attachment_ids".into(), json!(head.attachment_ids));
        if executor == "write_file" && head.reconcile_status.as_deref() == Some("continued") {
            rpc_params.insert("skip_if_unchanged".into(), json!(true));
        }
        if let Some(appr) = build_owner_approval_json(head, owner_id, task_id, &executor) {
            rpc_params.insert("owner_approval".into(), appr);
        }

        let op_id = head.id;
        if tx.commit().await.is_err() {
            return;
        }

        // 在同一短时 storage_operation 栅栏内发出帧（非阻塞入队），失败则立即回滚为 idle。
        match crate::acp::start_personal_agent_host_rpc_on_conn(
            st,
            hi.host_id,
            hi.conn_id,
            "pa_op_submit",
            Value::Object(rpc_params),
        ) {
            Ok(inflight) => DispatchPrep::InFlight { op_id, inflight },
            Err(_) => {
                let _ = sqlx::query(
                    "UPDATE agent_operations
                        SET dispatch_state = 'idle',
                            dispatch_conn_id = NULL,
                            queued_while_offline = true,
                            updated_at = now()
                      WHERE id = $1 AND dispatch_state = 'dispatching' AND dispatch_conn_id = $2",
                )
                .bind(op_id)
                .bind(hi.conn_id)
                .execute(&st.pool)
                .await;
                DispatchPrep::Nothing
            }
        }
    };

    let (op_id, inflight) = match prep {
        DispatchPrep::InFlight { op_id, inflight } => (op_id, inflight),
        DispatchPrep::Nothing => return,
    };

    // Phase B: 在存储锁之外等待 15 秒持久接单回执。
    let rpc_outcome = inflight.wait(ACCEPT_RPC_TIMEOUT).await;

    // Phase C: 重新获取 storage_operation，严格核对 restore_epoch 与 conn_id，拒收旧连接/跨恢复回复。
    let Some(_storage) = backup::storage_operation(st) else {
        return;
    };
    if st.restore_epoch.load(Ordering::Acquire) != epoch {
        return;
    }

    match rpc_outcome {
        Ok(Ok(data)) => {
            if !conn_and_epoch_valid(st, hi.host_id, hi.conn_id, epoch) {
                // 旧连接滞后回复拒收：新连接重连核对会以 pa_op_status 为准。
                return;
            }
            clear_auth_retry_backoff(hi.conn_id, op_id);
            let receipt_id = data
                .get("receipt_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let receipt_status = data
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("accepted")
                .to_string();
            let native_session_id = data
                .get("native_session_id")
                .and_then(Value::as_str)
                .map(str::to_string);

            let _ = record_host_operation_receipt(
                st,
                hi.host_id,
                HostOperationReceiptIn {
                    task_id,
                    operation_id: op_id,
                    receipt_id,
                    status: receipt_status.clone(),
                    native_session_id,
                    payload: extract_compact_receipt_payload(&data),
                    received_at: Some(Utc::now()),
                },
            )
            .await;

            match receipt_status.as_str() {
                "completed" | "failed" | "canceled" | "uncertain" => {
                    if let Some(ev) = build_event_from_host_status(task_id, op_id, &data) {
                        let ext_id = ev.external_event_id.clone();
                        let ev_kind = ev.kind.clone();
                        if let Err(err) = ingest_host_task_event(st, hi.host_id, ev).await {
                            let _ = fallback_on_rejected_event(
                                st,
                                hi.host_id,
                                task_id,
                                Some(op_id),
                                &ext_id,
                                &ev_kind,
                                &err,
                            )
                            .await;
                        }
                    }
                }
                "accepted" | "running" => {
                    mark_op_running_accepted_tx(st, owner_id, task_id, op_id).await;
                }
                _ => {}
            }

            // 若在 dispatching 期间收到了取消请求，立即唤醒派发器下发 pa_op_cancel。
            let cancel_pending = sqlx::query_scalar::<_, bool>(
                "SELECT cancel_requested FROM agent_tasks WHERE id = $1",
            )
            .bind(task_id)
            .fetch_optional(&st.pool)
            .await
            .ok()
            .flatten()
            .unwrap_or(false);
            if cancel_pending {
                st.pa_dispatch_wake.notify_one();
            }
        }
        Ok(Err(host_err)) => {
            if !conn_and_epoch_valid(st, hi.host_id, hi.conn_id, epoch) {
                return;
            }
            let (code, msg) = parse_host_rpc_error_code(&host_err);
            match code {
                "stale_grants_cache" | "stale_request_grants_version" => {
                    let _ = sqlx::query(
                        "UPDATE agent_operations
                            SET dispatch_state = 'idle',
                                dispatch_conn_id = NULL,
                                updated_at = now()
                          WHERE id = $1 AND dispatch_state = 'dispatching' AND dispatch_conn_id = $2",
                    )
                    .bind(op_id)
                    .bind(hi.conn_id)
                    .execute(&st.pool)
                    .await;
                    crate::supervisor::relay::push_host_grants_sync(st, hi.host_id, false).await;
                    let delay = record_auth_retry_backoff(hi.conn_id, op_id);
                    tracing::debug!(
                        host_id = %hi.host_id,
                        conn_id = %hi.conn_id,
                        %op_id,
                        backoff_secs = delay.as_secs(),
                        "deferred pa_op_submit after stale grants error"
                    );
                }
                "approval_required" => {
                    clear_auth_retry_backoff(hi.conn_id, op_id);
                    transition_op_to_pending_approval(
                        st, owner_id, hi.host_id, task_id, op_id, msg,
                    )
                    .await;
                }
                "host_id_mismatch" => {
                    clear_auth_retry_backoff(hi.conn_id, op_id);
                    let _ = sqlx::query(
                        "UPDATE agent_operations
                            SET dispatch_state = 'idle',
                                dispatch_conn_id = NULL,
                                queued_while_offline = true,
                                updated_at = now()
                          WHERE id = $1 AND dispatch_state = 'dispatching' AND dispatch_conn_id = $2",
                    )
                    .bind(op_id)
                    .bind(hi.conn_id)
                    .execute(&st.pool)
                    .await;
                }
                _ => {
                    clear_auth_retry_backoff(hi.conn_id, op_id);
                    record_server_side_op_failure(st, hi.host_id, task_id, op_id, code, msg).await;
                }
            }
        }
        Err(_) => {
            clear_auth_retry_backoff(hi.conn_id, op_id);
            // 帧已入队但等待接单回执超时或连接断开：标记 uncertain，绝不盲目重发，等 pa_op_status 核对。
            let _ = sqlx::query(
                "UPDATE agent_operations
                    SET dispatch_state = 'uncertain', updated_at = now()
                  WHERE id = $1
                    AND dispatch_state = 'dispatching'
                    AND dispatch_conn_id = $2
                    AND receipt_at IS NULL",
            )
            .bind(op_id)
            .bind(hi.conn_id)
            .execute(&st.pool)
            .await;
        }
    }
}
