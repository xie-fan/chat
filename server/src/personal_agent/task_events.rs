//! 个人 Agent 宿主回执与任务事件入库核心（仅供已由宿主 WS 连接鉴权的 Rust 侧写入）：
//! 事务内按 `(host_id, external_event_id)` 去重、防串操作、终态不回退、
//! 绑定不可重指向的原生主会话 ID，并在需要主动汇报时同事务登记 `device_event` 待处理输入。

use super::artifacts;
use super::detail;
use super::input;
use super::notifications;
use super::tasks::{
    event_row_to_view, is_terminal_status, is_work_op_kind, load_task_view_in_tx,
    load_visible_attachments_map, sha256_hex_json, EventRow, OpRow, TaskEventView, TaskView,
    OP_ROW_COLUMNS,
};
use super::visibility;
use crate::api;
use crate::error::{AppError, AppResult};
use crate::state::SharedState;
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

const ALLOWED_EVENT_KINDS: &[&str] = &[
    "queued",
    "running",
    "waiting",
    "progress",
    "completed",
    "failed",
    "canceled",
];
const MAX_EXTERNAL_EVENT_ID_CHARS: usize = 128;
const MAX_NATIVE_SESSION_ID_CHARS: usize = 256;
const MAX_NATIVE_TURN_ID_CHARS: usize = 128;
const MAX_SUMMARY_CHARS: usize = 8000;
const MAX_CONTENT_CHARS: usize = 200_000;
const MAX_EVENT_JSON_BYTES: usize = 64 * 1024;
const MAX_RECEIPT_ID_CHARS: usize = 128;
const MAX_RECEIPT_STATUS_CHARS: usize = 64;

#[derive(Debug, Clone)]
pub struct HostOperationReceiptIn {
    pub task_id: Uuid,
    pub operation_id: Uuid,
    pub receipt_id: Option<String>,
    pub status: String,
    pub native_session_id: Option<String>,
    pub payload: Value,
    pub received_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostOperationReceiptResult {
    pub task: TaskView,
    pub replayed: bool,
}

#[derive(Debug, Clone)]
pub struct HostTaskEventIn {
    pub task_id: Uuid,
    pub operation_id: Option<Uuid>,
    pub external_event_id: String,
    pub kind: String,
    pub native_session_id: Option<String>,
    pub native_turn_id: Option<String>,
    pub summary: String,
    pub content: String,
    pub artifacts: Value,
    pub payload: Value,
    pub occurred_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct IngestTaskEventResult {
    pub task: TaskView,
    pub event: TaskEventView,
    pub duplicate: bool,
    pub enqueued_input_id: Option<Uuid>,
}

/// 当 `device_event` 指向需要核对的一条原始操作时，随 `/claim` 返回的最小受限核对上下文。
#[derive(Debug, Clone, Serialize)]
pub struct ClaimReconcileView {
    pub task_id: Uuid,
    pub operation_id: Uuid,
    pub reason: String, // offline_reconnect | host_restarted_uncertain
    pub status: String, // pending | continued | adjusted | completed
    pub allowed_decisions: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub verbatim: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_newer_owner_messages: bool,
}

/// 随 `/internal/agent/claim` 返回给 Go runner 的 `device_event` 载荷视图。
#[derive(Debug, Clone, Serialize)]
pub struct ClaimDeviceEventView {
    pub event_id: Uuid,
    pub external_event_id: String,
    pub task_id: Uuid,
    pub operation_id: Option<Uuid>,
    pub host_id: Uuid,
    pub host_name: String,
    pub task_kind: String,
    pub executor: String,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_project_id: Option<String>,
    pub work_dir: String,
    pub native_session_id: Option<String>,
    pub native_turn_id: Option<String>,
    pub title: String,
    pub task_status: String,
    pub event_kind: String,
    pub summary: String,
    pub content: String,
    pub artifacts: Value,
    pub payload: Value,
    pub operation_instruction: Option<String>,
    pub source_message_id: Option<Uuid>,
    pub occurred_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconcile: Option<ClaimReconcileView>,
}

struct MutatedOp {
    id: Uuid,
    status: String,
    result_summary: Option<String>,
    result_json: Option<Value>,
    dispatch_state: Option<&'static str>,
    reconcile_status: Option<&'static str>,
    reconcile_reason: Option<&'static str>,
    reconcile_event_id: Option<Uuid>,
}

fn validate_optional_str(
    raw: Option<&str>,
    max_chars: usize,
    field: &str,
) -> AppResult<Option<String>> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) if s.chars().count() > max_chars => Err(AppError::bad_request(format!(
            "{field} exceeds {max_chars} chars"
        ))),
        Some(s) => Ok(Some(s.to_string())),
        None => Ok(None),
    }
}

fn sanitize_delivered_attachments(val: Option<&Value>) -> Value {
    let Some(arr) = val.and_then(Value::as_array) else {
        return json!([]);
    };
    let mut out = Vec::new();
    for item in arr.iter().take(20) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let mut clean = serde_json::Map::new();
        for (key, max_chars) in [
            ("attachment_id", 64usize),
            ("file_name", 256),
            ("mime", 128),
            ("delivery", 64),
            ("local_path", 1024),
        ] {
            if let Some(s) = obj.get(key).and_then(Value::as_str).map(str::trim) {
                if !s.is_empty() && !s.contains('\0') {
                    clean.insert(
                        key.into(),
                        json!(s.chars().take(max_chars).collect::<String>()),
                    );
                }
            }
        }
        if !clean.is_empty() {
            out.push(Value::Object(clean));
        }
    }
    Value::Array(out)
}

/// 按原生回合/审批/子会话阶段计算稳定去重键：
/// - 同一审批请求 (`kind=waiting` + `approval_id`) 无论跨通道重生多少次 `event_id`，归并到同一条事件；
/// - 同一原生回合 (`native_turn_id` + 可选 `child_conversation_id`) 的终态/等待阶段各自归并；
/// - `"progress"` 不参与 `native_dedup_key` 归并，保留同回合内多条独立进展事件（仍受 `(host_id, external_event_id)` 精确重试去重）；
/// - 无 `turn_id` 且无 `approval_id` 时返回 `None`，绝不按目录/正文/最近一条误吞不同回合。
pub(crate) fn compute_native_dedup_key(
    kind: &str,
    native_turn_id: Option<&str>,
    child_conversation_id: Option<&str>,
    approval_id: Option<&str>,
) -> Option<String> {
    let child = child_conversation_id
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if kind == "waiting" {
        if let Some(aid) = approval_id.map(str::trim).filter(|s| !s.is_empty()) {
            let digest = sha256_hex_json(&json!({ "aid": aid, "child": child }));
            return Some(format!("apr:{}", &digest[..32]));
        }
    }
    let tid = native_turn_id.map(str::trim).filter(|s| !s.is_empty())?;
    let phase = match kind {
        "completed" | "failed" | "canceled" => "terminal",
        "waiting" => "waiting",
        _ => return None,
    };
    let digest = sha256_hex_json(&json!({ "turn": tid, "child": child }));
    Some(format!("turn:{phase}:{}", &digest[..32]))
}

async fn event_summary_already_settled_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    existing: &EventRow,
) -> AppResult<bool> {
    if existing.reply_message_id.is_some() {
        return Ok(true);
    }
    let Some(iid) = existing.input_id else {
        return Ok(true);
    };
    let status = sqlx::query_scalar::<_, String>("SELECT status FROM agent_inputs WHERE id = $1")
        .bind(iid)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(!matches!(status.as_deref(), Some("pending" | "claimed")))
}

async fn resolve_artifact_reply_target_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    existing: &EventRow,
) -> AppResult<Option<Uuid>> {
    if let Some(rm) = existing.reply_message_id {
        return Ok(Some(rm));
    }
    if let Some(oid) = existing.operation_id {
        if let Some(rm) = sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT reply_message_id FROM agent_operations WHERE id = $1 AND owner_id = $2",
        )
        .bind(oid)
        .bind(owner_id)
        .fetch_optional(&mut **tx)
        .await?
        .flatten()
        {
            return Ok(Some(rm));
        }
    }
    let task_rm = sqlx::query_scalar::<_, Option<Uuid>>(
        "SELECT reply_message_id FROM agent_tasks WHERE id = $1 AND owner_id = $2",
    )
    .bind(existing.task_id)
    .bind(owner_id)
    .fetch_optional(&mut **tx)
    .await?
    .flatten();
    Ok(task_rm)
}

pub(crate) fn merge_artifact_arrays(existing: &Value, incoming: &Value) -> (Value, bool) {
    let mut base = existing.as_array().cloned().unwrap_or_default();
    let Some(inc) = incoming.as_array() else {
        return (Value::Array(base), false);
    };
    let mut changed = false;
    for item in inc {
        let item_att_id = item.get("attachment_id").and_then(Value::as_str);
        let already = base.iter().any(|b| {
            if let Some(aid) = item_att_id {
                b.get("attachment_id").and_then(Value::as_str) == Some(aid)
            } else {
                b == item
            }
        });
        if !already {
            base.push(item.clone());
            changed = true;
        }
    }
    (Value::Array(base), changed)
}

/// 当新通道/同轮补充回报命中已有事件（同 `native_dedup_key` 或已终态受控 op）时，
/// 仅合并新增附件产物与同类型更完整原文，绝不改动其他操作或重复登记 `agent_inputs`。
pub(crate) async fn merge_duplicate_event_enrichment_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    mut existing: EventRow,
    incoming_kind: &str,
    incoming_content: &str,
    incoming_artifacts: &Value,
    incoming_payload: &Value,
) -> AppResult<EventRow> {
    let (merged_artifacts, artifacts_changed) =
        merge_artifact_arrays(&existing.artifacts_json, incoming_artifacts);

    let same_kind = existing.kind == incoming_kind;
    let existing_summary_only = existing
        .payload_json
        .get("text_status")
        .and_then(Value::as_str)
        == Some("summary_only");
    let incoming_summary_only =
        incoming_payload.get("text_status").and_then(Value::as_str) == Some("summary_only");
    let should_upgrade_content = same_kind
        && !incoming_content.trim().is_empty()
        && ((existing_summary_only && !incoming_summary_only)
            || incoming_content.chars().count() > existing.content.chars().count());

    if !artifacts_changed && !should_upgrade_content {
        return Ok(existing);
    }

    if artifacts_changed {
        existing.artifacts_json = merged_artifacts;
    }
    if should_upgrade_content {
        existing.content = incoming_content.to_string();
        if let Some(obj) = existing.payload_json.as_object_mut() {
            match incoming_payload.get("text_status") {
                Some(ts) => {
                    obj.insert("text_status".into(), ts.clone());
                }
                None if existing_summary_only => {
                    obj.remove("text_status");
                }
                None => {}
            }
        }
    }

    sqlx::query(
        "UPDATE agent_events
            SET content = $2,
                artifacts_json = $3,
                payload_json = $4
          WHERE id = $1",
    )
    .bind(existing.id)
    .bind(&existing.content)
    .bind(&existing.artifacts_json)
    .bind(&existing.payload_json)
    .execute(&mut **tx)
    .await?;

    Ok(existing)
}

/// 由已鉴权的宿主 WS 连接写入操作回执（绝不暴露给 Go 内部工作接口或用户接口）：
/// 校验宿主归属、操作归属，锁定首份 `native_session_id` 防止被重指向其他原生会话。
pub async fn record_host_operation_receipt(
    st: &SharedState,
    authenticated_host_id: Uuid,
    req: HostOperationReceiptIn,
) -> AppResult<HostOperationReceiptResult> {
    let receipt_status = req.status.trim();
    if receipt_status.is_empty() || receipt_status.chars().count() > MAX_RECEIPT_STATUS_CHARS {
        return Err(AppError::bad_request("receipt status must be 1-64 chars"));
    }
    let receipt_id = validate_optional_str(
        req.receipt_id.as_deref(),
        MAX_RECEIPT_ID_CHARS,
        "receipt_id",
    )?;
    let native_session_id = validate_optional_str(
        req.native_session_id.as_deref(),
        MAX_NATIVE_SESSION_ID_CHARS,
        "native_session_id",
    )?;
    let payload = if req.payload.is_null() {
        json!({})
    } else if req.payload.is_object() {
        req.payload
    } else {
        return Err(AppError::bad_request(
            "receipt payload must be a JSON object",
        ));
    };
    if serde_json::to_vec(&payload)
        .map(|v| v.len())
        .unwrap_or(usize::MAX)
        > MAX_EVENT_JSON_BYTES
    {
        return Err(AppError::bad_request("receipt payload too large"));
    }

    let (owner_id, dm_id, task_host_id) = sqlx::query_as::<_, (Uuid, Uuid, Uuid)>(
        "SELECT owner_id, dm_id, host_id FROM agent_tasks WHERE id = $1",
    )
    .bind(req.task_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("task not found"))?;

    if task_host_id != authenticated_host_id {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "host_mismatch",
            "操作回执宿主与任务绑定宿主不一致",
        ));
    }

    let mut tx = st.pool.begin().await?;
    sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT 1 FROM personal_agents WHERE owner_id = $1 FOR UPDATE")
        .bind(owner_id)
        .execute(&mut *tx)
        .await?;

    let (task_kind, existing_native_session) = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT task_kind, native_session_id
           FROM agent_tasks
          WHERE id = $1 AND owner_id = $2
          FOR UPDATE",
    )
    .bind(req.task_id)
    .bind(owner_id)
    .fetch_one(&mut *tx)
    .await?;

    let op = sqlx::query_as::<
        _,
        (
            Uuid,
            Uuid,
            String,
            Option<String>,
            Option<String>,
            Option<Value>,
        ),
    >(
        "SELECT task_id, owner_id, status, receipt_id, receipt_status, receipt_json
           FROM agent_operations
          WHERE id = $1
          FOR UPDATE",
    )
    .bind(req.operation_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("operation not found"))?;

    if op.0 != req.task_id || op.1 != owner_id {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "operation_task_mismatch",
            "operation_id 不属于目标任务",
        ));
    }

    if let (Some(existing_sid), Some(incoming_sid)) = (
        existing_native_session.as_deref(),
        native_session_id.as_deref(),
    ) {
        if existing_sid != incoming_sid {
            return Err(AppError::coded(
                StatusCode::CONFLICT,
                "native_session_conflict",
                "任务已绑定原生会话，拒绝重指向其他会话",
            ));
        }
    }

    if let Some(ref incoming_rid) = receipt_id {
        if op.3.as_deref() == Some(incoming_rid.as_str()) {
            let same = op.4.as_deref() == Some(receipt_status)
                && op.5.as_ref().is_some_and(|v| v == &payload);
            if same {
                let task = load_task_view_in_tx(st, &mut tx, owner_id, req.task_id).await?;
                tx.rollback().await?;
                return Ok(HostOperationReceiptResult {
                    task,
                    replayed: true,
                });
            }
            return Err(AppError::coded(
                StatusCode::CONFLICT,
                "receipt_conflict",
                "receipt_id 已存在但内容不一致",
            ));
        }
    }

    // 若操作已进入终态（canceled / completed / failed），不允许滞后回执改写 dispatch_state 或状态。
    if is_terminal_status(&op.2) {
        if op.2 == "canceled" {
            return Err(AppError::coded(
                StatusCode::CONFLICT,
                "operation_already_canceled",
                "操作已在下发前被主人取消",
            ));
        }
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "operation_already_terminal",
            "操作已进入终态，拒绝写入滞后接单回执",
        ));
    }

    let received_at = req.received_at.unwrap_or_else(Utc::now);
    sqlx::query(
        "UPDATE agent_operations
            SET receipt_id = COALESCE($2, receipt_id),
                receipt_status = CASE
                    WHEN receipt_status = 'dispatched' AND $3 = 'accepted' THEN receipt_status
                    ELSE $3
                END,
                receipt_json = CASE
                    WHEN receipt_status = 'dispatched' AND $3 = 'accepted'
                        THEN $4 || COALESCE(receipt_json, '{}'::jsonb)
                    ELSE $4
                END,
                receipt_at = COALESCE(receipt_at, $5),
                dispatch_state = 'accepted',
                queued_while_offline = false,
                updated_at = now()
          WHERE id = $1",
    )
    .bind(req.operation_id)
    .bind(&receipt_id)
    .bind(receipt_status)
    .bind(&payload)
    .bind(received_at)
    .execute(&mut *tx)
    .await?;

    if task_kind == "harness" && existing_native_session.is_none() && native_session_id.is_some() {
        let updated = sqlx::query(
            "UPDATE agent_tasks
                SET native_session_id = $2, updated_at = now()
              WHERE id = $1",
        )
        .bind(req.task_id)
        .bind(&native_session_id)
        .execute(&mut *tx)
        .await;
        if let Err(err) = updated {
            if is_unique_violation(&err) {
                return Err(AppError::coded(
                    StatusCode::CONFLICT,
                    "native_session_conflict",
                    "该原生主会话已绑定到其他任务",
                ));
            }
            return Err(err.into());
        }
    }

    let task = load_task_view_in_tx(st, &mut tx, owner_id, req.task_id).await?;
    tx.commit().await?;
    api::notify(st, &[owner_id], "personal_agent");
    Ok(HostOperationReceiptResult {
        task,
        replayed: false,
    })
}

/// 在单事务内接收已由连接鉴权的宿主任务事件：
/// - 校验 `authenticated_host_id == task.host_id`（杜绝跨宿主/跨用户事件注入）
/// - 按 `(host_id, external_event_id)` 去重（同参幂等返回 `duplicate=true`，异参 409）
/// - 校验 `operation_id` 归属当前任务与主人（不串操作）
/// - 遵循与 SDK `task/` 一致的终态不回退与多操作顺序推进状态机
/// - 对产生有效状态跃迁的可汇报事件（`completed`/`failed`/`canceled`/`waiting`）在同事务登记一条
///   `source_kind='device_event'` 的 `agent_inputs`，每个完成事件只汇报一次。
pub async fn ingest_host_task_event(
    st: &SharedState,
    authenticated_host_id: Uuid,
    req: HostTaskEventIn,
) -> AppResult<IngestTaskEventResult> {
    let (owner_id, dm_id, task_host_id) = sqlx::query_as::<_, (Uuid, Uuid, Uuid)>(
        "SELECT owner_id, dm_id, host_id FROM agent_tasks WHERE id = $1",
    )
    .bind(req.task_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("task not found"))?;

    if task_host_id != authenticated_host_id {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "host_mismatch",
            "事件来源宿主与任务绑定宿主不一致",
        ));
    }

    let mut tx = st.pool.begin().await?;
    // 统一锁序：conversations(dm_id) -> personal_agents(owner_id) -> agent_tasks -> agent_operations / agent_events
    sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await?;

    let (agent_user_id, pa_enabled, owner_disabled, agent_disabled) =
        sqlx::query_as::<_, (Uuid, bool, bool, bool)>(
            "SELECT pa.agent_user_id, pa.enabled, (ou.disabled_at IS NOT NULL), (au.disabled_at IS NOT NULL)
               FROM personal_agents pa
               JOIN users ou ON ou.id = pa.owner_id
               JOIN users au ON au.id = pa.agent_user_id
              WHERE pa.owner_id = $1
              FOR UPDATE OF pa",
        )
        .bind(owner_id)
        .fetch_one(&mut *tx)
        .await?;

    let (result, should_wake, late_posteds, artifacts_merged) =
        ingest_host_task_event_with_late_in_tx(
            st,
            &mut tx,
            owner_id,
            dm_id,
            Some(agent_user_id),
            authenticated_host_id,
            pa_enabled,
            owner_disabled,
            agent_disabled,
            req,
            true,
        )
        .await?;

    tx.commit().await?;
    for p in &late_posteds {
        crate::ws::broadcast_posted(st, dm_id, p).await;
    }
    if !result.duplicate || !late_posteds.is_empty() || artifacts_merged {
        let emitted = if !late_posteds.is_empty()
            || artifacts_merged
            || matches!(
                result.event.kind.as_str(),
                "completed" | "failed" | "canceled" | "waiting"
            ) {
            detail::emit_task_updated(
                st,
                owner_id,
                dm_id,
                result.task.id,
                result.event.operation_id,
            )
            .await
        } else {
            false
        };
        if !emitted {
            api::notify(st, &[owner_id], "personal_agent");
        }
    }
    if should_wake {
        st.pa_dispatch_wake.notify_one();
    }

    Ok(result)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn ingest_host_task_event_in_tx(
    st: &SharedState,
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    dm_id: Uuid,
    authenticated_host_id: Uuid,
    pa_enabled: bool,
    owner_disabled: bool,
    agent_disabled: bool,
    req: HostTaskEventIn,
    allow_enqueue: bool,
) -> AppResult<(IngestTaskEventResult, bool)> {
    let (result, should_wake, _, _) = ingest_host_task_event_with_late_in_tx(
        st,
        tx,
        owner_id,
        dm_id,
        None,
        authenticated_host_id,
        pa_enabled,
        owner_disabled,
        agent_disabled,
        req,
        allow_enqueue,
    )
    .await?;
    Ok((result, should_wake))
}

#[allow(clippy::too_many_arguments)]
async fn ingest_host_task_event_with_late_in_tx(
    st: &SharedState,
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    dm_id: Uuid,
    agent_user_id: Option<Uuid>,
    authenticated_host_id: Uuid,
    pa_enabled: bool,
    owner_disabled: bool,
    agent_disabled: bool,
    req: HostTaskEventIn,
    allow_enqueue: bool,
) -> AppResult<(IngestTaskEventResult, bool, Vec<crate::domain::Posted>, bool)> {
    let external_event_id = req.external_event_id.trim();
    if external_event_id.is_empty()
        || external_event_id.chars().count() > MAX_EXTERNAL_EVENT_ID_CHARS
    {
        return Err(AppError::bad_request(
            "external_event_id must be 1-128 chars",
        ));
    }
    let kind = req.kind.trim();
    if !ALLOWED_EVENT_KINDS.contains(&kind) {
        return Err(AppError::bad_request(format!(
            "unsupported event kind: {kind}"
        )));
    }
    let native_session_id = validate_optional_str(
        req.native_session_id.as_deref(),
        MAX_NATIVE_SESSION_ID_CHARS,
        "native_session_id",
    )?;
    let native_turn_id = validate_optional_str(
        req.native_turn_id.as_deref(),
        MAX_NATIVE_TURN_ID_CHARS,
        "native_turn_id",
    )?;
    let summary = req.summary.trim();
    if summary.chars().count() > MAX_SUMMARY_CHARS {
        return Err(AppError::bad_request("event summary exceeds 8000 chars"));
    }
    if req.content.chars().count() > MAX_CONTENT_CHARS {
        return Err(AppError::bad_request("event content exceeds 200000 chars"));
    }
    let raw_artifacts = if req.artifacts.is_null() {
        json!([])
    } else if req.artifacts.is_array() {
        req.artifacts
    } else {
        return Err(AppError::bad_request(
            "event artifacts must be a JSON array",
        ));
    };
    let mut payload = if req.payload.is_null() {
        json!({})
    } else if req.payload.is_object() {
        req.payload
    } else {
        return Err(AppError::bad_request("event payload must be a JSON object"));
    };
    if let Some(obj) = payload.as_object_mut() {
        if obj.get("advice").is_some_and(|v| !v.is_null()) {
            obj.insert("advice_source".into(), json!("host"));
        } else {
            obj.remove("advice_source");
        }
    }
    if serde_json::to_vec(&raw_artifacts)
        .map(|v| v.len())
        .unwrap_or(usize::MAX)
        > MAX_EVENT_JSON_BYTES
        || serde_json::to_vec(&payload)
            .map(|v| v.len())
            .unwrap_or(usize::MAX)
            > MAX_EVENT_JSON_BYTES
    {
        return Err(AppError::bad_request("event JSON payload too large"));
    }

    let native_dedup_key = compute_native_dedup_key(
        kind,
        native_turn_id.as_deref(),
        payload.get("child_conversation_id").and_then(Value::as_str),
        payload.get("approval_id").and_then(Value::as_str),
    );
    let native_presented = payload
        .get("presented_on_native")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| payload.get("source").and_then(Value::as_str) == Some("hook"));

    let (task_kind, mut task_status, mut cancel_requested, existing_native_session) =
        sqlx::query_as::<_, (String, String, bool, Option<String>)>(
            "SELECT task_kind, status, cancel_requested, native_session_id
               FROM agent_tasks
              WHERE id = $1 AND owner_id = $2
              FOR UPDATE",
        )
        .bind(req.task_id)
        .bind(owner_id)
        .fetch_one(&mut **tx)
        .await?;

    // 先锁定既有重复/同回合事件（如存在），以便严格核验预上传产物的事件/操作绑定归属并保留合法重放幂等。
    let existing_by_ext = sqlx::query_as::<_, EventRow>(
        "SELECT id, owner_id, task_id, operation_id, host_id, external_event_id,
                kind, native_session_id, native_turn_id, summary, content,
                artifacts_json, payload_json, content_hash, input_id,
                reply_message_id, occurred_at, created_at
           FROM agent_events
          WHERE host_id = $1 AND external_event_id = $2
          FOR UPDATE",
    )
    .bind(authenticated_host_id)
    .bind(external_event_id)
    .fetch_optional(&mut **tx)
    .await?;

    let existing_by_dedup = if existing_by_ext.is_none() {
        if let Some(ref dkey) = native_dedup_key {
            sqlx::query_as::<_, EventRow>(
                "SELECT id, owner_id, task_id, operation_id, host_id, external_event_id,
                        kind, native_session_id, native_turn_id, summary, content,
                        artifacts_json, payload_json, content_hash, input_id,
                        reply_message_id, occurred_at, created_at
                   FROM agent_events
                  WHERE task_id = $1 AND native_dedup_key = $2
                  FOR UPDATE",
            )
            .bind(req.task_id)
            .bind(dkey)
            .fetch_optional(&mut **tx)
            .await?
        } else {
            None
        }
    } else {
        None
    };

    let matched_existing = existing_by_ext.as_ref().or(existing_by_dedup.as_ref());
    let matched_existing_event_id = matched_existing.map(|e| e.id);
    let expected_artifact_op_id = req
        .operation_id
        .or_else(|| matched_existing.and_then(|e| e.operation_id));

    // 严格校验宿主 WS 事件中声明的 attachment_id：仅放行当前 (owner_id, task_id) 在 agent_artifacts
    // 真实存在、未撤回且归属兼容（未绑定到其他事件/其他操作）的受控产物，任何冒用/跨轮声明一律剔除。
    let (artifacts, verified_artifact_ids, stripped_unverified_artifacts) =
        artifacts::sanitize_and_link_host_event_artifacts_in_tx(
            tx,
            owner_id,
            req.task_id,
            expected_artifact_op_id,
            matched_existing_event_id,
            &raw_artifacts,
        )
        .await?;
    if stripped_unverified_artifacts {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("unverified_artifacts_stripped".into(), json!(true));
        }
    }

    let content_hash = sha256_hex_json(&json!({
        "task_id": req.task_id,
        "operation_id": req.operation_id,
        "kind": kind,
        "native_session_id": native_session_id,
        "native_turn_id": native_turn_id,
        "summary": summary,
        "content": req.content,
        "artifacts": artifacts,
        "payload": payload,
    }));

    // 1. 按 (host_id, external_event_id) 原子去重。
    if let Some(existing) = existing_by_ext {
        if existing.owner_id == owner_id
            && existing.task_id == req.task_id
            && existing.operation_id == req.operation_id
            && existing.kind == kind
            && existing.content_hash == content_hash
        {
            let enqueued = existing.input_id;
            let existing_id = existing.id;
            let task_view = load_task_view_in_tx(st, tx, owner_id, req.task_id).await?;
            let event_view = task_view
                .events
                .iter()
                .find(|e| e.id == existing_id)
                .cloned()
                .unwrap_or_else(|| event_row_to_view(existing));
            return Ok((
                IngestTaskEventResult {
                    task: task_view,
                    event: event_view,
                    duplicate: true,
                    enqueued_input_id: enqueued,
                },
                false,
                Vec::new(),
                false,
            ));
        }
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "event_id_conflict",
            "该宿主事件标识已存在但任务/操作或内容不一致",
        ));
    }

    // 1b. 按 (task_id, native_dedup_key) 做原生回合/审批阶段幂等：
    //     跨通道重生的 event_id 或迟到的旧轮回执合并到既有事件，绝不误关下一轮或重复汇报。
    if let Some(existing) = existing_by_dedup {
        let newly_added_artifacts = !verified_artifact_ids.is_empty();
        let merged = merge_duplicate_event_enrichment_in_tx(
            tx,
            existing,
            kind,
            &req.content,
            &artifacts,
            &payload,
        )
        .await?;
        artifacts::link_verified_artifacts_to_event_in_tx(
            tx,
            owner_id,
            req.task_id,
            merged.id,
            merged.operation_id,
            &verified_artifact_ids,
        )
        .await?;
        let mut late_posteds = Vec::new();
        if newly_added_artifacts {
            if let Some(au_id) =
                agent_user_id.filter(|_| pa_enabled && !owner_disabled && !agent_disabled)
            {
                if event_summary_already_settled_in_tx(tx, &merged).await? {
                    let reply_to =
                        resolve_artifact_reply_target_in_tx(tx, owner_id, &merged).await?;
                    late_posteds = artifacts::deliver_pending_event_artifacts_in_tx(
                        tx,
                        owner_id,
                        dm_id,
                        au_id,
                        merged.id,
                        reply_to,
                    )
                    .await?;
                    if late_posteds.is_empty() {
                        artifacts::sync_event_artifacts_json_in_tx(tx, owner_id, merged.id).await?;
                    }
                } else {
                    artifacts::sync_event_artifacts_json_in_tx(tx, owner_id, merged.id).await?;
                }
            } else {
                artifacts::sync_event_artifacts_json_in_tx(tx, owner_id, merged.id).await?;
            }
        }
        let merged_id = merged.id;
        let task_view = load_task_view_in_tx(st, tx, owner_id, req.task_id).await?;
        let event_view = task_view
            .events
            .iter()
            .find(|e| e.id == merged_id)
            .cloned()
            .unwrap_or_else(|| event_row_to_view(merged));
        return Ok((
            IngestTaskEventResult {
                task: task_view,
                event: event_view,
                duplicate: true,
                enqueued_input_id: None,
            },
            false,
            late_posteds,
            newly_added_artifacts,
        ));
    }

    // 2. 校验 native_session_id 不可重指向。
    if let (Some(existing_sid), Some(incoming_sid)) = (
        existing_native_session.as_deref(),
        native_session_id.as_deref(),
    ) {
        if existing_sid != incoming_sid {
            return Err(AppError::coded(
                StatusCode::CONFLICT,
                "native_session_conflict",
                "事件携带的原生会话与任务绑定不一致",
            ));
        }
    }

    // 3. 锁定该任务所有操作并校验显式 operation_id 归属（不串操作）。
    let op_sql = format!(
        "SELECT {OP_ROW_COLUMNS}
           FROM agent_operations
          WHERE task_id = $1 AND owner_id = $2
          ORDER BY seq ASC
          FOR UPDATE"
    );
    let mut ops = sqlx::query_as::<_, OpRow>(&op_sql)
        .bind(req.task_id)
        .bind(owner_id)
        .fetch_all(&mut **tx)
        .await?;

    let ref_op_idx = if let Some(oid) = req.operation_id {
        match ops.iter().position(|o| o.id == oid) {
            Some(idx) => Some(idx),
            None => {
                // 进一步区分：完全不存在(404) vs 属于其他任务/其他用户(409 防止串操作)
                let exists_elsewhere = sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM agent_operations WHERE id = $1)",
                )
                .bind(oid)
                .fetch_one(&mut **tx)
                .await?;
                if exists_elsewhere {
                    return Err(AppError::coded(
                        StatusCode::CONFLICT,
                        "operation_task_mismatch",
                        "operation_id 属于其他任务或账号，拒绝串操作写入",
                    ));
                }
                return Err(AppError::not_found("operation not found"));
            }
        }
    } else {
        None
    };

    // 4. 插入去重事件记录（含原生阶段去重键与原生呈现标志）。
    let occurred_at = req.occurred_at.unwrap_or_else(Utc::now);
    let event_row_id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO agent_events
             (owner_id, task_id, operation_id, host_id, external_event_id, kind,
              native_session_id, native_turn_id, summary, content, artifacts_json,
              payload_json, content_hash, occurred_at, native_dedup_key, native_presented)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
         RETURNING id",
    )
    .bind(owner_id)
    .bind(req.task_id)
    .bind(req.operation_id)
    .bind(authenticated_host_id)
    .bind(external_event_id)
    .bind(kind)
    .bind(&native_session_id)
    .bind(&native_turn_id)
    .bind(summary)
    .bind(&req.content)
    .bind(&artifacts)
    .bind(&payload)
    .bind(&content_hash)
    .bind(occurred_at)
    .bind(&native_dedup_key)
    .bind(native_presented)
    .fetch_one(&mut **tx)
    .await?;

    artifacts::link_verified_artifacts_to_event_in_tx(
        tx,
        owner_id,
        req.task_id,
        event_row_id,
        req.operation_id,
        &verified_artifact_ids,
    )
    .await?;

    // 5. 状态跃迁（与 SDK task/store.go 一致：终态不回退、早先操作迟到事件不覆盖后续已启动操作）。
    let result_summary_opt = (!summary.is_empty()).then(|| summary.to_string());
    let result_json_opt = Some(json!({
        "event_id": event_row_id,
        "external_event_id": external_event_id,
        "kind": kind,
        "summary": summary,
        "payload": payload,
    }));

    let mut mutated_ops: Vec<MutatedOp> = Vec::new();
    let mut task_updated = false;
    let mut next_task_result_summary: Option<Option<String>> = None;
    let mut next_task_result_json: Option<Option<Value>> = None;
    let mut applied_transition = false;
    let mut dispatched_op_id: Option<Uuid> = None;
    let is_host_restarted_uncertain = kind == "waiting"
        && payload.get("reconcile_reason").and_then(Value::as_str)
            == Some("host_restarted_uncertain");
    let is_native_dispatch_event = kind == "running"
        && payload
            .get("dispatched_to_native")
            .and_then(Value::as_bool)
            == Some(true);
    let is_desktop_hook_turn = req.operation_id.is_none()
        && payload.get("source").and_then(Value::as_str) == Some("hook")
        && task_kind == "harness";

    if let Some(idx) = ref_op_idx.filter(|&i| ops[i].kind == "cancel") {
        if kind == "canceled" {
            let changed = if let Some(target_oid) = ops[idx].target_op_id {
                cancel_specific_work_op(
                    &mut ops,
                    target_oid,
                    &result_summary_opt,
                    &result_json_opt,
                    &mut mutated_ops,
                )
            } else {
                cancel_work_ops_before(
                    &mut ops,
                    idx,
                    &result_summary_opt,
                    &result_json_opt,
                    &mut mutated_ops,
                )
            };
            // 同步更新 cancel 操作自身为 canceled。
            if ops[idx].status != "canceled" {
                ops[idx].status = "canceled".to_string();
                mutated_ops.push(MutatedOp {
                    id: ops[idx].id,
                    status: "canceled".to_string(),
                    result_summary: None,
                    result_json: None,
                    dispatch_state: Some("accepted"),
                    reconcile_status: None,
                    reconcile_reason: None,
                    reconcile_event_id: None,
                });
            }
            if changed {
                applied_transition = true;
                let anchor = ops[idx]
                    .target_op_id
                    .and_then(|tid| ops.iter().position(|o| o.id == tid))
                    .unwrap_or_else(|| idx.saturating_sub(1));
                if !has_later_started_work_op(&ops, anchor) {
                    if let Some(next_idx) = next_pending_work_op(&ops, anchor) {
                        task_status = ops[next_idx].status.clone();
                        cancel_requested = super::tasks::has_pending_cancel_on_active_ops(&ops);
                        next_task_result_summary = Some(None);
                        next_task_result_json = Some(None);
                    } else {
                        task_status = "canceled".to_string();
                        cancel_requested = false;
                        next_task_result_summary = Some(result_summary_opt.clone());
                        next_task_result_json = Some(result_json_opt.clone());
                    }
                    task_updated = true;
                }
            }
        }
    } else if ref_op_idx.is_none()
        && kind == "canceled"
        && cancel_requested
        && !is_terminal_status(&task_status)
    {
        let limit = ops.len();
        let changed = cancel_work_ops_before(
            &mut ops,
            limit,
            &result_summary_opt,
            &result_json_opt,
            &mut mutated_ops,
        );
        if changed {
            applied_transition = true;
            task_status = "canceled".to_string();
            cancel_requested = false;
            next_task_result_summary = Some(result_summary_opt.clone());
            next_task_result_json = Some(result_json_opt.clone());
            task_updated = true;
        }
    } else {
        // 桌面手动/子会话 Hook（operation_id=None）不得盲选尚未派发的 queued 操作，防止误关下一轮。
        let target_idx = if is_desktop_hook_turn {
            None
        } else {
            ref_op_idx.or_else(|| select_implicit_work_op(&ops, &task_status))
        };
        if let Some(idx) = target_idx {
            if is_work_op_kind(&ops[idx].kind) && !is_terminal_status(&ops[idx].status) {
                let (new_op_status, set_result) = match kind {
                    "queued" => ("queued", false),
                    "running" => ("running", false),
                    "waiting" => ("waiting", is_host_restarted_uncertain),
                    "progress" => (ops[idx].status.as_str(), false),
                    "completed" => ("completed", true),
                    "failed" => ("failed", true),
                    "canceled" => ("canceled", true),
                    _ => (ops[idx].status.as_str(), false),
                };
                let op_status_owned = new_op_status.to_string();
                let target_op_id = ops[idx].id;
                if is_native_dispatch_event {
                    dispatched_op_id = Some(target_op_id);
                }
                ops[idx].has_event = true;
                ops[idx].status = op_status_owned.clone();
                if set_result {
                    ops[idx].result_summary = result_summary_opt.clone();
                    ops[idx].result_json = result_json_opt.clone();
                }
                let is_server_enforced = payload
                    .get("server_enforced")
                    .and_then(Value::as_bool)
                    == Some(true);
                let next_dispatch_state = if is_host_restarted_uncertain {
                    Some("awaiting_reconcile")
                } else if is_server_enforced && ops[idx].dispatch_state == "idle" {
                    None
                } else if matches!(
                    ops[idx].dispatch_state.as_str(),
                    "dispatching" | "uncertain" | "idle"
                ) {
                    Some("accepted")
                } else {
                    None
                };
                mutated_ops.push(MutatedOp {
                    id: target_op_id,
                    status: op_status_owned.clone(),
                    result_summary: if set_result {
                        result_summary_opt.clone()
                    } else {
                        None
                    },
                    result_json: if set_result {
                        result_json_opt.clone()
                    } else {
                        None
                    },
                    dispatch_state: next_dispatch_state,
                    reconcile_status: is_host_restarted_uncertain.then_some("pending"),
                    reconcile_reason: is_host_restarted_uncertain
                        .then_some("host_restarted_uncertain"),
                    reconcile_event_id: is_host_restarted_uncertain.then_some(event_row_id),
                });
                applied_transition = true;

                // 若该工作操作已进入终态，收敛所有指向它的挂起 cancel 操作，避免派发器继续重试过期取消。
                if is_terminal_status(&op_status_owned) {
                    for ci in 0..ops.len() {
                        if ops[ci].kind != "cancel" || is_terminal_status(&ops[ci].status) {
                            continue;
                        }
                        let matches_target = ops[ci].target_op_id == Some(target_op_id)
                            || (ops[ci].target_op_id.is_none()
                                && ops
                                    .iter()
                                    .take(ci)
                                    .filter(|o| is_work_op_kind(&o.kind))
                                    .all(|o| is_terminal_status(&o.status)));
                        if matches_target {
                            ops[ci].status = op_status_owned.clone();
                            mutated_ops.push(MutatedOp {
                                id: ops[ci].id,
                                status: op_status_owned.clone(),
                                result_summary: None,
                                result_json: None,
                                dispatch_state: Some("accepted"),
                                reconcile_status: None,
                                reconcile_reason: None,
                                reconcile_event_id: None,
                            });
                        }
                    }
                }

                if !has_later_started_work_op(&ops, idx) {
                    if is_terminal_status(&op_status_owned) {
                        if let Some(next_idx) = next_pending_work_op(&ops, idx) {
                            task_status = ops[next_idx].status.clone();
                            cancel_requested =
                                super::tasks::has_pending_cancel_on_active_ops(&ops);
                            next_task_result_summary = Some(None);
                            next_task_result_json = Some(None);
                        } else {
                            task_status = op_status_owned.clone();
                            cancel_requested = false;
                            next_task_result_summary = Some(result_summary_opt.clone());
                            next_task_result_json = Some(result_json_opt.clone());
                        }
                    } else {
                        task_status = op_status_owned;
                    }
                    task_updated = true;
                }
            }
        }
    }

    // 桌面端在上一轮完成后手动续跑产生的 Hook 事件（无活跃已接单 Chat 操作）：更新任务状态并触发主动汇报。
    if !applied_transition
        && is_desktop_hook_turn
        && matches!(kind, "completed" | "failed" | "waiting")
    {
        if ops
            .iter()
            .all(|o| !is_work_op_kind(&o.kind) || is_terminal_status(&o.status))
        {
            task_status = kind.to_string();
            cancel_requested = false;
            next_task_result_summary = Some(result_summary_opt.clone());
            next_task_result_json = Some(result_json_opt.clone());
            task_updated = true;
            applied_transition = true;
        } else if ops.iter().all(|o| {
            !is_work_op_kind(&o.kind)
                || is_terminal_status(&o.status)
                || (o.status == "queued" && o.receipt_at.is_none())
        }) {
            applied_transition = true;
        }
    }

    for m in mutated_ops {
        sqlx::query(
            "UPDATE agent_operations
                SET status = $2,
                    has_event = true,
                    result_summary = COALESCE($3, result_summary),
                    result_json = COALESCE($4, result_json),
                    dispatch_state = COALESCE($5, dispatch_state),
                    reconcile_status = COALESCE($6, reconcile_status),
                    reconcile_reason = COALESCE($7, reconcile_reason),
                    reconcile_event_id = COALESCE($8, reconcile_event_id),
                    queued_while_offline = false,
                    updated_at = now()
              WHERE id = $1",
        )
        .bind(m.id)
        .bind(&m.status)
        .bind(&m.result_summary)
        .bind(&m.result_json)
        .bind(m.dispatch_state)
        .bind(m.reconcile_status)
        .bind(m.reconcile_reason)
        .bind(m.reconcile_event_id)
        .execute(&mut **tx)
        .await?;
    }

    let dispatch_target_op_id = dispatched_op_id.or_else(|| {
        if is_native_dispatch_event {
            ref_op_idx
                .filter(|&i| is_work_op_kind(&ops[i].kind))
                .map(|i| ops[i].id)
        } else {
            None
        }
    });
    if let Some(op_id) = dispatch_target_op_id {
        let waiting_for_hook = payload
            .get("waiting_for_hook")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let delivered_truncated = payload
            .get("delivered_instruction_truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let delivered_attachments =
            sanitize_delivered_attachments(payload.get("delivered_attachments"));
        let dispatch_receipt = json!({
            "dispatched_to_native": true,
            "waiting_for_hook": waiting_for_hook,
            "dispatch_event_id": event_row_id,
            "verified_project_id": payload.get("verified_project_id"),
            "attachment_count": payload.get("attachment_count"),
            "delivered_instruction_bytes": payload.get("delivered_instruction_bytes"),
            "delivered_instruction_sha256": payload.get("delivered_instruction_sha256"),
            "delivered_instruction_truncated": delivered_truncated,
        });
        // 即使操作已到达终态（dispatched 乱序迟到），也补齐实际发出的 verbatim delivered_instruction，
        // 同时严守终态不回退（绝不改写已终态的 status / receipt_status）。
        sqlx::query(
            "UPDATE agent_operations
                SET delivered_instruction = CASE
                        WHEN delivered_instruction IS NULL AND $2 <> '' THEN $2
                        ELSE delivered_instruction
                    END,
                    delivered_instruction_truncated = CASE
                        WHEN delivered_instruction IS NULL AND $2 <> '' THEN $3
                        ELSE delivered_instruction_truncated
                    END,
                    delivered_attachments_json = CASE
                        WHEN jsonb_array_length(delivered_attachments_json) = 0
                             AND jsonb_array_length($4) > 0 THEN $4
                        ELSE delivered_attachments_json
                    END,
                    receipt_status = CASE
                        WHEN status NOT IN ('completed', 'failed', 'canceled') THEN 'dispatched'
                        ELSE receipt_status
                    END,
                    receipt_json = COALESCE(receipt_json, '{}'::jsonb) || $5,
                    updated_at = now()
              WHERE id = $1",
        )
        .bind(op_id)
        .bind(&req.content)
        .bind(delivered_truncated)
        .bind(&delivered_attachments)
        .bind(&dispatch_receipt)
        .execute(&mut **tx)
        .await?;
    }

    let bind_native_session =
        task_kind == "harness" && existing_native_session.is_none() && native_session_id.is_some();

    if task_updated || bind_native_session {
        let mut q_res_sum_set = false;
        let mut q_res_sum_val: Option<String> = None;
        if let Some(v) = next_task_result_summary {
            q_res_sum_set = true;
            q_res_sum_val = v;
        }
        let mut q_res_json_set = false;
        let mut q_res_json_val: Option<Value> = None;
        if let Some(v) = next_task_result_json {
            q_res_json_set = true;
            q_res_json_val = v;
        }

        let upd = sqlx::query(
            "UPDATE agent_tasks
                SET status = $2,
                    cancel_requested = $3,
                    native_session_id = CASE WHEN $4 THEN $5 ELSE native_session_id END,
                    result_summary = CASE WHEN $6 THEN $7 ELSE result_summary END,
                    result_json = CASE WHEN $8 THEN $9 ELSE result_json END,
                    last_event_id = CASE WHEN $10 THEN $11 ELSE last_event_id END,
                    updated_at = now()
              WHERE id = $1",
        )
        .bind(req.task_id)
        .bind(&task_status)
        .bind(cancel_requested)
        .bind(bind_native_session)
        .bind(&native_session_id)
        .bind(q_res_sum_set)
        .bind(&q_res_sum_val)
        .bind(q_res_json_set)
        .bind(&q_res_json_val)
        .bind(task_updated)
        .bind(event_row_id)
        .execute(&mut **tx)
        .await;
        if let Err(err) = upd {
            if is_unique_violation(&err) {
                return Err(AppError::coded(
                    StatusCode::CONFLICT,
                    "native_session_conflict",
                    "该原生主会话已绑定到其他任务",
                ));
            }
            return Err(err.into());
        }
    }

    // 任一恢复运行或终态事件到达时，收敛对应待审批补提醒，防止离开时误提醒已处理的审批。
    if applied_transition && matches!(kind, "running" | "completed" | "failed" | "canceled") {
        notifications::resolve_pending_reminders_in_tx(tx, req.task_id, req.operation_id).await?;
    }

    // 6. 仅当允许入队、事件产生了有效状态跃迁、属于可主动汇报类型、且个人 Agent 处于启用状态时，
    //    在同一事务内登记一条 `source_kind='device_event'` 待处理输入（每个完成事件只汇报一次）。
    let should_enqueue = allow_enqueue
        && applied_transition
        && matches!(kind, "completed" | "failed" | "canceled" | "waiting")
        && pa_enabled
        && !owner_disabled
        && !agent_disabled;

    let enqueued_input_id = if should_enqueue {
        let seq = input::next_input_seq(tx, owner_id).await?;
        let new_input_id = sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO agent_inputs
                 (owner_id, dm_id, seq, source_kind, source_key, message_id, batch_id, status)
             VALUES ($1, $2, $3, 'device_event', $4, NULL, NULL, 'pending')
             RETURNING id",
        )
        .bind(owner_id)
        .bind(dm_id)
        .bind(seq)
        .bind(event_row_id.to_string())
        .fetch_one(&mut **tx)
        .await?;

        sqlx::query("UPDATE agent_events SET input_id = $2 WHERE id = $1")
            .bind(event_row_id)
            .bind(new_input_id)
            .execute(&mut **tx)
            .await?;
        Some(new_input_id)
    } else {
        None
    };

    let event_row = sqlx::query_as::<_, EventRow>(
        "SELECT id, owner_id, task_id, operation_id, host_id, external_event_id,
                kind, native_session_id, native_turn_id, summary, content,
                artifacts_json, payload_json, content_hash, input_id,
                reply_message_id, occurred_at, created_at
           FROM agent_events
          WHERE id = $1",
    )
    .bind(event_row_id)
    .fetch_one(&mut **tx)
    .await?;

    let mut late_posteds = Vec::new();
    let mut artifacts_merged = false;
    if !verified_artifact_ids.is_empty() {
        if let Some(au_id) =
            agent_user_id.filter(|_| pa_enabled && !owner_disabled && !agent_disabled)
        {
            if enqueued_input_id.is_none()
                && event_summary_already_settled_in_tx(tx, &event_row).await?
            {
                let reply_to =
                    resolve_artifact_reply_target_in_tx(tx, owner_id, &event_row).await?;
                late_posteds = artifacts::deliver_pending_event_artifacts_in_tx(
                    tx,
                    owner_id,
                    dm_id,
                    au_id,
                    event_row_id,
                    reply_to,
                )
                .await?;
                if late_posteds.is_empty() {
                    artifacts::sync_event_artifacts_json_in_tx(tx, owner_id, event_row_id).await?;
                }
            } else {
                artifacts::sync_event_artifacts_json_in_tx(tx, owner_id, event_row_id).await?;
            }
        } else {
            artifacts::sync_event_artifacts_json_in_tx(tx, owner_id, event_row_id).await?;
        }
        artifacts_merged = true;
    }

    let task_view = load_task_view_in_tx(st, tx, owner_id, req.task_id).await?;
    let event_view = task_view
        .events
        .iter()
        .find(|e| e.id == event_row_id)
        .cloned()
        .unwrap_or_else(|| event_row_to_view(event_row));
    let should_wake = task_status == "queued";

    Ok((
        IngestTaskEventResult {
            task: task_view,
            event: event_view,
            duplicate: false,
            enqueued_input_id,
        },
        should_wake,
        late_posteds,
        artifacts_merged,
    ))
}

fn cancel_specific_work_op(
    ops: &mut [OpRow],
    target_oid: Uuid,
    result_summary: &Option<String>,
    result_json: &Option<Value>,
    mutated: &mut Vec<MutatedOp>,
) -> bool {
    if let Some(op) = ops
        .iter_mut()
        .find(|o| o.id == target_oid && is_work_op_kind(&o.kind) && !is_terminal_status(&o.status))
    {
        op.has_event = true;
        op.status = "canceled".to_string();
        op.result_summary = result_summary.clone();
        op.result_json = result_json.clone();
        mutated.push(MutatedOp {
            id: op.id,
            status: "canceled".to_string(),
            result_summary: result_summary.clone(),
            result_json: result_json.clone(),
            dispatch_state: Some("accepted"),
            reconcile_status: None,
            reconcile_reason: None,
            reconcile_event_id: None,
        });
        return true;
    }
    false
}

fn cancel_work_ops_before(
    ops: &mut [OpRow],
    limit: usize,
    result_summary: &Option<String>,
    result_json: &Option<Value>,
    mutated: &mut Vec<MutatedOp>,
) -> bool {
    let mut changed = false;
    for op in ops.iter_mut().take(limit) {
        if is_work_op_kind(&op.kind) && !is_terminal_status(&op.status) {
            op.has_event = true;
            op.status = "canceled".to_string();
            op.result_summary = result_summary.clone();
            op.result_json = result_json.clone();
            mutated.push(MutatedOp {
                id: op.id,
                status: "canceled".to_string(),
                result_summary: result_summary.clone(),
                result_json: result_json.clone(),
                dispatch_state: Some("accepted"),
                reconcile_status: None,
                reconcile_reason: None,
                reconcile_event_id: None,
            });
            changed = true;
        }
    }
    changed
}

fn has_later_started_work_op(ops: &[OpRow], idx: usize) -> bool {
    // 只有真正已派发或收到宿主事件（或进入 running/completed/failed）的后续操作才算已启动；
    // 尚未下发就被主人直接取消的排队项（status='canceled' && !has_event && receipt_at IS NULL）从未启动。
    ops.iter().skip(idx + 1).any(|o| {
        is_work_op_kind(&o.kind)
            && (o.has_event
                || o.receipt_at.is_some()
                || matches!(o.status.as_str(), "running" | "completed" | "failed"))
    })
}

fn next_pending_work_op(ops: &[OpRow], after_idx: usize) -> Option<usize> {
    ops.iter()
        .enumerate()
        .skip(after_idx + 1)
        .find(|(_, o)| is_work_op_kind(&o.kind) && !is_terminal_status(&o.status))
        .map(|(i, _)| i)
}

fn select_implicit_work_op(ops: &[OpRow], task_status: &str) -> Option<usize> {
    if is_terminal_status(task_status) {
        return ops
            .iter()
            .enumerate()
            .rev()
            .find(|(_, o)| is_work_op_kind(&o.kind))
            .map(|(i, _)| i);
    }
    for (i, op) in ops.iter().enumerate().rev() {
        if !is_work_op_kind(&op.kind) {
            continue;
        }
        if op.has_event || is_terminal_status(&op.status) {
            if !is_terminal_status(&op.status) {
                return Some(i);
            }
            if let Some(next_idx) = next_pending_work_op(ops, i) {
                return Some(next_idx);
            }
            return Some(i);
        }
    }
    ops.iter()
        .enumerate()
        .find(|(_, o)| is_work_op_kind(&o.kind) && !is_terminal_status(&o.status))
        .map(|(i, _)| i)
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db_err) if db_err.code().as_deref() == Some("23505"))
}

#[derive(sqlx::FromRow)]
struct ClaimDeviceEventRow {
    event_id: Uuid,
    external_event_id: String,
    task_id: Uuid,
    dm_id: Uuid,
    operation_id: Option<Uuid>,
    host_id: Uuid,
    host_name: String,
    task_kind: String,
    executor: String,
    project_id: Option<String>,
    project_name: Option<String>,
    native_project_id: Option<String>,
    work_dir: String,
    native_session_id: Option<String>,
    native_turn_id: Option<String>,
    title: String,
    task_status: String,
    cancel_requested: bool,
    event_kind: String,
    summary: String,
    content: String,
    artifacts_json: Value,
    payload_json: Value,
    operation_instruction: Option<String>,
    op_source_message_id: Option<Uuid>,
    task_source_message_id: Option<Uuid>,
    occurred_at: DateTime<Utc>,
    reconcile_op_id: Option<Uuid>,
    reconcile_reason: Option<String>,
    reconcile_status: Option<String>,
    reconcile_op_status: Option<String>,
    reconcile_op_dispatch_state: Option<String>,
    reconcile_op_receipt_at: Option<DateTime<Utc>>,
    reconcile_op_params_json: Option<Value>,
    has_newer_owner_messages: bool,
}

/// 在 `/claim` 事务中加载 `source_kind='device_event'` 对应的完整事件与任务快照。
pub(crate) async fn load_device_event_for_input_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    input_id: Uuid,
) -> AppResult<Option<ClaimDeviceEventView>> {
    let row = sqlx::query_as::<_, ClaimDeviceEventRow>(
        "SELECT e.id AS event_id, e.external_event_id, e.task_id, t.dm_id, e.operation_id,
                e.host_id, COALESCE(NULLIF(h.name, ''), t.host_name) AS host_name,
                t.task_kind, t.executor, t.project_id, t.project_name, t.native_project_id, t.work_dir,
                COALESCE(e.native_session_id, t.native_session_id) AS native_session_id,
                e.native_turn_id, t.title, t.status AS task_status, t.cancel_requested,
                e.kind AS event_kind, e.summary, e.content, e.artifacts_json, e.payload_json,
                o.instruction AS operation_instruction,
                o.source_message_id AS op_source_message_id,
                t.source_message_id AS task_source_message_id,
                e.occurred_at,
                ro.id AS reconcile_op_id,
                ro.reconcile_reason,
                ro.reconcile_status,
                ro.status AS reconcile_op_status,
                ro.dispatch_state AS reconcile_op_dispatch_state,
                ro.receipt_at AS reconcile_op_receipt_at,
                ro.params_json AS reconcile_op_params_json,
                CASE
                    WHEN ro.id IS NOT NULL THEN EXISTS(
                        SELECT 1 FROM messages m
                         WHERE m.conversation_id = t.dm_id
                           AND m.sender_id = t.owner_id
                           AND m.deleted_at IS NULL
                           AND m.created_at > ro.created_at
                    )
                    ELSE false
                END AS has_newer_owner_messages
           FROM agent_events e
           JOIN agent_tasks t ON t.id = e.task_id AND t.owner_id = $1
           LEFT JOIN agent_operations o ON o.id = e.operation_id AND o.owner_id = $1
           LEFT JOIN agent_operations ro ON ro.reconcile_event_id = e.id AND ro.owner_id = $1
           LEFT JOIN acp_hosts h ON h.id = e.host_id
          WHERE e.owner_id = $1 AND e.input_id = $2
          LIMIT 1",
    )
    .bind(owner_id)
    .bind(input_id)
    .fetch_optional(&mut **tx)
    .await?;

    let Some(r) = row else {
        return Ok(None);
    };

    let mut src_ids = Vec::new();
    if let Some(m) = r.op_source_message_id {
        src_ids.push(m);
    }
    if let Some(m) = r.task_source_message_id {
        if !src_ids.contains(&m) {
            src_ids.push(m);
        }
    }
    let recalled_msgs = visibility::load_recalled_message_ids(&mut **tx, &src_ids).await?;
    let op_source_recalled = r
        .op_source_message_id
        .is_some_and(|m| recalled_msgs.contains(&m));
    let task_source_recalled = r
        .task_source_message_id
        .is_some_and(|m| recalled_msgs.contains(&m));
    let effective_source_recalled =
        op_source_recalled || (r.op_source_message_id.is_none() && task_source_recalled);

    let mut rec_msg_ids = std::collections::HashSet::new();
    let mut rec_seqs = std::collections::HashSet::new();
    visibility::collect_offline_reconcile_refs_from_event(
        &r.event_kind,
        &r.payload_json,
        &r.external_event_id,
        &r.content,
        &mut rec_msg_ids,
        &mut rec_seqs,
    );
    let rec_msg_vec: Vec<Uuid> = rec_msg_ids.into_iter().collect();
    let rec_seq_vec: Vec<i64> = rec_seqs.into_iter().collect();
    let (recalled_dm_ids, recalled_dm_seqs) = visibility::load_recalled_dm_messages(
        &mut **tx,
        r.dm_id,
        &rec_msg_vec,
        &rec_seq_vec,
    )
    .await?;

    let task_artifacts =
        artifacts::load_task_artifacts(&mut **tx, owner_id, r.task_id, true).await?;
    let visible_artifact_att_ids: std::collections::HashSet<Uuid> = task_artifacts
        .iter()
        .filter(|a| a.available)
        .map(|a| a.attachment_id)
        .collect();
    let mut payload_att_ids = std::collections::HashSet::new();
    if let Some(arr) = r
        .payload_json
        .get("delivered_attachments")
        .and_then(Value::as_array)
    {
        for item in arr {
            if let Some(raw) = item.get("attachment_id").and_then(Value::as_str) {
                if let Ok(u) = Uuid::parse_str(raw.trim()) {
                    payload_att_ids.insert(u);
                }
            }
        }
    }
    let att_vec: Vec<Uuid> = payload_att_ids.into_iter().collect();
    let visible_atts = load_visible_attachments_map(&mut **tx, owner_id, &att_vec).await?;

    let dispatch = visibility::is_dispatch_event(&r.event_kind, &r.payload_json);
    let offline_reconcile = visibility::is_offline_reconcile_event(
        &r.event_kind,
        &r.payload_json,
        &r.external_event_id,
    );
    let clean_artifacts = visibility::filter_event_artifacts_for_visibility(
        r.artifacts_json,
        &visible_artifact_att_ids,
    );
    let (clean_payload, ev_hidden, ev_visible, payload_mod) =
        visibility::sanitize_event_payload(
            r.payload_json,
            effective_source_recalled,
            &[],
            &visible_atts,
        );
    let (clean_summary, clean_content) = if dispatch && effective_source_recalled {
        (
            if r.summary.is_empty() {
                String::new()
            } else {
                "已向执行端投递（原消息已撤回）".to_string()
            },
            String::new(),
        )
    } else if dispatch && (!ev_hidden.is_empty() || payload_mod) {
        (
            r.summary,
            visibility::sanitize_delivered_instruction_text(&r.content, &ev_hidden, &ev_visible).0,
        )
    } else if offline_reconcile {
        (
            r.summary,
            visibility::sanitize_offline_reconcile_content(
                &r.content,
                &clean_payload,
                effective_source_recalled,
                &recalled_dm_ids,
                &recalled_dm_seqs,
            ),
        )
    } else {
        (r.summary, r.content)
    };
    let clean_title = if task_source_recalled {
        visibility::RECALLED_SOURCE_TITLE.to_string()
    } else {
        r.title
    };
    let clean_op_instruction = if effective_source_recalled {
        None
    } else {
        r.operation_instruction
    };

    let reconcile = match (r.reconcile_op_id, r.reconcile_reason, r.reconcile_status) {
        (Some(op_id), Some(reason), Some(status)) => {
            let verbatim = r
                .reconcile_op_params_json
                .as_ref()
                .is_some_and(super::tasks::is_verbatim_params);
            let can_decide = reason == "offline_reconnect"
                && status == "pending"
                && r.reconcile_op_status.as_deref() == Some("waiting")
                && r.reconcile_op_dispatch_state.as_deref() == Some("awaiting_reconcile")
                && r.reconcile_op_receipt_at.is_none()
                && !r.cancel_requested;
            let allowed_decisions = if can_decide {
                if r.task_kind == "harness" && !verbatim {
                    vec![
                        "continue".to_string(),
                        "adjust".to_string(),
                        "mark_completed".to_string(),
                    ]
                } else {
                    vec!["continue".to_string(), "mark_completed".to_string()]
                }
            } else {
                Vec::new()
            };
            Some(ClaimReconcileView {
                task_id: r.task_id,
                operation_id: op_id,
                reason,
                status,
                allowed_decisions,
                verbatim,
                has_newer_owner_messages: r.has_newer_owner_messages,
            })
        }
        _ => None,
    };

    Ok(Some(ClaimDeviceEventView {
        event_id: r.event_id,
        external_event_id: r.external_event_id,
        task_id: r.task_id,
        operation_id: r.operation_id,
        host_id: r.host_id,
        host_name: r.host_name,
        task_kind: r.task_kind,
        executor: r.executor,
        project_id: r.project_id,
        project_name: r.project_name,
        native_project_id: r.native_project_id,
        work_dir: r.work_dir,
        native_session_id: r.native_session_id,
        native_turn_id: r.native_turn_id,
        title: clean_title,
        task_status: r.task_status,
        event_kind: r.event_kind,
        summary: clean_summary,
        content: clean_content,
        artifacts: clean_artifacts,
        payload: clean_payload,
        operation_instruction: clean_op_instruction,
        source_message_id: r.op_source_message_id.or(r.task_source_message_id),
        occurred_at: r.occurred_at,
        reconcile,
    }))
}
