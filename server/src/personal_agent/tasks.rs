//! 个人 Agent 任务与操作核心：事务内登记、追加、查询、按消息引用联查、取消与回复绑定。
//! 严格校验租约/代次/历史版本、owner/operator 授权、宿主配对、能力/目录/敏感路径与附件可见性，
//! 拒绝任何模型或消息注入的身份/角色/权限字段；不在此处向桌面宿主做同步直调。

use super::artifacts::{self, TaskArtifactView};
use super::detail;
use super::devices;
use super::visibility;
use super::worker::{self, LeaseRow};
use crate::api;
use crate::error::{AppError, AppResult};
use crate::state::SharedState;
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgExecutor, Postgres, Transaction};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

pub const HARNESS_EXECUTORS: &[&str] = &["antigravity", "codex", "pi", "deepseek", "claude"];
pub const LOCAL_TOOL_EXECUTORS: &[&str] = &["list_dir", "read_file", "write_file", "run_command"];

const MAX_INSTRUCTION_CHARS: usize = 32_000;
const MAX_TITLE_CHARS: usize = 200;
const MAX_REASON_CHARS: usize = 500;
const MAX_WORK_DIR_CHARS: usize = 1024;
const MAX_ATTACHMENTS_PER_OP: usize = 20;
const MAX_TOTAL_ATTACHMENTS_BYTES: i64 = 100 * 1024 * 1024;
const MAX_WRITE_FILE_CONTENT_BYTES: usize = 128 * 1024;
const MAX_COMMAND_CHARS: usize = 8000;
const MAX_PARAMS_JSON_BYTES: usize = 160 * 1024;
const SENSITIVE_PATH_SEGMENTS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".kube",
    ".git",
    ".github",
    "agents.md",
    "claude.md",
];

// ---------- DTOs ----------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperateTaskReq {
    #[serde(default)]
    pub lease_token: Option<String>,
    pub kind: String, // create | append | cancel
    pub task_id: Uuid,
    pub op_id: Uuid,
    #[serde(default)]
    pub base_history_version: Option<i64>,
    #[serde(default)]
    pub source_message_id: Option<Uuid>,
    #[serde(default)]
    pub task_kind: Option<String>, // harness | local_tool (create only)
    #[serde(default)]
    pub host_id: Option<Uuid>, // create only
    #[serde(default)]
    pub executor: Option<String>, // create only
    #[serde(default)]
    pub project_id: Option<String>, // create only
    #[serde(default)]
    pub work_dir: Option<String>, // create only
    #[serde(default)]
    pub title: Option<String>, // create only
    #[serde(default)]
    pub instruction: Option<String>, // create | append
    #[serde(default)]
    pub tool_args: Option<Value>, // create + local_tool only
    #[serde(default)]
    pub attachment_ids: Vec<Uuid>,
    #[serde(default)]
    pub verbatim: bool,
    #[serde(default)]
    pub target_op_id: Option<Uuid>, // cancel only
    #[serde(default)]
    pub reason: Option<String>, // cancel only
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientTaskActionReq {
    pub action: String, // cancel | approve | reject
    #[serde(default)]
    pub operation_id: Option<Uuid>,
    #[serde(default)]
    pub approval_id: Option<Uuid>,
    #[serde(default)]
    pub client_op_id: Option<Uuid>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReconcileOperationReq {
    #[serde(default)]
    pub lease_token: Option<String>,
    pub task_id: Uuid,
    pub operation_id: Uuid,
    pub decision: String, // continue | adjust | mark_completed
    #[serde(default)]
    pub adjusted_instruction: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListTasksQuery {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub host_id: Option<Uuid>,
    #[serde(default)]
    pub message_id: Option<Uuid>,
    #[serde(default)]
    pub current_input_only: Option<u8>,
    #[serde(default)]
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskAttachmentView {
    pub attachment_id: Uuid,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<i64>,
}

fn is_empty_json_array(v: &Value) -> bool {
    v.as_array().is_some_and(Vec::is_empty)
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskOperationView {
    pub id: Uuid,
    pub task_id: Uuid,
    pub seq: i64,
    pub kind: String,
    pub tool_name: String,
    pub status: String,
    pub approval_required: bool,
    pub dispatch_state: String,
    pub queued_while_offline: bool,
    pub approval_id: Option<Uuid>,
    pub approval_status: Option<String>,
    pub approval_decided_by: Option<Uuid>,
    pub approval_decided_at: Option<DateTime<Utc>>,
    pub reconcile_status: Option<String>,
    pub reconcile_reason: Option<String>,
    pub reconcile_event_id: Option<Uuid>,
    pub input_id: Option<Uuid>,
    pub source_message_id: Option<Uuid>,
    pub reply_message_id: Option<Uuid>,
    pub target_op_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub source_recalled: bool,
    pub instruction: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivered_instruction: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delivered_instruction_truncated: bool,
    #[serde(default, skip_serializing_if = "is_empty_json_array")]
    pub delivered_attachments: Value,
    pub params: Value,
    pub attachment_ids: Vec<Uuid>,
    pub attachments: Vec<TaskAttachmentView>,
    pub receipt_id: Option<String>,
    pub receipt_status: Option<String>,
    pub receipt: Option<Value>,
    pub receipt_at: Option<DateTime<Utc>>,
    pub result_summary: Option<String>,
    pub result: Option<Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskEventView {
    pub id: Uuid,
    pub task_id: Uuid,
    pub operation_id: Option<Uuid>,
    pub host_id: Uuid,
    pub external_event_id: String,
    pub kind: String,
    pub native_session_id: Option<String>,
    pub native_turn_id: Option<String>,
    pub summary: String,
    pub content: String,
    pub artifacts: Value,
    pub payload: Value,
    pub input_id: Option<Uuid>,
    pub reply_message_id: Option<Uuid>,
    pub occurred_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskView {
    pub id: Uuid,
    pub owner_id: Uuid,
    pub dm_id: Uuid,
    pub host_id: Uuid,
    pub host_name: String,
    pub host_online: bool,
    pub task_kind: String,
    pub executor: String,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub native_project_id: Option<String>,
    pub work_dir: String,
    pub native_session_id: Option<String>,
    pub title: String,
    pub status: String,
    pub cancel_requested: bool,
    pub approval_policy: String,
    pub source_input_id: Option<Uuid>,
    pub source_message_id: Option<Uuid>,
    pub reply_message_id: Option<Uuid>,
    pub result_summary: Option<String>,
    pub result: Option<Value>,
    pub last_event: Option<TaskEventView>,
    pub artifacts: Vec<TaskArtifactView>,
    pub operations: Vec<TaskOperationView>,
    pub events: Vec<TaskEventView>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OperateTaskResp {
    pub task: TaskView,
    pub operation: TaskOperationView,
    pub replayed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageTaskLinkView {
    pub message_id: Uuid,
    pub link_source: String, // operation_reply | operation_source | event_reply | task_reply | task_source
    pub task_id: Uuid,
    pub operation_id: Option<Uuid>,
    pub operation_seq: Option<i64>,
    pub event_id: Option<Uuid>,
    pub host_id: Uuid,
    pub host_name: String,
    pub task_kind: String,
    pub executor: String,
    pub project_name: Option<String>,
    pub work_dir: String,
    pub title: String,
    pub status: String,
    pub cancel_requested: bool,
    pub instruction_excerpt: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InternalTasksListResp {
    pub tasks: Vec<TaskView>,
    pub current_input_operations: Vec<TaskOperationView>,
    pub message_matches: Vec<MessageTaskLinkView>,
}

// ---------- Internal DB Row Types ----------

#[derive(sqlx::FromRow)]
pub(crate) struct TaskRow {
    pub id: Uuid,
    pub owner_id: Uuid,
    pub dm_id: Uuid,
    pub host_id: Uuid,
    pub host_name: String,
    pub live_host_name: Option<String>,
    pub db_host_online: Option<bool>,
    pub task_kind: String,
    pub executor: String,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub native_project_id: Option<String>,
    pub work_dir: String,
    pub native_session_id: Option<String>,
    pub title: String,
    pub status: String,
    pub cancel_requested: bool,
    pub approval_policy: String,
    pub source_input_id: Option<Uuid>,
    pub source_message_id: Option<Uuid>,
    pub reply_message_id: Option<Uuid>,
    pub result_summary: Option<String>,
    pub result_json: Option<Value>,
    pub last_event_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub(crate) const OP_ROW_COLUMNS: &str = "\
    id, task_id, seq, kind, tool_name, status, approval_required, \
    dispatch_state, dispatch_conn_id, dispatch_instance_id, dispatch_restore_epoch, \
    dispatch_started_at, queued_while_offline, \
    approval_id, approval_status, approval_decided_by, approval_decided_at, \
    reconcile_status, reconcile_reason, reconcile_event_id, \
    input_id, source_message_id, reply_message_id, target_op_id, \
    instruction, delivered_instruction, delivered_instruction_truncated, delivered_attachments_json, \
    params_json, attachment_ids, \
    receipt_id, receipt_status, receipt_json, receipt_at, \
    result_summary, result_json, has_event, created_at, updated_at";

#[derive(Clone, sqlx::FromRow)]
pub(crate) struct OpRow {
    pub id: Uuid,
    pub task_id: Uuid,
    pub seq: i64,
    pub kind: String,
    pub tool_name: String,
    pub status: String,
    pub approval_required: bool,
    pub dispatch_state: String,
    #[allow(dead_code)]
    pub dispatch_conn_id: Option<Uuid>,
    #[allow(dead_code)]
    pub dispatch_instance_id: Option<Uuid>,
    #[allow(dead_code)]
    pub dispatch_restore_epoch: Option<i64>,
    #[allow(dead_code)]
    pub dispatch_started_at: Option<DateTime<Utc>>,
    pub queued_while_offline: bool,
    pub approval_id: Option<Uuid>,
    pub approval_status: Option<String>,
    pub approval_decided_by: Option<Uuid>,
    pub approval_decided_at: Option<DateTime<Utc>>,
    pub reconcile_status: Option<String>,
    pub reconcile_reason: Option<String>,
    pub reconcile_event_id: Option<Uuid>,
    pub input_id: Option<Uuid>,
    pub source_message_id: Option<Uuid>,
    pub reply_message_id: Option<Uuid>,
    pub target_op_id: Option<Uuid>,
    pub instruction: String,
    pub delivered_instruction: Option<String>,
    pub delivered_instruction_truncated: bool,
    pub delivered_attachments_json: Value,
    pub params_json: Value,
    pub attachment_ids: Vec<Uuid>,
    pub receipt_id: Option<String>,
    pub receipt_status: Option<String>,
    pub receipt_json: Option<Value>,
    pub receipt_at: Option<DateTime<Utc>>,
    pub result_summary: Option<String>,
    pub result_json: Option<Value>,
    pub has_event: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Clone, sqlx::FromRow)]
pub(crate) struct EventRow {
    pub id: Uuid,
    pub owner_id: Uuid,
    pub task_id: Uuid,
    pub operation_id: Option<Uuid>,
    pub host_id: Uuid,
    pub external_event_id: String,
    pub kind: String,
    pub native_session_id: Option<String>,
    pub native_turn_id: Option<String>,
    pub summary: String,
    pub content: String,
    pub artifacts_json: Value,
    pub payload_json: Value,
    pub content_hash: String,
    pub input_id: Option<Uuid>,
    pub reply_message_id: Option<Uuid>,
    pub occurred_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
pub(crate) struct SnapshotRow {
    pub(crate) local_tools_enabled: bool,
    pub(crate) approval_mode: String,
    pub(crate) default_harness: String,
    pub(crate) harnesses_json: Value,
    pub(crate) projects_json: Value,
    pub(crate) capabilities_json: Value,
}

#[derive(sqlx::FromRow)]
struct LeaseOperateRow {
    #[sqlx(flatten)]
    lease: LeaseRow,
    default_harness: String,
    source_kind: String,
    source_key: Option<String>,
    message_id: Option<Uuid>,
    batch_id: Option<Uuid>,
}

// ---------- Path, Status & Canonical Helpers ----------

pub(crate) fn is_terminal_status(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "canceled")
}

pub(crate) fn is_work_op_kind(kind: &str) -> bool {
    matches!(kind, "create" | "append")
}

pub(crate) fn sha256_hex_json(val: &Value) -> String {
    let encoded = serde_json::to_vec(&canonicalize_json(val)).unwrap_or_default();
    hex::encode(Sha256::digest(&encoded))
}

fn canonicalize_json(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let sorted: BTreeMap<String, Value> = map
                .iter()
                .map(|(k, v)| (k.clone(), canonicalize_json(v)))
                .collect();
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_json).collect()),
        _ => val.clone(),
    }
}

/// 词法标准化跨平台宿主路径（同时兼容 Unix `/...` 与 Windows `C:\...`），拒绝相对路径、NUL 与 `..` 穿越。
pub(crate) fn normalize_host_path_key(raw: &str) -> AppResult<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.chars().count() > MAX_WORK_DIR_CHARS
    {
        return Err(AppError::bad_request("invalid host path"));
    }
    let mut s = trimmed.replace('\\', "/");
    if let Some(stripped) = s.strip_prefix("//?/") {
        s = stripped.to_string();
    }
    let is_windows_drive = s.len() >= 3
        && s.as_bytes()[0].is_ascii_alphabetic()
        && s.as_bytes()[1] == b':'
        && s.as_bytes()[2] == b'/';
    let is_unix_abs = s.starts_with('/') && !s.starts_with("//");
    if !is_windows_drive && !is_unix_abs {
        return Err(AppError::coded(
            StatusCode::BAD_REQUEST,
            "relative_path_rejected",
            "路径必须为绝对路径",
        ));
    }

    let (prefix, rest) = if is_windows_drive {
        (&s[..3], &s[3..])
    } else {
        ("/", &s[1..])
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in rest.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(AppError::coded(
                StatusCode::FORBIDDEN,
                "path_outside_authorized_dirs",
                "路径不允许包含 .. 穿越片段",
            ));
        }
        parts.push(seg);
    }

    let display = if parts.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}{}", parts.join("/"))
    };
    let key = if is_windows_drive {
        display.to_ascii_lowercase()
    } else {
        display.clone()
    };
    Ok((display, key))
}

pub(crate) fn is_sensitive_host_path(norm_key: &str) -> bool {
    let low = norm_key.to_ascii_lowercase();
    if low == "/etc/shadow" || low == "/etc/gshadow" || low == "/etc/master.passwd" {
        return true;
    }
    low.split('/').any(|seg| {
        !seg.is_empty()
            && (SENSITIVE_PATH_SEGMENTS.contains(&seg) || seg == ".env" || seg.starts_with(".env."))
    })
}

pub(crate) fn path_key_within_root(target_key: &str, root_key: &str) -> bool {
    if target_key == root_key {
        return true;
    }
    if root_key.ends_with('/') {
        target_key.starts_with(root_key)
    } else {
        target_key
            .strip_prefix(root_key)
            .is_some_and(|rest| rest.starts_with('/'))
    }
}

pub(crate) fn path_within_any_root(target_key: &str, roots: &[String]) -> bool {
    for raw_root in roots {
        if let Ok((_, root_key)) = normalize_host_path_key(raw_root) {
            if path_key_within_root(target_key, &root_key) {
                return true;
            }
        }
    }
    false
}

pub(crate) fn is_host_online_for_pa(st: &SharedState, host_id: Uuid, owner_id: Uuid) -> bool {
    st.acp_hosts.get(&host_id).is_some_and(|c| {
        c.personal_agent_v1
            && (!c.desktop_account_scoped || c.active_account_user_id == Some(owner_id))
    })
}

fn derive_title(explicit: Option<&str>, fallback: &str) -> AppResult<String> {
    if let Some(raw) = explicit {
        let t = raw.trim();
        if t.chars().count() > MAX_TITLE_CHARS {
            return Err(AppError::bad_request("title exceeds 200 chars"));
        }
        if !t.is_empty() {
            return Ok(t.to_string());
        }
    }
    let single_line = fallback
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    Ok(single_line.chars().take(80).collect())
}

fn dedupe_attachment_ids(ids: &[Uuid]) -> AppResult<Vec<Uuid>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for id in ids {
        if seen.insert(*id) {
            out.push(*id);
        }
    }
    if out.len() > MAX_ATTACHMENTS_PER_OP {
        return Err(AppError::bad_request(
            "too many attachments (max 20 per operation)",
        ));
    }
    Ok(out)
}

async fn validate_attachments_in_tx(
    st: &SharedState,
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    attachment_ids: &[Uuid],
) -> AppResult<super::harness_select::AttachmentHints> {
    if attachment_ids.is_empty() {
        return Ok(super::harness_select::AttachmentHints::default());
    }
    let rows = sqlx::query_as::<_, (Uuid, i64, String)>(
        "SELECT a.id, a.size, a.mime
           FROM attachments a
           JOIN memberships m ON m.conversation_id = a.conv_id AND m.user_id = $2
          WHERE a.id = ANY($1)
            AND a.recalled_at IS NULL
            AND (
                a.uploader_id = $2
                OR a.record_message_id IS NOT NULL
                OR EXISTS (
                    SELECT 1 FROM messages msg
                     WHERE msg.attachment_id = a.id
                       AND msg.conversation_id = a.conv_id
                       AND msg.deleted_at IS NULL
                )
                OR EXISTS (
                    SELECT 1 FROM agent_artifacts aa
                     WHERE aa.attachment_id = a.id
                       AND aa.owner_id = $2
                       AND aa.message_id IS NULL
                )
            )",
    )
    .bind(attachment_ids)
    .bind(owner_id)
    .fetch_all(&mut **tx)
    .await?;

    if rows.len() != attachment_ids.len() {
        return Err(AppError::coded(
            StatusCode::NOT_FOUND,
            "attachment_unavailable",
            "附件不存在、已撤回或当前账号无权访问",
        ));
    }

    let max_single = (st.cfg.upload_max_bytes as i64).clamp(
        25 * 1024 * 1024,
        super::host_attachments::MAX_HOST_ATTACHMENT_BYTES as i64,
    );
    let mut total_size: i64 = 0;
    let mut has_image = false;
    for (_, size, mime) in rows {
        if size < 0 || size > max_single {
            return Err(AppError::bad_request("attachment exceeds size limit"));
        }
        if mime.trim().to_ascii_lowercase().starts_with("image/") {
            has_image = true;
        }
        total_size = total_size.saturating_add(size);
    }
    if total_size > MAX_TOTAL_ATTACHMENTS_BYTES {
        return Err(AppError::bad_request(
            "total attachment size exceeds 100 MB limit",
        ));
    }
    Ok(super::harness_select::AttachmentHints {
        has_any: true,
        has_image,
    })
}

pub(crate) async fn load_visible_attachments_map<'e, E>(
    executor: E,
    owner_id: Uuid,
    attachment_ids: &[Uuid],
) -> AppResult<HashMap<Uuid, (String, String, i64)>>
where
    E: PgExecutor<'e>,
{
    if attachment_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, (Uuid, String, String, i64)>(
        "SELECT a.id, a.file_name, a.mime, a.size
           FROM attachments a
           JOIN memberships m ON m.conversation_id = a.conv_id AND m.user_id = $2
          WHERE a.id = ANY($1)
            AND a.recalled_at IS NULL
            AND NOT EXISTS (
                SELECT 1 FROM messages dm
                 WHERE dm.attachment_id = a.id
                   AND dm.deleted_at IS NOT NULL
            )
            AND (
                a.uploader_id = $2
                OR a.record_message_id IS NOT NULL
                OR EXISTS (
                    SELECT 1 FROM messages msg
                     WHERE msg.attachment_id = a.id
                       AND msg.conversation_id = a.conv_id
                       AND msg.deleted_at IS NULL
                )
                OR EXISTS (
                    SELECT 1 FROM agent_artifacts aa
                     WHERE aa.attachment_id = a.id
                       AND aa.owner_id = $2
                       AND aa.message_id IS NULL
                )
            )",
    )
    .bind(attachment_ids)
    .bind(owner_id)
    .fetch_all(executor)
    .await?;

    Ok(rows
        .into_iter()
        .map(|(id, name, mime, size)| (id, (name, mime, size)))
        .collect())
}

pub(crate) fn event_row_to_view(row: EventRow) -> TaskEventView {
    TaskEventView {
        id: row.id,
        task_id: row.task_id,
        operation_id: row.operation_id,
        host_id: row.host_id,
        external_event_id: row.external_event_id,
        kind: row.kind,
        native_session_id: row.native_session_id,
        native_turn_id: row.native_turn_id,
        summary: row.summary,
        content: row.content,
        artifacts: row.artifacts_json,
        payload: row.payload_json,
        input_id: row.input_id,
        reply_message_id: row.reply_message_id,
        occurred_at: row.occurred_at,
        created_at: row.created_at,
    }
}

pub(crate) async fn load_task_view_in_tx(
    st: &SharedState,
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    task_id: Uuid,
) -> AppResult<TaskView> {
    let task_row = sqlx::query_as::<_, TaskRow>(
        "SELECT t.id, t.owner_id, t.dm_id, t.host_id, t.host_name,
                h.name AS live_host_name, h.online AS db_host_online,
                t.task_kind, t.executor, t.project_id, t.project_name,
                t.native_project_id, t.work_dir, t.native_session_id,
                t.title, t.status, t.cancel_requested, t.approval_policy,
                t.source_input_id, t.source_message_id, t.reply_message_id,
                t.result_summary, t.result_json, t.last_event_id,
                t.created_at, t.updated_at
           FROM agent_tasks t
           LEFT JOIN acp_hosts h ON h.id = t.host_id
          WHERE t.id = $1 AND t.owner_id = $2",
    )
    .bind(task_id)
    .bind(owner_id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| AppError::not_found("task not found"))?;

    let op_sql = format!(
        "SELECT {OP_ROW_COLUMNS}
           FROM agent_operations
          WHERE task_id = $1 AND owner_id = $2
          ORDER BY seq ASC"
    );
    let op_rows = sqlx::query_as::<_, OpRow>(&op_sql)
        .bind(task_id)
        .bind(owner_id)
        .fetch_all(&mut **tx)
        .await?;

    let ev_rows = sqlx::query_as::<_, EventRow>(
        "SELECT id, owner_id, task_id, operation_id, host_id, external_event_id,
                kind, native_session_id, native_turn_id, summary, content,
                artifacts_json, payload_json, content_hash, input_id,
                reply_message_id, occurred_at, created_at
           FROM agent_events
          WHERE task_id = $1 AND owner_id = $2
          ORDER BY created_at ASC",
    )
    .bind(task_id)
    .bind(owner_id)
    .fetch_all(&mut **tx)
    .await?;

    let all_att_ids = visibility::collect_attachment_ids_from_rows(&op_rows, &ev_rows);
    let visible_atts = load_visible_attachments_map(&mut **tx, owner_id, &all_att_ids).await?;

    // 检查所有关联 source_message_id 的撤回态，确保任务与事件视图统一执行读时可见性过滤。
    let mut source_msg_ids: Vec<Uuid> =
        op_rows.iter().filter_map(|o| o.source_message_id).collect();
    if let Some(tid_src) = task_row.source_message_id {
        source_msg_ids.push(tid_src);
    }
    source_msg_ids.sort_unstable();
    source_msg_ids.dedup();
    let recalled_msgs = visibility::load_recalled_message_ids(&mut **tx, &source_msg_ids).await?;

    let (reconcile_msg_ids, reconcile_seqs) = visibility::collect_offline_reconcile_refs(&ev_rows);
    let (recalled_dm_ids, recalled_dm_seqs) = visibility::load_recalled_dm_messages(
        &mut **tx,
        task_row.dm_id,
        &reconcile_msg_ids,
        &reconcile_seqs,
    )
    .await?;

    let task_artifacts = artifacts::load_task_artifacts(&mut **tx, owner_id, task_id, true).await?;

    Ok(assemble_task_view(
        st,
        task_row,
        op_rows,
        ev_rows,
        &visible_atts,
        &recalled_msgs,
        &recalled_dm_ids,
        &recalled_dm_seqs,
        task_artifacts,
    ))
}

#[allow(clippy::too_many_arguments)]
fn assemble_task_view(
    st: &SharedState,
    t: TaskRow,
    op_rows: Vec<OpRow>,
    ev_rows: Vec<EventRow>,
    visible_atts: &HashMap<Uuid, (String, String, i64)>,
    recalled_msgs: &HashSet<Uuid>,
    recalled_dm_ids: &HashSet<Uuid>,
    recalled_dm_seqs: &HashSet<i64>,
    task_artifacts: Vec<TaskArtifactView>,
) -> TaskView {
    let live_online = st.acp_hosts.contains_key(&t.host_id);
    let host_online = t.db_host_online.unwrap_or(false) && live_online;
    let host_name = t
        .live_host_name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(t.host_name);
    let task_source_recalled = t
        .source_message_id
        .is_some_and(|mid| recalled_msgs.contains(&mid));

    let mut operations = Vec::with_capacity(op_rows.len());
    let mut op_ctxs =
        HashMap::<Uuid, visibility::OpVisibilityContext>::with_capacity(op_rows.len());
    let mut op_source_msg_ids = HashMap::<Uuid, Option<Uuid>>::with_capacity(op_rows.len());
    for o in op_rows {
        let op_src_msg_id = o.source_message_id;
        let src_recalled = op_src_msg_id.map_or(task_source_recalled, |mid| recalled_msgs.contains(&mid));
        let (view, ctx) = visibility::sanitize_operation_view(o, src_recalled, visible_atts);
        op_source_msg_ids.insert(view.id, op_src_msg_id);
        op_ctxs.insert(view.id, ctx);
        operations.push(view);
    }

    let visible_artifact_att_ids: HashSet<Uuid> = task_artifacts
        .iter()
        .filter(|a| a.available)
        .map(|a| a.attachment_id)
        .collect();
    let ev_op_by_id: HashMap<Uuid, Option<Uuid>> =
        ev_rows.iter().map(|e| (e.id, e.operation_id)).collect();
    let events: Vec<TaskEventView> = ev_rows
        .into_iter()
        .map(|e| {
            let op_ctx = e.operation_id.and_then(|oid| op_ctxs.get(&oid));
            let op_src_missing = e
                .operation_id
                .and_then(|oid| op_source_msg_ids.get(&oid))
                .is_none_or(|m| m.is_none());
            let reconcile_source_recalled =
                op_ctx.is_some_and(|c| c.source_recalled) || (op_src_missing && task_source_recalled);
            visibility::sanitize_event_view_with_recalled_excerpts(
                e,
                op_ctx,
                reconcile_source_recalled,
                visible_atts,
                &visible_artifact_att_ids,
                recalled_dm_ids,
                recalled_dm_seqs,
            )
        })
        .collect();
    let last_event = t
        .last_event_id
        .and_then(|eid| events.iter().find(|e| e.id == eid).cloned())
        .or_else(|| events.last().cloned());
    let title = if task_source_recalled {
        visibility::RECALLED_SOURCE_TITLE.to_string()
    } else {
        t.title
    };
    let result_op_ctx = t
        .result_json
        .as_ref()
        .and_then(|v| v.get("event_id"))
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s.trim()).ok())
        .and_then(|eid| ev_op_by_id.get(&eid).copied().flatten())
        .and_then(|oid| op_ctxs.get(&oid));
    let fallback_task_ctx = visibility::OpVisibilityContext {
        source_recalled: task_source_recalled,
        ..Default::default()
    };
    let result = visibility::sanitize_stored_result_json(
        t.result_json,
        result_op_ctx.or(Some(&fallback_task_ctx)),
        visible_atts,
    );

    TaskView {
        id: t.id,
        owner_id: t.owner_id,
        dm_id: t.dm_id,
        host_id: t.host_id,
        host_name,
        host_online,
        task_kind: t.task_kind,
        executor: t.executor,
        project_id: t.project_id,
        project_name: t.project_name,
        native_project_id: t.native_project_id,
        work_dir: t.work_dir,
        native_session_id: t.native_session_id,
        title,
        status: t.status,
        cancel_requested: t.cancel_requested,
        approval_policy: t.approval_policy,
        source_input_id: t.source_input_id,
        source_message_id: t.source_message_id,
        reply_message_id: t.reply_message_id,
        result_summary: t.result_summary,
        result,
        last_event,
        artifacts: task_artifacts,
        operations,
        events,
        created_at: t.created_at,
        updated_at: t.updated_at,
    }
}

pub(crate) async fn load_owner_snapshot_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    host_id: Uuid,
    owner_id: Uuid,
) -> AppResult<SnapshotRow> {
    let row = sqlx::query_as::<_, SnapshotRow>(
        "SELECT local_tools_enabled, approval_mode, default_harness,
                harnesses_json, projects_json, capabilities_json
           FROM agent_host_snapshots
          WHERE host_id = $1 AND user_id = $2",
    )
    .bind(host_id)
    .bind(owner_id)
    .fetch_optional(&mut **tx)
    .await?;

    Ok(row.unwrap_or(SnapshotRow {
        local_tools_enabled: false,
        approval_mode: "auto_read".to_string(),
        default_harness: "auto".to_string(),
        harnesses_json: json!([]),
        projects_json: json!([]),
        capabilities_json: json!({}),
    }))
}

pub(crate) fn harness_enabled_in_snapshot(harnesses: &Value, executor: &str) -> bool {
    harnesses.as_array().is_some_and(|arr| {
        arr.iter().any(|h| {
            h.get("id").and_then(Value::as_str) == Some(executor)
                && h.get("enabled").and_then(Value::as_bool) == Some(true)
        })
    })
}

struct ResolvedHarnessTarget {
    project: Option<SnapshotProject>,
    project_id: Option<String>,
    project_name: Option<String>,
    native_project_id: Option<String>,
    work_dir: String,
}

#[derive(Clone)]
pub(crate) struct SnapshotProject {
    pub id: String,
    pub name: String,
    pub directories: Vec<String>,
    pub native_harness: Option<String>,
    pub native_project_id: Option<String>,
    pub preferred_harness: Option<String>,
}

fn parse_snapshot_projects(projects_json: &Value) -> Vec<SnapshotProject> {
    let Some(arr) = projects_json.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for p in arr {
        let id = p
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let name = p
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let directories = p
            .get("directories")
            .and_then(Value::as_array)
            .map(|ds| {
                ds.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let native_harness = p
            .get("native_harness")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let native_project_id = p
            .get("native_project_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let preferred_harness = p
            .get("preferred_harness")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        out.push(SnapshotProject {
            id,
            name,
            directories,
            native_harness,
            native_project_id,
            preferred_harness,
        });
    }
    out
}

fn resolve_harness_target(
    snapshot: &SnapshotRow,
    explicit_executor: Option<&str>,
    req_project_id: Option<&str>,
    req_work_dir: Option<&str>,
) -> AppResult<ResolvedHarnessTarget> {
    let projects = parse_snapshot_projects(&snapshot.projects_json);
    let allowed_roots = devices::extract_allowed_roots(&snapshot.capabilities_json);

    if let Some(pid) = req_project_id.map(str::trim).filter(|s| !s.is_empty()) {
        let mut matches: Vec<&SnapshotProject> = projects
            .iter()
            .filter(|p| p.id == pid || p.native_project_id.as_deref() == Some(pid))
            .collect();
        if matches.len() > 1 {
            if let Some(ex) = explicit_executor {
                matches.retain(|p| {
                    p.native_harness.is_none() || p.native_harness.as_deref() == Some(ex)
                });
            }
        }
        if matches.is_empty() {
            return Err(AppError::coded(
                StatusCode::NOT_FOUND,
                "project_not_found",
                format!("目标宿主上未找到已授权项目 {pid}"),
            ));
        }
        if matches.len() > 1 {
            let names: Vec<String> = matches
                .iter()
                .map(|p| format!("{} (id={})", p.name, p.id))
                .collect();
            return Err(AppError::coded(
                StatusCode::CONFLICT,
                "ambiguous_project",
                format!(
                    "匹配到多个项目，请向主人确认具体项目：{}",
                    names.join(" / ")
                ),
            ));
        }
        let proj = matches[0];
        if let (Some(ex), Some(ref nh)) = (explicit_executor, &proj.native_harness) {
            if nh != ex {
                return Err(AppError::coded(
                    StatusCode::BAD_REQUEST,
                    "harness_project_mismatch",
                    format!("项目 {} 属于原生入口 {}，不能与 {} 混用", proj.name, nh, ex),
                ));
            }
        }
        let work_dir = match req_work_dir.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw_wd) => {
                let (display, key) = normalize_host_path_key(raw_wd)?;
                if !proj.directories.is_empty() && !path_within_any_root(&key, &proj.directories) {
                    return Err(AppError::coded(
                        StatusCode::FORBIDDEN,
                        "path_outside_authorized_dirs",
                        "指定工作目录不在目标项目的已授权目录范围内",
                    ));
                }
                display
            }
            None => proj
                .directories
                .first()
                .map(|d| normalize_host_path_key(d).map(|(disp, _)| disp))
                .transpose()?
                .unwrap_or_default(),
        };
        return Ok(ResolvedHarnessTarget {
            project: Some(proj.clone()),
            project_id: (!proj.id.is_empty()).then(|| proj.id.clone()),
            project_name: (!proj.name.is_empty()).then(|| proj.name.clone()),
            native_project_id: proj.native_project_id.clone(),
            work_dir,
        });
    }

    let raw_wd = req_work_dir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AppError::coded(
                StatusCode::BAD_REQUEST,
                "project_or_dir_required",
                "新建 Harness 任务必须指定 project_id 或 work_dir",
            )
        })?;
    let (display_wd, wd_key) = normalize_host_path_key(raw_wd)?;

    let matching_projects: Vec<&SnapshotProject> = projects
        .iter()
        .filter(|p| {
            let harness_ok = match explicit_executor {
                Some(ex) => p.native_harness.is_none() || p.native_harness.as_deref() == Some(ex),
                None => true,
            };
            harness_ok && path_within_any_root(&wd_key, &p.directories)
        })
        .collect();

    if matching_projects.len() > 1 {
        let names: Vec<String> = matching_projects
            .iter()
            .map(|p| {
                let nid = p.native_project_id.as_deref().unwrap_or(&p.id);
                format!("{} (project_id={}, native={})", p.name, p.id, nid)
            })
            .collect();
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "ambiguous_project",
            format!(
                "该目录对应多个项目，请指定明确 project_id 或向主人澄清：{}",
                names.join(" / ")
            ),
        ));
    }
    if let Some(proj) = matching_projects.first() {
        return Ok(ResolvedHarnessTarget {
            project: Some((*proj).clone()),
            project_id: (!proj.id.is_empty()).then(|| proj.id.clone()),
            project_name: (!proj.name.is_empty()).then(|| proj.name.clone()),
            native_project_id: proj.native_project_id.clone(),
            work_dir: display_wd,
        });
    }

    if path_within_any_root(&wd_key, &allowed_roots) {
        return Ok(ResolvedHarnessTarget {
            project: None,
            project_id: None,
            project_name: None,
            native_project_id: None,
            work_dir: display_wd,
        });
    }

    Err(AppError::coded(
        StatusCode::FORBIDDEN,
        "path_outside_authorized_dirs",
        "目标工作目录不在当前主人的已授权项目或目录范围内",
    ))
}

pub(crate) struct ValidatedLocalTool {
    pub(crate) work_dir: String,
    pub(crate) params: Value,
    pub(crate) default_instruction: String,
    pub(crate) status: &'static str,
    pub(crate) approval_required: bool,
}

pub(crate) fn validate_local_tool_request(
    snapshot: &SnapshotRow,
    executor: &str,
    raw_args: Option<Value>,
    strict_new_limits: bool,
) -> AppResult<ValidatedLocalTool> {
    if !snapshot.local_tools_enabled {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "local_tools_disabled",
            "目标宿主未开启「允许个人 Agent 控制本机」",
        ));
    }
    let authorized_roots = devices::extract_authorized_direct_roots(
        &snapshot.capabilities_json,
        &snapshot.projects_json,
    );
    if authorized_roots.is_empty() {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "no_authorized_directories",
            "目标宿主尚未配置本机显式授权目录",
        ));
    }

    let obj = match raw_args {
        Some(Value::Object(m)) => m,
        _ => {
            return Err(AppError::bad_request(
                "local_tool requires a JSON object in tool_args",
            ))
        }
    };

    let allowlist: &[&str] = match executor {
        "list_dir" => &["path", "max_depth", "max_entries"],
        "read_file" => &["path", "start_line", "end_line"],
        "write_file" => &["path", "content", "create_dirs"],
        "run_command" => &["command", "cwd", "timeout_secs"],
        _ => return Err(AppError::bad_request("unsupported local tool")),
    };
    for k in obj.keys() {
        if !allowlist.contains(&k.as_str()) {
            return Err(AppError::coded(
                StatusCode::BAD_REQUEST,
                "untrusted_tool_arg",
                format!("不允许向直接工具传入非白名单参数：{k}"),
            ));
        }
    }

    let mut clean = Map::new();
    let (work_dir, default_instruction) = match executor {
        "list_dir" => {
            let raw_path = obj
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::bad_request("list_dir requires path"))?;
            let (display, key) = normalize_host_path_key(raw_path)?;
            check_direct_path_allowed(&key, &authorized_roots)?;
            clean.insert("path".into(), json!(display));
            if let Some(v) = obj.get("max_depth") {
                let limit = if strict_new_limits { 4 } else { 10 };
                let n = v
                    .as_i64()
                    .filter(|&n| (1..=limit).contains(&n))
                    .ok_or_else(|| {
                        AppError::bad_request(format!("max_depth must be 1..={limit}"))
                    })?;
                clean.insert("max_depth".into(), json!(n));
            }
            if let Some(v) = obj.get("max_entries") {
                let limit = if strict_new_limits { 300 } else { 500 };
                let n = v
                    .as_i64()
                    .filter(|&n| (1..=limit).contains(&n))
                    .ok_or_else(|| {
                        AppError::bad_request(format!("max_entries must be 1..={limit}"))
                    })?;
                clean.insert("max_entries".into(), json!(n));
            }
            let instr = format!("list_dir {display}");
            (display, instr)
        }
        "read_file" => {
            let raw_path = obj
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::bad_request("read_file requires path"))?;
            let (display, key) = normalize_host_path_key(raw_path)?;
            check_direct_path_allowed(&key, &authorized_roots)?;
            clean.insert("path".into(), json!(display));
            let mut start_val = None;
            if let Some(v) = obj.get("start_line") {
                let n = v
                    .as_i64()
                    .filter(|&n| n >= 1)
                    .ok_or_else(|| AppError::bad_request("start_line must be >= 1"))?;
                start_val = Some(n);
                clean.insert("start_line".into(), json!(n));
            }
            if let Some(v) = obj.get("end_line") {
                let n = v
                    .as_i64()
                    .filter(|&n| n >= start_val.unwrap_or(1))
                    .ok_or_else(|| AppError::bad_request("end_line must be >= start_line"))?;
                clean.insert("end_line".into(), json!(n));
            }
            let instr = format!("read_file {display}");
            (display, instr)
        }
        "write_file" => {
            let raw_path = obj
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::bad_request("write_file requires path"))?;
            let (display, key) = normalize_host_path_key(raw_path)?;
            check_direct_path_allowed(&key, &authorized_roots)?;
            let content = obj
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::bad_request("write_file requires string content"))?;
            if content.len() > MAX_WRITE_FILE_CONTENT_BYTES {
                return Err(AppError::bad_request("write_file content exceeds 128 KiB"));
            }
            clean.insert("path".into(), json!(display));
            clean.insert("content".into(), json!(content));
            if let Some(v) = obj.get("create_dirs") {
                let b = v
                    .as_bool()
                    .ok_or_else(|| AppError::bad_request("create_dirs must be boolean"))?;
                clean.insert("create_dirs".into(), json!(b));
            }
            let instr = format!("write_file {display} ({} bytes)", content.len());
            (display, instr)
        }
        "run_command" => {
            let command = obj
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::bad_request("run_command requires command"))?;
            if command.chars().count() > MAX_COMMAND_CHARS {
                return Err(AppError::bad_request("command exceeds 8000 chars"));
            }
            let raw_cwd = obj
                .get("cwd")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::bad_request("run_command requires cwd"))?;
            let (display_cwd, cwd_key) = normalize_host_path_key(raw_cwd)?;
            check_direct_path_allowed(&cwd_key, &authorized_roots)?;
            clean.insert("command".into(), json!(command));
            clean.insert("cwd".into(), json!(display_cwd));
            if let Some(v) = obj.get("timeout_secs") {
                let n = v
                    .as_i64()
                    .filter(|&n| (1..=300).contains(&n))
                    .ok_or_else(|| AppError::bad_request("timeout_secs must be 1..=300"))?;
                clean.insert("timeout_secs".into(), json!(n));
            }
            let instr = format!("run_command in {display_cwd}: {command}");
            (display_cwd, instr)
        }
        _ => unreachable!(),
    };

    let params = Value::Object(clean);
    if serde_json::to_vec(&params)
        .map(|v| v.len())
        .unwrap_or(usize::MAX)
        > MAX_PARAMS_JSON_BYTES
    {
        return Err(AppError::bad_request("tool_args exceeds max size"));
    }

    let approval_required = match snapshot.approval_mode.as_str() {
        "allow_all" => false,
        "auto_read" => !matches!(executor, "list_dir" | "read_file"),
        _ => true, // "ask" 或任何未知值默认由主人审批
    };
    let status = if approval_required {
        "waiting"
    } else {
        "queued"
    };

    Ok(ValidatedLocalTool {
        work_dir,
        params,
        default_instruction,
        status,
        approval_required,
    })
}

pub(crate) fn check_direct_path_allowed(
    target_key: &str,
    authorized_roots: &[String],
) -> AppResult<()> {
    if is_sensitive_host_path(target_key) {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "sensitive_path",
            "拒绝访问敏感凭证或受保护路径",
        ));
    }
    if !path_within_any_root(target_key, authorized_roots) {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "path_outside_authorized_dirs",
            "目标路径不在本机显式授权目录范围内",
        ));
    }
    Ok(())
}

pub(crate) fn is_verbatim_params(params: &Value) -> bool {
    params
        .as_object()
        .and_then(|m| m.get("verbatim"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn normalize_instruction(
    raw: Option<&str>,
    verbatim: bool,
    missing_msg: &str,
) -> AppResult<String> {
    let s = raw.ok_or_else(|| AppError::bad_request(missing_msg))?;
    if s.trim().is_empty() {
        return Err(AppError::bad_request(missing_msg));
    }
    let effective = if verbatim { s } else { s.trim() };
    if effective.chars().count() > MAX_INSTRUCTION_CHARS {
        return Err(AppError::bad_request("instruction exceeds 32000 chars"));
    }
    Ok(effective.to_string())
}

fn compute_operate_request_hash(req: &OperateTaskReq, dedup_atts: &[Uuid]) -> String {
    let instruction = if req.verbatim {
        req.instruction.as_deref()
    } else {
        req.instruction.as_deref().map(str::trim)
    };
    let payload = json!({
        "kind": req.kind.trim(),
        "task_id": req.task_id,
        "task_kind": req.task_kind.as_deref().map(str::trim),
        "host_id": req.host_id,
        "executor": req.executor.as_deref().map(str::trim),
        "project_id": req.project_id.as_deref().map(str::trim),
        "work_dir": req.work_dir.as_deref().map(str::trim),
        "title": req.title.as_deref().map(str::trim),
        "instruction": instruction,
        "tool_args": req.tool_args,
        "attachment_ids": dedup_atts,
        "verbatim": req.verbatim,
        "target_op_id": req.target_op_id,
        "reason": req.reason.as_deref().map(str::trim),
    });
    sha256_hex_json(&payload)
}

async fn check_op_idempotency_in_tx(
    st: &SharedState,
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    task_id: Uuid,
    op_id: Uuid,
    kind: &str,
    request_hash: &str,
) -> AppResult<Option<OperateTaskResp>> {
    let existing = sqlx::query_as::<_, (Uuid, Uuid, String, String)>(
        "SELECT owner_id, task_id, kind, request_hash
           FROM agent_operations
          WHERE id = $1
          FOR UPDATE",
    )
    .bind(op_id)
    .fetch_optional(&mut **tx)
    .await?;

    let Some((ex_owner, ex_task, ex_kind, ex_hash)) = existing else {
        return Ok(None);
    };
    if ex_owner != owner_id || ex_task != task_id || ex_kind != kind || ex_hash != request_hash {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "operation_conflict",
            "operation_id 已存在但参数或归属不一致",
        ));
    }
    let task = load_task_view_in_tx(st, tx, owner_id, ex_task).await?;
    let operation = task
        .operations
        .iter()
        .find(|o| o.id == op_id)
        .cloned()
        .ok_or_else(|| AppError::internal("replayed operation missing from task"))?;
    Ok(Some(OperateTaskResp {
        task,
        operation,
        replayed: true,
    }))
}

async fn resolve_active_owner_source_message_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    dm_id: Uuid,
    source_kind: &str,
    input_message_id: Option<Uuid>,
    batch_id: Option<Uuid>,
    requested_source_message_id: Option<Uuid>,
) -> AppResult<Option<Uuid>> {
    if source_kind == "device_event" {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "device_event_side_effects_forbidden",
            "设备事件仅作上下文汇报，不能在未经主人新授权的情况下产生设备副作用",
        ));
    }

    let active_msg_ids: Vec<Uuid> = if source_kind == "batch" {
        if let Some(bid) = batch_id {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT m.id
                   FROM agent_input_batch_items bi
                   JOIN messages m ON m.id = bi.message_id
                  WHERE bi.batch_id = $1
                    AND m.conversation_id = $2
                    AND m.sender_id = $3
                    AND m.deleted_at IS NULL
                  ORDER BY bi.item_index ASC",
            )
            .bind(bid)
            .bind(dm_id)
            .bind(owner_id)
            .fetch_all(&mut **tx)
            .await?
        } else {
            Vec::new()
        }
    } else if let Some(mid) = input_message_id {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM messages
              WHERE id = $1 AND conversation_id = $2 AND sender_id = $3 AND deleted_at IS NULL",
        )
        .bind(mid)
        .bind(dm_id)
        .bind(owner_id)
        .fetch_all(&mut **tx)
        .await?
    } else {
        Vec::new()
    };

    if active_msg_ids.is_empty() {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "input_recalled",
            "主人原消息已撤回，禁止继续产生设备副作用",
        ));
    }

    if let Some(req_mid) = requested_source_message_id {
        if active_msg_ids.contains(&req_mid) {
            return Ok(Some(req_mid));
        }
        return Err(AppError::bad_request(
            "source_message_id does not belong to this active input",
        ));
    }

    Ok(active_msg_ids.last().copied())
}

// ---------- Internal Transactional Operate ----------

/// 内部工作接口 `POST /internal/agent/inputs/{input_id}/tasks/operate`：
/// 在单事务内以与 `finish` 相同的租约、版本、实例、restore_epoch 与授权校验持久化任务操作。
pub(crate) async fn operate_task_for_lease(
    st: &SharedState,
    input_id: Uuid,
    lease_token: &str,
    req: OperateTaskReq,
) -> AppResult<OperateTaskResp> {
    let kind = req.kind.trim();
    if !matches!(kind, "create" | "append" | "cancel") {
        return Err(AppError::bad_request(
            "kind must be create, append, or cancel",
        ));
    }
    let dedup_atts = dedupe_attachment_ids(&req.attachment_ids)?;
    let request_hash = compute_operate_request_hash(&req, &dedup_atts);
    let token_hash = worker::hash_lease_token(lease_token);

    let (owner_id, dm_id) =
        sqlx::query_as::<_, (Uuid, Uuid)>("SELECT owner_id, dm_id FROM agent_inputs WHERE id = $1")
            .bind(input_id)
            .fetch_optional(&st.pool)
            .await?
            .ok_or_else(|| AppError::not_found("input not found"))?;

    let mut tx = st.pool.begin().await?;
    // 统一锁序：conversations(dm_id) -> personal_agents(owner_id) -> agent_inputs(id) -> agent_tasks -> agent_operations
    sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await?;

    let row = sqlx::query_as::<_, LeaseOperateRow>(
        "SELECT i.id AS input_id, i.owner_id, pa.agent_user_id, pa.dm_id,
                pa.enabled, (ou.disabled_at IS NOT NULL) AS owner_disabled,
                (au.disabled_at IS NOT NULL) AS agent_disabled,
                pa.history_version, pa.default_harness,
                i.status, i.claim_token_hash, i.claim_instance_id,
                i.claim_restore_epoch, i.claim_history_version,
                (i.lease_expires_at IS NOT NULL AND i.lease_expires_at > now()) AS lease_live,
                i.attempt_count,
                i.source_kind, i.source_key, i.message_id, i.batch_id
           FROM personal_agents pa
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
           JOIN agent_inputs i ON i.owner_id = pa.owner_id AND i.id = $2
          WHERE pa.owner_id = $1
            FOR UPDATE OF pa, i",
    )
    .bind(owner_id)
    .bind(input_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("input not found"))?;

    let lease_ctx = worker::check_active_lease_row(st, &row.lease, &token_hash)?;
    if let Some(base_ver) = req.base_history_version {
        if base_ver != lease_ctx.history_version {
            return Err(AppError::coded(
                StatusCode::CONFLICT,
                "history_version_conflict",
                "base_history_version does not match current history_version",
            ));
        }
    }

    // 只有可执行的主人请求（message/batch 且未全部撤回）才能产生设备副作用。
    let source_message_id = resolve_active_owner_source_message_in_tx(
        &mut tx,
        owner_id,
        dm_id,
        &row.source_kind,
        row.message_id,
        row.batch_id,
        req.source_message_id,
    )
    .await?;

    // 幂等重放与冲突检测：同 op_id 同参直接返回既有结果，异参/跨任务/跨用户 409。
    if let Some(replayed) = check_op_idempotency_in_tx(
        st,
        &mut tx,
        owner_id,
        req.task_id,
        req.op_id,
        kind,
        &request_hash,
    )
    .await?
    {
        tx.rollback().await?;
        return Ok(replayed);
    }

    let resp = match kind {
        "create" => {
            apply_create_in_tx(
                st,
                &mut tx,
                owner_id,
                dm_id,
                input_id,
                source_message_id,
                &row.default_harness,
                &req,
                &dedup_atts,
                &request_hash,
            )
            .await?
        }
        "append" => {
            apply_append_in_tx(
                st,
                &mut tx,
                owner_id,
                input_id,
                source_message_id,
                &req,
                &dedup_atts,
                &request_hash,
            )
            .await?
        }
        "cancel" => {
            if req.host_id.is_some()
                || req.task_kind.is_some()
                || req.executor.is_some()
                || req.project_id.is_some()
                || req.work_dir.is_some()
                || req.instruction.is_some()
                || req.tool_args.is_some()
                || !dedup_atts.is_empty()
            {
                return Err(AppError::bad_request(
                    "cancel operation must not include create/append parameters",
                ));
            }
            apply_cancel_in_tx(
                st,
                &mut tx,
                owner_id,
                req.task_id,
                req.op_id,
                Some(input_id),
                source_message_id,
                req.target_op_id,
                req.reason.as_deref(),
                &request_hash,
                true,
            )
            .await?
        }
        _ => unreachable!(),
    };

    tx.commit().await?;
    api::notify(st, &[owner_id], "personal_agent");
    st.pa_dispatch_wake.notify_one();
    Ok(resp)
}

#[allow(clippy::too_many_arguments)]
async fn apply_create_in_tx(
    st: &SharedState,
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    dm_id: Uuid,
    input_id: Uuid,
    source_message_id: Option<Uuid>,
    owner_default_harness: &str,
    req: &OperateTaskReq,
    dedup_atts: &[Uuid],
    request_hash: &str,
) -> AppResult<OperateTaskResp> {
    if req.target_op_id.is_some() || req.reason.is_some() {
        return Err(AppError::bad_request(
            "create operation must not include cancel parameters",
        ));
    }
    let exists =
        sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM agent_tasks WHERE id = $1)")
            .bind(req.task_id)
            .fetch_one(&mut **tx)
            .await?;
    if exists {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "task_conflict",
            "task_id already exists",
        ));
    }

    let task_kind = req.task_kind.as_deref().map(str::trim).ok_or_else(|| {
        AppError::bad_request("create requires task_kind (harness or local_tool)")
    })?;
    let host_id = req
        .host_id
        .ok_or_else(|| AppError::bad_request("create requires host_id"))?;

    let (_role, host_name, _grants_version) =
        devices::require_paired_host_operator_in_tx(tx, owner_id, host_id).await?;
    let snapshot = load_owner_snapshot_in_tx(tx, host_id, owner_id).await?;
    let att_hints = validate_attachments_in_tx(st, tx, owner_id, dedup_atts).await?;

    let (
        resolved_executor,
        tool_name,
        project_id,
        project_name,
        native_project_id,
        work_dir,
        instruction,
        params_json,
        status,
        approval_required,
    ) = match task_kind {
        "harness" => {
            if req.tool_args.is_some() {
                return Err(AppError::bad_request(
                    "harness task must not supply local tool_args",
                ));
            }
            let explicit_executor = req
                .executor
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "auto");
            if let Some(ex) = explicit_executor {
                if !HARNESS_EXECUTORS.contains(&ex) {
                    return Err(AppError::bad_request(format!(
                        "unsupported harness executor: {ex}"
                    )));
                }
            }
            let target = resolve_harness_target(
                &snapshot,
                explicit_executor,
                req.project_id.as_deref(),
                req.work_dir.as_deref(),
            )?;
            let selected = super::harness_select::select_harness_for_new_task(
                explicit_executor,
                target.project.as_ref(),
                &snapshot,
                owner_default_harness,
                att_hints,
            )?;
            let instr = normalize_instruction(
                req.instruction.as_deref(),
                req.verbatim,
                "harness task requires instruction",
            )?;
            let mut params = Map::new();
            if req.verbatim {
                params.insert("verbatim".into(), json!(true));
            }
            if selected.source != "explicit" {
                params.insert("harness_selection_source".into(), json!(selected.source));
            }
            (
                selected.executor,
                "harness_create",
                target.project_id,
                target.project_name,
                target.native_project_id,
                target.work_dir,
                instr,
                Value::Object(params),
                "queued",
                false,
            )
        }
        "local_tool" => {
            let executor = req
                .executor
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::bad_request("create requires executor"))?;
            if !LOCAL_TOOL_EXECUTORS.contains(&executor) {
                return Err(AppError::bad_request(format!(
                    "unsupported local_tool executor: {executor}"
                )));
            }
            if !dedup_atts.is_empty() {
                return Err(AppError::bad_request(
                    "direct local_tool does not accept chat attachments",
                ));
            }
            let validated =
                validate_local_tool_request(&snapshot, executor, req.tool_args.clone(), true)?;
            let instr = match req.instruction.as_deref() {
                Some(raw) if !raw.trim().is_empty() => {
                    normalize_instruction(Some(raw), req.verbatim, "instruction is required")?
                }
                _ => validated.default_instruction,
            };
            (
                executor.to_string(),
                executor,
                None,
                None,
                None,
                validated.work_dir,
                instr,
                validated.params,
                validated.status,
                validated.approval_required,
            )
        }
        _ => {
            return Err(AppError::bad_request(
                "task_kind must be harness or local_tool",
            ))
        }
    };

    let title = derive_title(req.title.as_deref(), &instruction)?;
    let queued_while_offline = !is_host_online_for_pa(st, host_id, owner_id);
    let approval_id = approval_required.then(Uuid::new_v4);
    let approval_status = approval_required.then_some("pending");

    sqlx::query(
        "INSERT INTO agent_tasks
             (id, owner_id, dm_id, host_id, host_name, task_kind, executor,
              project_id, project_name, native_project_id, work_dir, title,
              status, cancel_requested, approval_policy, source_input_id, source_message_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, false, 'owner', $14, $15)",
    )
    .bind(req.task_id)
    .bind(owner_id)
    .bind(dm_id)
    .bind(host_id)
    .bind(&host_name)
    .bind(task_kind)
    .bind(&resolved_executor)
    .bind(&project_id)
    .bind(&project_name)
    .bind(&native_project_id)
    .bind(&work_dir)
    .bind(&title)
    .bind(status)
    .bind(input_id)
    .bind(source_message_id)
    .execute(&mut **tx)
    .await?;

    sqlx::query(
        "INSERT INTO agent_operations
             (id, task_id, owner_id, seq, kind, tool_name, status, approval_required,
              queued_while_offline, approval_id, approval_status,
              input_id, source_message_id, instruction, params_json, attachment_ids, request_hash)
         VALUES ($1, $2, $3, 1, 'create', $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
    )
    .bind(req.op_id)
    .bind(req.task_id)
    .bind(owner_id)
    .bind(tool_name)
    .bind(status)
    .bind(approval_required)
    .bind(queued_while_offline)
    .bind(approval_id)
    .bind(approval_status)
    .bind(input_id)
    .bind(source_message_id)
    .bind(&instruction)
    .bind(&params_json)
    .bind(dedup_atts)
    .bind(request_hash)
    .execute(&mut **tx)
    .await?;

    let task = load_task_view_in_tx(st, tx, owner_id, req.task_id).await?;
    let operation = task
        .operations
        .iter()
        .find(|o| o.id == req.op_id)
        .cloned()
        .ok_or_else(|| AppError::internal("created operation missing"))?;
    Ok(OperateTaskResp {
        task,
        operation,
        replayed: false,
    })
}

#[allow(clippy::too_many_arguments)]
async fn apply_append_in_tx(
    st: &SharedState,
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    input_id: Uuid,
    source_message_id: Option<Uuid>,
    req: &OperateTaskReq,
    dedup_atts: &[Uuid],
    request_hash: &str,
) -> AppResult<OperateTaskResp> {
    // 补充必须锁定原会话，不能换设备、入口、项目或目录。
    if req.host_id.is_some()
        || req.task_kind.is_some()
        || req.executor.is_some()
        || req.project_id.is_some()
        || req.work_dir.is_some()
        || req.tool_args.is_some()
        || req.target_op_id.is_some()
        || req.reason.is_some()
    {
        return Err(AppError::coded(
            StatusCode::BAD_REQUEST,
            "cannot_rebind_task",
            "追加操作锁定原任务会话，不能修改宿主、入口、项目或目录",
        ));
    }

    let instr = normalize_instruction(
        req.instruction.as_deref(),
        req.verbatim,
        "append requires instruction",
    )?;

    let task_meta = sqlx::query_as::<_, (Uuid, String, String, String, Option<String>)>(
        "SELECT host_id, task_kind, executor, status, native_session_id
           FROM agent_tasks
          WHERE id = $1 AND owner_id = $2
          FOR UPDATE",
    )
    .bind(req.task_id)
    .bind(owner_id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| AppError::not_found("task not found"))?;

    let (host_id, task_kind, executor, cur_status, native_session_id) = task_meta;
    if task_kind != "harness" {
        return Err(AppError::coded(
            StatusCode::BAD_REQUEST,
            "local_tool_not_appendable",
            "直接工具任务不支持追加，请新建独立工具操作",
        ));
    }
    if native_session_id
        .as_deref()
        .is_none_or(|s| s.trim().is_empty())
    {
        let has_non_terminal_work_op = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(
                 SELECT 1
                   FROM agent_operations
                  WHERE task_id = $1
                    AND kind IN ('create', 'append')
                    AND status NOT IN ('completed', 'failed', 'canceled')
             )",
        )
        .bind(req.task_id)
        .fetch_one(&mut **tx)
        .await?;
        if !has_non_terminal_work_op {
            return Err(AppError::coded(
                StatusCode::CONFLICT,
                "missing_native_session_id",
                "原任务缺少原生会话 ID 且初始操作已结束，无法追加，请新建任务",
            ));
        }
    }

    let (_role, host_name, _grants_version) =
        devices::require_paired_host_operator_in_tx(tx, owner_id, host_id).await?;
    let snapshot = load_owner_snapshot_in_tx(tx, host_id, owner_id).await?;
    if !harness_enabled_in_snapshot(&snapshot.harnesses_json, &executor) {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "harness_disabled",
            format!("目标宿主已关闭 Harness：{executor}"),
        ));
    }
    validate_attachments_in_tx(st, tx, owner_id, dedup_atts).await?;

    let next_seq = sqlx::query_scalar::<_, i64>(
        "SELECT COALESCE(MAX(seq), 0) + 1 FROM agent_operations WHERE task_id = $1",
    )
    .bind(req.task_id)
    .fetch_one(&mut **tx)
    .await?;

    let mut params = Map::new();
    if req.verbatim {
        params.insert("verbatim".into(), json!(true));
    }
    let params_json = Value::Object(params);
    let queued_while_offline = !is_host_online_for_pa(st, host_id, owner_id);

    sqlx::query(
        "INSERT INTO agent_operations
             (id, task_id, owner_id, seq, kind, tool_name, status, approval_required,
              queued_while_offline,
              input_id, source_message_id, instruction, params_json, attachment_ids, request_hash)
         VALUES ($1, $2, $3, $4, 'append', 'harness_append', 'queued', false, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(req.op_id)
    .bind(req.task_id)
    .bind(owner_id)
    .bind(next_seq)
    .bind(queued_while_offline)
    .bind(input_id)
    .bind(source_message_id)
    .bind(instr)
    .bind(&params_json)
    .bind(dedup_atts)
    .bind(request_hash)
    .execute(&mut **tx)
    .await?;

    // 与 SDK task/store.go 一致：上一轮进入终态后继续追加重新回到 queued 并清理上一轮终态结果与取消意图；
    // 运行中/排队中则保留当前状态，并基于仍在运行的既有操作重算 cancel_requested。
    if is_terminal_status(&cur_status) {
        sqlx::query(
            "UPDATE agent_tasks
                SET host_name = $2,
                    status = 'queued',
                    cancel_requested = false,
                    result_summary = NULL,
                    result_json = NULL,
                    updated_at = now()
              WHERE id = $1",
        )
        .bind(req.task_id)
        .bind(&host_name)
        .execute(&mut **tx)
        .await?;
    } else {
        let op_sql = format!(
            "SELECT {OP_ROW_COLUMNS}
               FROM agent_operations
              WHERE task_id = $1 AND owner_id = $2
              ORDER BY seq ASC
              FOR UPDATE"
        );
        let ops = sqlx::query_as::<_, OpRow>(&op_sql)
            .bind(req.task_id)
            .bind(owner_id)
            .fetch_all(&mut **tx)
            .await?;
        let next_cancel_requested = has_pending_cancel_on_active_ops(&ops);
        sqlx::query(
            "UPDATE agent_tasks
                SET host_name = $2,
                    cancel_requested = $3,
                    updated_at = now()
              WHERE id = $1",
        )
        .bind(req.task_id)
        .bind(&host_name)
        .bind(next_cancel_requested)
        .execute(&mut **tx)
        .await?;
    }

    let task = load_task_view_in_tx(st, tx, owner_id, req.task_id).await?;
    let operation = task
        .operations
        .iter()
        .find(|o| o.id == req.op_id)
        .cloned()
        .ok_or_else(|| AppError::internal("appended operation missing"))?;
    Ok(OperateTaskResp {
        task,
        operation,
        replayed: false,
    })
}

fn is_unsent_work_op(op: &OpRow) -> bool {
    is_work_op_kind(&op.kind)
        && matches!(op.status.as_str(), "queued" | "waiting")
        && op.receipt_at.is_none()
        && !op.has_event
        && (op.dispatch_state == "idle"
            || (op.dispatch_state == "awaiting_reconcile"
                && op.reconcile_reason.as_deref() == Some("offline_reconnect")))
}

pub(crate) fn op_has_pending_cancel(ops: &[OpRow], target_op_id: Uuid) -> bool {
    let Some(target_idx) = ops.iter().position(|o| o.id == target_op_id) else {
        return false;
    };
    if is_terminal_status(&ops[target_idx].status) {
        return false;
    }
    ops.iter().enumerate().any(|(ci, o)| {
        o.kind == "cancel"
            && !is_terminal_status(&o.status)
            && (o.target_op_id == Some(target_op_id)
                || (o.target_op_id.is_none() && ci > target_idx))
    })
}

pub(crate) fn has_pending_cancel_on_active_ops(ops: &[OpRow]) -> bool {
    ops.iter().any(|o| {
        is_work_op_kind(&o.kind)
            && !is_terminal_status(&o.status)
            && op_has_pending_cancel(ops, o.id)
    })
}

pub(crate) fn derive_task_status_from_work_ops(ops: &[OpRow]) -> (&'static str, bool) {
    let mut has_running = false;
    let mut has_waiting = false;
    let mut has_queued = false;
    for op in ops {
        if !is_work_op_kind(&op.kind) {
            continue;
        }
        match op.status.as_str() {
            "running" => has_running = true,
            "waiting" => has_waiting = true,
            "queued" => has_queued = true,
            _ => {}
        }
    }
    if has_running {
        return ("running", false);
    }
    if has_waiting {
        return ("waiting", false);
    }
    if has_queued {
        return ("queued", false);
    }
    ("canceled", true)
}

#[allow(clippy::too_many_arguments)]
async fn apply_cancel_in_tx(
    st: &SharedState,
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    task_id: Uuid,
    op_id: Uuid,
    input_id: Option<Uuid>,
    source_message_id: Option<Uuid>,
    target_op_id: Option<Uuid>,
    reason: Option<&str>,
    request_hash: &str,
    pa_active: bool,
) -> AppResult<OperateTaskResp> {
    let clean_reason = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.chars().count() > MAX_REASON_CHARS {
                Err(AppError::bad_request("cancel reason exceeds 500 chars"))
            } else {
                Ok(s.to_string())
            }
        })
        .transpose()?;

    let (cur_task_status, host_id, task_kind, executor) =
        sqlx::query_as::<_, (String, Uuid, String, String)>(
            "SELECT status, host_id, task_kind, executor
               FROM agent_tasks
              WHERE id = $1 AND owner_id = $2
              FOR UPDATE",
        )
        .bind(task_id)
        .bind(owner_id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| AppError::not_found("task not found"))?;
    let is_antigravity = task_kind == "harness" && executor == "antigravity";

    let op_sql = format!(
        "SELECT {OP_ROW_COLUMNS}
           FROM agent_operations
          WHERE task_id = $1 AND owner_id = $2
          ORDER BY seq ASC
          FOR UPDATE"
    );
    let mut ops = sqlx::query_as::<_, OpRow>(&op_sql)
        .bind(task_id)
        .bind(owner_id)
        .fetch_all(&mut **tx)
        .await?;

    if target_op_id.is_none() && !ops.iter().any(|o| is_work_op_kind(&o.kind)) {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "cancel_unsupported",
            "该任务由桌面原生会话发起，没有可控的远程操作，请在桌面原界面直接处理",
        ));
    }

    let next_seq = ops.last().map(|o| o.seq + 1).unwrap_or(1);
    let mut params = Map::new();
    if let Some(ref r) = clean_reason {
        params.insert("reason".into(), json!(r));
    }
    let params_json = Value::Object(params);
    let cancel_instruction = clean_reason.unwrap_or_default();

    let (cancel_op_status, recorded_target_op_id): (&str, Option<Uuid>) = if let Some(tid) =
        target_op_id
    {
        let Some(idx) = ops
            .iter()
            .position(|o| o.id == tid && is_work_op_kind(&o.kind))
        else {
            return Err(AppError::not_found("operation not found"));
        };
        if is_terminal_status(&ops[idx].status) {
            // 终态不回退，保留原终态，绝不影响同一任务的后续新操作。
            (ops[idx].status.as_str(), Some(tid))
        } else if is_unsent_work_op(&ops[idx]) {
            // 互斥更新：仅当操作尚未派发给宿主时，直接原子取消该单条操作（无需宿主在线或启用 PA）。
            let res = sqlx::query(
                    "UPDATE agent_operations
                        SET status = 'canceled',
                            dispatch_state = 'idle',
                            queued_while_offline = false,
                            approval_status = CASE WHEN approval_status = 'pending' THEN 'rejected' ELSE approval_status END,
                            reconcile_status = CASE WHEN reconcile_status = 'pending' THEN 'completed' ELSE reconcile_status END,
                            updated_at = now()
                      WHERE id = $1
                        AND status IN ('queued', 'waiting')
                        AND receipt_at IS NULL
                        AND (dispatch_state = 'idle' OR (dispatch_state = 'awaiting_reconcile' AND reconcile_reason = 'offline_reconnect'))",
                )
                .bind(tid)
                .execute(&mut **tx)
                .await?;
            if res.rows_affected() == 1 {
                ops[idx].status = "canceled".to_string();
                ops[idx].dispatch_state = "idle".to_string();
                let (next_task_status, all_terminal) = derive_task_status_from_work_ops(&ops);
                if all_terminal {
                    sqlx::query(
                            "UPDATE agent_tasks
                                SET status = 'canceled', cancel_requested = false, updated_at = now()
                              WHERE id = $1",
                        )
                        .bind(task_id)
                        .execute(&mut **tx)
                        .await?;
                } else {
                    let next_cancel_requested = has_pending_cancel_on_active_ops(&ops);
                    sqlx::query(
                        "UPDATE agent_tasks
                                SET status = $2, cancel_requested = $3, updated_at = now()
                              WHERE id = $1",
                    )
                    .bind(task_id)
                    .bind(next_task_status)
                    .bind(next_cancel_requested)
                    .execute(&mut **tx)
                    .await?;
                }
                ("canceled", Some(tid))
            } else {
                if is_antigravity && ops[idx].receipt_status.as_deref() == Some("dispatched") {
                    return Err(AppError::coded(
                        StatusCode::CONFLICT,
                        "cancel_unsupported",
                        "Antigravity 桌面端不支持远程中止已派发会话，请在桌面端手动停止",
                    ));
                }
                if !pa_active {
                    return Err(AppError::coded(
                        StatusCode::CONFLICT,
                        "personal_agent_disabled",
                        "个人 Agent 已停用或账号受限，无法向宿主机发送远程取消指令",
                    ));
                }
                devices::require_paired_host_operator_in_tx(tx, owner_id, host_id).await?;
                sqlx::query(
                    "UPDATE agent_tasks
                            SET cancel_requested = true, updated_at = now()
                          WHERE id = $1",
                )
                .bind(task_id)
                .execute(&mut **tx)
                .await?;
                ("queued", Some(tid))
            }
        } else {
            // 在途/已接单/运行中/状态不明：不伪造已取消，按真实状态申请取消。
            if is_antigravity && ops[idx].receipt_status.as_deref() == Some("dispatched") {
                return Err(AppError::coded(
                    StatusCode::CONFLICT,
                    "cancel_unsupported",
                    "Antigravity 桌面端不支持远程中止已派发会话，请在桌面端手动停止",
                ));
            }
            if !pa_active {
                return Err(AppError::coded(
                    StatusCode::CONFLICT,
                    "personal_agent_disabled",
                    "个人 Agent 已停用或账号受限，无法向宿主机发送远程取消指令",
                ));
            }
            devices::require_paired_host_operator_in_tx(tx, owner_id, host_id).await?;
            sqlx::query(
                "UPDATE agent_tasks
                        SET cancel_requested = true, updated_at = now()
                      WHERE id = $1",
            )
            .bind(task_id)
            .execute(&mut **tx)
            .await?;
            ("queued", Some(tid))
        }
    } else {
        // 任务级取消：直接取消尚未下发的排队项；若存在在途/已接单/运行中操作则保持真实状态并登记取消请求。
        let mut unsent_ids = Vec::new();
        let mut accepted_ids = Vec::new();
        let mut all_accepted_dispatched_ag = true;
        for op in &mut ops {
            if !is_work_op_kind(&op.kind) || is_terminal_status(&op.status) {
                continue;
            }
            if is_unsent_work_op(op) {
                unsent_ids.push(op.id);
                op.status = "canceled".to_string();
                op.dispatch_state = "idle".to_string();
            } else {
                if !(is_antigravity && op.receipt_status.as_deref() == Some("dispatched")) {
                    all_accepted_dispatched_ag = false;
                }
                accepted_ids.push(op.id);
            }
        }

        if !accepted_ids.is_empty() && unsent_ids.is_empty() {
            if is_antigravity && all_accepted_dispatched_ag {
                return Err(AppError::coded(
                    StatusCode::CONFLICT,
                    "cancel_unsupported",
                    "Antigravity 桌面端不支持远程中止已派发会话，请在桌面端手动停止",
                ));
            }
            if !pa_active {
                return Err(AppError::coded(
                    StatusCode::CONFLICT,
                    "personal_agent_disabled",
                    "个人 Agent 已停用或账号受限，无法向宿主机发送远程取消指令",
                ));
            }
            devices::require_paired_host_operator_in_tx(tx, owner_id, host_id).await?;
        }

        if !unsent_ids.is_empty() {
            sqlx::query(
                    "UPDATE agent_operations
                        SET status = 'canceled',
                            dispatch_state = 'idle',
                            queued_while_offline = false,
                            approval_status = CASE WHEN approval_status = 'pending' THEN 'rejected' ELSE approval_status END,
                            reconcile_status = CASE WHEN reconcile_status = 'pending' THEN 'completed' ELSE reconcile_status END,
                            updated_at = now()
                      WHERE id = ANY($1)
                        AND status IN ('queued', 'waiting')
                        AND receipt_at IS NULL
                        AND (dispatch_state = 'idle' OR (dispatch_state = 'awaiting_reconcile' AND reconcile_reason = 'offline_reconnect'))",
                )
                .bind(&unsent_ids)
                .execute(&mut **tx)
                .await?;
        }

        if !accepted_ids.is_empty() {
            if !(is_antigravity && all_accepted_dispatched_ag)
                && pa_active
                && devices::require_paired_host_operator_in_tx(tx, owner_id, host_id)
                    .await
                    .is_ok()
            {
                sqlx::query(
                    "UPDATE agent_tasks
                            SET cancel_requested = true, updated_at = now()
                          WHERE id = $1",
                )
                .bind(task_id)
                .execute(&mut **tx)
                .await?;
                ("queued", accepted_ids.last().copied())
            } else {
                ("canceled", unsent_ids.last().copied())
            }
        } else if !unsent_ids.is_empty() {
            sqlx::query(
                "UPDATE agent_tasks
                        SET status = 'canceled', cancel_requested = false, updated_at = now()
                      WHERE id = $1",
            )
            .bind(task_id)
            .execute(&mut **tx)
            .await?;
            ("canceled", unsent_ids.last().copied())
        } else {
            // 所有操作已处于终态：终态不回退。
            (cur_task_status.as_str(), None)
        }
    };

    sqlx::query(
        "INSERT INTO agent_operations
             (id, task_id, owner_id, seq, kind, tool_name, status, approval_required,
              input_id, source_message_id, target_op_id, instruction, params_json,
              attachment_ids, request_hash)
         VALUES ($1, $2, $3, $4, 'cancel', 'cancel', $5, false, $6, $7, $8, $9, $10, '{}'::uuid[], $11)",
    )
    .bind(op_id)
    .bind(task_id)
    .bind(owner_id)
    .bind(next_seq)
    .bind(cancel_op_status)
    .bind(input_id)
    .bind(source_message_id)
    .bind(recorded_target_op_id)
    .bind(&cancel_instruction)
    .bind(&params_json)
    .bind(request_hash)
    .execute(&mut **tx)
    .await?;

    super::notifications::resolve_pending_reminders_in_tx(tx, task_id, target_op_id).await?;

    let task = load_task_view_in_tx(st, tx, owner_id, task_id).await?;
    let operation = task
        .operations
        .iter()
        .find(|o| o.id == op_id)
        .cloned()
        .ok_or_else(|| AppError::internal("cancel operation missing"))?;
    Ok(OperateTaskResp {
        task,
        operation,
        replayed: false,
    })
}

// ---------- Client Action (POST /v1/personal-agent/tasks/{id}/actions) ----------

pub(crate) async fn execute_client_task_action(
    st: &SharedState,
    owner_id: Uuid,
    task_id: Uuid,
    req: ClientTaskActionReq,
) -> AppResult<OperateTaskResp> {
    let action = req.action.trim().to_string();
    match action.as_str() {
        "cancel" => execute_client_cancel_action(st, owner_id, task_id, req).await,
        "approve" | "reject" => {
            execute_client_approval_action(st, owner_id, task_id, &action, req).await
        }
        _ => Err(AppError::bad_request(
            "unsupported task action (supported: cancel, approve, reject)",
        )),
    }
}

async fn execute_client_cancel_action(
    st: &SharedState,
    owner_id: Uuid,
    task_id: Uuid,
    req: ClientTaskActionReq,
) -> AppResult<OperateTaskResp> {
    let dm_id = sqlx::query_scalar::<_, Uuid>(
        "SELECT dm_id FROM agent_tasks WHERE id = $1 AND owner_id = $2",
    )
    .bind(task_id)
    .bind(owner_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("task not found"))?;

    let op_id = req.client_op_id.unwrap_or_else(Uuid::new_v4);
    let request_hash = sha256_hex_json(&json!({
        "kind": "cancel",
        "task_id": task_id,
        "target_op_id": req.operation_id,
        "reason": req.reason.as_deref().map(str::trim),
    }));

    let mut tx = st.pool.begin().await?;
    sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await?;
    let (pa_enabled, owner_disabled, agent_disabled) = sqlx::query_as::<_, (bool, bool, bool)>(
        "SELECT pa.enabled, (ou.disabled_at IS NOT NULL), (au.disabled_at IS NOT NULL)
           FROM personal_agents pa
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
          WHERE pa.owner_id = $1
          FOR UPDATE OF pa",
    )
    .bind(owner_id)
    .fetch_one(&mut *tx)
    .await?;
    let pa_active = pa_enabled && !owner_disabled && !agent_disabled;

    if let Some(replayed) = check_op_idempotency_in_tx(
        st,
        &mut tx,
        owner_id,
        task_id,
        op_id,
        "cancel",
        &request_hash,
    )
    .await?
    {
        tx.rollback().await?;
        return Ok(replayed);
    }

    let resp = apply_cancel_in_tx(
        st,
        &mut tx,
        owner_id,
        task_id,
        op_id,
        None,
        None,
        req.operation_id,
        req.reason.as_deref(),
        &request_hash,
        pa_active,
    )
    .await?;

    tx.commit().await?;
    if !detail::emit_task_updated(
        st,
        owner_id,
        dm_id,
        task_id,
        req.operation_id.or(resp.operation.target_op_id),
    )
    .await
    {
        api::notify(st, &[owner_id], "personal_agent");
    }
    st.pa_dispatch_wake.notify_one();
    Ok(resp)
}

async fn execute_client_approval_action(
    st: &SharedState,
    owner_id: Uuid,
    task_id: Uuid,
    action: &str,
    req: ClientTaskActionReq,
) -> AppResult<OperateTaskResp> {
    let target_op_id = req
        .operation_id
        .ok_or_else(|| AppError::bad_request("approve/reject requires operation_id"))?;
    let approval_id = req
        .approval_id
        .ok_or_else(|| AppError::bad_request("approve/reject requires approval_id"))?;
    let clean_reason = req
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.chars().count() > MAX_REASON_CHARS {
                Err(AppError::bad_request("reason exceeds 500 chars"))
            } else {
                Ok(s.to_string())
            }
        })
        .transpose()?;

    let (dm_id, host_id, task_kind, executor) = sqlx::query_as::<_, (Uuid, Uuid, String, String)>(
        "SELECT dm_id, host_id, task_kind, executor FROM agent_tasks WHERE id = $1 AND owner_id = $2",
    )
    .bind(task_id)
    .bind(owner_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("task not found"))?;

    if task_kind == "harness" && executor == "antigravity" {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "approval_callback_unsupported",
            "Antigravity 桌面 App 当前没有可用的远程审批回传协议，请在 Antigravity 桌面界面直接处理该审批",
        ));
    }

    let mut tx = st.pool.begin().await?;
    // 统一锁序：conversations(dm_id) -> personal_agents(owner_id) -> agent_tasks -> agent_operations
    sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await?;
    let (pa_enabled, owner_disabled, agent_disabled) = sqlx::query_as::<_, (bool, bool, bool)>(
        "SELECT pa.enabled, (ou.disabled_at IS NOT NULL), (au.disabled_at IS NOT NULL)
           FROM personal_agents pa
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
          WHERE pa.owner_id = $1
          FOR UPDATE OF pa",
    )
    .bind(owner_id)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("SELECT 1 FROM agent_tasks WHERE id = $1 AND owner_id = $2 FOR UPDATE")
        .bind(task_id)
        .bind(owner_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::not_found("task not found"))?;

    let op_sql = format!(
        "SELECT {OP_ROW_COLUMNS}
           FROM agent_operations
          WHERE task_id = $1 AND owner_id = $2
          ORDER BY seq ASC
          FOR UPDATE"
    );
    let mut ops = sqlx::query_as::<_, OpRow>(&op_sql)
        .bind(task_id)
        .bind(owner_id)
        .fetch_all(&mut *tx)
        .await?;

    let Some(idx) = ops
        .iter()
        .position(|o| o.id == target_op_id && is_work_op_kind(&o.kind))
    else {
        return Err(AppError::not_found("operation not found"));
    };

    if ops[idx].approval_id != Some(approval_id) {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "approval_mismatch",
            "审批编号与目标操作不匹配",
        ));
    }

    match (action, ops[idx].approval_status.as_deref()) {
        ("approve", Some("approved")) | ("reject", Some("rejected")) => {
            super::notifications::resolve_pending_reminders_in_tx(
                &mut tx,
                task_id,
                Some(target_op_id),
            )
            .await?;

            let task = load_task_view_in_tx(st, &mut tx, owner_id, task_id).await?;
            let operation = task
                .operations
                .iter()
                .find(|o| o.id == target_op_id)
                .cloned()
                .ok_or_else(|| AppError::internal("approved operation missing"))?;
            tx.commit().await?;
            return Ok(OperateTaskResp {
                task,
                operation,
                replayed: true,
            });
        }
        ("approve", Some("rejected")) | ("reject", Some("approved")) => {
            return Err(AppError::coded(
                StatusCode::CONFLICT,
                "approval_already_decided",
                "该审批已完成决策，不可覆盖",
            ));
        }
        (_, Some("pending")) => {}
        _ => {
            return Err(AppError::coded(
                StatusCode::CONFLICT,
                "approval_not_pending",
                "该操作当前不处于待审批状态",
            ));
        }
    }

    if ops[idx].status != "waiting"
        || ops[idx].receipt_at.is_some()
        || ops[idx].dispatch_state != "idle"
    {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "approval_not_pending",
            "操作状态已变更，无法继续审批",
        ));
    }

    if action == "approve" {
        if !pa_enabled || owner_disabled || agent_disabled {
            return Err(AppError::coded(
                StatusCode::CONFLICT,
                "personal_agent_disabled",
                "个人 Agent 已停用或账号受限，无法批准并继续执行该操作",
            ));
        }
        devices::require_paired_host_operator_in_tx(&mut tx, owner_id, host_id).await?;
        let offline = !is_host_online_for_pa(st, host_id, owner_id);
        let updated = sqlx::query(
            "UPDATE agent_operations
                SET status = 'queued',
                    approval_status = 'approved',
                    approval_decided_by = $2,
                    approval_decided_at = now(),
                    queued_while_offline = $3,
                    updated_at = now()
              WHERE id = $1
                AND status = 'waiting'
                AND approval_id = $4
                AND approval_status = 'pending'
                AND receipt_at IS NULL
                AND dispatch_state = 'idle'",
        )
        .bind(target_op_id)
        .bind(owner_id)
        .bind(offline)
        .bind(approval_id)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(AppError::coded(
                StatusCode::CONFLICT,
                "approval_not_pending",
                "审批状态已被并发更新",
            ));
        }
        ops[idx].status = "queued".to_string();
        let (next_task_status, _) = derive_task_status_from_work_ops(&ops);
        sqlx::query("UPDATE agent_tasks SET status = $2, updated_at = now() WHERE id = $1")
            .bind(task_id)
            .bind(next_task_status)
            .execute(&mut *tx)
            .await?;
    } else {
        let summary = clean_reason
            .map(|r| format!("主人拒绝了该操作的执行审批：{r}"))
            .unwrap_or_else(|| "主人拒绝了该操作的执行审批".to_string());
        let updated = sqlx::query(
            "UPDATE agent_operations
                SET status = 'canceled',
                    approval_status = 'rejected',
                    approval_decided_by = $2,
                    approval_decided_at = now(),
                    queued_while_offline = false,
                    result_summary = $3,
                    updated_at = now()
              WHERE id = $1
                AND status = 'waiting'
                AND approval_id = $4
                AND approval_status = 'pending'
                AND receipt_at IS NULL
                AND dispatch_state = 'idle'",
        )
        .bind(target_op_id)
        .bind(owner_id)
        .bind(&summary)
        .bind(approval_id)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(AppError::coded(
                StatusCode::CONFLICT,
                "approval_not_pending",
                "审批状态已被并发更新",
            ));
        }
        ops[idx].status = "canceled".to_string();
        let (next_task_status, all_terminal) = derive_task_status_from_work_ops(&ops);
        if all_terminal {
            sqlx::query(
                "UPDATE agent_tasks
                    SET status = 'canceled',
                        cancel_requested = false,
                        result_summary = $2,
                        updated_at = now()
                  WHERE id = $1",
            )
            .bind(task_id)
            .bind(&summary)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query("UPDATE agent_tasks SET status = $2, updated_at = now() WHERE id = $1")
                .bind(task_id)
                .bind(next_task_status)
                .execute(&mut *tx)
                .await?;
        }
    }

    super::notifications::resolve_pending_reminders_in_tx(&mut tx, task_id, Some(target_op_id))
        .await?;

    let task = load_task_view_in_tx(st, &mut tx, owner_id, task_id).await?;
    let operation = task
        .operations
        .iter()
        .find(|o| o.id == target_op_id)
        .cloned()
        .ok_or_else(|| AppError::internal("decided operation missing"))?;
    tx.commit().await?;
    if !detail::emit_task_updated(st, owner_id, dm_id, task_id, Some(target_op_id)).await {
        api::notify(st, &[owner_id], "personal_agent");
    }
    if action == "approve" {
        st.pa_dispatch_wake.notify_one();
    }
    Ok(OperateTaskResp {
        task,
        operation,
        replayed: false,
    })
}

/// 内部受控恢复接口 `POST /internal/agent/inputs/{input_id}/tasks/reconcile`：
/// 严格绑定到当前 `device_event` 轮次对应的单条 `offline_reconnect` 待核对原始操作，
/// 只允许做一次决定（`continue` / `adjust` / `mark_completed`），禁止跨操作、跨任务或重做状态不明操作。
pub(crate) async fn reconcile_operation_for_lease(
    st: &SharedState,
    input_id: Uuid,
    lease_token: &str,
    req: ReconcileOperationReq,
) -> AppResult<OperateTaskResp> {
    let decision = req.decision.trim();
    if !matches!(decision, "continue" | "adjust" | "mark_completed") {
        return Err(AppError::bad_request(
            "decision must be continue, adjust, or mark_completed",
        ));
    }
    let token_hash = worker::hash_lease_token(lease_token);
    let (owner_id, dm_id) =
        sqlx::query_as::<_, (Uuid, Uuid)>("SELECT owner_id, dm_id FROM agent_inputs WHERE id = $1")
            .bind(input_id)
            .fetch_optional(&st.pool)
            .await?
            .ok_or_else(|| AppError::not_found("input not found"))?;

    let mut tx = st.pool.begin().await?;
    // 统一锁序：conversations(dm_id) -> personal_agents(owner_id) -> agent_inputs -> agent_tasks -> agent_operations
    sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await?;

    let row = sqlx::query_as::<_, LeaseOperateRow>(
        "SELECT i.id AS input_id, i.owner_id, pa.agent_user_id, pa.dm_id,
                pa.enabled, (ou.disabled_at IS NOT NULL) AS owner_disabled,
                (au.disabled_at IS NOT NULL) AS agent_disabled,
                pa.history_version, pa.default_harness,
                i.status, i.claim_token_hash, i.claim_instance_id,
                i.claim_restore_epoch, i.claim_history_version,
                (i.lease_expires_at IS NOT NULL AND i.lease_expires_at > now()) AS lease_live,
                i.attempt_count,
                i.source_kind, i.source_key, i.message_id, i.batch_id
           FROM personal_agents pa
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
           JOIN agent_inputs i ON i.owner_id = pa.owner_id AND i.id = $2
          WHERE pa.owner_id = $1
            FOR UPDATE OF pa, i",
    )
    .bind(owner_id)
    .bind(input_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("input not found"))?;

    let _lease_ctx = worker::check_active_lease_row(st, &row.lease, &token_hash)?;
    if row.source_kind != "device_event" {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "reconcile_requires_device_event",
            "仅允许在待核对设备事件轮次中调用恢复决策",
        ));
    }
    let event_id = row
        .source_key
        .as_deref()
        .and_then(|s| Uuid::parse_str(s.trim()).ok())
        .ok_or_else(|| {
            AppError::coded(
                StatusCode::FORBIDDEN,
                "reconcile_event_missing",
                "当前轮次未绑定有效待核对事件",
            )
        })?;

    let event_exists = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1 FROM agent_events
              WHERE id = $1 AND owner_id = $2 AND input_id = $3 AND task_id = $4
         )",
    )
    .bind(event_id)
    .bind(owner_id)
    .bind(input_id)
    .bind(req.task_id)
    .fetch_one(&mut *tx)
    .await?;
    if !event_exists {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "reconcile_operation_mismatch",
            "待核对任务与当前设备事件不匹配",
        ));
    }

    let (host_id, task_kind, executor, project_id, work_dir, cancel_requested) =
        sqlx::query_as::<_, (Uuid, String, String, Option<String>, String, bool)>(
            "SELECT host_id, task_kind, executor, project_id, work_dir, cancel_requested
           FROM agent_tasks
          WHERE id = $1 AND owner_id = $2
          FOR UPDATE",
        )
        .bind(req.task_id)
        .bind(owner_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::not_found("task not found"))?;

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
        .fetch_all(&mut *tx)
        .await?;

    let Some(idx) = ops
        .iter()
        .position(|o| o.id == req.operation_id && is_work_op_kind(&o.kind))
    else {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "reconcile_operation_mismatch",
            "目标操作不属于当前待核对任务",
        ));
    };

    if ops[idx].reconcile_event_id != Some(event_id) {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "reconcile_operation_mismatch",
            "目标操作未绑定到当前待核对事件，拒绝越权操作",
        ));
    }
    if ops[idx].reconcile_reason.as_deref() != Some("offline_reconnect") {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "reconcile_requires_owner",
            "宿主重启导致状态不明的操作不可自动重做，请先向主人说明情况",
        ));
    }
    if ops[idx].reconcile_status.as_deref() != Some("pending")
        || ops[idx].dispatch_state != "awaiting_reconcile"
        || ops[idx].status != "waiting"
        || ops[idx].receipt_at.is_some()
        || ops[idx].has_event
    {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "reconcile_already_decided",
            "该待核对操作已完成一次恢复决策，不能重复决定",
        ));
    }
    if cancel_requested && decision != "mark_completed" {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "task_cancel_requested",
            "该任务已收到取消请求，不能继续派发或调整该操作",
        ));
    }

    let mut should_wake = false;
    match decision {
        "continue" => {
            devices::require_paired_host_operator_in_tx(&mut tx, owner_id, host_id).await?;
            let snapshot = load_owner_snapshot_in_tx(&mut tx, host_id, owner_id).await?;
            let needs_approval = if task_kind == "local_tool" {
                let validated = validate_local_tool_request(
                    &snapshot,
                    &executor,
                    Some(ops[idx].params_json.clone()),
                    false,
                )?;
                validated.approval_required
                    && ops[idx].approval_status.as_deref() != Some("approved")
            } else {
                if let Err((code, msg)) = super::dispatcher::validate_harness_snapshot_access(
                    &snapshot,
                    &executor,
                    project_id.as_deref(),
                    &work_dir,
                ) {
                    return Err(AppError::coded(StatusCode::FORBIDDEN, code, msg));
                }
                false
            };

            if needs_approval {
                let aid = ops[idx].approval_id.unwrap_or_else(Uuid::new_v4);
                sqlx::query(
                    "UPDATE agent_operations
                        SET status = 'waiting',
                            dispatch_state = 'idle',
                            queued_while_offline = false,
                            reconcile_status = 'continued',
                            approval_required = true,
                            approval_id = $2,
                            approval_status = 'pending',
                            updated_at = now()
                      WHERE id = $1 AND reconcile_status = 'pending'",
                )
                .bind(req.operation_id)
                .bind(aid)
                .execute(&mut *tx)
                .await?;
                ops[idx].status = "waiting".to_string();
            } else {
                let offline = !is_host_online_for_pa(st, host_id, owner_id);
                sqlx::query(
                    "UPDATE agent_operations
                        SET status = 'queued',
                            dispatch_state = 'idle',
                            queued_while_offline = $2,
                            reconcile_status = 'continued',
                            updated_at = now()
                      WHERE id = $1 AND reconcile_status = 'pending'",
                )
                .bind(req.operation_id)
                .bind(offline)
                .execute(&mut *tx)
                .await?;
                ops[idx].status = "queued".to_string();
                should_wake = true;
            }
            let (next_task_status, _) = derive_task_status_from_work_ops(&ops);
            sqlx::query("UPDATE agent_tasks SET status = $2, updated_at = now() WHERE id = $1")
                .bind(req.task_id)
                .bind(next_task_status)
                .execute(&mut *tx)
                .await?;
        }
        "adjust" => {
            if task_kind != "harness" {
                return Err(AppError::coded(
                    StatusCode::BAD_REQUEST,
                    "adjust_harness_only",
                    "仅 Harness 任务支持按剩余工作调整指令；直接工具只能继续或标记已完成",
                ));
            }
            if is_verbatim_params(&ops[idx].params_json) {
                return Err(AppError::coded(
                    StatusCode::BAD_REQUEST,
                    "adjust_verbatim_forbidden",
                    "原操作要求原样发送（verbatim=true），禁止使用 adjust 改写原文",
                ));
            }
            let adjusted = req
                .adjusted_instruction
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    AppError::bad_request("adjust requires non-empty adjusted_instruction")
                })?;
            if adjusted.chars().count() > MAX_INSTRUCTION_CHARS {
                return Err(AppError::bad_request(
                    "adjusted_instruction exceeds 32000 chars",
                ));
            }
            devices::require_paired_host_operator_in_tx(&mut tx, owner_id, host_id).await?;
            let snapshot = load_owner_snapshot_in_tx(&mut tx, host_id, owner_id).await?;
            if let Err((code, msg)) = super::dispatcher::validate_harness_snapshot_access(
                &snapshot,
                &executor,
                project_id.as_deref(),
                &work_dir,
            ) {
                return Err(AppError::coded(StatusCode::FORBIDDEN, code, msg));
            }
            let offline = !is_host_online_for_pa(st, host_id, owner_id);
            sqlx::query(
                "UPDATE agent_operations
                    SET instruction = $2,
                        status = 'queued',
                        dispatch_state = 'idle',
                        queued_while_offline = $3,
                        reconcile_status = 'adjusted',
                        updated_at = now()
                  WHERE id = $1 AND reconcile_status = 'pending'",
            )
            .bind(req.operation_id)
            .bind(adjusted)
            .bind(offline)
            .execute(&mut *tx)
            .await?;
            ops[idx].status = "queued".to_string();
            let (next_task_status, _) = derive_task_status_from_work_ops(&ops);
            sqlx::query("UPDATE agent_tasks SET status = $2, updated_at = now() WHERE id = $1")
                .bind(req.task_id)
                .bind(next_task_status)
                .execute(&mut *tx)
                .await?;
            should_wake = true;
        }
        "mark_completed" => {
            let summary = req
                .summary
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    if s.chars().count() > MAX_REASON_CHARS {
                        Err(AppError::bad_request("summary exceeds 500 chars"))
                    } else {
                        Ok(s.to_string())
                    }
                })
                .transpose()?
                .unwrap_or_else(|| "离线重连核对：原工作目标已满足，标记为已完成".to_string());
            sqlx::query(
                "UPDATE agent_operations
                    SET status = 'completed',
                        dispatch_state = 'idle',
                        queued_while_offline = false,
                        reconcile_status = 'completed',
                        result_summary = $2,
                        updated_at = now()
                  WHERE id = $1 AND reconcile_status = 'pending'",
            )
            .bind(req.operation_id)
            .bind(&summary)
            .execute(&mut *tx)
            .await?;
            ops[idx].status = "completed".to_string();
            let (next_task_status, all_terminal) = derive_task_status_from_work_ops(&ops);
            if all_terminal {
                sqlx::query(
                    "UPDATE agent_tasks
                        SET status = 'completed',
                            cancel_requested = false,
                            result_summary = $2,
                            updated_at = now()
                      WHERE id = $1",
                )
                .bind(req.task_id)
                .bind(&summary)
                .execute(&mut *tx)
                .await?;
            } else {
                sqlx::query("UPDATE agent_tasks SET status = $2, updated_at = now() WHERE id = $1")
                    .bind(req.task_id)
                    .bind(next_task_status)
                    .execute(&mut *tx)
                    .await?;
                should_wake = true;
            }
        }
        _ => unreachable!(),
    }

    let task = load_task_view_in_tx(st, &mut tx, owner_id, req.task_id).await?;
    let operation = task
        .operations
        .iter()
        .find(|o| o.id == req.operation_id)
        .cloned()
        .ok_or_else(|| AppError::internal("reconciled operation missing"))?;
    tx.commit().await?;
    if !detail::emit_task_updated(st, owner_id, dm_id, req.task_id, Some(req.operation_id)).await {
        api::notify(st, &[owner_id], "personal_agent");
    }
    if should_wake {
        st.pa_dispatch_wake.notify_one();
    }
    Ok(OperateTaskResp {
        task,
        operation,
        replayed: false,
    })
}

// ---------- Queries, Message Reference Lookup & Reply Binding ----------

pub(crate) async fn get_task_for_owner(
    st: &SharedState,
    owner_id: Uuid,
    task_id: Uuid,
) -> AppResult<TaskView> {
    let mut tx = st.pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let view = load_task_view_in_tx(st, &mut tx, owner_id, task_id).await?;
    tx.commit().await?;
    Ok(view)
}

pub(crate) async fn list_tasks_for_owner(
    st: &SharedState,
    owner_id: Uuid,
    q: &ListTasksQuery,
) -> AppResult<Vec<TaskView>> {
    let limit = q.limit.unwrap_or(20).clamp(1, 50);
    let status_filter = q.status.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if let Some(sf) = status_filter {
        if !matches!(
            sf,
            "active" | "queued" | "running" | "waiting" | "completed" | "failed" | "canceled"
        ) {
            return Err(AppError::bad_request("invalid status filter"));
        }
    }

    let mut tx = st.pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let task_ids: Vec<Uuid> = if let Some(msg_id) = q.message_id {
        let links = lookup_message_task_links_in_tx(&mut tx, owner_id, &[msg_id]).await?;
        let mut seen = HashSet::new();
        links
            .into_iter()
            .filter_map(|l| seen.insert(l.task_id).then_some(l.task_id))
            .take(limit as usize)
            .collect()
    } else {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id
               FROM agent_tasks
              WHERE owner_id = $1
                AND ($2::uuid IS NULL OR host_id = $2)
                AND (
                    $3::text IS NULL
                    OR ($3 = 'active' AND status IN ('queued', 'running', 'waiting'))
                    OR status = $3
                )
              ORDER BY updated_at DESC
              LIMIT $4",
        )
        .bind(owner_id)
        .bind(q.host_id)
        .bind(status_filter)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?
    };

    let mut views = Vec::with_capacity(task_ids.len());
    for tid in task_ids {
        views.push(load_task_view_in_tx(st, &mut tx, owner_id, tid).await?);
    }
    tx.commit().await?;
    Ok(views)
}

pub(crate) async fn list_tasks_for_internal(
    st: &SharedState,
    owner_id: Uuid,
    input_id: Uuid,
    q: &ListTasksQuery,
) -> AppResult<InternalTasksListResp> {
    let mut tx = st.pool.begin().await?;
    let current_input_operations = list_input_operations_in_tx(&mut tx, owner_id, input_id).await?;
    let message_matches = match q.message_id {
        Some(mid) => lookup_message_task_links_in_tx(&mut tx, owner_id, &[mid]).await?,
        None => Vec::new(),
    };
    tx.commit().await?;

    let tasks = if q.current_input_only == Some(1) {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for op in &current_input_operations {
            if seen.insert(op.task_id) {
                if let Ok(t) = get_task_for_owner(st, owner_id, op.task_id).await {
                    out.push(t);
                }
            }
        }
        out
    } else {
        list_tasks_for_owner(st, owner_id, q).await?
    };

    Ok(InternalTasksListResp {
        tasks,
        current_input_operations,
        message_matches,
    })
}

pub(crate) async fn list_input_operations_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    input_id: Uuid,
) -> AppResult<Vec<TaskOperationView>> {
    let op_sql = format!(
        "SELECT {OP_ROW_COLUMNS}
           FROM agent_operations
          WHERE owner_id = $1 AND input_id = $2
          ORDER BY created_at ASC, seq ASC"
    );
    let op_rows = sqlx::query_as::<_, OpRow>(&op_sql)
        .bind(owner_id)
        .bind(input_id)
        .fetch_all(&mut **tx)
        .await?;

    let all_att_ids = visibility::collect_attachment_ids_from_rows(&op_rows, &[]);
    let visible_atts = load_visible_attachments_map(&mut **tx, owner_id, &all_att_ids).await?;
    let mut source_msg_ids: Vec<Uuid> =
        op_rows.iter().filter_map(|o| o.source_message_id).collect();
    source_msg_ids.sort_unstable();
    source_msg_ids.dedup();
    let recalled_msgs = visibility::load_recalled_message_ids(&mut **tx, &source_msg_ids).await?;

    Ok(op_rows
        .into_iter()
        .map(|o| {
            let src_recalled = o
                .source_message_id
                .is_some_and(|mid| recalled_msgs.contains(&mid));
            visibility::sanitize_operation_view(o, src_recalled, &visible_atts).0
        })
        .collect())
}

#[derive(sqlx::FromRow)]
struct MessageLinkRow {
    message_id: Uuid,
    link_source: String,
    task_id: Uuid,
    operation_id: Option<Uuid>,
    operation_seq: Option<i64>,
    event_id: Option<Uuid>,
    host_id: Uuid,
    host_name: String,
    task_kind: String,
    executor: String,
    project_name: Option<String>,
    work_dir: String,
    title: String,
    status: String,
    cancel_requested: bool,
    instruction: Option<String>,
}

/// 按普通消息 / 回复消息 / 产物消息 ID 精确联查其对应的当次任务、操作与事件记录
/// （严格按 owner_id 隔离并过滤已撤回消息，后续轮次不会覆盖旧操作关联）。
pub(crate) async fn lookup_message_task_links_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    message_ids: &[Uuid],
) -> AppResult<Vec<MessageTaskLinkView>> {
    if message_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, MessageLinkRow>(
        "SELECT links.message_id, links.link_source, t.id AS task_id,
                links.operation_id, links.operation_seq, links.event_id,
                t.host_id, COALESCE(NULLIF(h.name, ''), t.host_name) AS host_name,
                t.task_kind, t.executor, t.project_name, t.work_dir,
                CASE
                    WHEN EXISTS (
                        SELECT 1 FROM messages tsm
                         WHERE tsm.id = t.source_message_id AND tsm.deleted_at IS NOT NULL
                    ) THEN '原消息已撤回'
                    ELSE t.title
                END AS title,
                t.status, t.cancel_requested,
                CASE
                    WHEN links.op_source_msg_id IS NOT NULL AND EXISTS (
                        SELECT 1 FROM messages osm
                         WHERE osm.id = links.op_source_msg_id AND osm.deleted_at IS NOT NULL
                    ) THEN NULL
                    ELSE links.instruction
                END AS instruction
           FROM (
               SELECT aa.message_id AS message_id, 'artifact_message'::text AS link_source,
                      aa.task_id, aa.operation_id, o.seq AS operation_seq,
                      aa.event_id, COALESCE(o.instruction, e.summary, a.file_name) AS instruction,
                      o.source_message_id AS op_source_msg_id, 0 AS prio, aa.created_at
                 FROM agent_artifacts aa
                 JOIN attachments a ON a.id = aa.attachment_id AND a.recalled_at IS NULL
                 LEFT JOIN agent_operations o ON o.id = aa.operation_id
                 LEFT JOIN agent_events e ON e.id = aa.event_id
                WHERE aa.owner_id = $1 AND aa.message_id = ANY($2)
               UNION ALL
               SELECT o.reply_message_id AS message_id, 'operation_reply'::text AS link_source,
                      o.task_id, o.id AS operation_id, o.seq AS operation_seq,
                      NULL::uuid AS event_id, o.instruction,
                      o.source_message_id AS op_source_msg_id, 1 AS prio, o.created_at
                 FROM agent_operations o
                WHERE o.owner_id = $1 AND o.reply_message_id = ANY($2)
               UNION ALL
               SELECT e.reply_message_id AS message_id, 'event_reply'::text AS link_source,
                      e.task_id, e.operation_id, o.seq AS operation_seq,
                      e.id AS event_id, COALESCE(o.instruction, e.summary) AS instruction,
                      o.source_message_id AS op_source_msg_id, 2 AS prio, e.created_at
                 FROM agent_events e
                 LEFT JOIN agent_operations o ON o.id = e.operation_id
                WHERE e.owner_id = $1 AND e.reply_message_id = ANY($2)
               UNION ALL
               SELECT o.source_message_id AS message_id, 'operation_source'::text AS link_source,
                      o.task_id, o.id AS operation_id, o.seq AS operation_seq,
                      NULL::uuid AS event_id, o.instruction,
                      o.source_message_id AS op_source_msg_id, 3 AS prio, o.created_at
                 FROM agent_operations o
                WHERE o.owner_id = $1 AND o.source_message_id = ANY($2)
               UNION ALL
               SELECT t2.reply_message_id AS message_id, 'task_reply'::text AS link_source,
                      t2.id AS task_id, NULL::uuid AS operation_id, NULL::bigint AS operation_seq,
                      NULL::uuid AS event_id, NULL::text AS instruction,
                      t2.source_message_id AS op_source_msg_id, 4 AS prio, t2.created_at
                 FROM agent_tasks t2
                WHERE t2.owner_id = $1 AND t2.reply_message_id = ANY($2)
               UNION ALL
               SELECT t2.source_message_id AS message_id, 'task_source'::text AS link_source,
                      t2.id AS task_id, NULL::uuid AS operation_id, NULL::bigint AS operation_seq,
                      NULL::uuid AS event_id, NULL::text AS instruction,
                      t2.source_message_id AS op_source_msg_id, 5 AS prio, t2.created_at
                 FROM agent_tasks t2
                WHERE t2.owner_id = $1 AND t2.source_message_id = ANY($2)
           ) links
           JOIN messages vis_m ON vis_m.id = links.message_id AND vis_m.deleted_at IS NULL
           JOIN agent_tasks t ON t.id = links.task_id AND t.owner_id = $1
           LEFT JOIN acp_hosts h ON h.id = t.host_id
          ORDER BY links.prio ASC, links.created_at ASC",
    )
    .bind(owner_id)
    .bind(message_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for r in rows {
        // 避免同一 (message_id, task_id, operation_id, event_id) 重复，同时保留单条消息对应的多条不同操作/事件。
        if !seen.insert((r.message_id, r.task_id, r.operation_id, r.event_id)) {
            continue;
        }
        // 若已有精确的 operation/event 链接覆盖该 (message_id, task_id)，跳过泛化的 task_reply/task_source。
        if matches!(r.link_source.as_str(), "task_reply" | "task_source")
            && out.iter().any(|x: &MessageTaskLinkView| {
                x.message_id == r.message_id && x.task_id == r.task_id
            })
        {
            continue;
        }
        let excerpt = r.instruction.and_then(|s| {
            if s.trim().is_empty() {
                None
            } else {
                Some(s.chars().take(200).collect())
            }
        });
        out.push(MessageTaskLinkView {
            message_id: r.message_id,
            link_source: r.link_source,
            task_id: r.task_id,
            operation_id: r.operation_id,
            operation_seq: r.operation_seq,
            event_id: r.event_id,
            host_id: r.host_id,
            host_name: r.host_name,
            task_kind: r.task_kind,
            executor: r.executor,
            project_name: r.project_name,
            work_dir: r.work_dir,
            title: r.title,
            status: r.status,
            cancel_requested: r.cancel_requested,
            instruction_excerpt: excerpt,
        });
    }
    Ok(out)
}

/// 在 `finish_input` 同一事务中把可见回复消息稳定绑定到本轮产生的操作、任务和处理的设备事件。
pub(crate) async fn bind_reply_message_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    input_id: Uuid,
    reply_message_id: Uuid,
) -> AppResult<()> {
    sqlx::query(
        "UPDATE agent_operations
            SET reply_message_id = $3, updated_at = now()
          WHERE owner_id = $1 AND input_id = $2 AND reply_message_id IS NULL",
    )
    .bind(owner_id)
    .bind(input_id)
    .bind(reply_message_id)
    .execute(&mut **tx)
    .await?;

    sqlx::query(
        "UPDATE agent_tasks
            SET reply_message_id = $3, updated_at = now()
          WHERE owner_id = $1 AND source_input_id = $2 AND reply_message_id IS NULL",
    )
    .bind(owner_id)
    .bind(input_id)
    .bind(reply_message_id)
    .execute(&mut **tx)
    .await?;

    sqlx::query(
        "UPDATE agent_events
            SET reply_message_id = $3
          WHERE owner_id = $1 AND input_id = $2 AND reply_message_id IS NULL",
    )
    .bind(owner_id)
    .bind(input_id)
    .bind(reply_message_id)
    .execute(&mut **tx)
    .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_normalization_and_sensitive_checks_work_across_os() {
        let (disp, key) = normalize_host_path_key(r"C:\Repo\Chat\src\main.rs").unwrap();
        assert_eq!(disp, "C:/Repo/Chat/src/main.rs");
        assert_eq!(key, "c:/repo/chat/src/main.rs");

        let (_, root_key) = normalize_host_path_key(r"c:\repo\chat\").unwrap();
        assert!(path_key_within_root(&key, &root_key));
        assert!(!path_key_within_root("c:/repo/chat2/a.rs", &root_key));

        assert!(normalize_host_path_key("relative/path.txt").is_err());
        assert!(normalize_host_path_key("/repo/chat/../secret").is_err());
        assert!(is_sensitive_host_path("/repo/chat/.env"));
        assert!(is_sensitive_host_path("c:/repo/chat/.env.local"));
        assert!(is_sensitive_host_path("/home/u/.ssh/id_rsa"));
        assert!(!is_sensitive_host_path("/repo/chat/src/env.rs"));
    }

    #[test]
    fn operate_req_rejects_untrusted_identity_role_and_approval_fields() {
        let base = json!({
            "kind": "create",
            "task_id": Uuid::new_v4(),
            "op_id": Uuid::new_v4(),
            "task_kind": "harness",
            "host_id": Uuid::new_v4(),
            "executor": "codex",
            "work_dir": "/repo/chat",
            "instruction": "fix login"
        });
        assert!(serde_json::from_value::<OperateTaskReq>(base.clone()).is_ok());
        for bad_key in [
            "owner_id",
            "user_id",
            "role",
            "approved",
            "approval_policy",
            "permission_policy",
            "native_session_id",
            "grants_version",
        ] {
            let mut mutated = base.clone();
            mutated[bad_key] = json!("injected");
            assert!(
                serde_json::from_value::<OperateTaskReq>(mutated).is_err(),
                "must reject untrusted field {bad_key}"
            );
        }
    }
}
