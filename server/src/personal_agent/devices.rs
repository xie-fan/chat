//! 个人 Agent 设备身份、受控归属绑定（acp_hosts ↔ harness_tokens）、
//! 允许机器/项目/入口查询，以及 `personal_agent_v1` 宿主安全 RPC 调用。

use crate::acp::authz::HostRole;
use crate::api;
use crate::auth;
use crate::error::{AppError, AppResult};
use crate::state::SharedState;
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::Row;
use std::sync::atomic::Ordering;
use std::time::Duration;
use uuid::Uuid;

fn maintenance_err() -> AppError {
    AppError::coded(
        StatusCode::SERVICE_UNAVAILABLE,
        "maintenance",
        "服务维护中，请稍后",
    )
}

fn is_maintenance_err(err: &AppError) -> bool {
    matches!(
        err,
        AppError::Coded {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "maintenance",
            ..
        }
    )
}

pub const PERSONAL_AGENT_PROTOCOL: &str = "personal_agent_v1";
const ALLOWED_LOCAL_TOOLS: &[&str] = &["list_dir", "read_file", "write_file", "run_command"];
const ALLOWED_APPROVAL_MODES: &[&str] = &["ask", "auto_read", "allow_all"];
const ALLOWED_DEFAULT_HARNESSES: &[&str] =
    &["auto", "antigravity", "codex", "pi", "deepseek", "claude"];
const MAX_SNAPSHOT_JSON_BYTES: usize = 256 * 1024;
const CAPABILITIES_RPC_TIMEOUT: Duration = Duration::from_secs(5);
const SUBMIT_ACCEPT_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const LOCAL_TOOL_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Serialize)]
pub struct PersonalAgentHostView {
    pub host_id: Uuid,
    pub name: String,
    pub os: String,
    pub online: bool,
    pub personal_agent_v1: bool,
    pub my_role: String,
    pub grants_version: i64,
    pub bound_machine_id: Option<Uuid>,
    pub bound_machine_name: Option<String>,
    pub bound_at: Option<DateTime<Utc>>,
    pub local_tools_enabled: bool,
    pub approval_mode: String,
    pub default_harness: String,
    pub allowed_roots: Vec<String>,
    pub harnesses: Value,
    pub projects: Value,
    pub capabilities: Value,
    pub snapshot_updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Deserialize)]
pub struct BindHostHarnessReq {
    pub machine_id: Uuid,
    pub host_token: String,
    pub install_id: Uuid,
}

#[derive(Debug, Deserialize)]
pub struct VerifyLegacyHostReq {
    pub host_token: String,
    pub install_id: Uuid,
}

#[derive(Debug, Clone, Serialize)]
pub struct LegacyHostClaimView {
    pub verified: bool,
    pub host_id: Uuid,
    pub my_role: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostHarnessBindingView {
    pub host_id: Uuid,
    pub machine_id: Uuid,
    pub machine_name: String,
    pub my_role: String,
    pub bound_at: DateTime<Utc>,
}

struct VerifiedHostCredential {
    role: HostRole,
    legacy_owner_id: Option<Uuid>,
    token_created_by_user_id: Option<Uuid>,
    active_owner_count: i64,
}

async fn verify_host_credential_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner_id: Uuid,
    host_id: Uuid,
    host_token: &str,
    install_id: Uuid,
    min_role: HostRole,
) -> AppResult<VerifiedHostCredential> {
    let raw_token = host_token.trim();
    if !raw_token.starts_with("chost_") {
        return Err(AppError::unauthorized("无效的宿主配对凭据"));
    }
    let token_hash = auth::hash_token(raw_token);

    let role_row = sqlx::query_as::<_, (String, Uuid, Option<Uuid>, i64)>(
        "SELECT g.role, h.install_id, h.user_id,
                (
                    SELECT COUNT(*)
                      FROM acp_host_grants og
                      JOIN users ou ON ou.id = og.user_id
                     WHERE og.host_id = h.id
                       AND og.role = 'owner'
                       AND ou.disabled_at IS NULL
                ) AS active_owner_count
           FROM acp_hosts h
           JOIN acp_host_grants g ON g.host_id = h.id
           JOIN users u ON u.id = g.user_id
          WHERE h.id = $1
            AND g.user_id = $2
            AND u.account_kind = 'human'
            AND u.disabled_at IS NULL
          FOR SHARE OF h",
    )
    .bind(host_id)
    .bind(owner_id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| AppError::not_found("host not found"))?;

    if role_row.3 <= 0 {
        return Err(AppError::forbidden("宿主没有可用 owner"));
    }
    let role = HostRole::from_str(&role_row.0)
        .ok_or_else(|| AppError::forbidden("insufficient host role"))?;
    if role < min_role {
        return Err(AppError::forbidden("insufficient host role"));
    }
    if role_row.1 != install_id {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "install_id_mismatch",
            "宿主安装标识不匹配，请重新配对",
        ));
    }

    let token_row = sqlx::query_as::<_, (Option<Uuid>,)>(
        "SELECT created_by_user_id
           FROM acp_host_tokens
          WHERE host_id = $1
            AND token_hash = $2
            AND revoked_at IS NULL
            AND (expires_at IS NULL OR expires_at > now())
          LIMIT 1",
    )
    .bind(host_id)
    .bind(&token_hash)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| AppError::unauthorized("宿主配对凭据无效、已撤销或不属于该宿主"))?;

    Ok(VerifiedHostCredential {
        role,
        legacy_owner_id: role_row.2,
        token_created_by_user_id: token_row.0,
        active_owner_count: role_row.3,
    })
}

async fn require_active_human_host_operator(
    st: &SharedState,
    owner_id: Uuid,
    host_id: Uuid,
) -> AppResult<(HostRole, i64)> {
    let row = sqlx::query_as::<_, (String, i64, bool)>(
        "SELECT g.role, h.grants_version,
                EXISTS (
                    SELECT 1 FROM acp_host_grants og
                      JOIN users ou ON ou.id = og.user_id
                     WHERE og.host_id = h.id
                       AND og.role = 'owner'
                       AND ou.disabled_at IS NULL
                ) AS has_active_owner
           FROM acp_hosts h
           JOIN acp_host_grants g ON g.host_id = h.id
           JOIN users u ON u.id = g.user_id
          WHERE h.id = $1
            AND g.user_id = $2
            AND u.account_kind = 'human'
            AND u.disabled_at IS NULL",
    )
    .bind(host_id)
    .bind(owner_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("host not found"))?;

    if !row.2 {
        return Err(AppError::forbidden("宿主没有可用 owner"));
    }
    let role = HostRole::from_str(&row.0)
        .ok_or_else(|| AppError::forbidden("insufficient host role"))?;
    if role < HostRole::Operator {
        return Err(AppError::forbidden("insufficient host role"));
    }
    Ok((role, row.1))
}

fn sanitize_local_tool_args(tool: &str, args: Value) -> AppResult<Value> {
    let obj = match args {
        Value::Null => serde_json::Map::new(),
        Value::Object(map) => map,
        _ => return Err(AppError::bad_request("tool args must be a JSON object")),
    };
    let allowlist: &[&str] = match tool {
        "list_dir" => &["path", "max_depth", "max_entries"],
        "read_file" => &["path", "start_line", "end_line"],
        "write_file" => &["path", "content", "create_dirs"],
        "run_command" => &["command", "cwd", "timeout_secs"],
        _ => return Err(AppError::bad_request("unsupported personal agent local tool")),
    };
    let mut clean = serde_json::Map::new();
    for (k, v) in obj {
        if allowlist.contains(&k.as_str()) {
            clean.insert(k, v);
        }
    }
    Ok(Value::Object(clean))
}

pub(crate) fn map_host_rpc_error(raw: &str) -> AppError {
    let (code, msg) = match raw.split_once(':') {
        Some((c, rest)) => (c.trim(), rest.trim()),
        None => ("", raw.trim()),
    };
    let message = if msg.is_empty() { raw.trim() } else { msg };
    match code {
        "unauthorized_host_role" => {
            AppError::coded(StatusCode::FORBIDDEN, "unauthorized_host_role", message)
        }
        "stale_request_grants_version" => AppError::coded(
            StatusCode::FORBIDDEN,
            "stale_request_grants_version",
            message,
        ),
        "local_tools_disabled" => {
            AppError::coded(StatusCode::FORBIDDEN, "local_tools_disabled", message)
        }
        "harness_disabled" => AppError::coded(StatusCode::FORBIDDEN, "harness_disabled", message),
        "cloud_control_disabled" => {
            AppError::coded(StatusCode::FORBIDDEN, "cloud_control_disabled", message)
        }
        "no_authorized_directories" => {
            AppError::coded(StatusCode::FORBIDDEN, "no_authorized_directories", message)
        }
        "path_outside_authorized_dirs" => AppError::coded(
            StatusCode::FORBIDDEN,
            "path_outside_authorized_dirs",
            message,
        ),
        "path_outside_task_scope" => {
            AppError::coded(StatusCode::FORBIDDEN, "path_outside_task_scope", message)
        }
        "sensitive_path" => AppError::coded(StatusCode::FORBIDDEN, "sensitive_path", message),
        "approval_required" => AppError::coded(StatusCode::FORBIDDEN, "approval_required", message),
        "host_not_paired" => AppError::coded(StatusCode::FORBIDDEN, "host_not_paired", message),
        "artifact_forbidden" => {
            AppError::coded(StatusCode::FORBIDDEN, "artifact_forbidden", message)
        }
        "artifact_not_found" => {
            AppError::coded(StatusCode::NOT_FOUND, "artifact_not_found", message)
        }
        "artifact_not_file" => {
            AppError::coded(StatusCode::BAD_REQUEST, "artifact_not_file", message)
        }
        "artifact_empty" => AppError::coded(StatusCode::BAD_REQUEST, "artifact_empty", message),
        "artifact_too_large" | "quota_or_size_exceeded" => AppError::coded(
            StatusCode::PAYLOAD_TOO_LARGE,
            "quota_or_size_exceeded",
            message,
        ),
        "artifact_conflict" => AppError::coded(StatusCode::CONFLICT, "artifact_conflict", message),
        "stale_grants_cache" => {
            AppError::coded(StatusCode::CONFLICT, "stale_grants_cache", message)
        }
        "operation_conflict" => {
            AppError::coded(StatusCode::CONFLICT, "operation_conflict", message)
        }
        "host_id_mismatch" => AppError::coded(StatusCode::CONFLICT, "host_id_mismatch", message),
        _ => AppError::bad_request(message),
    }
}

pub(crate) async fn invoke_personal_agent_rpc<F>(
    st: &SharedState,
    owner_id: Uuid,
    host_id: Uuid,
    method: &str,
    timeout: Duration,
    mut build_params: F,
) -> AppResult<Value>
where
    F: FnMut(i64) -> Value,
{
    let start_epoch = st.restore_epoch.load(Ordering::Acquire);
    let deadline = tokio::time::Instant::now() + timeout;

    for attempt in 0..2 {
        if st.maintenance.load(Ordering::Acquire)
            || st.restore_epoch.load(Ordering::Acquire) != start_epoch
        {
            return Err(maintenance_err());
        }
        if deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .is_zero()
        {
            return Err(AppError::bad_gateway("宿主机器响应超时"));
        }

        let (_role, grants_version) =
            require_active_human_host_operator(st, owner_id, host_id).await?;

        if st.maintenance.load(Ordering::Acquire)
            || st.restore_epoch.load(Ordering::Acquire) != start_epoch
        {
            return Err(maintenance_err());
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(AppError::bad_gateway("宿主机器响应超时"));
        }

        let params = build_params(grants_version);
        match crate::acp::call_personal_agent_host_rpc(st, host_id, method, params, remaining)
            .await?
        {
            Ok(data) => return Ok(data),
            Err(host_err) => {
                let is_stale_cache = host_err.trim_start().starts_with("stale_grants_cache:");
                if is_stale_cache && attempt == 0 {
                    if st.maintenance.load(Ordering::Acquire)
                        || st.restore_epoch.load(Ordering::Acquire) != start_epoch
                    {
                        return Err(maintenance_err());
                    }
                    if deadline
                        .saturating_duration_since(tokio::time::Instant::now())
                        .is_zero()
                    {
                        return Err(AppError::bad_gateway("宿主机器响应超时"));
                    }
                    // 宿主授权缓存过期或版本落后：先重验权限，再强制推送最新 host_grants_sync 后重试一次。
                    let _ = require_active_human_host_operator(st, owner_id, host_id).await?;
                    if st.maintenance.load(Ordering::Acquire)
                        || st.restore_epoch.load(Ordering::Acquire) != start_epoch
                    {
                        return Err(maintenance_err());
                    }
                    if deadline
                        .saturating_duration_since(tokio::time::Instant::now())
                        .is_zero()
                    {
                        return Err(AppError::bad_gateway("宿主机器响应超时"));
                    }
                    crate::supervisor::relay::push_host_grants_sync(st, host_id, false).await;
                    continue;
                }
                return Err(map_host_rpc_error(&host_err));
            }
        }
    }
    Err(AppError::coded(
        StatusCode::CONFLICT,
        "stale_grants_cache",
        "宿主授权缓存同步失败",
    ))
}

fn sanitize_allowed_roots(val: Option<&Value>) -> Vec<String> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in arr {
        let Some(raw) = item.as_str() else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.contains('\0') || trimmed.chars().count() > 1024 {
            continue;
        }
        let key = super::tasks::normalize_host_path_key(trimmed)
            .map(|(_, k)| k)
            .unwrap_or_else(|_| trimmed.to_string());
        if seen.insert(key) {
            out.push(trimmed.to_string());
            if out.len() >= 64 {
                break;
            }
        }
    }
    out
}

pub(crate) fn extract_allowed_roots(capabilities: &Value) -> Vec<String> {
    sanitize_allowed_roots(capabilities.get("allowed_roots"))
}

/// 仅从本机显式添加和授权的来源（allowed_roots 与 source='manual' 的项目目录）收集直接工具根目录；
/// 来自 hook 或未经确认来源的目录绝不作为直接工具权限来源。
pub(crate) fn extract_authorized_direct_roots(capabilities: &Value, projects: &Value) -> Vec<String> {
    let mut out = extract_allowed_roots(capabilities);
    let mut seen: std::collections::HashSet<String> = out
        .iter()
        .map(|s| {
            super::tasks::normalize_host_path_key(s)
                .map(|(_, k)| k)
                .unwrap_or_else(|_| s.clone())
        })
        .collect();
    if let Some(arr) = projects.as_array() {
        for proj in arr {
            if proj.get("source").and_then(Value::as_str) != Some("manual") {
                continue;
            }
            if let Some(dirs) = proj.get("directories").and_then(Value::as_array) {
                for d in dirs {
                    let Some(raw) = d.as_str() else {
                        continue;
                    };
                    let trimmed = raw.trim();
                    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.chars().count() > 1024 {
                        continue;
                    }
                    let key = super::tasks::normalize_host_path_key(trimmed)
                        .map(|(_, k)| k)
                        .unwrap_or_else(|_| trimmed.to_string());
                    if seen.insert(key) {
                        out.push(trimmed.to_string());
                        if out.len() >= 128 {
                            return out;
                        }
                    }
                }
            }
        }
    }
    out
}

pub(crate) async fn require_paired_host_operator_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner_id: Uuid,
    host_id: Uuid,
) -> AppResult<(HostRole, String, i64)> {
    let row = sqlx::query_as::<_, (String, String, i64, bool, bool)>(
        "SELECT g.role, h.name, h.grants_version,
                EXISTS (
                    SELECT 1 FROM acp_host_grants og
                      JOIN users ou ON ou.id = og.user_id
                     WHERE og.host_id = h.id
                       AND og.role = 'owner'
                       AND ou.disabled_at IS NULL
                ) AS has_active_owner,
                EXISTS (
                    SELECT 1 FROM acp_host_tokens ht
                     WHERE ht.host_id = h.id
                       AND ht.revoked_at IS NULL
                       AND (ht.expires_at IS NULL OR ht.expires_at > now())
                ) AS has_active_token
           FROM acp_hosts h
           JOIN acp_host_grants g ON g.host_id = h.id
           JOIN users u ON u.id = g.user_id
          WHERE h.id = $1
            AND g.user_id = $2
            AND u.account_kind = 'human'
            AND u.disabled_at IS NULL
          FOR SHARE OF h",
    )
    .bind(host_id)
    .bind(owner_id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| AppError::not_found("host not found"))?;

    if !row.3 {
        return Err(AppError::forbidden("宿主没有可用 owner"));
    }
    if !row.4 {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "host_not_paired",
            "目标宿主配对凭据已撤销或失效，请重新配对",
        ));
    }
    let role = HostRole::from_str(&row.0)
        .ok_or_else(|| AppError::forbidden("insufficient host role"))?;
    if role < HostRole::Operator {
        return Err(AppError::forbidden("insufficient host role"));
    }
    Ok((role, row.1, row.2))
}

async fn upsert_snapshot(
    st: &SharedState,
    host_id: Uuid,
    user_id: Uuid,
    payload: &Value,
) -> AppResult<()> {
    let encoded_len = serde_json::to_vec(payload).map(|v| v.len()).unwrap_or(usize::MAX);
    if encoded_len > MAX_SNAPSHOT_JSON_BYTES {
        return Err(AppError::bad_request("host capabilities snapshot too large"));
    }
    let local_tools_enabled = payload
        .get("local_tools_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let approval_mode = payload
        .get("approval_mode")
        .and_then(Value::as_str)
        .filter(|s| ALLOWED_APPROVAL_MODES.contains(s))
        .unwrap_or("auto_read");
    let default_harness = payload
        .get("default_harness")
        .and_then(Value::as_str)
        .filter(|s| ALLOWED_DEFAULT_HARNESSES.contains(s))
        .unwrap_or("auto");
    let harnesses = payload
        .get("harnesses")
        .filter(|v| v.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));
    let projects = payload
        .get("projects")
        .filter(|v| v.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));
    let mut capabilities = payload
        .get("capabilities")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let allowed_roots = sanitize_allowed_roots(
        payload
            .get("allowed_roots")
            .or_else(|| capabilities.get("allowed_roots")),
    );
    if let Some(obj) = capabilities.as_object_mut() {
        obj.insert("allowed_roots".to_string(), json!(allowed_roots));
    }

    sqlx::query(
        "INSERT INTO agent_host_snapshots
             (host_id, user_id, local_tools_enabled, approval_mode, default_harness,
              harnesses_json, projects_json, capabilities_json, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now())
         ON CONFLICT (host_id, user_id) DO UPDATE
            SET local_tools_enabled = EXCLUDED.local_tools_enabled,
                approval_mode = EXCLUDED.approval_mode,
                default_harness = EXCLUDED.default_harness,
                harnesses_json = EXCLUDED.harnesses_json,
                projects_json = EXCLUDED.projects_json,
                capabilities_json = EXCLUDED.capabilities_json,
                updated_at = now()",
    )
    .bind(host_id)
    .bind(user_id)
    .bind(local_tools_enabled)
    .bind(approval_mode)
    .bind(default_harness)
    .bind(harnesses)
    .bind(projects)
    .bind(capabilities)
    .execute(&st.pool)
    .await?;
    Ok(())
}

/// 处理来自已鉴权 `personal_agent_v1` 宿主连接上报的本机能力快照。
/// 只接受已校验宿主本身，且仅为当前仍拥有该宿主 owner/operator 授权的活跃人类账号落库。
pub(crate) async fn apply_host_capabilities_sync(st: &SharedState, host_id: Uuid, frame: &Value) {
    let Some(account_user_id) = frame
        .get("account_user_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s.trim()).ok())
    else {
        return;
    };
    if let Some(reported_hid) = frame
        .get("host_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s.trim()).ok())
    {
        if reported_hid != host_id {
            return;
        }
    }
    let epoch = st.restore_epoch.load(Ordering::Acquire);
    if st.maintenance.load(Ordering::Acquire) {
        return;
    }
    if require_active_human_host_operator(st, account_user_id, host_id)
        .await
        .is_err()
    {
        return;
    }
    let Some(_storage) = crate::backup::storage_operation(st) else {
        return;
    };
    if st.restore_epoch.load(Ordering::Acquire) != epoch {
        return;
    }
    if let Err(err) = upsert_snapshot(st, host_id, account_user_id, frame).await {
        tracing::warn!(%host_id, %account_user_id, error = ?err, "failed to store pa_capabilities_sync");
    }
}

/// 向在线 `personal_agent_v1` 宿主实时查询当前主人的本机控制开关、Harness 列表与项目清单。
pub async fn query_host_capabilities(
    st: &SharedState,
    owner_id: Uuid,
    host_id: Uuid,
) -> AppResult<Value> {
    let epoch = st.restore_epoch.load(Ordering::Acquire);
    if st.maintenance.load(Ordering::Acquire) {
        return Err(maintenance_err());
    }
    let data = invoke_personal_agent_rpc(
        st,
        owner_id,
        host_id,
        "pa_get_capabilities",
        CAPABILITIES_RPC_TIMEOUT,
        |grants_version| {
            json!({
                "protocol": PERSONAL_AGENT_PROTOCOL,
                "host_id": host_id,
                "requester_user_id": owner_id,
                "grants_version": grants_version,
            })
        },
    )
    .await?;
    let Some(_storage) = crate::backup::storage_operation(st) else {
        return Err(maintenance_err());
    };
    if st.restore_epoch.load(Ordering::Acquire) != epoch {
        return Err(maintenance_err());
    }
    let _ = upsert_snapshot(st, host_id, owner_id, &data).await;
    Ok(data)
}

/// 在指定在线 `conn_id` 上刷新当前主人的本机能力快照（不在网络等待期间持有存储锁）。
pub(crate) async fn query_host_capabilities_on_conn(
    st: &SharedState,
    owner_id: Uuid,
    host_id: Uuid,
    conn_id: Uuid,
) -> AppResult<Value> {
    let epoch = st.restore_epoch.load(Ordering::Acquire);
    let deadline = tokio::time::Instant::now() + CAPABILITIES_RPC_TIMEOUT;
    for attempt in 0..2 {
        if st.maintenance.load(Ordering::Acquire) || st.restore_epoch.load(Ordering::Acquire) != epoch
        {
            return Err(maintenance_err());
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(AppError::bad_gateway("宿主机器响应超时"));
        }
        let inflight = {
            let Some(_storage) = crate::backup::storage_operation(st) else {
                return Err(maintenance_err());
            };
            if st.restore_epoch.load(Ordering::Acquire) != epoch {
                return Err(maintenance_err());
            }
            let (_role, grants_version) =
                require_active_human_host_operator(st, owner_id, host_id).await?;
            crate::acp::start_personal_agent_host_rpc_on_conn(
                st,
                host_id,
                conn_id,
                "pa_get_capabilities",
                json!({
                    "protocol": PERSONAL_AGENT_PROTOCOL,
                    "host_id": host_id,
                    "requester_user_id": owner_id,
                    "grants_version": grants_version,
                }),
            )?
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(AppError::bad_gateway("宿主机器响应超时"));
        }
        match inflight.wait(remaining).await? {
            Ok(data) => {
                let Some(_storage) = crate::backup::storage_operation(st) else {
                    return Err(maintenance_err());
                };
                if st.restore_epoch.load(Ordering::Acquire) != epoch {
                    return Err(maintenance_err());
                }
                if st
                    .acp_hosts
                    .get(&host_id)
                    .is_some_and(|c| c.conn_id == conn_id)
                {
                    let _ = upsert_snapshot(st, host_id, owner_id, &data).await;
                }
                return Ok(data);
            }
            Err(host_err) => {
                if host_err.trim_start().starts_with("stale_grants_cache:") && attempt == 0 {
                    if st.maintenance.load(Ordering::Acquire)
                        || st.restore_epoch.load(Ordering::Acquire) != epoch
                    {
                        return Err(maintenance_err());
                    }
                    if deadline
                        .saturating_duration_since(tokio::time::Instant::now())
                        .is_zero()
                    {
                        return Err(AppError::bad_gateway("宿主机器响应超时"));
                    }
                    let _ = require_active_human_host_operator(st, owner_id, host_id).await?;
                    if st.maintenance.load(Ordering::Acquire)
                        || st.restore_epoch.load(Ordering::Acquire) != epoch
                    {
                        return Err(maintenance_err());
                    }
                    if deadline
                        .saturating_duration_since(tokio::time::Instant::now())
                        .is_zero()
                    {
                        return Err(AppError::bad_gateway("宿主机器响应超时"));
                    }
                    crate::supervisor::relay::push_host_grants_sync(st, host_id, false).await;
                    continue;
                }
                return Err(map_host_rpc_error(&host_err));
            }
        }
    }
    Err(AppError::coded(
        StatusCode::CONFLICT,
        "stale_grants_cache",
        "宿主授权缓存同步失败",
    ))
}

/// 服务端受控的个人 Agent 直接工具执行兼容封装：
/// 统一走宿主持久幂等异步路径 `pa_op_submit`（15s 接单）+ `pa_op_status` 轮询，
/// 不再保留任何绕过幂等的同步 `pa_exec_local_tool` 路径。
pub async fn execute_local_tool(
    st: &SharedState,
    owner_id: Uuid,
    host_id: Uuid,
    tool: &str,
    args: Value,
) -> AppResult<Value> {
    let tool = tool.trim();
    if !ALLOWED_LOCAL_TOOLS.contains(&tool) {
        return Err(AppError::bad_request(format!(
            "unsupported personal agent local tool: {tool}"
        )));
    }
    let clean_args = sanitize_local_tool_args(tool, args)?;
    let task_id = Uuid::new_v4();
    let op_id = Uuid::new_v4();

    let receipt = invoke_personal_agent_rpc(
        st,
        owner_id,
        host_id,
        "pa_op_submit",
        SUBMIT_ACCEPT_RPC_TIMEOUT,
        |grants_version| {
            json!({
                "protocol": PERSONAL_AGENT_PROTOCOL,
                "host_id": host_id,
                "requester_user_id": owner_id,
                "grants_version": grants_version,
                "task_id": task_id,
                "operation_id": op_id,
                "kind": "create",
                "task_kind": "local_tool",
                "executor": tool,
                "params": clean_args,
            })
        },
    )
    .await?;

    let deadline = tokio::time::Instant::now() + LOCAL_TOOL_WAIT_TIMEOUT;
    let mut latest = receipt;
    loop {
        match latest.get("status").and_then(Value::as_str) {
            Some("completed") => {
                return Ok(json!({
                    "tool": tool,
                    "host_id": host_id,
                    "requester_user_id": owner_id,
                    "verified_role": latest.get("verified_role").cloned().unwrap_or(Value::Null),
                    "grants_version": latest.get("grants_version").cloned().unwrap_or(Value::Null),
                    "result": latest.get("result").cloned().unwrap_or(Value::Null),
                    "summary": latest.get("result_summary").cloned().unwrap_or(Value::Null),
                    "content": latest
                        .get("latest_event")
                        .and_then(|e| e.get("content"))
                        .cloned()
                        .unwrap_or(Value::Null),
                }));
            }
            Some("failed") => {
                let code = latest
                    .get("error_code")
                    .and_then(Value::as_str)
                    .unwrap_or("local_tool_failed");
                let msg = latest
                    .get("error_message")
                    .and_then(Value::as_str)
                    .unwrap_or("本机工具执行失败");
                return Err(map_host_rpc_error(&format!("{code}: {msg}")));
            }
            Some("canceled") => {
                return Err(AppError::conflict("本机工具操作已取消"));
            }
            _ => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(AppError::bad_gateway("等待宿主机执行结果超时"));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        latest = invoke_personal_agent_rpc(
            st,
            owner_id,
            host_id,
            "pa_op_status",
            SUBMIT_ACCEPT_RPC_TIMEOUT,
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
        .await?;
    }
}

fn host_view_from_row(st: &SharedState, row: &sqlx::postgres::PgRow) -> PersonalAgentHostView {
    let host_id: Uuid = row.get("host_id");
    let db_online: bool = row.get("online");
    let conn_caps = st
        .acp_hosts
        .get(&host_id)
        .map(|c| (true, c.personal_agent_v1));
    let (live_online, personal_agent_v1) = conn_caps.unwrap_or((false, false));
    let capabilities: Value = row.get("capabilities_json");
    let allowed_roots = extract_allowed_roots(&capabilities);
    PersonalAgentHostView {
        host_id,
        name: row.get("name"),
        os: row.get("os"),
        online: db_online && live_online,
        personal_agent_v1: db_online && live_online && personal_agent_v1,
        my_role: row.get("my_role"),
        grants_version: row.get("grants_version"),
        bound_machine_id: row.get("bound_machine_id"),
        bound_machine_name: row.get("bound_machine_name"),
        bound_at: row.get("bound_at"),
        local_tools_enabled: row.get("local_tools_enabled"),
        approval_mode: row.get("approval_mode"),
        default_harness: row.get("default_harness"),
        allowed_roots,
        harnesses: row.get("harnesses_json"),
        projects: row.get("projects_json"),
        capabilities,
        snapshot_updated_at: row.get("snapshot_updated_at"),
    }
}

async fn query_allowed_hosts_rows(
    st: &SharedState,
    owner_id: Uuid,
    single_host_id: Option<Uuid>,
) -> AppResult<Vec<PersonalAgentHostView>> {
    let rows = sqlx::query(
        "SELECT h.id AS host_id, h.name, h.os, h.online, h.grants_version,
                g.role AS my_role,
                bt.id AS bound_machine_id,
                bt.name AS bound_machine_name,
                bt.host_bound_at AS bound_at,
                COALESCE(s.local_tools_enabled, false) AS local_tools_enabled,
                COALESCE(s.approval_mode, 'auto_read') AS approval_mode,
                COALESCE(s.default_harness, 'auto') AS default_harness,
                COALESCE(s.harnesses_json, '[]'::jsonb) AS harnesses_json,
                COALESCE(s.projects_json, '[]'::jsonb) AS projects_json,
                COALESCE(s.capabilities_json, '{}'::jsonb) AS capabilities_json,
                s.updated_at AS snapshot_updated_at
           FROM acp_hosts h
           JOIN acp_host_grants g ON g.host_id = h.id AND g.user_id = $1
           JOIN users u ON u.id = g.user_id
           LEFT JOIN LATERAL (
               SELECT t.id, t.name, t.host_bound_at
                 FROM harness_tokens t
                WHERE t.user_id = $1
                  AND t.host_id = h.id
                  AND EXISTS (
                      SELECT 1 FROM acp_host_tokens ht
                       WHERE ht.host_id = h.id
                         AND ht.revoked_at IS NULL
                         AND (ht.expires_at IS NULL OR ht.expires_at > now())
                  )
                LIMIT 1
           ) bt ON true
           LEFT JOIN agent_host_snapshots s
             ON s.host_id = h.id AND s.user_id = $1
          WHERE u.account_kind = 'human'
            AND u.disabled_at IS NULL
            AND g.role IN ('owner', 'operator')
            AND EXISTS (
                SELECT 1 FROM acp_host_grants og
                  JOIN users ou ON ou.id = og.user_id
                 WHERE og.host_id = h.id
                   AND og.role = 'owner'
                   AND ou.disabled_at IS NULL
            )
            AND ($2::uuid IS NULL OR h.id = $2)
          ORDER BY h.online DESC, h.last_seen DESC, h.name ASC",
    )
    .bind(owner_id)
    .bind(single_host_id)
    .fetch_all(&st.pool)
    .await?;

    Ok(rows.iter().map(|r| host_view_from_row(st, r)).collect())
}

/// 列出当前主人拥有 owner/operator 授权的机器、绑定状态、项目清单与 Harness 入口。
pub async fn list_allowed_hosts_for_owner(
    st: &SharedState,
    owner_id: Uuid,
    refresh_live: bool,
) -> AppResult<Vec<PersonalAgentHostView>> {
    let start_epoch = st.restore_epoch.load(Ordering::Acquire);
    if st.maintenance.load(Ordering::Acquire) {
        return Err(maintenance_err());
    }
    let hosts = query_allowed_hosts_rows(st, owner_id, None).await?;
    if !refresh_live {
        return Ok(hosts);
    }
    let live_ids: Vec<Uuid> = hosts
        .iter()
        .filter(|h| h.online && h.personal_agent_v1)
        .map(|h| h.host_id)
        .collect();
    if live_ids.is_empty() {
        return Ok(hosts);
    }
    for hid in live_ids {
        if st.maintenance.load(Ordering::Acquire)
            || st.restore_epoch.load(Ordering::Acquire) != start_epoch
        {
            return Err(maintenance_err());
        }
        if let Err(err) = query_host_capabilities(st, owner_id, hid).await {
            if is_maintenance_err(&err) {
                return Err(err);
            }
        }
    }
    if st.maintenance.load(Ordering::Acquire)
        || st.restore_epoch.load(Ordering::Acquire) != start_epoch
    {
        return Err(maintenance_err());
    }
    query_allowed_hosts_rows(st, owner_id, None).await
}

pub async fn get_allowed_host_for_owner(
    st: &SharedState,
    owner_id: Uuid,
    host_id: Uuid,
    refresh_live: bool,
) -> AppResult<PersonalAgentHostView> {
    let start_epoch = st.restore_epoch.load(Ordering::Acquire);
    if st.maintenance.load(Ordering::Acquire) {
        return Err(maintenance_err());
    }
    let _ = require_active_human_host_operator(st, owner_id, host_id).await?;
    if refresh_live
        && st
            .acp_hosts
            .get(&host_id)
            .is_some_and(|c| c.personal_agent_v1)
    {
        if st.maintenance.load(Ordering::Acquire)
            || st.restore_epoch.load(Ordering::Acquire) != start_epoch
        {
            return Err(maintenance_err());
        }
        if let Err(err) = query_host_capabilities(st, owner_id, host_id).await {
            if is_maintenance_err(&err) {
                return Err(err);
            }
        }
    }
    if st.maintenance.load(Ordering::Acquire)
        || st.restore_epoch.load(Ordering::Acquire) != start_epoch
    {
        return Err(maintenance_err());
    }
    query_allowed_hosts_rows(st, owner_id, Some(host_id))
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| AppError::not_found("host not found"))
}

/// 旧版桌面升级迁移校验：要求当前活跃人类账号为该宿主的 owner，且有效 `host_token`、`install_id`
/// 与 `acp_host_tokens.created_by_user_id`（或历史无 creator 时的唯一活跃 owner）均能明确证明归属；
/// 证据不足时拒绝认领，由客户端保留旧 `host-auth.json` 并走手动重新配对。
pub async fn verify_legacy_host_claim(
    st: &SharedState,
    owner_id: Uuid,
    host_id: Uuid,
    req: VerifyLegacyHostReq,
) -> AppResult<LegacyHostClaimView> {
    let mut tx = st.pool.begin().await?;
    let verified = verify_host_credential_in_tx(
        &mut tx,
        owner_id,
        host_id,
        &req.host_token,
        req.install_id,
        HostRole::Owner,
    )
    .await?;
    tx.commit().await?;

    let ownership_proven = match verified.token_created_by_user_id {
        Some(creator) => creator == owner_id,
        None => {
            verified.legacy_owner_id == Some(owner_id) && verified.active_owner_count == 1
        }
    };
    if !ownership_proven {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "legacy_claim_unverified",
            "无法确认该旧宿主凭据属于当前账号，请手动重新配对",
        ));
    }

    Ok(LegacyHostClaimView {
        verified: true,
        host_id,
        my_role: verified.role.as_str().to_string(),
    })
}

/// 受控绑定：在当前登录用户对目标 `host_id` 具备 owner/operator 授权，且 `host_token` + `install_id`
/// 通过配对校验的前提下，将该用户的 `harness_tokens.id` 唯一绑定到该 `acp_hosts.id`。
pub async fn bind_host_harness(
    st: &SharedState,
    owner_id: Uuid,
    host_id: Uuid,
    req: BindHostHarnessReq,
) -> AppResult<HostHarnessBindingView> {
    let _guard = st.lock_harness(owner_id).await;
    let mut tx = st.pool.begin().await?;

    let verified = verify_host_credential_in_tx(
        &mut tx,
        owner_id,
        host_id,
        &req.host_token,
        req.install_id,
        HostRole::Operator,
    )
    .await?;

    let prev_host_id: Option<Option<Uuid>> = sqlx::query_scalar(
        "SELECT host_id
           FROM harness_tokens
          WHERE id = $1 AND user_id = $2
          FOR UPDATE",
    )
    .bind(req.machine_id)
    .bind(owner_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(prev_host_id) = prev_host_id else {
        return Err(AppError::not_found("机器不存在"));
    };

    // 保证同一用户在同一宿主上只有唯一有效归属：先解绑旧记录再写入目标记录，
    // 并立即收敛被顶替机器及原宿主关联的待补提醒，避免后续离开时误提醒。
    let displaced_ids = sqlx::query_scalar::<_, Uuid>(
        "UPDATE harness_tokens
            SET host_id = NULL, host_bound_at = NULL
          WHERE user_id = $1 AND host_id = $2 AND id <> $3
         RETURNING id",
    )
    .bind(owner_id)
    .bind(host_id)
    .bind(req.machine_id)
    .fetch_all(&mut *tx)
    .await?;
    for displaced_id in displaced_ids {
        super::notifications::resolve_machine_reminders_in_tx(&mut tx, owner_id, displaced_id)
            .await?;
    }
    if prev_host_id.is_some_and(|old_hid| old_hid != host_id) {
        super::notifications::resolve_machine_reminders_in_tx(&mut tx, owner_id, req.machine_id)
            .await?;
    }

    let (machine_name, bound_at): (String, DateTime<Utc>) = sqlx::query_as(
        "UPDATE harness_tokens
            SET host_id = $3, host_bound_at = now()
          WHERE id = $1 AND user_id = $2
          RETURNING name, host_bound_at",
    )
    .bind(req.machine_id)
    .bind(owner_id)
    .bind(host_id)
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;
    drop(_guard);

    api::notify(st, &[owner_id], "personal_agent");
    Ok(HostHarnessBindingView {
        host_id,
        machine_id: req.machine_id,
        machine_name,
        my_role: verified.role.as_str().to_string(),
        bound_at,
    })
}

pub async fn unbind_host_harness(
    st: &SharedState,
    owner_id: Uuid,
    host_id: Uuid,
) -> AppResult<bool> {
    let _guard = st.lock_harness(owner_id).await;
    let mut tx = st.pool.begin().await?;
    let unbound_ids = sqlx::query_scalar::<_, Uuid>(
        "UPDATE harness_tokens
            SET host_id = NULL, host_bound_at = NULL
          WHERE user_id = $1 AND host_id = $2
         RETURNING id",
    )
    .bind(owner_id)
    .bind(host_id)
    .fetch_all(&mut *tx)
    .await?;
    for machine_id in &unbound_ids {
        super::notifications::resolve_machine_reminders_in_tx(&mut tx, owner_id, *machine_id)
            .await?;
    }
    sqlx::query("DELETE FROM agent_host_snapshots WHERE host_id = $1 AND user_id = $2")
        .bind(host_id)
        .bind(owner_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    drop(_guard);

    api::notify(st, &[owner_id], "personal_agent");
    Ok(!unbound_ids.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_local_tool_args_strips_untrusted_privilege_and_env_fields() {
        let dirty = json!({
            "path": "/repo/chat",
            "max_depth": 2,
            "role": "owner",
            "requester_host_role": "owner",
            "trigger_kind": "cron",
            "approved": true,
            "local_tools_enabled": true,
            "env": { "LD_PRELOAD": "/evil.so" },
            "grants_version": 999
        });
        let clean = sanitize_local_tool_args("list_dir", dirty).unwrap();
        assert_eq!(clean, json!({ "path": "/repo/chat", "max_depth": 2 }));

        let cmd_clean = sanitize_local_tool_args(
            "run_command",
            json!({
                "command": "echo hi",
                "cwd": "/repo/chat",
                "timeout_secs": 10,
                "env": { "PATH": "/evil" },
                "trigger_kind": "cron"
            }),
        )
        .unwrap();
        assert_eq!(
            cmd_clean,
            json!({ "command": "echo hi", "cwd": "/repo/chat", "timeout_secs": 10 })
        );
        assert!(sanitize_local_tool_args("post_message", json!({})).is_err());
        assert!(sanitize_local_tool_args("list_dir", json!(["bad"])).is_err());
    }
}
