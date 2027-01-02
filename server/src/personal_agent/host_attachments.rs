//! 个人 Agent 受限宿主附件下载、受限产物上传与主 Agent 按需索取产物端点：
//! - 下载：仅供已通过 `chost_` 配对凭据鉴权的在线宿主在执行具体未终态操作时下载显式绑定的原图/附件；
//! - 上传：仅供已通过 `chost_` 鉴权的所属宿主将受控产物直接上传为 Chat 标准附件并关联 `agent_artifacts`，
//!   沿用既有配额、图片尺寸/缩略图生成、撤回与防误清逻辑，并按需静默发送标准聊天附件消息；
//! - 按需索取：供 `agentd` 在主人对话轮次（禁止 `device_event`）请求宿主校验权限后上传原任务产物。

use super::artifacts;
use super::detail;
use super::devices::{self, PERSONAL_AGENT_PROTOCOL};
use super::tasks::{
    is_sensitive_host_path, is_terminal_status, load_owner_snapshot_in_tx, normalize_host_path_key,
    path_within_any_root,
};
use super::worker;
use crate::api;
use crate::auth;
use crate::error::{AppError, AppResult};
use crate::state::SharedState;
use axum::{
    body::Body,
    extract::{Multipart, Path, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::Response,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Transaction};
use std::io::Read;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio_util::io::ReaderStream;
use uuid::Uuid;

struct ResolvedArtifactTurnBinding {
    operation_id: Option<Uuid>,
    event_id: Option<Uuid>,
    reply_to_candidate: Option<Uuid>,
}

/// 统一校验同一任务内 `(operation_id, event_id)` 的真实归属与轮次对应关系：
/// - 两者必须属于 `(owner_id, task_id)`；
/// - 同时提供两者时，`event.operation_id` 必须严格等于 `operation_id`（严禁跨轮混绑或把托管 op 挂到无 op 的原生事件）；
/// - 仅提供 `event_id` 而缺省 `operation_id` 时，自动从 `event.operation_id` 推导实际操作 ID。
async fn resolve_artifact_turn_binding_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    task_id: Uuid,
    req_operation_id: Option<Uuid>,
    req_event_id: Option<Uuid>,
    task_reply_msg_id: Option<Uuid>,
    task_source_msg_id: Option<Uuid>,
) -> AppResult<ResolvedArtifactTurnBinding> {
    let mut op_msgs = if let Some(oid) = req_operation_id {
        let row = sqlx::query_as::<_, (Option<Uuid>, Option<Uuid>)>(
            "SELECT reply_message_id, source_message_id
               FROM agent_operations
              WHERE id = $1 AND task_id = $2 AND owner_id = $3",
        )
        .bind(oid)
        .bind(task_id)
        .bind(owner_id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| {
            AppError::coded(
                StatusCode::CONFLICT,
                "operation_task_mismatch",
                "operation_id 不属于目标任务",
            )
        })?;
        Some(row)
    } else {
        None
    };

    let mut effective_operation_id = req_operation_id;
    let ev_reply_msg_id = if let Some(eid) = req_event_id {
        let (ev_op_id, ev_reply_id) = sqlx::query_as::<_, (Option<Uuid>, Option<Uuid>)>(
            "SELECT operation_id, reply_message_id
               FROM agent_events
              WHERE id = $1 AND task_id = $2 AND owner_id = $3",
        )
        .bind(eid)
        .bind(task_id)
        .bind(owner_id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| {
            AppError::coded(
                StatusCode::CONFLICT,
                "event_task_mismatch",
                "event_id 不属于目标任务",
            )
        })?;

        match req_operation_id {
            Some(req_oid) => {
                if ev_op_id != Some(req_oid) {
                    return Err(AppError::coded(
                        StatusCode::CONFLICT,
                        "operation_event_mismatch",
                        "operation_id 与 event_id 不属于同一执行轮次",
                    ));
                }
            }
            None => {
                effective_operation_id = ev_op_id;
                if let Some(derived_oid) = ev_op_id {
                    op_msgs = sqlx::query_as::<_, (Option<Uuid>, Option<Uuid>)>(
                        "SELECT reply_message_id, source_message_id
                           FROM agent_operations
                          WHERE id = $1 AND task_id = $2 AND owner_id = $3",
                    )
                    .bind(derived_oid)
                    .bind(task_id)
                    .bind(owner_id)
                    .fetch_optional(&mut **tx)
                    .await?;
                }
            }
        }
        ev_reply_id
    } else {
        None
    };

    let reply_to_candidate = ev_reply_msg_id
        .or_else(|| op_msgs.and_then(|(r, _)| r))
        .or(task_reply_msg_id)
        .or_else(|| op_msgs.and_then(|(_, s)| s))
        .or(task_source_msg_id);

    Ok(ResolvedArtifactTurnBinding {
        operation_id: effective_operation_id,
        event_id: req_event_id,
        reply_to_candidate,
    })
}

async fn hash_and_measure_stored_file_streaming(
    path: std::path::PathBuf,
) -> AppResult<(u64, String)> {
    tokio::task::spawn_blocking(move || -> Result<(u64, String), std::io::Error> {
        let mut f = std::fs::File::open(&path)?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut total: u64 = 0;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            hasher.update(&buf[..n]);
        }
        Ok((total, hex::encode(hasher.finalize())))
    })
    .await
    .map_err(|e| AppError::internal(format!("hash stored artifact worker error: {e}")))?
    .map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            AppError::coded(
                StatusCode::NOT_FOUND,
                "attachment_unavailable",
                "附件原文件不存在",
            )
        } else {
            AppError::internal(format!("read stored artifact failed: {e}"))
        }
    })
}

pub(super) const MAX_HOST_ATTACHMENT_BYTES: u64 = 50 * 1024 * 1024;
const ARTIFACT_UPLOAD_RPC_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostArtifactUploadResp {
    pub artifact_id: Uuid,
    pub attachment_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<Uuid>,
    pub task_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_id: Option<Uuid>,
    pub file_name: String,
    pub mime: String,
    pub size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<i32>,
    pub has_thumb: bool,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    pub replayed: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FetchTaskArtifactReq {
    #[serde(default)]
    pub lease_token: Option<String>,
    pub path: String,
    #[serde(default)]
    pub operation_id: Option<Uuid>,
    #[serde(default)]
    pub event_id: Option<Uuid>,
    #[serde(default)]
    pub client_upload_id: Option<Uuid>,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default = "default_true")]
    pub deliver_message: bool,
}

fn default_true() -> bool {
    true
}

/// GET /v1/personal-agent/host-ops/{task_id}/{operation_id}/attachments/{attachment_id}
pub(super) async fn download_host_op_attachment(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((task_id, operation_id, attachment_id)): Path<(Uuid, Uuid, Uuid)>,
) -> AppResult<Response> {
    let host_ctx = auth::require_host_auth(&st, &headers).await?;
    let host_id = host_ctx.host_id;

    let mut tx = st.pool.begin().await?;
    let op_row = sqlx::query_as::<
        _,
        (
            Uuid,
            Uuid,
            String,
            String,
            String,
            bool,
            Option<String>,
            Vec<Uuid>,
        ),
    >(
        "SELECT t.owner_id, t.host_id, o.kind, o.status, o.dispatch_state,
                o.approval_required, o.approval_status, o.attachment_ids
           FROM agent_operations o
           JOIN agent_tasks t ON t.id = o.task_id
          WHERE o.id = $1 AND o.task_id = $2",
    )
    .bind(operation_id)
    .bind(task_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("operation not found"))?;

    let (
        owner_id,
        task_host_id,
        op_kind,
        op_status,
        dispatch_state,
        approval_required,
        approval_status,
        op_att_ids,
    ) = op_row;
    if task_host_id != host_id {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "host_mismatch",
            "该宿主无权访问其他宿主任务的附件",
        ));
    }
    if is_terminal_status(&op_status) {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "operation_already_terminal",
            "目标操作已结束，不再开放临时附件下载",
        ));
    }
    if !matches!(op_kind.as_str(), "create" | "append") {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "operation_kind_unsupported",
            "该操作类型不支持下载附件",
        ));
    }
    if approval_required && approval_status.as_deref() != Some("approved") {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "operation_approval_pending",
            "操作尚待主人审批，禁止提前下载附件",
        ));
    }
    if !matches!(op_status.as_str(), "queued" | "running")
        || !matches!(
            dispatch_state.as_str(),
            "dispatching" | "accepted" | "uncertain"
        )
    {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "operation_not_dispatched",
            "操作尚未下发到宿主，暂不可下载附件",
        ));
    }
    if !op_att_ids.contains(&attachment_id) {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "attachment_not_bound_to_operation",
            "附件未绑定到该操作",
        ));
    }

    // 校验主人个人 Agent 启用状态及该宿主最新 owner/operator 配对授权。
    let pa_ok = sqlx::query_scalar::<_, bool>(
        "SELECT (pa.enabled AND ou.disabled_at IS NULL AND au.disabled_at IS NULL)
           FROM personal_agents pa
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
          WHERE pa.owner_id = $1",
    )
    .bind(owner_id)
    .fetch_optional(&mut *tx)
    .await?
    .unwrap_or(false);
    if !pa_ok {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "personal_agent_disabled",
            "个人 Agent 未启用或账号已停用",
        ));
    }
    devices::require_paired_host_operator_in_tx(&mut tx, owner_id, host_id).await?;

    // 复用与操作登记相同的附件可见性与非撤回校验（含本任务未发送产物）。
    let att = sqlx::query_as::<_, (String, String, i64, String)>(
        "SELECT a.file_name, a.mime, a.size, a.storage_path
           FROM attachments a
           JOIN memberships m ON m.conversation_id = a.conv_id AND m.user_id = $2
          WHERE a.id = $1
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
    .bind(attachment_id)
    .bind(owner_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| {
        AppError::coded(
            StatusCode::NOT_FOUND,
            "attachment_unavailable",
            "附件不存在、已撤回或当前账号无权访问",
        )
    })?;
    tx.commit().await?;

    let (file_name, mime, recorded_size, storage_path) = att;
    if recorded_size <= 0 || recorded_size as u64 > MAX_HOST_ATTACHMENT_BYTES {
        return Err(AppError::coded(
            StatusCode::BAD_REQUEST,
            "attachment_size_invalid",
            "附件大小超出允许范围",
        ));
    }

    let disk_path = api::stored_file_path(&st.cfg.files_dir, &storage_path);
    let (actual_size, sha256) = hash_and_measure_stored_file_streaming(disk_path.clone()).await?;
    if actual_size == 0
        || actual_size > MAX_HOST_ATTACHMENT_BYTES
        || actual_size != recorded_size as u64
    {
        return Err(AppError::coded(
            StatusCode::BAD_REQUEST,
            "attachment_size_invalid",
            "附件内容为空、大小不匹配或超出上限",
        ));
    }

    let file = tokio::fs::File::open(&disk_path).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            AppError::coded(
                StatusCode::NOT_FOUND,
                "attachment_unavailable",
                "附件原文件不存在",
            )
        } else {
            AppError::internal(format!("open attachment failed: {e}"))
        }
    })?;
    let stream = ReaderStream::new(file);

    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_str(&mime)
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
        )
        .header(header::CONTENT_LENGTH, actual_size.to_string())
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-attachment-sha256", sha256)
        .header("x-attachment-size", actual_size.to_string());

    if let Ok(encoded_name) = HeaderValue::from_str(&api::pct_encode(&file_name)) {
        resp = resp.header("x-attachment-name", encoded_name);
    }

    resp.body(Body::from_stream(stream))
        .map_err(|e| AppError::internal(format!("build attachment response: {e}")))
}

/// POST /v1/personal-agent/host-ops/{task_id}/artifacts：
/// 仅供已通过 `chost_` 配对凭据鉴权且绑定到该任务的宿主机上传受控产物文件。
/// 复用 Chat 现有配额、流式上传、图片缩略图与静默分条消息能力，并按 `client_upload_id` 保证幂等。
pub(super) async fn upload_host_task_artifact(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(task_id): Path<Uuid>,
    mut mp: Multipart,
) -> AppResult<Json<HostArtifactUploadResp>> {
    let host_ctx = auth::require_host_auth(&st, &headers).await?;
    let host_id = host_ctx.host_id;
    let start_epoch = st.restore_epoch.load(Ordering::Acquire);

    // 1. 预检任务归属与宿主权限，避免未授权宿主消耗磁盘或带宽。
    let pre = sqlx::query_as::<_, (Uuid, Uuid, Uuid, Uuid, bool, bool, bool)>(
        "SELECT t.owner_id, t.dm_id, t.host_id, pa.agent_user_id,
                pa.enabled, (ou.disabled_at IS NOT NULL), (au.disabled_at IS NOT NULL)
           FROM agent_tasks t
           JOIN personal_agents pa ON pa.owner_id = t.owner_id
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
          WHERE t.id = $1",
    )
    .bind(task_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("task not found"))?;

    let (owner_id, dm_id, task_host_id, agent_user_id, pa_enabled, owner_disabled, agent_disabled) =
        pre;
    if task_host_id != host_id {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "host_mismatch",
            "该宿主无权向其他宿主任务上传产物",
        ));
    }
    if !pa_enabled || owner_disabled || agent_disabled {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "personal_agent_disabled",
            "个人 Agent 未启用或账号已停用",
        ));
    }
    {
        let mut pre_tx = st.pool.begin().await?;
        devices::require_paired_host_operator_in_tx(&mut pre_tx, owner_id, host_id).await?;
        pre_tx.rollback().await?;
    }

    // 2. 沿用 Chat 统一配额与流式落盘（owner + all bots 共用主人配额）。
    let (quota_mb, quota_bytes, used_bytes) = api::upload_quota(&st, owner_id).await?;
    let max_bytes = st
        .cfg
        .upload_max_bytes
        .min(MAX_HOST_ATTACHMENT_BYTES as usize);
    let rd = api::read_upload_for_state(
        &st,
        &mut mp,
        max_bytes,
        quota_bytes,
        used_bytes,
        &[
            "client_upload_id",
            "operation_id",
            "event_id",
            "source",
            "source_path",
            "sha256",
            "deliver_message",
            "caption",
        ],
    )
    .await?;

    let client_upload_id = rd
        .fields
        .get("client_upload_id")
        .map(|raw| {
            Uuid::parse_str(raw.trim())
                .map_err(|_| AppError::bad_request("invalid client_upload_id"))
        })
        .transpose()?;
    let operation_id = rd
        .fields
        .get("operation_id")
        .map(|raw| raw.trim())
        .filter(|s| !s.is_empty())
        .map(|raw| Uuid::parse_str(raw).map_err(|_| AppError::bad_request("invalid operation_id")))
        .transpose()?;
    let event_id = rd
        .fields
        .get("event_id")
        .map(|raw| raw.trim())
        .filter(|s| !s.is_empty())
        .map(|raw| Uuid::parse_str(raw).map_err(|_| AppError::bad_request("invalid event_id")))
        .transpose()?;
    let source = match rd
        .fields
        .get("source")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("host_upload")
    {
        "host_upload" => "host_upload",
        "on_demand" => "on_demand",
        _ => return Err(AppError::bad_request("invalid artifact source")),
    };
    let source_path = rd
        .fields
        .get("source_path")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.chars().count() > 1024 || s.contains('\0') {
                Err(AppError::bad_request("invalid source_path"))
            } else {
                Ok(s.to_string())
            }
        })
        .transpose()?;
    let declared_sha = rd
        .fields
        .get("sha256")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
                Ok(s)
            } else {
                Err(AppError::bad_request("invalid sha256"))
            }
        })
        .transpose()?;
    let deliver_message = rd
        .fields
        .get("deliver_message")
        .map(|s| !matches!(s.trim().to_ascii_lowercase().as_str(), "false" | "0" | "no"))
        .unwrap_or(true);
    let caption = rd
        .fields
        .get("caption")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.chars().count() > 2000 {
                Err(AppError::bad_request("caption exceeds 2000 chars"))
            } else {
                Ok(s.to_string())
            }
        })
        .transpose()?;

    if let (Some(ref expected), Some(ref actual)) = (&declared_sha, &rd.file_sha256) {
        if expected != actual {
            return Err(AppError::bad_request("uploaded artifact sha256 mismatch"));
        }
    }
    let actual_size = rd.file_size as i64;
    let safe_file_name: String = rd.file_name.chars().take(200).collect();
    let safe_mime: String = rd.mime.chars().take(120).collect();

    // 3. 在统一锁序事务内校验幂等、配额、归属与落库（conversations -> personal_agents -> users(owner_id) -> agent_tasks）。
    let mut tx = st.pool.begin().await?;
    sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await?;
    let pa_live = sqlx::query_scalar::<_, bool>(
        "SELECT (pa.enabled AND ou.disabled_at IS NULL AND au.disabled_at IS NULL)
           FROM personal_agents pa
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
          WHERE pa.owner_id = $1
          FOR UPDATE OF pa",
    )
    .bind(owner_id)
    .fetch_optional(&mut *tx)
    .await?
    .unwrap_or(false);
    if !pa_live {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "personal_agent_disabled",
            "个人 Agent 未启用或账号已停用",
        ));
    }
    sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(owner_id)
        .fetch_one(&mut *tx)
        .await?;
    devices::require_paired_host_operator_in_tx(&mut tx, owner_id, host_id).await?;

    let (task_reply_msg_id, task_source_msg_id) =
        sqlx::query_as::<_, (Option<Uuid>, Option<Uuid>)>(
            "SELECT reply_message_id, source_message_id
               FROM agent_tasks
              WHERE id = $1 AND owner_id = $2 AND host_id = $3
              FOR UPDATE",
        )
        .bind(task_id)
        .bind(owner_id)
        .bind(host_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::not_found("task not found"))?;

    let binding = resolve_artifact_turn_binding_in_tx(
        &mut tx,
        owner_id,
        task_id,
        operation_id,
        event_id,
        task_reply_msg_id,
        task_source_msg_id,
    )
    .await?;
    let effective_operation_id = binding.operation_id;
    let effective_event_id = binding.event_id;
    let reply_to_candidate = binding.reply_to_candidate;

    // 幂等重放：相同 client_upload_id 命中时严格核验绑定、原件元数据、服务端实算 SHA-256 与非撤回态。
    // 有效相同重试允许把待发产物升级为 deliver_message=true，但绝不改写原始绑定或复活已撤回产物。
    if let Some(key) = client_upload_id {
        let lock = i64::from_be_bytes(key.as_bytes()[..8].try_into().unwrap());
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(lock)
            .execute(&mut *tx)
            .await?;

        #[allow(clippy::type_complexity)]
        if let Some((
            existing_att_id,
            existing_file_name,
            existing_mime,
            existing_size,
            existing_storage_path,
            width,
            height,
            has_thumb,
            recalled_at,
        )) = sqlx::query_as::<
            _,
            (
                Uuid,
                String,
                String,
                i64,
                String,
                Option<i32>,
                Option<i32>,
                bool,
                Option<chrono::DateTime<chrono::Utc>>,
            ),
        >(
            "SELECT id, file_name, mime, size, storage_path, width, height,
                    (thumb_path IS NOT NULL), recalled_at
               FROM attachments
              WHERE uploader_id = $1 AND conv_id = $2 AND client_upload_id = $3",
        )
        .bind(agent_user_id)
        .bind(dm_id)
        .bind(key)
        .fetch_optional(&mut *tx)
        .await?
        {
            #[allow(clippy::type_complexity)]
            let art_row = sqlx::query_as::<
                _,
                (
                    Uuid,
                    Uuid,
                    Option<Uuid>,
                    Option<Uuid>,
                    Option<Uuid>,
                    String,
                    Option<String>,
                    Option<String>,
                ),
            >(
                "SELECT id, task_id, operation_id, event_id, message_id, source, source_path, sha256
                   FROM agent_artifacts
                  WHERE attachment_id = $1
                  FOR UPDATE",
            )
            .bind(existing_att_id)
            .fetch_optional(&mut *tx)
            .await?;

            let Some((
                art_id,
                art_task_id,
                art_op_id,
                art_ev_id,
                mut art_msg_id,
                art_source,
                art_path,
                art_sha256,
            )) = art_row
            else {
                return Err(AppError::coded(
                    StatusCode::CONFLICT,
                    "artifact_conflict",
                    "client_upload_id 已被其他附件占用",
                ));
            };
            if recalled_at.is_some() {
                return Err(AppError::coded(
                    StatusCode::CONFLICT,
                    "artifact_recalled",
                    "该产物附件已撤回，禁止通过重放恢复",
                ));
            }
            let existing_msg_state = if let Some(mid) = art_msg_id {
                let row = sqlx::query_as::<_, (String, Option<chrono::DateTime<chrono::Utc>>)>(
                    "SELECT content, deleted_at FROM messages WHERE id = $1",
                )
                .bind(mid)
                .fetch_optional(&mut *tx)
                .await?;
                match row {
                    Some((content, None)) => Some(content),
                    _ => {
                        return Err(AppError::coded(
                            StatusCode::CONFLICT,
                            "artifact_recalled",
                            "该产物消息已撤回，禁止通过重放恢复",
                        ));
                    }
                }
            } else {
                None
            };

            let actual_sha = rd
                .file_sha256
                .as_deref()
                .filter(|_| rd.file_size > 0)
                .ok_or_else(|| AppError::bad_request("missing file"))?;

            let stored_sha = match art_sha256 {
                Some(s) => s,
                None => {
                    hash_and_measure_stored_file_streaming(api::stored_file_path(
                        &st.cfg.files_dir,
                        &existing_storage_path,
                    ))
                    .await?
                    .1
                }
            };

            let expected_msg_content = match caption.as_deref() {
                Some(cap) => cap.to_string(),
                None if existing_mime.starts_with("image/") => "[图片]".to_string(),
                None => format!("[文件] {existing_file_name}"),
            };
            let caption_matches = match existing_msg_state.as_deref() {
                Some(sent_content) => sent_content == expected_msg_content,
                None => true,
            };
            if art_task_id != task_id
                || art_op_id != effective_operation_id
                || art_ev_id != effective_event_id
                || art_source != source
                || art_path != source_path
                || existing_file_name != safe_file_name
                || existing_mime != safe_mime
                || existing_size != actual_size
                || stored_sha != actual_sha
                || !caption_matches
            {
                return Err(AppError::coded(
                    StatusCode::CONFLICT,
                    "artifact_conflict",
                    "同一 client_upload_id 重放但任务轮次、绑定参数或文件内容不一致",
                ));
            }

            if st.maintenance.load(Ordering::Acquire)
                || st.restore_epoch.load(Ordering::Acquire) != start_epoch
            {
                return Err(AppError::coded(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "maintenance",
                    "服务维护中，请稍后",
                ));
            }

            let mut newly_posted = None;
            if deliver_message && art_msg_id.is_none() {
                if let Some((mid, maybe_p)) = artifacts::send_artifact_message_in_tx(
                    &mut tx,
                    dm_id,
                    agent_user_id,
                    art_id,
                    existing_att_id,
                    reply_to_candidate,
                    caption.as_deref(),
                )
                .await?
                {
                    art_msg_id = Some(mid);
                    newly_posted = maybe_p;
                    if let Some(eid) = art_ev_id {
                        artifacts::sync_event_artifacts_json_in_tx(&mut tx, owner_id, eid).await?;
                    }
                }
            }
            tx.commit().await?;
            if let Some(p) = newly_posted {
                crate::ws::broadcast_posted(&st, dm_id, &p).await;
                detail::emit_task_updated(&st, owner_id, dm_id, task_id, art_op_id).await;
            }
            return Ok(Json(HostArtifactUploadResp {
                artifact_id: art_id,
                attachment_id: existing_att_id,
                message_id: art_msg_id,
                task_id,
                operation_id: art_op_id,
                event_id: art_ev_id,
                file_name: existing_file_name,
                mime: existing_mime,
                size: existing_size,
                width,
                height,
                has_thumb,
                source: art_source,
                source_path: art_path,
                replayed: true,
            }));
        }
    }

    let auth_settings = crate::settings::load(&mut *tx).await?;
    let auth_quota_bytes =
        (auth_settings.storage_quota_mb > 0).then(|| auth_settings.storage_quota_mb * 1024 * 1024);
    let auth_used = match auth_quota_bytes {
        Some(_) => crate::domain::storage_used_with(&mut *tx, owner_id).await?,
        None => 0,
    };
    if rd.over_quota {
        let msg = match auth_quota_bytes {
            Some(_) => api::quota_message(auth_used, auth_settings.storage_quota_mb),
            None => api::quota_message(used_bytes, quota_mb),
        };
        return Err(AppError::payload_too_large(msg));
    }
    if let Some(qb) = auth_quota_bytes {
        if auth_used.saturating_add(actual_size) > qb {
            return Err(AppError::payload_too_large(api::quota_message(
                auth_used,
                auth_settings.storage_quota_mb,
            )));
        }
    }
    let Some(actual_sha) = rd.file_sha256.clone().filter(|_| rd.file_size > 0) else {
        return Err(AppError::bad_request("missing file"));
    };
    let Some(file) = rd.file.filter(|f| f.size > 0) else {
        return Err(AppError::bad_request("missing file"));
    };
    if st.maintenance.load(Ordering::Acquire)
        || st.restore_epoch.load(Ordering::Acquire) != start_epoch
    {
        return Err(AppError::coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "maintenance",
            "服务维护中，请稍后",
        ));
    }

    let (att_view, mut stored_guard) = api::store_upload(
        &st,
        &mut tx,
        agent_user_id,
        dm_id,
        safe_file_name,
        safe_mime,
        file,
        None,
        client_upload_id,
    )
    .await?;

    let artifact_id = artifacts::insert_agent_artifact_in_tx(
        &mut tx,
        owner_id,
        dm_id,
        task_id,
        effective_operation_id,
        effective_event_id,
        att_view.id,
        None,
        source,
        source_path.as_deref(),
        Some(&actual_sha),
    )
    .await?;

    let mut message_id = None;
    let mut newly_posted = None;
    if deliver_message {
        if let Some((mid, maybe_p)) = artifacts::send_artifact_message_in_tx(
            &mut tx,
            dm_id,
            agent_user_id,
            artifact_id,
            att_view.id,
            reply_to_candidate,
            caption.as_deref(),
        )
        .await?
        {
            message_id = Some(mid);
            newly_posted = maybe_p;
        }
    }

    if let Some(eid) = effective_event_id {
        artifacts::sync_event_artifacts_json_in_tx(&mut tx, owner_id, eid).await?;
    }

    tx.commit().await?;
    stored_guard.disarm();

    if let Some(p) = newly_posted {
        crate::ws::broadcast_posted(&st, dm_id, &p).await;
    }
    if !detail::emit_task_updated(&st, owner_id, dm_id, task_id, effective_operation_id).await {
        api::notify(&st, &[owner_id], "personal_agent");
    }

    Ok(Json(HostArtifactUploadResp {
        artifact_id,
        attachment_id: att_view.id,
        message_id,
        task_id,
        operation_id: effective_operation_id,
        event_id: effective_event_id,
        file_name: att_view.file_name,
        mime: att_view.mime,
        size: att_view.size,
        width: att_view.width,
        height: att_view.height,
        has_thumb: att_view.has_thumb,
        source: source.to_string(),
        source_path,
        replayed: false,
    }))
}

/// 内部按需索取任务产物端点 `POST /internal/agent/inputs/{input_id}/tasks/{task_id}/artifacts/fetch`：
/// - 仅限活跃主人对话轮次（严禁 `device_event` 轮次触发，避免外部事件诱导上传）；
/// - 校验任务归属、宿主 owner/operator 配对授权、`local_tools_enabled`、显式授权目录、
///   已绑定任务工作目录范围及非敏感路径；
/// - 通过 `pa_upload_artifact` RPC 由在线宿主完成本机校验并回传到 `/host-ops/{task_id}/artifacts`。
pub(crate) async fn fetch_task_artifact_for_lease(
    st: &SharedState,
    input_id: Uuid,
    lease_token: &str,
    task_id: Uuid,
    req: FetchTaskArtifactReq,
) -> AppResult<HostArtifactUploadResp> {
    let ctx = worker::verify_active_lease(st, input_id, lease_token).await?;
    let start_epoch = st.restore_epoch.load(Ordering::Acquire);
    if st.maintenance.load(Ordering::Acquire) {
        return Err(AppError::coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "maintenance",
            "服务维护中，请稍后",
        ));
    }

    let source_kind = sqlx::query_scalar::<_, String>(
        "SELECT source_kind FROM agent_inputs WHERE id = $1 AND owner_id = $2",
    )
    .bind(input_id)
    .bind(ctx.owner_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("input not found"))?;
    if source_kind == "device_event" {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "device_event_artifact_fetch_denied",
            "设备事件回报轮次不可未经主人新请求主动拉取本机文件",
        ));
    }

    let (clean_path, path_key) = normalize_host_path_key(&req.path)?;
    if is_sensitive_host_path(&path_key) {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "sensitive_path",
            "目标路径属于敏感目录或凭证文件，拒绝上传",
        ));
    }
    if let Some(ref cap) = req.caption {
        if cap.trim().chars().count() > 2000 {
            return Err(AppError::bad_request("caption exceeds 2000 chars"));
        }
    }

    let mut tx = st.pool.begin().await?;
    let task_row = sqlx::query_as::<_, (Uuid, Option<String>, Option<String>, String, Option<Uuid>, Option<Uuid>)>(
        "SELECT host_id, project_id, native_project_id, work_dir, reply_message_id, source_message_id
           FROM agent_tasks
          WHERE id = $1 AND owner_id = $2",
    )
    .bind(task_id)
    .bind(ctx.owner_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("task not found"))?;
    let (host_id, project_id, native_project_id, work_dir, task_reply_msg_id, task_source_msg_id) =
        task_row;

    let binding = resolve_artifact_turn_binding_in_tx(
        &mut tx,
        ctx.owner_id,
        task_id,
        req.operation_id,
        req.event_id,
        task_reply_msg_id,
        task_source_msg_id,
    )
    .await?;
    let effective_operation_id = binding.operation_id;
    let effective_event_id = binding.event_id;

    devices::require_paired_host_operator_in_tx(&mut tx, ctx.owner_id, host_id).await?;
    let snapshot = load_owner_snapshot_in_tx(&mut tx, host_id, ctx.owner_id).await?;
    tx.commit().await?;

    if !snapshot.local_tools_enabled {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "local_tools_disabled",
            "目标设备未开启「允许个人 Agent 控制本机」，无法主动提取本机产物文件",
        ));
    }
    if snapshot.approval_mode == "ask" {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "approval_required",
            "目标设备审批模式为 ask，当前不支持自动读取并上传本机文件，请主人在本机放宽只读权限或在桌面端手动发送",
        ));
    }

    let direct_roots = devices::extract_authorized_direct_roots(
        &snapshot.capabilities_json,
        &snapshot.projects_json,
    );
    if direct_roots.is_empty() {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "no_authorized_directories",
            "目标设备未配置已授权目录，无法提取本机产物文件",
        ));
    }
    if !path_within_any_root(&path_key, &direct_roots) {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "path_outside_authorized_dirs",
            "目标文件不在该设备已授权目录范围内，拒绝提取",
        ));
    }

    // 额外校验必须落在原已绑定任务的工作目录或绑定项目目录范围内，防止借任务名义跨目录取文件。
    let mut task_dirs: Vec<String> = Vec::new();
    if !work_dir.trim().is_empty() {
        task_dirs.push(work_dir.trim().to_string());
    }
    if let Some(arr) = snapshot.projects_json.as_array() {
        for proj in arr {
            if proj.get("source").and_then(Value::as_str) == Some("hook") {
                continue;
            }
            let pid_match = project_id
                .as_deref()
                .is_some_and(|pid| proj.get("id").and_then(Value::as_str) == Some(pid));
            let npid_match = native_project_id.as_deref().is_some_and(|npid| {
                proj.get("native_project_id").and_then(Value::as_str) == Some(npid)
            });
            if pid_match || npid_match {
                if let Some(ds) = proj.get("directories").and_then(Value::as_array) {
                    for d in ds.iter().filter_map(Value::as_str) {
                        let t = d.trim();
                        if !t.is_empty() && !task_dirs.iter().any(|x| x == t) {
                            task_dirs.push(t.to_string());
                        }
                    }
                }
            }
        }
    }
    if task_dirs.is_empty() {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "path_outside_task_scope",
            "该任务缺少已绑定的工作目录，无法安全核对产物范围",
        ));
    }
    if !path_within_any_root(&path_key, &task_dirs) {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "path_outside_task_scope",
            "目标文件不在该任务绑定的工作目录范围内，拒绝提取",
        ));
    }

    let upload_id = req.client_upload_id.unwrap_or_else(Uuid::new_v4);
    let data = devices::invoke_personal_agent_rpc(
        st,
        ctx.owner_id,
        host_id,
        "pa_upload_artifact",
        ARTIFACT_UPLOAD_RPC_TIMEOUT,
        |grants_version| {
            let mut m = serde_json::Map::new();
            m.insert("protocol".into(), json!(PERSONAL_AGENT_PROTOCOL));
            m.insert("host_id".into(), json!(host_id));
            m.insert("requester_user_id".into(), json!(ctx.owner_id));
            m.insert("grants_version".into(), json!(grants_version));
            m.insert("task_id".into(), json!(task_id));
            m.insert("path".into(), json!(clean_path));
            m.insert("client_upload_id".into(), json!(upload_id));
            m.insert("source".into(), json!("on_demand"));
            m.insert("deliver_message".into(), json!(req.deliver_message));
            if let Some(oid) = effective_operation_id {
                m.insert("operation_id".into(), json!(oid));
            }
            if let Some(eid) = effective_event_id {
                m.insert("event_id".into(), json!(eid));
            }
            if let Some(ref cap) = req.caption {
                if !cap.trim().is_empty() {
                    m.insert("caption".into(), json!(cap.trim()));
                }
            }
            if !work_dir.trim().is_empty() {
                m.insert("expected_work_dir".into(), json!(work_dir.trim()));
            }
            if !task_dirs.is_empty() {
                m.insert("expected_project_dirs".into(), json!(task_dirs));
            }
            Value::Object(m)
        },
    )
    .await?;

    if st.maintenance.load(Ordering::Acquire)
        || st.restore_epoch.load(Ordering::Acquire) != start_epoch
    {
        return Err(AppError::coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "maintenance",
            "服务维护中，请稍后",
        ));
    }

    serde_json::from_value::<HostArtifactUploadResp>(data)
        .map_err(|e| AppError::internal(format!("invalid host artifact upload response: {e}")))
}
