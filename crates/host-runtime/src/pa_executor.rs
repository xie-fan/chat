//! Durable SQLite-backed asynchronous executor and event outbox for Personal Agent (`personal_agent_v1`).
//!
//! All direct local tool operations and Harness dispatches go through a single idempotent
//! `pa_op_submit` / `pa_op_status` / `pa_op_cancel` / `pa_op_verify_write` pipeline shared by CLI
//! and Tauri desktop.

mod antigravity;
mod cli_exec;
mod cli_parse;
mod cli_protocol;
pub(crate) mod cli_resolve;
#[cfg(test)]
mod cli_tests;
mod format;
mod store;

use crate::auth::HostAuthStore;
use crate::daemon::HostRuntime;
use crate::personal_agent::{
    normalize_server_url, GrantCheckResult, PersonalAgentLocalSettings, PersonalAgentScope,
    PERSONAL_AGENT_HARNESS_IDS, PERSONAL_AGENT_LOCAL_TOOLS, PERSONAL_AGENT_PROTOCOL,
};
use crate::tools::{self, LocalToolPolicy, RunCommandOutcome};
use chrono::Utc;
use format::{
    compact_result_value_for_status, enforce_compact_json_budget, format_local_tool_outcome,
    normalize_outbox_event, MAX_PA_PAYLOAD_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use tokio::sync::watch;
use uuid::Uuid;

pub const PA_RPC_METHODS: &[&str] = &[
    "pa_get_capabilities",
    "pa_op_submit",
    "pa_op_status",
    "pa_op_cancel",
    "pa_op_verify_write",
    "pa_upload_artifact",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaOperationRow {
    pub server_url: String,
    pub host_id: String,
    pub account_user_id: String,
    pub operation_id: String,
    pub task_id: String,
    pub kind: String,
    pub task_kind: String,
    pub executor: String,
    pub request_hash: String,
    pub request_json: String,
    pub status: String,
    pub receipt_id: String,
    pub approval_id: Option<String>,
    pub approval_status: Option<String>,
    pub cancel_requested: bool,
    pub native_session_id: Option<String>,
    pub result_summary: Option<String>,
    pub result_json: Option<String>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub side_effect_risk: bool,
    pub exec_started: bool,
    pub created_at: String,
    pub updated_at: String,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaOutboxEvent {
    pub event_id: String,
    pub server_url: String,
    pub host_id: String,
    pub account_user_id: String,
    pub task_id: String,
    pub operation_id: String,
    pub kind: String,
    pub native_session_id: Option<String>,
    pub native_turn_id: Option<String>,
    pub summary: String,
    pub content: String,
    pub artifacts_json: String,
    pub payload_json: String,
    pub occurred_at: String,
    pub acked_at: Option<String>,
    pub attempts: i64,
    pub last_sent_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone)]
pub enum PaSubmitOutcome {
    Accepted(PaOperationRow),
    Replayed(PaOperationRow),
    Conflict,
}

#[derive(Debug, Clone)]
pub enum PaCancelOutcome {
    NotFound,
    AlreadyTerminal(PaOperationRow),
    CanceledImmediately(PaOperationRow),
    CancelRequested(PaOperationRow),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaCancelScopeFilter {
    All,
    Host {
        server_url: String,
        host_id: String,
    },
    Accounts {
        server_url: String,
        host_id: String,
        user_ids: Vec<String>,
    },
}

impl PaCancelScopeFilter {
    pub fn matches(&self, server_url: &str, host_id: &str, account_user_id: &str) -> bool {
        match self {
            PaCancelScopeFilter::All => true,
            PaCancelScopeFilter::Host {
                server_url: s,
                host_id: h,
            } => normalize_server_url(server_url) == normalize_server_url(s) && host_id == h.trim(),
            PaCancelScopeFilter::Accounts {
                server_url: s,
                host_id: h,
                user_ids,
            } => {
                normalize_server_url(server_url) == normalize_server_url(s)
                    && host_id == h.trim()
                    && user_ids.iter().any(|u| u.trim() == account_user_id)
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RevocationCancelReport {
    pub canceled_immediately: Vec<String>,
    pub stopping_local: Vec<String>,
    pub unstoppable_handed_off: Vec<String>,
}

pub(crate) struct VerifiedPaRpcContext {
    pub scope: PersonalAgentScope,
    pub verified_role: String,
    pub verified_version: i64,
}

struct RunningOpGuard {
    rt: HostRuntime,
    key: String,
}

impl Drop for RunningOpGuard {
    fn drop(&mut self) {
        self.rt.running_pa_ops.lock().unwrap().remove(&self.key);
    }
}

pub(crate) fn now_rfc3339() -> String {
    Utc::now().to_rfc3339()
}

pub(crate) fn is_terminal_pa_status(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "canceled")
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

pub(crate) fn compute_pa_request_hash(canonical_payload: &Value) -> String {
    let encoded = serde_json::to_vec(&canonicalize_json(canonical_payload)).unwrap_or_default();
    hex::encode(Sha256::digest(&encoded))
}

fn op_runtime_key(scope: &PersonalAgentScope, operation_id: &str) -> String {
    format!(
        "{}|{}|{}|{}",
        scope.server_url, scope.host_id, scope.account_user_id, operation_id
    )
}

fn parse_op_runtime_key(key: &str) -> Option<(&str, &str, &str, &str)> {
    let mut parts = key.rsplitn(4, '|');
    let op_id = parts.next()?;
    let user_id = parts.next()?;
    let host_id = parts.next()?;
    let server_url = parts.next()?;
    Some((server_url, host_id, user_id, op_id))
}

fn validate_owner_approval(
    params: &Value,
    task_id: &str,
    operation_id: &str,
    requester_user_id: &str,
    executor: &str,
    instruction: &str,
) -> Result<String, String> {
    let Some(appr) = params.get("owner_approval").and_then(Value::as_object) else {
        return Err("missing owner_approval".into());
    };
    let approval_id = appr
        .get("approval_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| Uuid::parse_str(s).is_ok())
        .ok_or_else(|| "invalid approval_id".to_string())?;
    let appr_task = appr
        .get("task_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let appr_op = appr
        .get("operation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let appr_by = appr
        .get("approved_by_user_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let appr_at = appr
        .get("approved_at")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let appr_exec = appr
        .get("executor")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let appr_instr = appr.get("instruction").and_then(Value::as_str);

    if appr_task != task_id
        || appr_op != operation_id
        || appr_by != requester_user_id
        || appr_at.is_empty()
        || (!appr_exec.is_empty() && appr_exec != executor)
    {
        return Err("owner_approval binding mismatch".into());
    }
    if !instruction.is_empty() {
        if appr_instr != Some(instruction) {
            return Err("owner_approval instruction mismatch".into());
        }
    } else if let Some(ai) = appr_instr {
        if !ai.is_empty() {
            return Err("owner_approval instruction mismatch".into());
        }
    }
    Ok(approval_id.to_string())
}

fn format_tool_error(err_val: &Value) -> (String, String) {
    let code = err_val
        .get("code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("local_tool_failed")
        .to_string();
    let msg = err_val
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("本机工具执行失败")
        .to_string();
    (code, msg)
}

fn op_to_response_json(
    op: &PaOperationRow,
    latest_ev: Option<&PaOutboxEvent>,
    verified_role: &str,
    verified_version: i64,
    replayed: bool,
) -> Value {
    let result_val = compact_result_value_for_status(op.result_json.as_deref());
    let latest_event = latest_ev.map(|e| {
        let norm = normalize_outbox_event(e);
        json!({
            "event_id": e.event_id,
            "task_id": e.task_id,
            "operation_id": e.operation_id,
            "kind": e.kind,
            "native_session_id": e.native_session_id,
            "native_turn_id": e.native_turn_id,
            "summary": norm.summary,
            "content": norm.content,
            "artifacts": norm.artifacts,
            "payload": norm.payload,
            "occurred_at": e.occurred_at,
            "acked": e.acked_at.is_some(),
        })
    });
    json!({
        "ok": true,
        "found": true,
        "replayed": replayed,
        "receipt_id": op.receipt_id,
        "status": op.status,
        "task_id": op.task_id,
        "operation_id": op.operation_id,
        "host_id": op.host_id,
        "requester_user_id": op.account_user_id,
        "kind": op.kind,
        "task_kind": op.task_kind,
        "executor": op.executor,
        "cancel_requested": op.cancel_requested,
        "approval_id": op.approval_id,
        "approval_status": op.approval_status,
        "native_session_id": op.native_session_id,
        "result_summary": op.result_summary,
        "result": result_val,
        "error_code": op.error_code,
        "error_message": op.error_message,
        "latest_event_id": latest_ev.map(|e| e.event_id.as_str()),
        "latest_event_kind": latest_ev.map(|e| e.kind.as_str()),
        "latest_event_acked": latest_ev.map(|e| e.acked_at.is_some()),
        "latest_event": latest_event,
        "verified_role": verified_role,
        "grants_version": verified_version,
    })
}

impl HostRuntime {
    pub(crate) fn verify_pa_rpc_auth(
        &self,
        params: &Value,
    ) -> Result<VerifiedPaRpcContext, String> {
        if !self.local_policy().cloud_control_enabled {
            return Err("cloud_control_disabled: 宿主机已关闭云端控制".into());
        }
        if params.get("protocol").and_then(Value::as_str) != Some(PERSONAL_AGENT_PROTOCOL) {
            return Err("invalid_protocol: 缺少或无效的 personal_agent_v1 协议声明".into());
        }
        let auth = self
            .current_auth()
            .ok_or_else(|| "host_id_mismatch: 宿主机未配对".to_string())?;
        let current_host_id = auth
            .host_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| self.engine.host_id());
        if current_host_id.is_empty() {
            return Err("host_id_mismatch: 宿主机缺少有效 host_id".into());
        }
        let req_host_id = params
            .get("host_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if req_host_id != current_host_id {
            return Err("host_id_mismatch: 请求 host_id 与当前宿主连接不匹配".into());
        }
        let requester_user_id = params
            .get("requester_user_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing_requester_user_id: 缺少服务端注入的请求者身份".to_string())?;
        let grants_version = params
            .get("grants_version")
            .and_then(Value::as_i64)
            .filter(|&v| v >= 0)
            .ok_or_else(|| "missing_grants_version: 缺少服务端注入的 grants_version".to_string())?;

        if self.desktop_account_scoped() && self.active_account().is_none() {
            return Err("unauthorized_host_role: 桌面端未登录".into());
        }
        if let Some(active) = self.active_account() {
            if active.server_url != normalize_server_url(&auth.server_url) {
                return Err("host_id_mismatch: 桌面端已切换服务器".into());
            }
            if active.user_id != requester_user_id {
                return Err("unauthorized_host_role: 请求者与当前桌面端登录账号不一致".into());
            }
        }
        if self
            .store
            .is_account_revoked(&auth.server_url, &current_host_id, requester_user_id)?
        {
            return Err("unauthorized_host_role: 当前账号的宿主授权已撤销".into());
        }

        let (verified_role, verified_version) = match self.store.verify_personal_agent_grant(
            &current_host_id,
            requester_user_id,
            grants_version,
        )? {
            GrantCheckResult::Authorized {
                role,
                grants_version,
            } => (role, grants_version),
            GrantCheckResult::StaleCache { reason } => {
                return Err(format!("stale_grants_cache: {reason}"));
            }
            GrantCheckResult::StaleRequest {
                cached_version,
                request_version,
            } => {
                return Err(format!(
                    "stale_request_grants_version: 请求版本 {request_version} 落后于宿主最新授权版本 {cached_version}"
                ));
            }
            GrantCheckResult::Unauthorized { reason } => {
                return Err(format!("unauthorized_host_role: {reason}"));
            }
        };

        let scope = PersonalAgentScope::new(&auth.server_url, &current_host_id, requester_user_id)?;
        Ok(VerifiedPaRpcContext {
            scope,
            verified_role,
            verified_version,
        })
    }

    pub(crate) async fn handle_pa_rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        let ctx = self.verify_pa_rpc_auth(&params)?;
        match method {
            "pa_get_capabilities" => {
                let settings = self.store.personal_agent_settings(&ctx.scope)?;
                self.refresh_cli_probe_cache(&settings).await;
                let mut payload =
                    settings.capabilities_payload(&ctx.scope.host_id, &ctx.scope.account_user_id);
                self.enrich_pa_capabilities(&settings, &mut payload);
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("verified_role".into(), json!(ctx.verified_role));
                    obj.insert("grants_version".into(), json!(ctx.verified_version));
                }
                Ok(payload)
            }
            "pa_op_submit" => self.handle_pa_op_submit(ctx, params).await,
            "pa_op_status" => self.handle_pa_op_status(ctx, params).await,
            "pa_op_cancel" => self.handle_pa_op_cancel(ctx, params).await,
            "pa_op_verify_write" => self.handle_pa_op_verify_write(ctx, params).await,
            "pa_upload_artifact" => self.handle_pa_upload_artifact(ctx, params).await,
            other => Err(format!("不支持的个人 Agent RPC 方法：{other}")),
        }
    }

    fn build_local_tool_policy(&self, settings: &PersonalAgentLocalSettings) -> LocalToolPolicy {
        let blocked_dir = self
            .data_dir
            .canonicalize()
            .unwrap_or_else(|_| self.data_dir.clone());
        LocalToolPolicy {
            authorized_roots: Some(settings.authorized_roots()),
            scrub_host_env: true,
            blocked_dirs: vec![blocked_dir],
        }
    }

    async fn handle_pa_upload_artifact(
        &self,
        ctx: VerifiedPaRpcContext,
        params: Value,
    ) -> Result<Value, String> {
        let task_id = params
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| Uuid::parse_str(s).is_ok())
            .ok_or_else(|| "invalid_params: 缺少有效的 task_id".to_string())?
            .to_string();
        let raw_path = params
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains('\0'))
            .ok_or_else(|| "invalid_params: 缺少有效的文件路径".to_string())?
            .to_string();
        let operation_id = params
            .get("operation_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if Uuid::parse_str(s).is_ok() {
                    Ok(s.to_string())
                } else {
                    Err("invalid_params: operation_id 格式无效".to_string())
                }
            })
            .transpose()?;
        let event_id = params
            .get("event_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if Uuid::parse_str(s).is_ok() {
                    Ok(s.to_string())
                } else {
                    Err("invalid_params: event_id 格式无效".to_string())
                }
            })
            .transpose()?;
        let client_upload_id = params
            .get("client_upload_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| Uuid::parse_str(s).is_ok())
            .map(str::to_string)
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let source = match params
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("on_demand")
        {
            "on_demand" => "on_demand",
            "host_upload" => "host_upload",
            _ => return Err("invalid_params: 不支持的产物来源标记".into()),
        };
        let deliver_message = params
            .get("deliver_message")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let caption = params
            .get("caption")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let settings = self.store.personal_agent_settings(&ctx.scope)?;
        if !settings.local_tools_enabled {
            return Err(
                "local_tools_disabled: 本机未开启「允许个人 Agent 控制本机」，无法读取本机产物文件"
                    .into(),
            );
        }
        if let Err((code, msg)) = settings.check_tool_approval("read_file") {
            return Err(format!("{code}: {msg}"));
        }

        let auth_roots = settings.authorized_roots();
        if auth_roots.is_empty() {
            return Err(
                "no_authorized_directories: 本机尚未配置已授权目录，无法读取产物文件".into(),
            );
        }
        let policy = self.build_local_tool_policy(&settings);

        let expanded = crate::pa_attachments::resolve_harness_work_dir(&raw_path);
        let canon = expanded
            .canonicalize()
            .map_err(|_| "artifact_not_found: 目标产物文件不存在或无法访问".to_string())?;
        if !canon.is_file() {
            return Err("artifact_not_file: 目标路径不是普通文件".into());
        }
        if tools::is_blocked_path(&canon, &policy) {
            return Err("sensitive_path: 目标路径属于敏感目录或凭证文件，拒绝上传".into());
        }
        if !crate::personal_agent::is_within_roots(&canon, &auth_roots) {
            return Err(
                "path_outside_authorized_dirs: 目标文件不在本机已授权目录范围内，拒绝上传".into(),
            );
        }

        // Enforce bound task directory scope unconditionally (fail closed when missing or invalid).
        let mut expected_dirs: Vec<std::path::PathBuf> = Vec::new();
        if let Some(wd) = params
            .get("expected_work_dir")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let c = crate::pa_attachments::resolve_harness_work_dir(wd)
                .canonicalize()
                .map_err(|_| {
                    "path_outside_task_scope: 已绑定任务的工作目录不存在，无法核对产物归属"
                        .to_string()
                })?;
            if !c.is_dir() {
                return Err(
                    "path_outside_task_scope: 已绑定任务的工作目录不是有效目录，无法核对产物归属"
                        .into(),
                );
            }
            expected_dirs.push(c);
        }
        if let Some(arr) = params
            .get("expected_project_dirs")
            .and_then(Value::as_array)
        {
            for item in arr {
                if let Some(d) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if let Ok(c) = crate::pa_attachments::resolve_harness_work_dir(d).canonicalize()
                    {
                        if c.is_dir() && !expected_dirs.contains(&c) {
                            expected_dirs.push(c);
                        }
                    }
                }
            }
        }
        if expected_dirs.is_empty() {
            return Err(
                "path_outside_task_scope: 该任务缺少有效的已绑定工作目录，无法核对产物归属".into(),
            );
        }
        if !crate::personal_agent::is_within_roots(&canon, &expected_dirs) {
            return Err(
                "path_outside_task_scope: 目标文件不在该已绑定任务的工作目录范围内，拒绝上传"
                    .into(),
            );
        }

        let host_token = self
            .current_auth()
            .and_then(|a| a.host_token)
            .filter(|t| !t.trim().is_empty())
            .ok_or_else(|| "host_not_paired: 宿主机缺少有效配对凭据".to_string())?;

        crate::pa_attachments::upload_task_artifact(
            crate::pa_attachments::UploadTaskArtifactParams {
                server_url: &ctx.scope.server_url,
                host_token: &host_token,
                task_id: &task_id,
                operation_id: operation_id.as_deref(),
                event_id: event_id.as_deref(),
                client_upload_id: &client_upload_id,
                source,
                deliver_message,
                caption: caption.as_deref(),
                canonical_file_path: &canon,
            },
        )
        .await
        .map_err(|(code, msg)| format!("{code}: {msg}"))
    }

    async fn handle_pa_op_verify_write(
        &self,
        ctx: VerifiedPaRpcContext,
        params: Value,
    ) -> Result<Value, String> {
        let task_id = params
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "invalid_params: 缺少 task_id".to_string())?
            .to_string();
        let operation_id = params
            .get("operation_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "invalid_params: 缺少 operation_id".to_string())?
            .to_string();
        let path = params
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "invalid_params: 缺少 path".to_string())?
            .to_string();
        let expected_sha256 = params
            .get("expected_sha256")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| "invalid_params: 缺少有效的 expected_sha256".to_string())?
            .to_string();
        let expected_bytes = params
            .get("expected_bytes")
            .and_then(Value::as_u64)
            .ok_or_else(|| "invalid_params: 缺少 expected_bytes".to_string())?;
        let instruction = params
            .get("instruction")
            .and_then(Value::as_str)
            .unwrap_or("");

        let settings = self.store.personal_agent_settings(&ctx.scope)?;
        if !settings.local_tools_enabled {
            return Err("local_tools_disabled: 本机未开启「允许个人 Agent 控制本机」".into());
        }
        if let Err((code, msg)) = settings.check_tool_approval("write_file") {
            validate_owner_approval(
                &params,
                &task_id,
                &operation_id,
                &ctx.scope.account_user_id,
                "write_file",
                instruction,
            )
            .map_err(|_| format!("{code}: {msg}"))?;
        }
        let policy = self.build_local_tool_policy(&settings);
        let res = tokio::task::spawn_blocking(move || {
            tools::verify_write_file_unchanged(&path, &policy, &expected_sha256, expected_bytes)
        })
        .await
        .map_err(|e| format!("worker_panicked: {e}"))?;
        match res {
            Ok(val) => Ok(val),
            Err((_, err_val)) => {
                let (code, msg) = format_tool_error(&err_val);
                Err(format!("{code}: {msg}"))
            }
        }
    }

    async fn handle_pa_op_submit(
        &self,
        ctx: VerifiedPaRpcContext,
        params: Value,
    ) -> Result<Value, String> {
        let task_id = params
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "invalid_params: 缺少 task_id".to_string())?
            .to_string();
        let operation_id = params
            .get("operation_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "invalid_params: 缺少 operation_id".to_string())?
            .to_string();
        let kind = params
            .get("kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("create");
        if !matches!(kind, "create" | "append") {
            return Err(format!("invalid_params: 不支持的操作类型 {kind}"));
        }
        let task_kind = params
            .get("task_kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let executor = params
            .get("executor")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let instruction = params
            .get("instruction")
            .and_then(Value::as_str)
            .unwrap_or("");
        let project_id = params
            .get("project_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let native_project_id = params
            .get("native_project_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let work_dir = params
            .get("work_dir")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let native_session_id = params
            .get("native_session_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let op_params = match params.get("params").or_else(|| params.get("args")) {
            Some(Value::Object(_)) => params
                .get("params")
                .or_else(|| params.get("args"))
                .cloned()
                .unwrap_or_else(|| json!({})),
            Some(Value::Null) | None => json!({}),
            _ => return Err("invalid_tool_args: params 必须为 JSON 对象".into()),
        };
        let attachment_ids = params
            .get("attachment_ids")
            .cloned()
            .filter(Value::is_array)
            .unwrap_or_else(|| json!([]));
        let skip_if_unchanged = params
            .get("skip_if_unchanged")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut canonical_map = Map::new();
        canonical_map.insert("task_id".into(), json!(task_id));
        canonical_map.insert("kind".into(), json!(kind));
        canonical_map.insert("task_kind".into(), json!(task_kind));
        canonical_map.insert("executor".into(), json!(executor));
        canonical_map.insert("project_id".into(), json!(project_id));
        canonical_map.insert("native_project_id".into(), json!(native_project_id));
        canonical_map.insert("work_dir".into(), json!(work_dir));
        canonical_map.insert("native_session_id".into(), json!(native_session_id));
        canonical_map.insert("instruction".into(), json!(instruction));
        canonical_map.insert("params".into(), op_params.clone());
        canonical_map.insert("attachment_ids".into(), attachment_ids);
        if skip_if_unchanged {
            canonical_map.insert("skip_if_unchanged".into(), json!(true));
        }
        let canonical_req = Value::Object(canonical_map);
        let request_hash = compute_pa_request_hash(&canonical_req);

        // 1. Check idempotent replay / conflict first so replays return persisted truth without re-running.
        if let Some((existing, latest_ev)) =
            self.store.pa_get_operation(&ctx.scope, &operation_id)?
        {
            if existing.request_hash != request_hash || existing.task_id != task_id {
                return Err("operation_conflict: operation_id 已存在但参数不一致".into());
            }
            if latest_ev.as_ref().is_some_and(|e| e.acked_at.is_none()) {
                let rt = self.clone();
                tokio::spawn(async move {
                    rt.flush_pa_outbox().await;
                });
            }
            return Ok(op_to_response_json(
                &existing,
                latest_ev.as_ref(),
                &ctx.verified_role,
                ctx.verified_version,
                true,
            ));
        }

        // 2. Validate local settings, switches, paths, and owner approval before durable acceptance.
        let settings = self.store.personal_agent_settings(&ctx.scope)?;
        let mut approval_id_opt: Option<String> = None;
        let mut approval_status_opt: Option<&str> = None;
        let side_effect_risk: bool;

        match task_kind {
            "local_tool" => {
                if !settings.local_tools_enabled {
                    return Err(
                        "local_tools_disabled: 本机未开启「允许个人 Agent 控制本机」".into(),
                    );
                }
                if !PERSONAL_AGENT_LOCAL_TOOLS.contains(&executor) {
                    return Err(format!(
                        "unsupported_local_tool: 不支持的个人 Agent 本机工具 {executor}"
                    ));
                }
                let policy = self.build_local_tool_policy(&settings);
                if let Err((_, err_val)) =
                    tools::validate_local_tool_policy(executor, &op_params, &policy)
                {
                    let (code, msg) = format_tool_error(&err_val);
                    return Err(format!("{code}: {msg}"));
                }
                if let Err((code, msg)) = settings.check_tool_approval(executor) {
                    match validate_owner_approval(
                        &params,
                        &task_id,
                        &operation_id,
                        &ctx.scope.account_user_id,
                        executor,
                        instruction,
                    ) {
                        Ok(aid) => {
                            approval_id_opt = Some(aid);
                            approval_status_opt = Some("approved");
                        }
                        Err(_) => {
                            return Err(format!("{code}: {msg}"));
                        }
                    }
                }
                side_effect_risk = !matches!(executor, "list_dir" | "read_file");
            }
            "harness" => {
                if !PERSONAL_AGENT_HARNESS_IDS.contains(&executor) {
                    return Err(format!("unsupported_harness: 不支持的 Harness {executor}"));
                }
                let enabled = settings
                    .harnesses
                    .iter()
                    .any(|h| h.id == executor && h.enabled);
                if !enabled {
                    return Err(format!(
                        "harness_disabled: 本机未开启 Harness 入口：{executor}"
                    ));
                }
                side_effect_risk = true;
            }
            _ => return Err(format!("invalid_params: 不支持的 task_kind {task_kind}")),
        }

        // 3. Durably persist acceptance in SQLite.
        let req_json = serde_json::to_string(&canonical_req).map_err(|e| e.to_string())?;
        match self.store.pa_submit_operation(
            &ctx.scope,
            &operation_id,
            &task_id,
            kind,
            task_kind,
            executor,
            &request_hash,
            &req_json,
            native_session_id,
            approval_id_opt.as_deref(),
            approval_status_opt,
            side_effect_risk,
        )? {
            PaSubmitOutcome::Accepted(op) => {
                self.spawn_pa_op_execution(ctx.scope.clone(), op.clone());
                Ok(op_to_response_json(
                    &op,
                    None,
                    &ctx.verified_role,
                    ctx.verified_version,
                    false,
                ))
            }
            PaSubmitOutcome::Replayed(existing) => {
                let latest_ev = self
                    .store
                    .pa_get_operation(&ctx.scope, &operation_id)?
                    .and_then(|(_, ev)| ev);
                Ok(op_to_response_json(
                    &existing,
                    latest_ev.as_ref(),
                    &ctx.verified_role,
                    ctx.verified_version,
                    true,
                ))
            }
            PaSubmitOutcome::Conflict => {
                Err("operation_conflict: operation_id 已存在但参数不一致".into())
            }
        }
    }

    async fn handle_pa_op_status(
        &self,
        ctx: VerifiedPaRpcContext,
        params: Value,
    ) -> Result<Value, String> {
        let task_id = params
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "invalid_params: 缺少 task_id".to_string())?;
        let operation_id = params
            .get("operation_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "invalid_params: 缺少 operation_id".to_string())?;

        match self.store.pa_get_operation(&ctx.scope, operation_id)? {
            None => Ok(json!({
                "ok": true,
                "found": false,
                "status": "not_found",
                "task_id": task_id,
                "operation_id": operation_id,
                "host_id": ctx.scope.host_id,
                "requester_user_id": ctx.scope.account_user_id,
                "verified_role": ctx.verified_role,
                "grants_version": ctx.verified_version,
            })),
            Some((op, latest_ev)) => {
                if op.task_id != task_id {
                    return Err("operation_task_mismatch: operation_id 不属于目标任务".into());
                }
                if latest_ev.as_ref().is_some_and(|e| e.acked_at.is_none()) {
                    let rt = self.clone();
                    tokio::spawn(async move {
                        rt.flush_pa_outbox().await;
                    });
                }
                Ok(op_to_response_json(
                    &op,
                    latest_ev.as_ref(),
                    &ctx.verified_role,
                    ctx.verified_version,
                    false,
                ))
            }
        }
    }

    async fn handle_pa_op_cancel(
        &self,
        ctx: VerifiedPaRpcContext,
        params: Value,
    ) -> Result<Value, String> {
        let task_id = params
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "invalid_params: 缺少 task_id".to_string())?;
        let operation_id = params
            .get("operation_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "invalid_params: 缺少 operation_id".to_string())?;
        let reason = params
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if let Some((existing, _)) = self.store.pa_get_operation(&ctx.scope, operation_id)? {
            if existing.task_id != task_id {
                return Err("operation_task_mismatch: operation_id 不属于目标任务".into());
            }
        }

        match self
            .store
            .pa_cancel_operation(&ctx.scope, operation_id, reason)?
        {
            PaCancelOutcome::NotFound => Ok(json!({
                "ok": true,
                "found": false,
                "status": "not_found",
                "stopped": false,
                "cancel_state": "not_found",
                "cancel_supported": false,
                "task_id": task_id,
                "operation_id": operation_id,
            })),
            PaCancelOutcome::AlreadyTerminal(row) => Ok(json!({
                "ok": true,
                "found": true,
                "status": row.status,
                "stopped": row.status == "canceled",
                "already_terminal": true,
                "cancel_state": "already_terminal",
                "cancel_supported": false,
                "cancel_requested": row.cancel_requested,
                "task_id": row.task_id,
                "operation_id": row.operation_id,
            })),
            PaCancelOutcome::CanceledImmediately(row) => {
                crate::pa_attachments::cleanup_operation_attachments(
                    &self.store,
                    &row.operation_id,
                );
                let rt = self.clone();
                tokio::spawn(async move {
                    rt.flush_pa_outbox().await;
                });
                Ok(json!({
                    "ok": true,
                    "found": true,
                    "status": "canceled",
                    "stopped": true,
                    "cancel_state": "canceled_immediately",
                    "cancel_supported": true,
                    "cancel_requested": true,
                    "task_id": row.task_id,
                    "operation_id": row.operation_id,
                }))
            }
            PaCancelOutcome::CancelRequested(row) => {
                let key = op_runtime_key(&ctx.scope, operation_id);
                let running_tx = self.running_pa_ops.lock().unwrap().get(&key).cloned();
                if row.executor == "antigravity" {
                    let dispatched_in_db = row
                        .result_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .and_then(|v| v.get("dispatched_to_native").and_then(Value::as_bool))
                        == Some(true);
                    let canceled_in_queue =
                        self.sidecar_bridge().cancel_pending_job(operation_id);
                    if !canceled_in_queue
                        && (running_tx.is_none()
                            || self.sidecar_bridge().is_handed_off(operation_id)
                            || dispatched_in_db)
                    {
                        return Ok(json!({
                            "ok": true,
                            "found": true,
                            "status": row.status,
                            "stopped": false,
                            "cancel_state": "unsupported_by_native",
                            "cancel_supported": false,
                            "cancel_requested": true,
                            "message": "Antigravity 桌面端不支持远程中止正在运行的会话，请在桌面端手动停止",
                            "task_id": row.task_id,
                            "operation_id": row.operation_id,
                        }));
                    }
                    if let Some(cancel_tx) = running_tx {
                        let _ = cancel_tx.send(true);
                    }
                    return Ok(json!({
                        "ok": true,
                        "found": true,
                        "status": row.status,
                        "stopped": false,
                        "cancel_state": "stopping",
                        "cancel_supported": true,
                        "cancel_requested": true,
                        "task_id": row.task_id,
                        "operation_id": row.operation_id,
                    }));
                }
                if let Some(cancel_tx) = running_tx {
                    let _ = cancel_tx.send(true);
                }
                Ok(json!({
                    "ok": true,
                    "found": true,
                    "status": row.status,
                    "stopped": false,
                    "cancel_state": "stopping",
                    "cancel_supported": true,
                    "cancel_requested": true,
                    "task_id": row.task_id,
                    "operation_id": row.operation_id,
                }))
            }
        }
    }

    pub fn cancel_active_pa_ops(
        &self,
        filter: PaCancelScopeFilter,
        reason: &str,
    ) -> RevocationCancelReport {
        let matching_running: Vec<(String, watch::Sender<bool>)> = {
            let guard = self.running_pa_ops.lock().unwrap();
            guard
                .iter()
                .filter_map(|(key, tx)| {
                    let (server_url, host_id, user_id, op_id) = parse_op_runtime_key(key)?;
                    filter
                        .matches(server_url, host_id, user_id)
                        .then(|| (op_id.to_string(), tx.clone()))
                })
                .collect()
        };

        for (op_id, _) in &matching_running {
            let _ = self.sidecar_bridge().cancel_pending_job(op_id);
        }

        let report = self
            .store
            .pa_cancel_active_operations_for_revocation(&filter, reason, |op_id| {
                self.sidecar_bridge().is_handed_off(op_id)
            })
            .unwrap_or_default();

        for op_id in &report.canceled_immediately {
            crate::pa_attachments::cleanup_operation_attachments(&self.store, op_id);
        }

        if !report.stopping_local.is_empty() {
            let stopping_set: std::collections::HashSet<&str> =
                report.stopping_local.iter().map(String::as_str).collect();
            for (op_id, tx) in matching_running {
                if stopping_set.contains(op_id.as_str()) {
                    let _ = tx.send(true);
                }
            }
        }

        if self.live_out_tx_clone().is_some()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            let rt = self.clone();
            tokio::spawn(async move {
                rt.flush_pa_outbox().await;
            });
        }

        report
    }

    pub(crate) fn spawn_pa_op_execution(&self, scope: PersonalAgentScope, op: PaOperationRow) {
        let rt = self.clone();
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            rt.execute_pa_operation(scope, op.operation_id).await;
        });
    }

    pub(crate) fn resume_readonly_accepted_ops(&self, server_url: &str, host_id: &str) {
        let Ok(ops) = self
            .store
            .pa_list_readonly_accepted_ops(server_url, host_id)
        else {
            return;
        };
        for op in ops {
            if let Ok(scope) =
                PersonalAgentScope::new(&op.server_url, &op.host_id, &op.account_user_id)
            {
                let key = op_runtime_key(&scope, &op.operation_id);
                if self.running_pa_ops.lock().unwrap().contains_key(&key) {
                    continue;
                }
                self.spawn_pa_op_execution(scope, op);
            }
        }
    }

    fn verify_live_execution_auth(
        &self,
        scope: &PersonalAgentScope,
        op: &PaOperationRow,
    ) -> Result<PersonalAgentLocalSettings, (String, String)> {
        if !self.local_policy().cloud_control_enabled {
            return Err((
                "cloud_control_disabled".into(),
                "宿主机已关闭云端控制".into(),
            ));
        }
        if self.desktop_account_scoped() {
            match self.active_account() {
                Some(acc)
                    if acc.server_url == scope.server_url
                        && acc.user_id == scope.account_user_id => {}
                _ => {
                    return Err((
                        "unauthorized_host_role".into(),
                        "桌面端账号已切换或退出登录，拒绝继续执行".into(),
                    ));
                }
            }
        }
        if self
            .store
            .is_account_revoked(&scope.server_url, &scope.host_id, &scope.account_user_id)
            .map_err(|e| ("grant_check_failed".into(), e))?
        {
            return Err((
                "unauthorized_host_role".into(),
                "当前账号的宿主授权已撤销，已阻止执行".into(),
            ));
        }
        let role = self
            .store
            .grant_role(&scope.account_user_id)
            .map_err(|e| ("grant_check_failed".into(), e))?;
        if !matches!(role.as_deref(), Some("owner" | "operator")) {
            return Err((
                "unauthorized_host_role".into(),
                "当前账号的宿主授权已撤销，已阻止执行".into(),
            ));
        }
        let settings = self
            .store
            .personal_agent_settings(scope)
            .map_err(|e| ("settings_load_failed".into(), e))?;
        match op.task_kind.as_str() {
            "local_tool" if !settings.local_tools_enabled => {
                return Err((
                    "local_tools_disabled".into(),
                    "本机控制开关已关闭，已阻止执行".into(),
                ));
            }
            "harness"
                if !settings
                    .harnesses
                    .iter()
                    .any(|h| h.id == op.executor && h.enabled) =>
            {
                return Err((
                    "harness_disabled".into(),
                    format!("本机已关闭 Harness 入口：{}", op.executor),
                ));
            }
            _ => {}
        }
        Ok(settings)
    }

    async fn execute_pa_operation(&self, scope: PersonalAgentScope, operation_id: String) {
        let Some((pre_op, _)) = self
            .store
            .pa_get_operation(&scope, &operation_id)
            .ok()
            .flatten()
        else {
            return;
        };
        if pre_op.status != "accepted" || pre_op.cancel_requested {
            return;
        }

        let settings = match self.verify_live_execution_auth(&scope, &pre_op) {
            Ok(s) => s,
            Err((code, msg)) => {
                let ev = build_outbox_event(
                    &scope,
                    &pre_op,
                    "failed",
                    &msg,
                    "",
                    json!({ "error_code": code, "error": msg, "not_started": true }),
                );
                let _ = self.store.pa_finish_operation_with_event(
                    &scope,
                    &operation_id,
                    "failed",
                    Some(&msg),
                    None,
                    Some(&code),
                    Some(&msg),
                    &ev,
                );
                self.flush_pa_outbox().await;
                return;
            }
        };

        let key = op_runtime_key(&scope, &operation_id);
        let (cancel_tx, cancel_rx) = watch::channel(pre_op.cancel_requested);
        self.running_pa_ops
            .lock()
            .unwrap()
            .insert(key.clone(), cancel_tx.clone());
        let _guard = RunningOpGuard {
            rt: self.clone(),
            key,
        };

        let Some(op) = self
            .store
            .pa_claim_for_execution(&scope, &operation_id)
            .ok()
            .flatten()
        else {
            return;
        };

        if let Ok(Some((latest, _))) = self.store.pa_get_operation(&scope, &operation_id) {
            if latest.cancel_requested {
                let _ = cancel_tx.send(true);
            }
        }

        self.execute_claimed_pa_operation(&scope, &op, &settings, cancel_rx)
            .await;

        self.flush_pa_outbox().await;
    }

    async fn execute_claimed_pa_operation(
        &self,
        scope: &PersonalAgentScope,
        op: &PaOperationRow,
        settings: &PersonalAgentLocalSettings,
        cancel_rx: watch::Receiver<bool>,
    ) {
        let operation_id = &op.operation_id;
        let req_val: Value = serde_json::from_str(&op.request_json).unwrap_or_else(|_| json!({}));
        let op_params = req_val.get("params").cloned().unwrap_or_else(|| json!({}));
        let skip_if_unchanged = req_val
            .get("skip_if_unchanged")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        match op.task_kind.as_str() {
            "local_tool" => {
                let policy = self.build_local_tool_policy(settings);
                match op.executor.as_str() {
                    "list_dir" | "read_file" | "write_file" => {
                        if *cancel_rx.borrow() {
                            let summary = "操作在执行前已取消".to_string();
                            let ev = build_outbox_event(
                                scope,
                                op,
                                "canceled",
                                &summary,
                                "",
                                json!({
                                    "tool": op.executor,
                                    "stopped": true,
                                    "canceled_before_start": true,
                                }),
                            );
                            let _ = self.store.pa_finish_operation_with_event(
                                scope,
                                operation_id,
                                "canceled",
                                Some(&summary),
                                None,
                                None,
                                None,
                                &ev,
                            );
                        } else {
                            let executor = op.executor.clone();
                            let res =
                                tokio::task::spawn_blocking(move || match executor.as_str() {
                                    "list_dir" => tools::exec_list_dir(&op_params, &policy),
                                    "read_file" => tools::exec_read_file(&op_params, &policy),
                                    "write_file" => tools::exec_write_file_with_options(
                                        &op_params,
                                        &policy,
                                        skip_if_unchanged,
                                    ),
                                    _ => Err((400, json!({ "error": "unsupported tool" }))),
                                })
                                .await;
                            match res {
                                Ok(Ok(result)) => {
                                    let formatted =
                                        format_local_tool_outcome(&op.executor, &result);
                                    let result_str =
                                        serde_json::to_string(&formatted.compact_result).ok();
                                    let ev = build_outbox_event(
                                        scope,
                                        op,
                                        formatted.final_status,
                                        &formatted.summary,
                                        &formatted.content,
                                        formatted.payload,
                                    );
                                    let _ = self.store.pa_finish_operation_with_event(
                                        scope,
                                        operation_id,
                                        formatted.final_status,
                                        Some(&formatted.summary),
                                        result_str.as_deref(),
                                        formatted.error_code.as_deref(),
                                        formatted.error_message.as_deref(),
                                        &ev,
                                    );
                                }
                                Ok(Err((_, err_val))) => {
                                    let (code, msg) = format_tool_error(&err_val);
                                    let ev = build_outbox_event(
                                        scope,
                                        op,
                                        "failed",
                                        &msg,
                                        "",
                                        json!({ "tool": op.executor, "error_code": code, "error": msg }),
                                    );
                                    let _ = self.store.pa_finish_operation_with_event(
                                        scope,
                                        operation_id,
                                        "failed",
                                        Some(&msg),
                                        None,
                                        Some(&code),
                                        Some(&msg),
                                        &ev,
                                    );
                                }
                                Err(join_err) => {
                                    let msg = format!("本机工具线程异常：{join_err}");
                                    let ev = build_outbox_event(
                                        scope,
                                        op,
                                        "failed",
                                        &msg,
                                        "",
                                        json!({ "tool": op.executor, "error_code": "worker_panicked", "error": msg }),
                                    );
                                    let _ = self.store.pa_finish_operation_with_event(
                                        scope,
                                        operation_id,
                                        "failed",
                                        Some(&msg),
                                        None,
                                        Some("worker_panicked"),
                                        Some(&msg),
                                        &ev,
                                    );
                                }
                            }
                        }
                    }
                    "run_command" => {
                        match tools::exec_run_command_cancellable(&op_params, &policy, cancel_rx)
                            .await
                        {
                            Ok(RunCommandOutcome::Completed(result)) => {
                                let formatted = format_local_tool_outcome("run_command", &result);
                                let result_str =
                                    serde_json::to_string(&formatted.compact_result).ok();
                                let ev = build_outbox_event(
                                    scope,
                                    op,
                                    formatted.final_status,
                                    &formatted.summary,
                                    &formatted.content,
                                    formatted.payload,
                                );
                                let _ = self.store.pa_finish_operation_with_event(
                                    scope,
                                    operation_id,
                                    formatted.final_status,
                                    Some(&formatted.summary),
                                    result_str.as_deref(),
                                    formatted.error_code.as_deref(),
                                    formatted.error_message.as_deref(),
                                    &ev,
                                );
                            }
                            Ok(RunCommandOutcome::Canceled) => {
                                let summary = "命令已被中止（进程树已终止）".to_string();
                                let ev = build_outbox_event(
                                    scope,
                                    op,
                                    "canceled",
                                    &summary,
                                    "",
                                    json!({ "tool": "run_command", "stopped": true }),
                                );
                                let _ = self.store.pa_finish_operation_with_event(
                                    scope,
                                    operation_id,
                                    "canceled",
                                    Some(&summary),
                                    None,
                                    None,
                                    None,
                                    &ev,
                                );
                            }
                            Err((_, err_val)) => {
                                let (code, msg) = format_tool_error(&err_val);
                                let ev = build_outbox_event(
                                    scope,
                                    op,
                                    "failed",
                                    &msg,
                                    "",
                                    json!({ "tool": "run_command", "error_code": code, "error": msg }),
                                );
                                let _ = self.store.pa_finish_operation_with_event(
                                    scope,
                                    operation_id,
                                    "failed",
                                    Some(&msg),
                                    None,
                                    Some(&code),
                                    Some(&msg),
                                    &ev,
                                );
                            }
                        }
                    }
                    _ => {
                        let msg = format!("不支持的本机工具：{}", op.executor);
                        let ev = build_outbox_event(
                            scope,
                            op,
                            "failed",
                            &msg,
                            "",
                            json!({ "error_code": "unsupported_local_tool", "error": msg }),
                        );
                        let _ = self.store.pa_finish_operation_with_event(
                            scope,
                            operation_id,
                            "failed",
                            Some(&msg),
                            None,
                            Some("unsupported_local_tool"),
                            Some(&msg),
                            &ev,
                        );
                    }
                }
            }
            "harness" => {
                if op.executor == "antigravity" {
                    self.execute_antigravity_operation(scope, op, &req_val, settings, cancel_rx)
                        .await;
                } else if cli_resolve::is_cli_harness(&op.executor) {
                    self.execute_cli_harness_operation(scope, op, &req_val, settings, cancel_rx)
                        .await;
                } else {
                    let summary = format!(
                        "Harness 适配器（{}）尚未接入本机运行时，任务未启动",
                        op.executor
                    );
                    let payload = enforce_compact_json_budget(
                        json!({
                            "not_started": true,
                            "reason_code": "harness_adapter_unavailable",
                            "executor": op.executor,
                            "work_dir": req_val.get("work_dir"),
                            "project_id": req_val.get("project_id"),
                        }),
                        MAX_PA_PAYLOAD_BYTES,
                    );
                    let result_str = serde_json::to_string(&payload).ok();
                    let ev = build_outbox_event(scope, op, "failed", &summary, &summary, payload);
                    let _ = self.store.pa_finish_operation_with_event(
                        scope,
                        operation_id,
                        "failed",
                        Some(&summary),
                        result_str.as_deref(),
                        Some("harness_adapter_unavailable"),
                        Some(&summary),
                        &ev,
                    );
                }
            }
            _ => {}
        }
    }

    pub async fn flush_pa_outbox(&self) {
        self.flush_pa_outbox_inner(false).await;
    }

    pub async fn flush_pa_outbox_due(&self) {
        self.flush_pa_outbox_inner(true).await;
    }

    async fn flush_pa_outbox_inner(&self, due_only: bool) {
        let _flush_guard = self.pa_outbox_flush_lock.lock().await;
        let Some(auth) = self.current_auth() else {
            return;
        };
        let Some(host_id) = auth
            .host_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            return;
        };
        let Some(out_tx) = self.live_out_tx_clone() else {
            return;
        };
        let events = if due_only {
            self.store
                .pa_list_due_outbox(&auth.server_url, &host_id, 64)
        } else {
            self.store
                .pa_list_pending_outbox_prioritized(&auth.server_url, &host_id, 64)
        };
        let Ok(events) = events else {
            return;
        };
        for ev in events {
            let Some(cur_tx) = self.live_out_tx_clone() else {
                break;
            };
            if !out_tx.same_channel(&cur_tx) {
                break;
            }
            let norm = normalize_outbox_event(&ev);
            let frame = json!({
                "type": "pa_task_event",
                "host_id": ev.host_id,
                "event_id": ev.event_id,
                "task_id": ev.task_id,
                "operation_id": ev.operation_id,
                "kind": ev.kind,
                "native_session_id": ev.native_session_id,
                "native_turn_id": ev.native_turn_id,
                "summary": norm.summary,
                "content": norm.content,
                "artifacts": norm.artifacts,
                "payload": norm.payload,
                "occurred_at": ev.occurred_at,
            });
            match tokio::time::timeout(std::time::Duration::from_secs(2), out_tx.send(frame)).await
            {
                Ok(Ok(())) => {
                    let _ = self.store.pa_mark_outbox_sent(&ev.event_id);
                }
                _ => break,
            }
        }
    }

    pub(crate) fn handle_pa_task_event_ack(&self, v: &Value, auth: &HostAuthStore) {
        let Some(cur_hid) = auth
            .host_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        if let Some(ack_hid) = v.get("host_id").and_then(Value::as_str).map(str::trim) {
            if !ack_hid.is_empty() && ack_hid != cur_hid {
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
        let Some(task_id) = v
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        let operation_id = v
            .get("operation_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let _ = self.store.pa_ack_outbox_event(
            &auth.server_url,
            cur_hid,
            event_id,
            task_id,
            operation_id,
        );
    }

    pub(crate) fn handle_pa_op_settled(&self, v: &Value, auth: &HostAuthStore) {
        let Some(cur_hid) = auth
            .host_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        if let Some(frame_hid) = v.get("host_id").and_then(Value::as_str).map(str::trim) {
            if !frame_hid.is_empty() && frame_hid != cur_hid {
                return;
            }
        }
        let Some(task_id) = v
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        let Some(operation_id) = v
            .get("operation_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        let status = v
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("completed");
        let summary = v
            .get("summary")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let suffix = format!("|{operation_id}");
        if self
            .running_pa_ops
            .lock()
            .unwrap()
            .keys()
            .any(|k| k.ends_with(&suffix))
        {
            // An active local CLI/tool execution owns its own finalization and attachment cleanup.
            return;
        }
        let _ = self.store.pa_settle_operation_from_server(
            &auth.server_url,
            cur_hid,
            task_id,
            operation_id,
            status,
            summary,
        );
        crate::pa_attachments::cleanup_operation_attachments(&self.store, operation_id);
    }
}

fn build_outbox_event(
    scope: &PersonalAgentScope,
    op: &PaOperationRow,
    kind: &str,
    summary: &str,
    content: &str,
    payload: Value,
) -> PaOutboxEvent {
    let ts = now_rfc3339();
    let compact_payload = enforce_compact_json_budget(payload, MAX_PA_PAYLOAD_BYTES);
    PaOutboxEvent {
        event_id: format!("pa:{}:final", op.operation_id),
        server_url: scope.server_url.clone(),
        host_id: scope.host_id.clone(),
        account_user_id: scope.account_user_id.clone(),
        task_id: op.task_id.clone(),
        operation_id: op.operation_id.clone(),
        kind: kind.to_string(),
        native_session_id: op.native_session_id.clone(),
        native_turn_id: None,
        summary: summary.to_string(),
        content: content.to_string(),
        artifacts_json: "[]".to_string(),
        payload_json: compact_payload.to_string(),
        occurred_at: ts.clone(),
        acked_at: None,
        attempts: 0,
        last_sent_at: None,
        created_at: ts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::HostRuntimeOptions;
    use crate::personal_agent::{HarnessTogglePatch, PersonalAgentLocalSettingsPatch};
    use std::time::Duration;
    use tempfile::tempdir;
    use tokio::sync::mpsc;

    async fn wait_status(rt: &HostRuntime, params: Value, want: &[&str]) -> Value {
        let wait_budget = if cfg!(windows) {
            Duration::from_secs(30)
        } else {
            Duration::from_secs(5)
        };
        let mut last = Value::Null;
        let res = tokio::time::timeout(wait_budget, async {
            loop {
                let cur = rt.handle_rpc("pa_op_status", params.clone()).await.unwrap();
                if let Some(st) = cur["status"].as_str() {
                    if want.contains(&st) {
                        return cur;
                    }
                    if is_terminal_pa_status(st) {
                        panic!("unexpected terminal pa_op_status={st} (want {want:?}): {cur}");
                    }
                }
                last = cur;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        match res {
            Ok(v) => v,
            Err(_) => panic!(
                "timed out after {}s waiting for pa_op_status {want:?}, last={last}",
                wait_budget.as_secs()
            ),
        }
    }

    async fn setup_runtime() -> (
        tempfile::TempDir,
        HostRuntime,
        HostAuthStore,
        std::path::PathBuf,
        mpsc::Receiver<Value>,
    ) {
        let dir = tempdir().unwrap();
        let data_dir = dir.path().join("host-data");
        let sandbox = dir.path().join("sandbox");
        let empty_home = dir.path().join("home");
        let empty_cli_bin = dir.path().join("cli-bin");
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::create_dir_all(&empty_home).unwrap();
        std::fs::create_dir_all(&empty_cli_bin).unwrap();
        std::fs::write(sandbox.join("hello.txt"), "one\ntwo\nthree").unwrap();

        let rt = HostRuntime::with_data_dir(
            data_dir,
            HostRuntimeOptions {
                home_dir_override: Some(empty_home),
                cli_search_paths_override: Some(vec![empty_cli_bin]),
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();
        let auth = HostAuthStore {
            server_url: "http://127.0.0.1:3000".into(),
            host_id: Some("host-pa-exec".into()),
            host_token: Some("chost_exec".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("ExecHost".into()),
            account_user_id: Some("owner-1".into()),
        };
        rt.set_auth(auth.clone());
        let (tx, rx) = mpsc::channel(64);
        rt.handle_frame_for_test(
            &json!({ "type": "host_ready", "host_id": "host-pa-exec" }).to_string(),
            &auth,
            &tx,
        )
        .await;
        rt.handle_frame_for_test(
            &json!({
                "type": "host_grants_sync",
                "host_id": "host-pa-exec",
                "grants_version": 1,
                "ttl_secs": 3600,
                "grants": [{ "user_id": "owner-1", "role": "owner" }]
            })
            .to_string(),
            &auth,
            &tx,
        )
        .await;

        let scope =
            PersonalAgentScope::new("http://127.0.0.1:3000", "host-pa-exec", "owner-1").unwrap();
        rt.update_personal_agent_settings(
            &scope,
            PersonalAgentLocalSettingsPatch {
                local_tools_enabled: Some(true),
                approval_mode: Some("auto_read".into()),
                allowed_roots: Some(vec![sandbox.to_string_lossy().into_owned()]),
                harnesses: Some(vec![HarnessTogglePatch {
                    id: "codex".into(),
                    enabled: Some(true),
                    ..Default::default()
                }]),
                ..Default::default()
            },
        )
        .unwrap();
        (dir, rt, auth, sandbox, rx)
    }

    #[tokio::test]
    async fn idempotent_submit_conflict_outbox_ack_and_unimplemented_harness() {
        let (_dir, rt, auth, sandbox, mut rx) = setup_runtime().await;
        let _ = rx.try_recv();

        let task_id = Uuid::new_v4().to_string();
        let op_id = Uuid::new_v4().to_string();
        let submit_req = json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-pa-exec",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": task_id,
            "operation_id": op_id,
            "kind": "create",
            "task_kind": "local_tool",
            "executor": "read_file",
            "params": { "path": sandbox.join("hello.txt").to_string_lossy(), "start_line": 2, "end_line": 2 }
        });

        let rcpt = rt
            .handle_rpc("pa_op_submit", submit_req.clone())
            .await
            .unwrap();
        assert_eq!(rcpt["replayed"], false);
        assert_eq!(rcpt["status"], "accepted");

        let ev = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let frame = rx.recv().await.unwrap();
                if frame["type"] == "pa_task_event" && frame["operation_id"] == op_id {
                    return frame;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(ev["kind"], "completed");
        assert_eq!(ev["content"], "two");
        assert!(ev["payload"].get("content").is_none());
        assert_eq!(ev["payload"]["tool"], "read_file");
        assert_eq!(ev["payload"]["truncated"], false);
        let event_id = ev["event_id"].as_str().unwrap().to_string();

        // Replay same params returns completed status without re-running and matches outbox event.
        let replay = rt
            .handle_rpc("pa_op_submit", submit_req.clone())
            .await
            .unwrap();
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["status"], "completed");
        assert_eq!(replay["latest_event"]["content"], ev["content"]);
        assert_eq!(replay["latest_event"]["payload"], ev["payload"]);

        // Mutated params with same op_id -> conflict.
        let mut mutated = submit_req.clone();
        mutated["params"]["start_line"] = json!(1);
        let err = rt.handle_rpc("pa_op_submit", mutated).await.unwrap_err();
        assert!(err.starts_with("operation_conflict:"), "{err}");

        // Without ACK, flush retransmits the same event_id.
        rt.flush_pa_outbox().await;
        let retried = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let frame = rx.recv().await.unwrap();
                if frame["type"] == "pa_task_event" && frame["event_id"] == event_id {
                    return frame;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(retried["event_id"], event_id);

        // Wrong host ACK is ignored; matching ACK removes from pending outbox.
        rt.handle_pa_task_event_ack(
            &json!({ "type": "pa_task_event_ack", "host_id": "other-host", "event_id": event_id, "task_id": task_id, "operation_id": op_id }),
            &auth,
        );
        assert_eq!(
            rt.store
                .pa_list_pending_outbox(&auth.server_url, "host-pa-exec", 10)
                .unwrap()
                .len(),
            1
        );

        rt.handle_pa_task_event_ack(
            &json!({ "type": "pa_task_event_ack", "host_id": "host-pa-exec", "event_id": event_id, "task_id": task_id, "operation_id": op_id }),
            &auth,
        );
        assert!(rt
            .store
            .pa_list_pending_outbox(&auth.server_url, "host-pa-exec", 10)
            .unwrap()
            .is_empty());

        // Enabled CLI Harness without installed binary in isolated PATH fails with not_started;
        // non-git sandbox triggers codex_untrusted_directory or cli_not_installed cleanly without real CLI.
        std::fs::create_dir_all(sandbox.join(".git")).unwrap();
        let h_task = Uuid::new_v4().to_string();
        let h_op = Uuid::new_v4().to_string();
        let h_rcpt = rt
            .handle_rpc(
                "pa_op_submit",
                json!({
                    "protocol": "personal_agent_v1",
                    "host_id": "host-pa-exec",
                    "requester_user_id": "owner-1",
                    "grants_version": 1,
                    "task_id": h_task,
                    "operation_id": h_op,
                    "kind": "create",
                    "task_kind": "harness",
                    "executor": "codex",
                    "work_dir": sandbox.to_string_lossy(),
                    "instruction": "fix ui"
                }),
            )
            .await
            .unwrap();
        assert_eq!(h_rcpt["status"], "accepted");

        let h_status = wait_status(
            &rt,
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-pa-exec",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": h_task,
                "operation_id": h_op
            }),
            &["failed"],
        )
        .await;
        assert_eq!(h_status["error_code"], "cli_not_installed");
        assert_eq!(h_status["result"]["not_started"], true);

        let dis_err = rt
            .handle_rpc(
                "pa_op_submit",
                json!({
                    "protocol": "personal_agent_v1",
                    "host_id": "host-pa-exec",
                    "requester_user_id": "owner-1",
                    "grants_version": 1,
                    "task_id": Uuid::new_v4().to_string(),
                    "operation_id": Uuid::new_v4().to_string(),
                    "kind": "create",
                    "task_kind": "harness",
                    "executor": "pi",
                    "work_dir": sandbox.to_string_lossy(),
                    "instruction": "nope"
                }),
            )
            .await
            .unwrap_err();
        assert!(dis_err.starts_with("harness_disabled:"), "{dis_err}");
    }

    #[tokio::test]
    async fn large_quoted_read_file_legacy_outbox_run_command_failures_and_verify_write() {
        let (_dir, rt, auth, sandbox, mut rx) = setup_runtime().await;
        let _ = rx.try_recv();

        // 1. 90 KiB read_file with quotes & tabs hits MAX_READ_BYTES (64 KiB):
        //    content retains full 64 KiB visible text, payload stays compact (< 32 KiB),
        //    and WS pa_task_event matches pa_op_status latest_event identically.
        let mut big = String::from("隔离文本开始：");
        let chunk = "\"quoted\"\tcol1\t\"val\"\r\n";
        while big.len() < 90 * 1024 {
            big.push_str(chunk);
        }
        let big_file = sandbox.join("large_quoted.txt");
        std::fs::write(&big_file, &big).unwrap();

        let big_task = Uuid::new_v4().to_string();
        let big_op = Uuid::new_v4().to_string();
        rt.handle_rpc(
            "pa_op_submit",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-pa-exec",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": big_task,
                "operation_id": big_op,
                "kind": "create",
                "task_kind": "local_tool",
                "executor": "read_file",
                "params": { "path": big_file.to_string_lossy() }
            }),
        )
        .await
        .unwrap();

        let big_ev = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let frame = rx.recv().await.unwrap();
                if frame["type"] == "pa_task_event" && frame["operation_id"] == big_op {
                    return frame;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(big_ev["kind"], "completed");
        assert!(big_ev["content"]
            .as_str()
            .unwrap()
            .starts_with("隔离文本开始："));
        assert!(big_ev["content"].as_str().unwrap().len() >= 60 * 1024);
        assert_eq!(big_ev["payload"]["truncated"], true);
        assert!(big_ev["payload"].get("content").is_none());
        let payload_bytes = serde_json::to_vec(&big_ev["payload"]).unwrap().len();
        assert!(
            payload_bytes < 4096,
            "payload should be compact metadata, got {payload_bytes} bytes"
        );

        let big_st = rt
            .handle_rpc(
                "pa_op_status",
                json!({
                    "protocol": "personal_agent_v1",
                    "host_id": "host-pa-exec",
                    "requester_user_id": "owner-1",
                    "grants_version": 1,
                    "task_id": big_task,
                    "operation_id": big_op
                }),
            )
            .await
            .unwrap();
        assert_eq!(big_st["latest_event"]["content"], big_ev["content"]);
        assert_eq!(big_st["latest_event"]["payload"], big_ev["payload"]);
        assert!(
            serde_json::to_vec(&big_st["result"]).unwrap().len() < 4096,
            "status result must stay compact"
        );

        // 2. Legacy oversized SQLite outbox row (> 64 KiB duplicated payload_json) is compacted
        //    identically on both flush_pa_outbox and pa_op_status readback.
        let scope = PersonalAgentScope::new(&auth.server_url, "host-pa-exec", "owner-1").unwrap();
        let legacy_task = Uuid::new_v4().to_string();
        let legacy_op = Uuid::new_v4().to_string();
        let legacy_req = json!({ "task_id": legacy_task, "executor": "read_file" });
        let legacy_hash = compute_pa_request_hash(&legacy_req);
        rt.store
            .pa_submit_operation(
                &scope,
                &legacy_op,
                &legacy_task,
                "create",
                "local_tool",
                "read_file",
                &legacy_hash,
                &legacy_req.to_string(),
                None,
                None,
                None,
                false,
            )
            .unwrap();
        let legacy_content = big_ev["content"].as_str().unwrap().to_string();
        let oversized_payload = json!({
            "tool": "read_file",
            "result": {
                "path": big_file.to_string_lossy(),
                "total_lines": 1000,
                "truncated": true,
                "content": legacy_content,
            }
        })
        .to_string();
        assert!(oversized_payload.len() > 64 * 1024);
        let legacy_ev = PaOutboxEvent {
            event_id: format!("pa:{legacy_op}:final"),
            server_url: scope.server_url.clone(),
            host_id: scope.host_id.clone(),
            account_user_id: scope.account_user_id.clone(),
            task_id: legacy_task.clone(),
            operation_id: legacy_op.clone(),
            kind: "completed".into(),
            native_session_id: None,
            native_turn_id: None,
            summary: "legacy large read".into(),
            content: legacy_content.clone(),
            artifacts_json: "[]".into(),
            payload_json: oversized_payload.clone(),
            occurred_at: now_rfc3339(),
            acked_at: None,
            attempts: 0,
            last_sent_at: None,
            created_at: now_rfc3339(),
        };
        rt.store
            .pa_finish_operation_with_event(
                &scope,
                &legacy_op,
                "completed",
                Some("legacy large read"),
                Some(&oversized_payload),
                None,
                None,
                &legacy_ev,
            )
            .unwrap();
        rt.flush_pa_outbox().await;
        let legacy_sent = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let frame = rx.recv().await.unwrap();
                if frame["type"] == "pa_task_event" && frame["operation_id"] == legacy_op {
                    return frame;
                }
            }
        })
        .await
        .unwrap();
        let legacy_st = rt
            .handle_rpc(
                "pa_op_status",
                json!({
                    "protocol": "personal_agent_v1",
                    "host_id": "host-pa-exec",
                    "requester_user_id": "owner-1",
                    "grants_version": 1,
                    "task_id": legacy_task,
                    "operation_id": legacy_op
                }),
            )
            .await
            .unwrap();
        assert!(serde_json::to_vec(&legacy_sent["payload"]).unwrap().len() <= MAX_PA_PAYLOAD_BYTES);
        assert_eq!(legacy_sent["payload"], legacy_st["latest_event"]["payload"]);
        assert_eq!(legacy_sent["content"], legacy_content);
        assert_eq!(legacy_st["latest_event"]["content"], legacy_content);
        assert!(serde_json::to_vec(&legacy_st["result"]).unwrap().len() <= MAX_PA_PAYLOAD_BYTES);

        // 3. run_command non-zero exit code & timeout MUST finish as failed (not completed),
        //    preserving real exit_code / timed_out and visible output.
        rt.update_personal_agent_settings(
            &scope,
            PersonalAgentLocalSettingsPatch {
                approval_mode: Some("allow_all".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let _ = rx.try_recv();

        let fail_cmd = if cfg!(windows) {
            "Write-Output 'visible-out'; Write-Error 'boom-err'; exit 1"
        } else {
            "echo visible-out; echo boom-err >&2; exit 1"
        };
        let f_task = Uuid::new_v4().to_string();
        let f_op = Uuid::new_v4().to_string();
        rt.handle_rpc(
            "pa_op_submit",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-pa-exec",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": f_task,
                "operation_id": f_op,
                "kind": "create",
                "task_kind": "local_tool",
                "executor": "run_command",
                "params": {
                    "command": fail_cmd,
                    "cwd": sandbox.to_string_lossy(),
                    "timeout_secs": if cfg!(windows) { 25 } else { 15 }
                }
            }),
        )
        .await
        .unwrap();
        let f_st = wait_status(
            &rt,
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-pa-exec",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": f_task,
                "operation_id": f_op
            }),
            &["failed"],
        )
        .await;
        assert_eq!(f_st["error_code"], "command_exit_nonzero");
        assert_eq!(f_st["result"]["exit_code"], 1);
        assert_eq!(f_st["result"]["timed_out"], false);
        assert_eq!(f_st["latest_event"]["kind"], "failed");
        let f_out = f_st["latest_event"]["content"].as_str().unwrap();
        assert!(
            f_out.contains("visible-out") && f_out.contains("boom-err"),
            "{f_out}"
        );

        // 4. pa_op_verify_write matches authorized unchanged file without leaking content,
        //    and blocks unauthorized / sensitive paths.
        let v_file = sandbox.join("verified.txt");
        let v_content = "exact-content-123";
        std::fs::write(&v_file, v_content).unwrap();
        let mtime_before = std::fs::metadata(&v_file).unwrap().modified().unwrap();
        let v_hash = hex::encode(Sha256::digest(v_content.as_bytes()));
        let v_ok = rt
            .handle_rpc(
                "pa_op_verify_write",
                json!({
                    "protocol": "personal_agent_v1",
                    "host_id": "host-pa-exec",
                    "requester_user_id": "owner-1",
                    "grants_version": 1,
                    "task_id": Uuid::new_v4().to_string(),
                    "operation_id": Uuid::new_v4().to_string(),
                    "path": v_file.to_string_lossy(),
                    "expected_sha256": v_hash,
                    "expected_bytes": v_content.len()
                }),
            )
            .await
            .unwrap();
        assert_eq!(v_ok["matched"], true);
        assert!(v_ok.get("content").is_none());
        assert_eq!(
            std::fs::metadata(&v_file).unwrap().modified().unwrap(),
            mtime_before
        );

        let v_sens = rt
            .handle_rpc(
                "pa_op_verify_write",
                json!({
                    "protocol": "personal_agent_v1",
                    "host_id": "host-pa-exec",
                    "requester_user_id": "owner-1",
                    "grants_version": 1,
                    "task_id": Uuid::new_v4().to_string(),
                    "operation_id": Uuid::new_v4().to_string(),
                    "path": sandbox.join(".env").to_string_lossy(),
                    "expected_sha256": v_hash,
                    "expected_bytes": v_content.len()
                }),
            )
            .await
            .unwrap_err();
        assert!(v_sens.starts_with("sensitive_path:"), "{v_sens}");
    }

    #[tokio::test]
    async fn approval_binding_running_cancel_truth_and_restart_uncertainty_never_redo() {
        let (dir, rt, auth, sandbox, mut rx) = setup_runtime().await;
        let _ = rx.try_recv();

        // 1. write_file under auto_read rejected without valid bound owner_approval.
        let w_task = Uuid::new_v4().to_string();
        let w_op = Uuid::new_v4().to_string();
        let write_base = json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-pa-exec",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": w_task,
            "operation_id": w_op,
            "kind": "create",
            "task_kind": "local_tool",
            "executor": "write_file",
            "instruction": "write approved.txt",
            "params": { "path": sandbox.join("approved.txt").to_string_lossy(), "content": "ok-approved" }
        });
        let err = rt
            .handle_rpc("pa_op_submit", write_base.clone())
            .await
            .unwrap_err();
        assert!(err.starts_with("approval_required:"), "{err}");
        assert!(!sandbox.join("approved.txt").exists());

        // Mismatched operation_id or instruction in owner_approval is also rejected.
        let mut bad_appr = write_base.clone();
        bad_appr["owner_approval"] = json!({
            "approval_id": Uuid::new_v4().to_string(),
            "task_id": w_task,
            "operation_id": Uuid::new_v4().to_string(),
            "approved_by_user_id": "owner-1",
            "approved_at": Utc::now().to_rfc3339(),
            "executor": "write_file",
            "instruction": "write approved.txt"
        });
        assert!(rt
            .handle_rpc("pa_op_submit", bad_appr)
            .await
            .unwrap_err()
            .starts_with("approval_required:"));

        let mut bad_instr = write_base.clone();
        bad_instr["owner_approval"] = json!({
            "approval_id": Uuid::new_v4().to_string(),
            "task_id": w_task,
            "operation_id": w_op,
            "approved_by_user_id": "owner-1",
            "approved_at": Utc::now().to_rfc3339(),
            "executor": "write_file",
            "instruction": "different instruction"
        });
        assert!(rt
            .handle_rpc("pa_op_submit", bad_instr)
            .await
            .unwrap_err()
            .starts_with("approval_required:"));

        // Valid bound owner_approval succeeds once.
        let appr_id = Uuid::new_v4().to_string();
        let mut ok_appr = write_base.clone();
        ok_appr["owner_approval"] = json!({
            "approval_id": appr_id,
            "task_id": w_task,
            "operation_id": w_op,
            "approved_by_user_id": "owner-1",
            "approved_at": Utc::now().to_rfc3339(),
            "executor": "write_file",
            "instruction": "write approved.txt"
        });
        rt.handle_rpc("pa_op_submit", ok_appr).await.unwrap();
        let w_done = wait_status(
            &rt,
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-pa-exec",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": w_task,
                "operation_id": w_op
            }),
            &["completed"],
        )
        .await;
        assert_eq!(w_done["approval_id"], appr_id);
        assert_eq!(
            std::fs::read_to_string(sandbox.join("approved.txt")).unwrap(),
            "ok-approved"
        );

        // 2. Running slow command cancel returns stopped=false until child actually exits -> canceled.
        let c_task = Uuid::new_v4().to_string();
        let c_op = Uuid::new_v4().to_string();
        let slow_cmd = if cfg!(windows) {
            "Start-Sleep -Seconds 20"
        } else {
            "sleep 20"
        };
        rt.handle_rpc(
            "pa_op_submit",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-pa-exec",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": c_task,
                "operation_id": c_op,
                "kind": "create",
                "task_kind": "local_tool",
                "executor": "run_command",
                "params": { "command": slow_cmd, "cwd": sandbox.to_string_lossy(), "timeout_secs": 30 },
                "owner_approval": {
                    "approval_id": Uuid::new_v4().to_string(),
                    "task_id": c_task,
                    "operation_id": c_op,
                    "approved_by_user_id": "owner-1",
                    "approved_at": Utc::now().to_rfc3339(),
                    "executor": "run_command"
                }
            }),
        )
        .await
        .unwrap();
        let _ = wait_status(
            &rt,
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-pa-exec",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": c_task,
                "operation_id": c_op
            }),
            &["running"],
        )
        .await;

        let cancel_resp = rt
            .handle_rpc(
                "pa_op_cancel",
                json!({
                    "protocol": "personal_agent_v1",
                    "host_id": "host-pa-exec",
                    "requester_user_id": "owner-1",
                    "grants_version": 1,
                    "task_id": c_task,
                    "operation_id": c_op,
                    "reason": "abort slow command"
                }),
            )
            .await
            .unwrap();
        assert_eq!(cancel_resp["status"], "running");
        assert_eq!(cancel_resp["stopped"], false);
        assert_eq!(cancel_resp["cancel_requested"], true);

        let c_done = wait_status(
            &rt,
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-pa-exec",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": c_task,
                "operation_id": c_op
            }),
            &["canceled"],
        )
        .await;
        assert_eq!(c_done["status"], "canceled");

        // 3. Simulate crash mid-execution -> restart marks uncertain, never redoes!
        let scope = PersonalAgentScope::new(&auth.server_url, "host-pa-exec", "owner-1").unwrap();
        let crash_task = Uuid::new_v4().to_string();
        let crash_op = Uuid::new_v4().to_string();
        let crash_file = sandbox.join("should-not-rewrite.txt");
        let crash_req = json!({
            "task_id": crash_task,
            "kind": "create",
            "task_kind": "local_tool",
            "executor": "write_file",
            "project_id": null,
            "native_project_id": null,
            "work_dir": null,
            "native_session_id": null,
            "instruction": "",
            "params": { "path": crash_file.to_string_lossy(), "content": "MUST-NOT-REDO" },
            "attachment_ids": []
        });
        let crash_hash = compute_pa_request_hash(&crash_req);
        rt.store
            .pa_submit_operation(
                &scope,
                &crash_op,
                &crash_task,
                "create",
                "local_tool",
                "write_file",
                &crash_hash,
                &crash_req.to_string(),
                None,
                None,
                None,
                true,
            )
            .unwrap();
        rt.store.pa_claim_for_execution(&scope, &crash_op).unwrap();

        let data_dir = dir.path().join("host-data");
        drop(rx);
        rt.shutdown_all().await;
        let weak_store = std::sync::Arc::downgrade(&rt.store);
        drop(rt);
        tokio::time::timeout(Duration::from_secs(2), async {
            while weak_store.strong_count() > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("previous HostStore did not drop");

        let rt2 = HostRuntime::with_data_dir(data_dir, HostRuntimeOptions::default()).unwrap();
        rt2.set_auth(auth.clone());
        let (tx2, mut _rx2) = mpsc::channel(16);
        rt2.handle_frame_for_test(
            &json!({
                "type": "host_grants_sync",
                "host_id": "host-pa-exec",
                "grants_version": 1,
                "ttl_secs": 3600,
                "grants": [{ "user_id": "owner-1", "role": "owner" }]
            })
            .to_string(),
            &auth,
            &tx2,
        )
        .await;

        let st_after = rt2
            .handle_rpc(
                "pa_op_status",
                json!({
                    "protocol": "personal_agent_v1",
                    "host_id": "host-pa-exec",
                    "requester_user_id": "owner-1",
                    "grants_version": 1,
                    "task_id": crash_task,
                    "operation_id": crash_op
                }),
            )
            .await
            .unwrap();
        assert_eq!(st_after["status"], "uncertain");
        assert_eq!(st_after["error_code"], "host_restarted_uncertain");
        assert!(
            !crash_file.exists(),
            "restart MUST NOT re-execute uncertain side-effecting op"
        );
        let pending = rt2
            .store
            .pa_list_pending_outbox(&auth.server_url, "host-pa-exec", 20)
            .unwrap();
        assert!(
            pending
                .iter()
                .any(|e| e.operation_id == crash_op && e.kind == "waiting"),
            "expected waiting uncertain outbox event; got {pending:?}"
        );
    }

    #[tokio::test]
    async fn pa_upload_artifact_fails_closed_when_task_scope_missing_or_invalid() {
        let (_dir, rt, _auth, sandbox, _rx) = setup_runtime().await;
        let scope =
            PersonalAgentScope::new("http://127.0.0.1:3000", "host-pa-exec", "owner-1").unwrap();
        let other_dir = _dir.path().join("other-root");
        std::fs::create_dir_all(&other_dir).unwrap();
        rt.update_personal_agent_settings(
            &scope,
            PersonalAgentLocalSettingsPatch {
                local_tools_enabled: Some(true),
                approval_mode: Some("auto_read".into()),
                allowed_roots: Some(vec![
                    sandbox.to_string_lossy().into_owned(),
                    other_dir.to_string_lossy().into_owned(),
                ]),
                ..Default::default()
            },
        )
        .unwrap();

        let artifact = sandbox.join("hello.txt");
        let regular_file = other_dir.join("not-a-dir.txt");
        std::fs::write(&regular_file, "abc").unwrap();
        let missing_dir = sandbox.join("missing-subdir");

        let call = |extra: Value| {
            let mut m = serde_json::Map::new();
            m.insert("protocol".into(), json!("personal_agent_v1"));
            m.insert("host_id".into(), json!("host-pa-exec"));
            m.insert("requester_user_id".into(), json!("owner-1"));
            m.insert("grants_version".into(), json!(1));
            m.insert("task_id".into(), json!(Uuid::new_v4().to_string()));
            m.insert("path".into(), json!(artifact.to_string_lossy()));
            if let Value::Object(em) = extra {
                for (k, v) in em {
                    m.insert(k, v);
                }
            }
            Value::Object(m)
        };

        // 1. Omitting both expected_work_dir and expected_project_dirs -> fails closed.
        let err_omitted = rt
            .handle_rpc("pa_upload_artifact", call(json!({})))
            .await
            .unwrap_err();
        assert!(
            err_omitted.starts_with("path_outside_task_scope:"),
            "{err_omitted}"
        );

        // 2. expected_work_dir pointing to a regular file -> fails closed.
        let err_file_wd = rt
            .handle_rpc(
                "pa_upload_artifact",
                call(json!({ "expected_work_dir": regular_file.to_string_lossy() })),
            )
            .await
            .unwrap_err();
        assert!(
            err_file_wd.starts_with("path_outside_task_scope:"),
            "{err_file_wd}"
        );

        // 3. expected_work_dir pointing to a non-existent dir -> fails closed.
        let err_missing_wd = rt
            .handle_rpc(
                "pa_upload_artifact",
                call(json!({ "expected_work_dir": missing_dir.to_string_lossy() })),
            )
            .await
            .unwrap_err();
        assert!(
            err_missing_wd.starts_with("path_outside_task_scope:"),
            "{err_missing_wd}"
        );

        // 4. expected_work_dir omitted + expected_project_dirs empty or invalid -> fails closed.
        let err_empty_proj = rt
            .handle_rpc(
                "pa_upload_artifact",
                call(json!({ "expected_project_dirs": [] })),
            )
            .await
            .unwrap_err();
        assert!(
            err_empty_proj.starts_with("path_outside_task_scope:"),
            "{err_empty_proj}"
        );
        let err_bad_proj = rt
            .handle_rpc(
                "pa_upload_artifact",
                call(json!({
                    "expected_project_dirs": [
                        missing_dir.to_string_lossy(),
                        regular_file.to_string_lossy()
                    ]
                })),
            )
            .await
            .unwrap_err();
        assert!(
            err_bad_proj.starts_with("path_outside_task_scope:"),
            "{err_bad_proj}"
        );

        // 5. expected_work_dir omitted + expected_project_dirs has valid dir not containing artifact -> fails closed.
        let err_wrong_proj = rt
            .handle_rpc(
                "pa_upload_artifact",
                call(json!({ "expected_project_dirs": [other_dir.to_string_lossy()] })),
            )
            .await
            .unwrap_err();
        assert!(
            err_wrong_proj.starts_with("path_outside_task_scope:"),
            "{err_wrong_proj}"
        );
    }

    #[tokio::test]
    async fn m22_revocation_cancels_accepted_staging_queued_ag_and_local_cli_while_preserving_uncertain_handed_off_and_reconnect() {
        use crate::antigravity::SIDECAR_ID;
        use crate::http_client_for_url;
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::Notify;

        // 1. Mock attachment server that blocks on download until released (tests cli_exec cancel during stage_operation_attachments)
        let att_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let att_base = format!("http://{}", att_listener.local_addr().unwrap());
        let att_started = Arc::new(Notify::new());
        let att_release = Arc::new(Notify::new());
        let att_started_srv = att_started.clone();
        let att_release_srv = att_release.clone();
        let att_srv = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = att_listener.accept().await else {
                    break;
                };
                let started = att_started_srv.clone();
                let release = att_release_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    started.notify_one();
                    release.notified().await;
                    let body = b"hello-attachment";
                    let sha = hex::encode(Sha256::digest(body));
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nX-Attachment-Sha256: {sha}\r\nX-Attachment-Size: {}\r\nX-Attachment-Name: note.txt\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len(),
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                });
            }
        });

        let dir = tempdir().unwrap();
        let data_dir = dir.path().join("host-data");
        let sandbox = dir.path().join("sandbox");
        let home_dir = dir.path().join("home");
        let cli_bin = dir.path().join("cli-bin");
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::create_dir_all(sandbox.join(".git")).unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();
        std::fs::create_dir_all(&cli_bin).unwrap();
        // Create dummy `codex` binary in isolated cli_bin so resolve_cli_program succeeds before staging attachments
        #[cfg(windows)]
        {
            std::fs::write(cli_bin.join("codex.exe"), b"MZ").unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = cli_bin.join("codex");
            std::fs::write(&p, b"#!/bin/sh\nsleep 30\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        // Install controlled Antigravity Sidecar metadata on disk so antigravity_sidecar_status is "installed"
        std::fs::create_dir_all(home_dir.join(".gemini").join("antigravity")).unwrap();
        let rt = HostRuntime::with_data_dir(
            data_dir.clone(),
            HostRuntimeOptions {
                home_dir_override: Some(home_dir.clone()),
                cli_search_paths_override: Some(vec![cli_bin.clone()]),
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();
        let auth = HostAuthStore {
            server_url: att_base.clone(),
            host_id: Some("host-m22".into()),
            host_token: Some("chost_m22".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("M22Host".into()),
            account_user_id: None,
        };
        rt.set_auth(auth.clone());
        let (tx, mut rx) = mpsc::channel(64);
        rt.handle_frame_for_test(
            &json!({ "type": "host_ready", "host_id": "host-m22" }).to_string(),
            &auth,
            &tx,
        )
        .await;
        rt.handle_frame_for_test(
            &json!({
                "type": "host_grants_sync",
                "host_id": "host-m22",
                "grants_version": 1,
                "ttl_secs": 3600,
                "grants": [
                    { "user_id": "owner-1", "role": "owner" },
                    { "user_id": "op-2", "role": "operator" }
                ]
            })
            .to_string(),
            &auth,
            &tx,
        )
        .await;

        let scope_owner = PersonalAgentScope::new(&att_base, "host-m22", "owner-1").unwrap();
        let scope_op = PersonalAgentScope::new(&att_base, "host-m22", "op-2").unwrap();
        for sc in [&scope_owner, &scope_op] {
            rt.update_personal_agent_settings(
                sc,
                PersonalAgentLocalSettingsPatch {
                    local_tools_enabled: Some(true),
                    approval_mode: Some("allow_all".into()),
                    allowed_roots: Some(vec![sandbox.to_string_lossy().into_owned()]),
                    harnesses: Some(vec![
                        HarnessTogglePatch {
                            id: "codex".into(),
                            enabled: Some(true),
                            ..Default::default()
                        },
                        HarnessTogglePatch {
                            id: "antigravity".into(),
                            enabled: Some(true),
                            ..Default::default()
                        },
                    ]),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let _ = rx.try_recv();

        // Start Antigravity Sidecar bridge & mark connected + agentapi available via heartbeat
        let ag_port = rt.sidecar_bridge().ensure_started().await.unwrap();
        rt.install_antigravity_sidecar(Some(&home_dir), Some(true))
            .await
            .unwrap();
        let bridge_desc: Value = serde_json::from_str(
            &std::fs::read_to_string(rt.sidecar_bridge().config_path()).unwrap(),
        )
        .unwrap();
        let ag_secret = bridge_desc["secret"].as_str().unwrap().to_string();
        let ag_client = http_client_for_url(&format!("http://127.0.0.1:{ag_port}"));
        let hb_res = ag_client
            .post(format!("http://127.0.0.1:{ag_port}/sidecar/heartbeat"))
            .bearer_auth(&ag_secret)
            .json(&json!({
                "sidecar_id": SIDECAR_ID,
                "sidecar_version": "1",
                "agentapi_available": true,
                "agentapi_mode": "direct"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(hb_res.status().as_u16(), 200);

        // A. Same-account WS reconnect (`stop_ws_only` + `start_embedded`) MUST NOT kill active local run_command
        let recon_task = Uuid::new_v4().to_string();
        let recon_op = Uuid::new_v4().to_string();
        let slow_cmd = if cfg!(windows) {
            "Start-Sleep -Seconds 20"
        } else {
            "sleep 20"
        };
        rt.handle_rpc(
            "pa_op_submit",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-m22",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": recon_task,
                "operation_id": recon_op,
                "kind": "create",
                "task_kind": "local_tool",
                "executor": "run_command",
                "params": { "command": slow_cmd, "cwd": sandbox.to_string_lossy(), "timeout_secs": 30 }
            }),
        )
        .await
        .unwrap();
        let _ = wait_status(
            &rt,
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-m22",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": recon_task,
                "operation_id": recon_op
            }),
            &["running"],
        )
        .await;
        rt.stop_ws_only();
        tokio::time::sleep(Duration::from_millis(60)).await;
        let still_running = rt.store.pa_get_operation(&scope_owner, &recon_op).unwrap().unwrap().0;
        assert_eq!(still_running.status, "running");
        assert!(!still_running.cancel_requested);

        // Re-attach live out_tx via host_ready for partial host_grants_sync check
        rt.handle_frame_for_test(
            &json!({ "type": "host_ready", "host_id": "host-m22" }).to_string(),
            &auth,
            &tx,
        )
        .await;

        // B. Create operations owned by `op-2`:
        // 1) Accepted unstarted op (direct in store so it stays `accepted`)
        let acc_task = Uuid::new_v4().to_string();
        let acc_op = Uuid::new_v4().to_string();
        let acc_req = json!({ "task_id": acc_task, "executor": "read_file" });
        rt.store
            .pa_submit_operation(
                &scope_op,
                &acc_op,
                &acc_task,
                "create",
                "local_tool",
                "read_file",
                &compute_pa_request_hash(&acc_req),
                &acc_req.to_string(),
                None,
                None,
                None,
                false,
            )
            .unwrap();

        // 2) Uncertain op (must NEVER be touched by revocation cancel!)
        let unc_task = Uuid::new_v4().to_string();
        let unc_op = Uuid::new_v4().to_string();
        let unc_req = json!({ "task_id": unc_task, "executor": "write_file" });
        rt.store
            .pa_submit_operation(
                &scope_op,
                &unc_op,
                &unc_task,
                "create",
                "local_tool",
                "write_file",
                &compute_pa_request_hash(&unc_req),
                &unc_req.to_string(),
                None,
                None,
                None,
                true,
            )
            .unwrap();
        rt.store.pa_claim_for_execution(&scope_op, &unc_op).unwrap();
        let unc_ev = PaOutboxEvent {
            event_id: format!("pa:{unc_op}:uncertain"),
            server_url: scope_op.server_url.clone(),
            host_id: scope_op.host_id.clone(),
            account_user_id: scope_op.account_user_id.clone(),
            task_id: unc_task.clone(),
            operation_id: unc_op.clone(),
            kind: "waiting".into(),
            native_session_id: None,
            native_turn_id: None,
            summary: "uncertain".into(),
            content: "uncertain".into(),
            artifacts_json: "[]".into(),
            payload_json: json!({ "uncertain": true }).to_string(),
            occurred_at: now_rfc3339(),
            acked_at: None,
            attempts: 0,
            last_sent_at: None,
            created_at: now_rfc3339(),
        };
        rt.store
            .pa_finish_operation_with_event(
                &scope_op,
                &unc_op,
                "uncertain",
                Some("uncertain"),
                None,
                Some("host_restarted_uncertain"),
                Some("uncertain"),
                &unc_ev,
            )
            .unwrap();

        // 3) CLI operation stuck in stage_operation_attachments
        let stage_task = Uuid::new_v4().to_string();
        let stage_op = Uuid::new_v4().to_string();
        let att_id = Uuid::new_v4().to_string();
        rt.handle_rpc(
            "pa_op_submit",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-m22",
                "requester_user_id": "op-2",
                "grants_version": 1,
                "task_id": stage_task,
                "operation_id": stage_op,
                "kind": "create",
                "task_kind": "harness",
                "executor": "codex",
                "work_dir": sandbox.to_string_lossy(),
                "instruction": "stage test",
                "attachment_ids": [att_id]
            }),
        )
        .await
        .unwrap();
        att_started.notified().await;

        // 4) Queued un-polled Antigravity op (`pending_queue`, NOT polled yet)
        let ag_q_task = Uuid::new_v4().to_string();
        let ag_q_op = Uuid::new_v4().to_string();
        rt.handle_rpc(
            "pa_op_submit",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-m22",
                "requester_user_id": "op-2",
                "grants_version": 1,
                "task_id": ag_q_task,
                "operation_id": ag_q_op,
                "kind": "append",
                "task_kind": "harness",
                "executor": "antigravity",
                "native_session_id": "conv-ag-queued",
                "work_dir": sandbox.to_string_lossy(),
                "instruction": "queued ag"
            }),
        )
        .await
        .unwrap();
        // Wait until ag_q_op is queued in bridge (running in DB, not handed off)
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let row = rt.store.pa_get_operation(&scope_op, &ag_q_op).unwrap().unwrap().0;
                if row.status == "running" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let _ = rx.try_recv();

        // Trigger partial `host_grants_sync` revoking ONLY `op-2` (keeping `owner-1`)
        let stop_ws = rt
            .handle_frame_for_test(
                &json!({
                    "type": "host_grants_sync",
                    "host_id": "host-m22",
                    "grants_version": 2,
                    "ttl_secs": 3600,
                    "grants": [{ "user_id": "owner-1", "role": "owner" }]
                })
                .to_string(),
                &auth,
                &tx,
            )
            .await;
        assert!(!stop_ws);

        // Wait for stage_op and ag_q_op to settle as `canceled`
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let s_acc = rt.store.pa_get_operation(&scope_op, &acc_op).unwrap().unwrap().0;
                let s_stage = rt.store.pa_get_operation(&scope_op, &stage_op).unwrap().unwrap().0;
                let s_ag_q = rt.store.pa_get_operation(&scope_op, &ag_q_op).unwrap().unwrap().0;
                if s_acc.status == "canceled"
                    && s_stage.status == "canceled"
                    && s_ag_q.status == "canceled"
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("op-2 accepted, staging cli, and queued antigravity ops should cancel");

        // Verify staging directory for stage_op was cleaned up
        assert!(
            !sandbox.join(".chat-pa-tmp").exists(),
            "staging dir should be cleaned up after cancel"
        );
        // Verify uncertain op was NOT touched
        let unc_after = rt.store.pa_get_operation(&scope_op, &unc_op).unwrap().unwrap().0;
        assert_eq!(unc_after.status, "uncertain");
        assert!(!unc_after.cancel_requested);

        // Verify unaffected `owner-1` operation (`recon_op`) is STILL running!
        let owner_after = rt
            .store
            .pa_get_operation(&scope_owner, &recon_op)
            .unwrap()
            .unwrap()
            .0;
        assert_eq!(owner_after.status, "running");
        assert!(!owner_after.cancel_requested);

        // Now submit `ag_h_op` for `owner-1` and poll it via Sidecar so `handed_to_sidecar == true`, then revoke `All`!
        let ag_h_task = Uuid::new_v4().to_string();
        let ag_h_op = Uuid::new_v4().to_string();
        rt.handle_rpc(
            "pa_op_submit",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-m22",
                "requester_user_id": "owner-1",
                "grants_version": 2,
                "task_id": ag_h_task,
                "operation_id": ag_h_op,
                "kind": "append",
                "task_kind": "harness",
                "executor": "antigravity",
                "native_session_id": "conv-ag-handed",
                "work_dir": sandbox.to_string_lossy(),
                "instruction": "handed ag"
            }),
        )
        .await
        .unwrap();
        let poll_resp: Value = ag_client
            .post(format!("http://127.0.0.1:{ag_port}/sidecar/poll"))
            .bearer_auth(&ag_secret)
            .json(&json!({ "sidecar_id": SIDECAR_ID, "agentapi_available": true }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(poll_resp["job"]["operation_id"], ag_h_op);
        assert!(rt.sidecar_bridge().is_handed_off(&ag_h_op));

        // Revoke everything (`All`) — kills `owner-1`'s `recon_op` process tree, reports `ag_h_op` as `unstoppable_handed_off`!
        let report = rt.cancel_active_pa_ops(PaCancelScopeFilter::All, "host_revoked");
        assert!(
            report.stopping_local.contains(&recon_op),
            "expected recon_op in stopping_local: {report:?}"
        );
        assert!(
            report.unstoppable_handed_off.contains(&ag_h_op),
            "expected handed-off ag_h_op in unstoppable_handed_off: {report:?}"
        );

        // Verify `recon_op` terminates as `canceled` (process tree killed)
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let row = rt
                    .store
                    .pa_get_operation(&scope_owner, &recon_op)
                    .unwrap()
                    .unwrap()
                    .0;
                if row.status == "canceled" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("active run_command process tree should be killed on revocation");

        // Verify `ag_h_op` is NOT falsely marked `canceled` or `stopped: true`
        let (ag_h_row, ag_h_ev) = rt.store.pa_get_operation(&scope_owner, &ag_h_op).unwrap().unwrap();
        assert_ne!(ag_h_row.status, "canceled");
        assert!(ag_h_row.cancel_requested);
        if let Some(ev) = ag_h_ev {
            assert_ne!(ev.kind, "canceled");
        }

        // Verify verify_live_execution_auth blocks execution for revoked user
        let revoked_exec = rt
            .handle_rpc(
                "pa_op_submit",
                json!({
                    "protocol": "personal_agent_v1",
                    "host_id": "host-m22",
                    "requester_user_id": "op-2",
                    "grants_version": 2,
                    "task_id": Uuid::new_v4().to_string(),
                    "operation_id": Uuid::new_v4().to_string(),
                    "kind": "create",
                    "task_kind": "local_tool",
                    "executor": "list_dir",
                    "params": { "path": sandbox.to_string_lossy() }
                }),
            )
            .await
            .unwrap_err();
        assert!(revoked_exec.starts_with("unauthorized_host_role:"), "{revoked_exec}");

        att_release.notify_waiters();
        att_srv.abort();
        rt.shutdown_all().await;
    }

    #[tokio::test]
    async fn m27_outbox_due_backoff_prioritization_and_reset() {
        let (_dir, rt, auth, _sandbox, _rx) = setup_runtime().await;
        let scope = PersonalAgentScope::new(&auth.server_url, "host-pa-exec", "owner-1").unwrap();
        let now = Utc::now();

        let insert_ev = |idx: usize, attempts: i64, last_sent_at: Option<String>, created_at: String| {
            let task_id = Uuid::new_v4().to_string();
            let op_id = Uuid::new_v4().to_string();
            let req = json!({ "task_id": task_id, "idx": idx });
            rt.store
                .pa_submit_operation(
                    &scope,
                    &op_id,
                    &task_id,
                    "create",
                    "local_tool",
                    "read_file",
                    &compute_pa_request_hash(&req),
                    &req.to_string(),
                    None,
                    None,
                    None,
                    false,
                )
                .unwrap();
            let ev = PaOutboxEvent {
                event_id: format!("pa:{op_id}:final"),
                server_url: scope.server_url.clone(),
                host_id: scope.host_id.clone(),
                account_user_id: scope.account_user_id.clone(),
                task_id,
                operation_id: op_id.clone(),
                kind: "completed".into(),
                native_session_id: None,
                native_turn_id: None,
                summary: format!("ev-{idx}"),
                content: format!("ev-{idx}"),
                artifacts_json: "[]".into(),
                payload_json: "{}".into(),
                occurred_at: created_at.clone(),
                acked_at: None,
                attempts,
                last_sent_at: last_sent_at.clone(),
                created_at: created_at.clone(),
            };
            rt.store
                .pa_finish_operation_with_event(
                    &scope,
                    &op_id,
                    "completed",
                    Some("done"),
                    None,
                    None,
                    None,
                    &ev,
                )
                .unwrap();
            // Set exact attempts/last_sent_at/created_at for deterministic backoff verification.
            let conn = rt.store.conn.lock().unwrap();
            conn.execute(
                "UPDATE pa_event_outbox SET attempts = ?2, last_sent_at = ?3, created_at = ?4 WHERE event_id = ?1",
                rusqlite::params![ev.event_id, attempts, last_sent_at, created_at],
            )
            .unwrap();
            ev.event_id
        };

        // 65 older backed-off rows (attempts=1, sent just now -> 2s backoff not elapsed).
        for i in 0..65 {
            let ts = (now - chrono::Duration::seconds(100 - i as i64)).to_rfc3339();
            insert_ev(i, 1, Some(now.to_rfc3339()), ts);
        }
        // 1 newly created row (attempts=0) that MUST NOT starve behind the 65 older rows.
        let fresh_id = insert_ev(999, 0, None, now.to_rfc3339());

        let all_pending = rt
            .store
            .pa_list_pending_outbox(&auth.server_url, "host-pa-exec", 100)
            .unwrap();
        assert_eq!(all_pending.len(), 66);

        let prioritized = rt
            .store
            .pa_list_pending_outbox_prioritized(&auth.server_url, "host-pa-exec", 64)
            .unwrap();
        assert_eq!(prioritized.len(), 64);
        assert_eq!(prioritized[0].event_id, fresh_id);

        let due_initial = rt
            .store
            .pa_list_due_outbox(&auth.server_url, "host-pa-exec", 64)
            .unwrap();
        assert_eq!(due_initial.len(), 1);
        assert_eq!(due_initial[0].event_id, fresh_id);

        // Verify exponential backoff thresholds (2s, 4s, ..., 30s) & unparseable timestamp fallback.
        let not_due_a2 = insert_ev(
            1000,
            2,
            Some((now - chrono::Duration::seconds(3)).to_rfc3339()),
            now.to_rfc3339(),
        );
        let due_a2 = insert_ev(
            1001,
            2,
            Some((now - chrono::Duration::seconds(5)).to_rfc3339()),
            now.to_rfc3339(),
        );
        let not_due_a5 = insert_ev(
            1002,
            5,
            Some((now - chrono::Duration::seconds(25)).to_rfc3339()),
            now.to_rfc3339(),
        );
        let due_a5 = insert_ev(
            1003,
            5,
            Some((now - chrono::Duration::seconds(31)).to_rfc3339()),
            now.to_rfc3339(),
        );
        let due_bad_ts = insert_ev(
            1004,
            3,
            Some("not-a-timestamp".to_string()),
            now.to_rfc3339(),
        );

        let due_ids: Vec<String> = rt
            .store
            .pa_list_due_outbox(&auth.server_url, "host-pa-exec", 64)
            .unwrap()
            .into_iter()
            .map(|e| e.event_id)
            .collect();
        assert!(due_ids.contains(&fresh_id));
        assert!(due_ids.contains(&due_a2));
        assert!(due_ids.contains(&due_a5));
        assert!(due_ids.contains(&due_bad_ts));
        assert!(!due_ids.contains(&not_due_a2));
        assert!(!due_ids.contains(&not_due_a5));

        // Reset backoff on reconnect clears last_sent_at so all unacked events become immediately due.
        rt.store
            .pa_reset_outbox_backoff(&auth.server_url, "host-pa-exec")
            .unwrap();
        let after_reset = rt
            .store
            .pa_list_due_outbox(&auth.server_url, "host-pa-exec", 100)
            .unwrap();
        assert_eq!(after_reset.len(), 71);
        assert_eq!(after_reset[0].event_id, fresh_id);

        rt.shutdown_all().await;
    }

    #[tokio::test]
    async fn m27_concurrent_flush_serializes_and_stops_on_channel_swap() {
        let (_dir, rt, auth, _sandbox, mut rx) = setup_runtime().await;
        let _ = rx.try_recv();
        let scope = PersonalAgentScope::new(&auth.server_url, "host-pa-exec", "owner-1").unwrap();

        let mut event_ids = Vec::new();
        for idx in 0..3 {
            let task_id = Uuid::new_v4().to_string();
            let op_id = Uuid::new_v4().to_string();
            let req = json!({ "task_id": task_id, "idx": idx });
            rt.store
                .pa_submit_operation(
                    &scope,
                    &op_id,
                    &task_id,
                    "create",
                    "local_tool",
                    "read_file",
                    &compute_pa_request_hash(&req),
                    &req.to_string(),
                    None,
                    None,
                    None,
                    false,
                )
                .unwrap();
            let ev = PaOutboxEvent {
                event_id: format!("pa:{op_id}:final"),
                server_url: scope.server_url.clone(),
                host_id: scope.host_id.clone(),
                account_user_id: scope.account_user_id.clone(),
                task_id,
                operation_id: op_id.clone(),
                kind: "completed".into(),
                native_session_id: None,
                native_turn_id: None,
                summary: format!("msg-{idx}"),
                content: format!("msg-{idx}"),
                artifacts_json: "[]".into(),
                payload_json: "{}".into(),
                occurred_at: now_rfc3339(),
                acked_at: None,
                attempts: 0,
                last_sent_at: None,
                created_at: now_rfc3339(),
            };
            rt.store
                .pa_finish_operation_with_event(
                    &scope,
                    &op_id,
                    "completed",
                    Some("done"),
                    None,
                    None,
                    None,
                    &ev,
                )
                .unwrap();
            event_ids.push(ev.event_id);
        }

        // Concurrent flush_pa_outbox + flush_pa_outbox_due serialize via pa_outbox_flush_lock:
        // first flush sends all 3 (attempts=1, last_sent_at=now), second due flush sends 0.
        tokio::join!(rt.flush_pa_outbox(), rt.flush_pa_outbox_due());

        let mut received = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            if frame["type"] == "pa_task_event" {
                received.push(frame["event_id"].as_str().unwrap().to_string());
            }
        }
        assert_eq!(received.len(), 3, "expected exactly 3 frames, got {received:?}");

        // Verify pa_outbox_flush_lock blocks a concurrent flush until the holder releases it.
        let (lock_tx, mut lock_rx) = mpsc::channel::<Value>(16);
        rt.handle_frame_for_test(
            &json!({ "type": "host_ready", "host_id": "host-pa-exec" }).to_string(),
            &auth,
            &lock_tx,
        )
        .await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        while lock_rx.try_recv().is_ok() {}
        // Clear backoff so flush_pa_outbox has work to do, then hold pa_outbox_flush_lock.
        rt.store
            .pa_reset_outbox_backoff(&auth.server_url, "host-pa-exec")
            .unwrap();
        let held = rt.pa_outbox_flush_lock.lock().await;
        let rt_blocked = rt.clone();
        let blocked_handle = tokio::spawn(async move {
            rt_blocked.flush_pa_outbox().await;
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            lock_rx.try_recv().is_err(),
            "flush_pa_outbox must wait for pa_outbox_flush_lock"
        );
        drop(held);
        blocked_handle.await.unwrap();
        let mut after_release = 0usize;
        while let Ok(frame) = lock_rx.try_recv() {
            if frame["type"] == "pa_task_event" {
                after_release += 1;
            }
        }
        assert_eq!(after_release, 3);

        // Now verify mid-flush channel swap stops cleanly without sending remaining frames on old channel.
        let (cap1_tx, mut cap1_rx) = mpsc::channel::<Value>(1);
        cap1_tx.send(json!({ "type": "filler" })).await.unwrap();
        rt.handle_frame_for_test(
            &json!({ "type": "host_ready", "host_id": "host-pa-exec" }).to_string(),
            &auth,
            &cap1_tx,
        )
        .await;
        tokio::time::sleep(Duration::from_millis(40)).await;

        // Swap live_out_tx to a fresh channel while the old flush is suspended on cap1_tx.
        let (new_tx, mut new_rx) = mpsc::channel::<Value>(16);
        rt.handle_frame_for_test(
            &json!({ "type": "host_ready", "host_id": "host-pa-exec" }).to_string(),
            &auth,
            &new_tx,
        )
        .await;
        // Unblock cap1_tx so the old flush finishes the single in-flight send, observes channel swap, and exits.
        let filler = cap1_rx.recv().await.unwrap();
        assert_eq!(filler["type"], "filler");
        let first_on_old = tokio::time::timeout(Duration::from_secs(2), cap1_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first_on_old["type"], "pa_task_event");

        // Wait until the new channel receives the flush that ran after the old flush exited.
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(frame) = new_rx.recv().await {
                    if frame["type"] == "pa_task_event" {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        // Old channel must NOT receive the remaining 2 events.
        assert!(
            cap1_rx.try_recv().is_err(),
            "old channel should not receive remaining events after live_out_tx changed"
        );

        rt.shutdown_all().await;
    }

    #[tokio::test]
    async fn m26_cancel_during_antigravity_staging_returns_stopping_and_settles_canceled() {
        use crate::antigravity::SIDECAR_ID;
        use crate::http_client_for_url;
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::Notify;

        let att_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let att_base = format!("http://{}", att_listener.local_addr().unwrap());
        let att_started = Arc::new(Notify::new());
        let att_release = Arc::new(Notify::new());
        let att_started_srv = att_started.clone();
        let att_release_srv = att_release.clone();
        let att_srv = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = att_listener.accept().await else {
                    break;
                };
                let started = att_started_srv.clone();
                let release = att_release_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    started.notify_one();
                    release.notified().await;
                    let body = b"ok";
                    let sha = hex::encode(Sha256::digest(body));
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nX-Attachment-Sha256: {sha}\r\nX-Attachment-Size: {}\r\nX-Attachment-Name: note.txt\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len(),
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                });
            }
        });

        let dir = tempdir().unwrap();
        let data_dir = dir.path().join("host-data");
        let sandbox = dir.path().join("sandbox");
        let home_dir = dir.path().join("home");
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::create_dir_all(home_dir.join(".gemini").join("antigravity")).unwrap();

        let rt = HostRuntime::with_data_dir(
            data_dir,
            HostRuntimeOptions {
                home_dir_override: Some(home_dir.clone()),
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();
        let auth = HostAuthStore {
            server_url: att_base.clone(),
            host_id: Some("host-m26".into()),
            host_token: Some("chost_m26".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("M26Host".into()),
            account_user_id: Some("owner-1".into()),
        };
        rt.set_auth(auth.clone());
        let (tx, _rx) = mpsc::channel(32);
        rt.handle_frame_for_test(
            &json!({ "type": "host_ready", "host_id": "host-m26" }).to_string(),
            &auth,
            &tx,
        )
        .await;
        rt.handle_frame_for_test(
            &json!({
                "type": "host_grants_sync",
                "host_id": "host-m26",
                "grants_version": 1,
                "ttl_secs": 3600,
                "grants": [{ "user_id": "owner-1", "role": "owner" }]
            })
            .to_string(),
            &auth,
            &tx,
        )
        .await;

        let scope = PersonalAgentScope::new(&att_base, "host-m26", "owner-1").unwrap();
        rt.update_personal_agent_settings(
            &scope,
            PersonalAgentLocalSettingsPatch {
                local_tools_enabled: Some(true),
                approval_mode: Some("allow_all".into()),
                allowed_roots: Some(vec![sandbox.to_string_lossy().into_owned()]),
                harnesses: Some(vec![HarnessTogglePatch {
                    id: "antigravity".into(),
                    enabled: Some(true),
                    ..Default::default()
                }]),
                ..Default::default()
            },
        )
        .unwrap();

        let ag_port = rt.sidecar_bridge().ensure_started().await.unwrap();
        rt.install_antigravity_sidecar(Some(&home_dir), Some(true))
            .await
            .unwrap();
        let bridge_desc: Value = serde_json::from_str(
            &std::fs::read_to_string(rt.sidecar_bridge().config_path()).unwrap(),
        )
        .unwrap();
        let ag_secret = bridge_desc["secret"].as_str().unwrap().to_string();
        let ag_client = http_client_for_url(&format!("http://127.0.0.1:{ag_port}"));
        let hb_res = ag_client
            .post(format!("http://127.0.0.1:{ag_port}/sidecar/heartbeat"))
            .bearer_auth(&ag_secret)
            .json(&json!({
                "sidecar_id": SIDECAR_ID,
                "sidecar_version": "1",
                "agentapi_available": true,
                "agentapi_mode": "direct"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(hb_res.status().as_u16(), 200);

        let task_id = Uuid::new_v4().to_string();
        let op_id = Uuid::new_v4().to_string();
        let att_id = Uuid::new_v4().to_string();
        rt.handle_rpc(
            "pa_op_submit",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-m26",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": task_id,
                "operation_id": op_id,
                "kind": "append",
                "task_kind": "harness",
                "executor": "antigravity",
                "native_session_id": "conv-m26",
                "work_dir": sandbox.to_string_lossy(),
                "instruction": "cancel during staging",
                "attachment_ids": [att_id]
            }),
        )
        .await
        .unwrap();

        att_started.notified().await;

        let cancel_resp = rt
            .handle_rpc(
                "pa_op_cancel",
                json!({
                    "protocol": "personal_agent_v1",
                    "host_id": "host-m26",
                    "requester_user_id": "owner-1",
                    "grants_version": 1,
                    "task_id": task_id,
                    "operation_id": op_id,
                    "reason": "user canceled during staging"
                }),
            )
            .await
            .unwrap();
        assert_eq!(cancel_resp["cancel_state"], "stopping");
        assert_eq!(cancel_resp["cancel_supported"], true);

        let final_st = wait_status(
            &rt,
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-m26",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": task_id,
                "operation_id": op_id
            }),
            &["canceled"],
        )
        .await;
        assert_eq!(final_st["status"], "canceled");
        assert_eq!(final_st["latest_event"]["kind"], "canceled");
        assert_eq!(final_st["latest_event"]["payload"]["canceled_before_start"], true);

        // Also verify pre-spawn_blocking local_tool cancel guard when cancel_rx is true.
        let lt_task = Uuid::new_v4().to_string();
        let lt_op = Uuid::new_v4().to_string();
        let target_file = sandbox.join("must-not-be-written.txt");
        let lt_req = json!({
            "task_id": lt_task,
            "kind": "create",
            "task_kind": "local_tool",
            "executor": "write_file",
            "params": { "path": target_file.to_string_lossy(), "content": "nope" }
        });
        rt.store
            .pa_submit_operation(
                &scope,
                &lt_op,
                &lt_task,
                "create",
                "local_tool",
                "write_file",
                &compute_pa_request_hash(&lt_req),
                &lt_req.to_string(),
                None,
                None,
                None,
                true,
            )
            .unwrap();
        // Register in running_pa_ops and trigger cancel_tx immediately after claim simulation:
        let key = op_runtime_key(&scope, &lt_op);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        rt.running_pa_ops.lock().unwrap().insert(key.clone(), cancel_tx.clone());
        let _guard = RunningOpGuard { rt: rt.clone(), key };
        let claimed = rt.store.pa_claim_for_execution(&scope, &lt_op).unwrap().unwrap();
        let _ = cancel_tx.send(true);
        let lt_settings = rt.store.personal_agent_settings(&scope).unwrap();
        rt.execute_claimed_pa_operation(&scope, &claimed, &lt_settings, cancel_rx)
            .await;
        let (lt_row, lt_ev) = rt.store.pa_get_operation(&scope, &lt_op).unwrap().unwrap();
        assert_eq!(lt_row.status, "canceled");
        assert_eq!(lt_ev.unwrap().kind, "canceled");
        assert!(!target_file.exists());

        att_release.notify_waiters();
        att_srv.abort();
        rt.shutdown_all().await;
    }
}
