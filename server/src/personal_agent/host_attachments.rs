//! 个人 Agent 受限宿主附件下载端点：
//! 仅供已通过 `chost_` 配对凭据鉴权的在线宿主在执行具体未终态操作时下载该操作显式绑定的原图/附件，
//! 返回 `X-Attachment-Sha256`、`X-Attachment-Size` 与 `X-Attachment-Name` 供宿主完整性校验。

use super::devices;
use super::tasks::is_terminal_status;
use crate::api;
use crate::auth;
use crate::error::{AppError, AppResult};
use crate::state::SharedState;
use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::Response,
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const MAX_HOST_ATTACHMENT_BYTES: u64 = 50 * 1024 * 1024;

/// GET /v1/personal-agent/host-ops/{task_id}/{operation_id}/attachments/{attachment_id}
pub(super) async fn download_host_op_attachment(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((task_id, operation_id, attachment_id)): Path<(Uuid, Uuid, Uuid)>,
) -> AppResult<Response> {
    let host_ctx = auth::require_host_auth(&st, &headers).await?;
    let host_id = host_ctx.host_id;

    let mut tx = st.pool.begin().await?;
    let op_row = sqlx::query_as::<_, (Uuid, Uuid, String, Vec<Uuid>)>(
        "SELECT t.owner_id, t.host_id, o.status, o.attachment_ids
           FROM agent_operations o
           JOIN agent_tasks t ON t.id = o.task_id
          WHERE o.id = $1 AND o.task_id = $2",
    )
    .bind(operation_id)
    .bind(task_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("operation not found"))?;

    let (owner_id, task_host_id, op_status, op_att_ids) = op_row;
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

    // 复用与操作登记相同的附件可见性与非撤回校验。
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
    let bytes = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, String), std::io::Error> {
        let data = std::fs::read(&disk_path)?;
        let sha = hex::encode(Sha256::digest(&data));
        Ok((data, sha))
    })
    .await
    .map_err(|e| AppError::internal(format!("read attachment worker error: {e}")))?
    .map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            AppError::coded(
                StatusCode::NOT_FOUND,
                "attachment_unavailable",
                "附件原文件不存在",
            )
        } else {
            AppError::internal(format!("read attachment failed: {e}"))
        }
    })?;

    let (data, sha256) = bytes;
    if data.is_empty() || data.len() as u64 > MAX_HOST_ATTACHMENT_BYTES {
        return Err(AppError::coded(
            StatusCode::BAD_REQUEST,
            "attachment_size_invalid",
            "附件内容为空或超出上限",
        ));
    }

    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_str(&mime)
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
        )
        .header(header::CONTENT_LENGTH, data.len().to_string())
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-attachment-sha256", sha256)
        .header("x-attachment-size", data.len().to_string());

    if let Ok(encoded_name) = HeaderValue::from_str(&api::pct_encode(&file_name)) {
        resp = resp.header("x-attachment-name", encoded_name);
    }

    resp.body(Body::from(data))
        .map_err(|e| AppError::internal(format!("build attachment response: {e}")))
}
