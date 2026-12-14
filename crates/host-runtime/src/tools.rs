use crate::cron::CronExpr;
use crate::guardrails::{self, WakeupMessageState};
use crate::store::{
    agent_effective_supports_mcp, ApprovalRequest, HostStore, LocalAgent, ModelProfile,
    PendingReply, Schedule, StagedAttachment, SubagentIdentity,
};
use chrono::{DateTime, Duration, Utc};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::sync::{Mutex as TokioMutex, OwnedMutexGuard};
use uuid::Uuid;

pub const MAX_MESSAGE_CHARS: usize = 4000;
pub const MAX_MESSAGE_CHUNKS: usize = 5;
const MAX_OUTPUT_READS_PER_TURN: u32 = 24;

/// 结构化 AI 执行上下文（随消息或本机直连发信传入，用于确定性指定项目/身份/模型/思考/权限与引用消息）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AiContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_policy: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub referenced_message_ids: Vec<String>,
}

impl AiContext {
    pub fn from_json_opt(v: Option<&Value>) -> Option<Self> {
        let raw = v?;
        if raw.is_null() || !raw.is_object() {
            return None;
        }
        let parsed: Self = serde_json::from_value(raw.clone()).ok()?;
        parsed.sanitize()
    }

    pub fn sanitize(self) -> Option<Self> {
        let trim_opt = |v: Option<String>, max_len: usize| -> Option<String> {
            v.map(|s| s.trim().chars().take(max_len).collect::<String>())
                .filter(|s| !s.is_empty())
        };
        let permission_policy = trim_opt(self.permission_policy, 32)
            .filter(|p| matches!(p.as_str(), "ask" | "auto_read" | "allow_all"));
        let mut seen = std::collections::HashSet::new();
        let referenced_message_ids: Vec<String> = self
            .referenced_message_ids
            .into_iter()
            .filter_map(|id| {
                let t = id.trim().to_string();
                if t.is_empty() || t.len() > 64 || !seen.insert(t.clone()) {
                    None
                } else {
                    Some(t)
                }
            })
            .take(20)
            .collect();
        let out = Self {
            project_id: trim_opt(self.project_id, 128),
            project_name: trim_opt(self.project_name, 128),
            identity_id: trim_opt(self.identity_id, 128),
            identity_name: trim_opt(self.identity_name, 128),
            model_override: trim_opt(self.model_override, 128),
            thinking_level: trim_opt(self.thinking_level, 32),
            permission_policy,
            referenced_message_ids,
        };
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.project_id.is_none()
            && self.project_name.is_none()
            && self.identity_id.is_none()
            && self.identity_name.is_none()
            && self.model_override.is_none()
            && self.thinking_level.is_none()
            && self.permission_policy.is_none()
            && self.referenced_message_ids.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallContext {
    pub brain_run_id: String,
    pub conversation_id: String,
    pub conv_type: String,
    pub source_client_msg_id: String,
    pub source_server_msg_id: Option<String>,
    pub requester_user_id: String,
    pub requester_host_role: Option<String>,
    pub trigger_kind: String,
    pub host_id: String,
    #[serde(default)]
    pub attachments: Vec<StagedAttachment>,
    #[serde(default)]
    pub ai_context: Option<AiContext>,
}

impl ToolCallContext {
    pub fn can_view_paths(&self) -> bool {
        self.requester_host_role
            .as_deref()
            .is_some_and(|r| matches!(r, "owner" | "operator" | "viewer"))
    }

    pub fn can_operate(&self) -> bool {
        self.requester_host_role
            .as_deref()
            .is_some_and(|r| matches!(r, "owner" | "operator"))
            || matches!(
                self.trigger_kind.as_str(),
                "cron" | "subagent_done" | "approval_resolved" | "delegation"
            )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepEvent {
    pub conversation_id: String,
    pub brain_run_id: String,
    pub phase: String,
    pub label: String,
    pub detail: Option<String>,
    pub is_error: bool,
    pub ts: i64,
}

pub trait SubagentRuntimeHooks: Send + Sync {
    fn on_step(&self, s: StepEvent) -> BoxFuture<'static, ()>;
    fn dispatch_subagent(
        &self,
        ctx: ToolCallContext,
        args: Value,
    ) -> BoxFuture<'static, Result<Value, String>>;
    fn followup_subagent(
        &self,
        ctx: ToolCallContext,
        run_id: String,
        prompt: String,
        model: Option<String>,
        thinking_level: Option<String>,
    ) -> BoxFuture<'static, Result<Value, String>>;
    #[allow(clippy::too_many_arguments)]
    fn followup_subagent_with_profile(
        &self,
        ctx: ToolCallContext,
        run_id: String,
        prompt: String,
        profile_id: Option<String>,
        profile_name: Option<String>,
        no_fallback: bool,
        model: Option<String>,
        thinking_level: Option<String>,
        media_args: Option<Value>,
    ) -> BoxFuture<'static, Result<Value, String>> {
        let _ = (profile_id, profile_name, no_fallback, media_args);
        self.followup_subagent(ctx, run_id, prompt, model, thinking_level)
    }
    fn cancel_subagent(
        &self,
        ctx: ToolCallContext,
        run_id: String,
        reason: Option<String>,
    ) -> BoxFuture<'static, Result<Value, String>>;
    fn delegate_supervisor(
        &self,
        ctx: ToolCallContext,
        args: Value,
    ) -> BoxFuture<'static, Result<Value, String>>;
    fn on_local_reply(&self, r: PendingReply) -> BoxFuture<'static, ()>;
    fn on_approval_created(&self, a: ApprovalRequest) -> BoxFuture<'static, ()>;
    fn on_worker_progress(
        &self,
        run_id: String,
        kind: String,
        summary: String,
    ) -> BoxFuture<'static, ()>;
}

pub struct NoopHooks;

impl SubagentRuntimeHooks for NoopHooks {
    fn on_step(&self, _: StepEvent) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
    fn dispatch_subagent(
        &self,
        _: ToolCallContext,
        _: Value,
    ) -> BoxFuture<'static, Result<Value, String>> {
        Box::pin(async { Ok(json!({"status":"accepted"})) })
    }
    fn followup_subagent(
        &self,
        _: ToolCallContext,
        _: String,
        _: String,
        _: Option<String>,
        _: Option<String>,
    ) -> BoxFuture<'static, Result<Value, String>> {
        Box::pin(async { Ok(json!({"status":"accepted"})) })
    }
    fn cancel_subagent(
        &self,
        _: ToolCallContext,
        _: String,
        _: Option<String>,
    ) -> BoxFuture<'static, Result<Value, String>> {
        Box::pin(async { Ok(json!({"status":"accepted"})) })
    }
    fn delegate_supervisor(
        &self,
        _: ToolCallContext,
        _: Value,
    ) -> BoxFuture<'static, Result<Value, String>> {
        Box::pin(async { Ok(json!({"status":"accepted"})) })
    }
    fn on_local_reply(&self, _: PendingReply) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
    fn on_approval_created(&self, _: ApprovalRequest) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
    fn on_worker_progress(&self, _: String, _: String, _: String) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

/// 同目录写模式串行互斥锁（ADR-003 开关 2：默认同目录串行锁，worktree 显式 opt-in）。
#[derive(Clone, Default)]
pub struct DirWriteLocks {
    locks: Arc<Mutex<HashMap<PathBuf, Arc<TokioMutex<()>>>>>,
}

impl DirWriteLocks {
    pub async fn acquire(&self, p: impl AsRef<Path>) -> Result<OwnedMutexGuard<()>, String> {
        let normalized = crate::permission::resolve_path(p.as_ref())
            .unwrap_or_else(|| p.as_ref().to_path_buf());
        let key = PathBuf::from(normalized.to_string_lossy().to_ascii_lowercase());
        let lock = {
            let mut m = self
                .locks
                .lock()
                .map_err(|_| "dir write lock poisoned".to_string())?;
            m.entry(key)
                .or_insert_with(|| Arc::new(TokioMutex::new(())))
                .clone()
        };
        Ok(lock.lock_owned().await)
    }
}

#[derive(Clone)]
struct OutputPollState {
    count: u32,
    last_after_seq: Option<i64>,
    last_at: Instant,
}

/// 只读能力切片：`list_capabilities` / `find_projects` / `get_subagent` / `read_subagent_output` / `read_subagent_diff`
#[derive(Clone)]
pub struct ReadOnlyCapability {
    store: Arc<HostStore>,
    polls: Arc<Mutex<HashMap<(String, String), OutputPollState>>>,
}

/// 执行能力切片：`dispatch_subagent` / `followup_subagent` / `cancel_subagent` / `schedule_wakeup` / `delegate_supervisor`
#[derive(Clone)]
pub struct ExecutionCapability {
    store: Arc<HostStore>,
    hooks: Arc<dyn SubagentRuntimeHooks>,
    runs: Arc<Mutex<HashMap<String, Vec<String>>>>,
}

/// 消息与审批能力切片：`post_message` / `request_approval` / `report_progress`
#[derive(Clone)]
pub struct MessagingCapability {
    store: Arc<HostStore>,
    hooks: Arc<dyn SubagentRuntimeHooks>,
    posted: Arc<Mutex<HashMap<String, WakeupMessageState>>>,
}

#[derive(Clone)]
pub struct LocalToolExecutor {
    pub store: Arc<HostStore>,
    pub hooks: Arc<dyn SubagentRuntimeHooks>,
    pub dir_write_locks: DirWriteLocks,
    pub read_only: ReadOnlyCapability,
    pub execution: ExecutionCapability,
    pub messaging: MessagingCapability,
}

impl LocalToolExecutor {
    pub fn new(store: Arc<HostStore>, hooks: Arc<dyn SubagentRuntimeHooks>) -> Self {
        let read_only = ReadOnlyCapability {
            store: store.clone(),
            polls: Default::default(),
        };
        let execution = ExecutionCapability {
            store: store.clone(),
            hooks: hooks.clone(),
            runs: Default::default(),
        };
        let messaging = MessagingCapability {
            store: store.clone(),
            hooks: hooks.clone(),
            posted: Default::default(),
        };
        Self {
            store,
            hooks,
            dir_write_locks: Default::default(),
            read_only,
            execution,
            messaging,
        }
    }

    pub fn posted_to_source_conv(&self, brain_run_id: &str) -> bool {
        self.messaging
            .posted
            .lock()
            .ok()
            .and_then(|m| m.get(brain_run_id).map(|s| s.posted_to_source))
            .unwrap_or(false)
    }

    pub fn dispatched_run_ids(&self, brain_run_id: &str) -> Vec<String> {
        self.execution
            .runs
            .lock()
            .ok()
            .and_then(|m| m.get(brain_run_id).cloned())
            .unwrap_or_default()
    }

    pub fn record_dispatched_run_id(&self, brain_run_id: &str, run_id: String) {
        if let Ok(mut m) = self.execution.runs.lock() {
            let entry = m.entry(brain_run_id.to_string()).or_default();
            if !entry.contains(&run_id) {
                entry.push(run_id);
            }
        }
    }

    pub async fn handle_http(
        &self,
        ctx: &ToolCallContext,
        _method: &str,
        path: &str,
        body: Value,
    ) -> (u16, Value) {
        let slug = path
            .strip_prefix("/v1/supervisor-tools/")
            .unwrap_or(path)
            .trim_matches('/');

        if let Some((phase, label, detail)) = step_meta_for_tool(slug, &body) {
            self.hooks
                .on_step(StepEvent {
                    conversation_id: ctx.conversation_id.clone(),
                    brain_run_id: ctx.brain_run_id.clone(),
                    phase: phase.to_string(),
                    label,
                    detail,
                    is_error: false,
                    ts: Utc::now().timestamp_millis(),
                })
                .await;
        }

        match slug {
            "list-capabilities" => self.read_only.list_capabilities(ctx),
            "list-identities" => self.read_only.list_identities(ctx, &body),
            "find-projects" => self.read_only.find_projects(ctx, &body),
            "get-subagent" => self.read_only.get_subagent(ctx, &body),
            "read-subagent-output" => self.read_only.read_subagent_output(ctx, &body),
            "read-subagent-diff" => self.read_only.read_subagent_diff(ctx, &body),
            "dispatch-subagent" => self.execution.dispatch_subagent(ctx, body).await,
            "followup-subagent" => self.execution.followup_subagent(ctx, body).await,
            "cancel-subagent" => self.execution.cancel_subagent(ctx, body).await,
            "schedule-wakeup" => self.execution.schedule_wakeup(ctx, &body),
            "delegate-supervisor" => self.execution.delegate_supervisor(ctx, body).await,
            "post-message" => self.messaging.post_message(ctx, &body).await,
            "request-approval" => self.messaging.request_approval(ctx, &body).await,
            "report-progress" => self.messaging.report_progress(&body).await,
            _ => (404, json!({ "error": format!("未知或已移除的工具：{slug}") })),
        }
    }
}

fn step_meta_for_tool(slug: &str, body: &Value) -> Option<(&'static str, String, Option<String>)> {
    match slug {
        "list-capabilities" => Some(("tool", "读取主机能力".into(), None)),
        "list-identities" => Some(("tool", "查询子代理身份与档位".into(), None)),
        "find-projects" => {
            let q = body
                .get("query")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Some(("tool", "查找项目".into(), q))
        }
        "dispatch-subagent" => {
            let who = body
                .get("identity_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("子代理");
            let detail = body
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Some(("dispatch", format!("调用 {who}"), detail))
        }
        "followup-subagent" => Some(("dispatch", "追问子代理".into(), None)),
        "get-subagent" | "read-subagent-output" | "read-subagent-diff" => {
            Some(("tool", "查看子代理输出".into(), None))
        }
        "cancel-subagent" => Some(("tool", "取消子代理".into(), None)),
        "post-message" => Some(("reply", "整理并发送回答".into(), None)),
        "request-approval" => {
            let title = body
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Some(("approval", "请求权限审批".into(), title))
        }
        "schedule-wakeup" => Some(("tool", "安排定时唤醒".into(), None)),
        "delegate-supervisor" => {
            let target = body
                .get("target_supervisor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Some(("dispatch", "委派其他主管".into(), target))
        }
        _ => None,
    }
}

fn idempotency_key(brain_run_id: &str, tool_name: &str, explicit: Option<&str>, payload: &Value) -> String {
    if let Some(raw) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return format!("{brain_run_id}:{tool_name}:key:{raw}");
    }
    let mut h = Sha256::new();
    h.update(brain_run_id.as_bytes());
    h.update(b":");
    h.update(tool_name.as_bytes());
    h.update(b":");
    h.update(canonical_json_string(payload).as_bytes());
    format!("{brain_run_id}:{tool_name}:{}", hex::encode(h.finalize()))
}

fn canonical_json_string(v: &Value) -> String {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let items: Vec<String> = keys
                .into_iter()
                .map(|k| format!("{}:{}", json!(k), canonical_json_string(&map[k])))
                .collect();
            format!("{{{}}}", items.join(","))
        }
        Value::Array(arr) => {
            let items: Vec<String> = arr.iter().map(canonical_json_string).collect();
            format!("[{}]", items.join(","))
        }
        _ => serde_json::to_string(v).unwrap_or_default(),
    }
}

fn extract_run_id(body: &Value) -> Option<String> {
    body.get("run_id")
        .or_else(|| body.get("task_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// 统一的只读身份与模型档位视图序列化（`list_identities`、`list_capabilities` 共享，绝不暴露 `cmd`/`env`/`system_prompt`/MCP 凭据）。
pub fn serialize_identity_view(
    store: &HostStore,
    ident: &SubagentIdentity,
    profiles_by_id: &HashMap<String, ModelProfile>,
    agents_by_id: &HashMap<String, LocalAgent>,
) -> Value {
    let resolved = store.resolve_identity_profiles(ident, profiles_by_id, agents_by_id);
    let primary = resolved.first();
    let profile_items: Vec<Value> = resolved
        .iter()
        .map(|p| {
            json!({
                "order": p.order,
                "profile_id": p.profile_id,
                "profile_name": p.profile_name,
                "agent_id": p.agent_id,
                "agent_name": p.agent_name,
                "agent_preset": p.agent_preset,
                "supports_mcp": p.supports_mcp,
                "model": p.model,
                "thinking_level": p.thinking_level,
                "preference": p.preference,
                "missing_profile": p.missing_profile,
                "missing_agent": p.missing_agent,
            })
        })
        .collect();
    json!({
        "id": ident.id,
        "name": ident.name,
        "description": ident.description,
        "permission_policy": ident.permission_policy,
        "mode": ident.mode,
        "use_worktree": ident.use_worktree,
        "custom_mcp_count": ident.custom_mcp_servers.len(),
        "profiles": profile_items,
        // 兼容字段（镜像主档摘要）
        "agent_id": primary.map(|p| p.agent_id.clone()).filter(|s| !s.is_empty()).or_else(|| ident.agent_id.clone()),
        "agent_name": primary.and_then(|p| p.agent_name.clone()),
        "agent_preset": primary.and_then(|p| p.agent_preset.clone()),
        "model": primary.map(|p| p.model.clone()).unwrap_or_else(|| ident.model.clone()),
        "thinking_level": primary.map(|p| p.thinking_level.clone()).unwrap_or_else(|| ident.thinking_level.clone()),
    })
}

pub fn serialize_model_profile_view(
    prof: &ModelProfile,
    agents_by_id: &HashMap<String, LocalAgent>,
) -> Value {
    let ag = agents_by_id.get(&prof.agent_id);
    json!({
        "id": prof.id,
        "name": prof.name,
        "description": prof.description,
        "agent_id": prof.agent_id,
        "agent_name": ag.map(|a| a.name.clone()),
        "agent_preset": ag.map(|a| a.preset.clone()),
        "supports_mcp": ag.is_some_and(agent_effective_supports_mcp),
        "model": if prof.model.trim().is_empty() {
            ag.and_then(|a| a.default_model.clone()).unwrap_or_default()
        } else {
            prof.model.clone()
        },
        "thinking_level": prof.thinking_level,
        "missing_agent": ag.is_none(),
    })
}

impl ReadOnlyCapability {
    /// 实时查询本机子代理身份及其按主备优先级绑定的模型档位与偏好描述。
    /// 非 `viewer`/`operator`/`owner` 直接返回 403，避免泄露主机模型与策略配置。
    pub fn list_identities(&self, ctx: &ToolCallContext, body: &Value) -> (u16, Value) {
        if !ctx.can_view_paths() {
            return (
                403,
                json!({ "error": "当前用户缺少主机查看权限（需 viewer/operator/owner）" }),
            );
        }
        let ver = self.store.config_version();
        let agents = match self.store.list_agents() {
            Ok(v) => v,
            Err(e) => return (500, json!({ "error": e })),
        };
        let profiles = match self.store.list_model_profiles() {
            Ok(v) => v,
            Err(e) => return (500, json!({ "error": e })),
        };
        let mut identities = match self.store.list_identities() {
            Ok(v) => v,
            Err(e) => return (500, json!({ "error": e })),
        };
        let req_iid = body
            .get("identity_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(iid) = req_iid {
            identities.retain(|x| x.id == iid);
        }
        let req_iname = body
            .get("identity_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(iname) = req_iname {
            identities.retain(|x| x.name.trim().eq_ignore_ascii_case(iname));
        }
        let is_filtered = req_iid.is_some() || req_iname.is_some();
        let agents_by_id: HashMap<String, LocalAgent> =
            agents.into_iter().map(|a| (a.id.clone(), a)).collect();
        let profiles_by_id: HashMap<String, ModelProfile> =
            profiles.iter().map(|p| (p.id.clone(), p.clone())).collect();
        let safe_identities: Vec<Value> = identities
            .iter()
            .map(|i| serialize_identity_view(&self.store, i, &profiles_by_id, &agents_by_id))
            .collect();
        let safe_profiles: Vec<Value> = profiles
            .iter()
            .map(|p| serialize_model_profile_view(p, &agents_by_id))
            .collect();
        // 仅在返回完整身份列表时推进整个会话的已读配置版本，避免按单身份过滤（甚至未命中）掩盖其他身份的过期提示。
        if !is_filtered {
            self.store.record_identities_seen(&ctx.conversation_id, ver);
        }
        (
            200,
            json!({
                "config_version": ver,
                "identities": safe_identities,
                "profiles": safe_profiles,
                "routing_note": "每个身份仅允许使用其自身 `profiles` 列表内绑定的档位；未传 profile_id/profile_name 时按 order 从上到下自动主备回退；指定某档位失败时默认按剩余档位顺序回退（除非 no_fallback=true）。",
            }),
        )
    }

    pub fn list_capabilities(&self, ctx: &ToolCallContext) -> (u16, Value) {
        let can_view = ctx.can_view_paths();
        let ver = self.store.config_version();
        let agents = match self.store.list_agents() {
            Ok(v) => v,
            Err(e) => return (500, json!({ "error": e })),
        };
        let profiles = match self.store.list_model_profiles() {
            Ok(v) => v,
            Err(e) => return (500, json!({ "error": e })),
        };
        let identities = match self.store.list_identities() {
            Ok(v) => v,
            Err(e) => return (500, json!({ "error": e })),
        };
        let projects = match self.store.list_projects() {
            Ok(v) => v,
            Err(e) => return (500, json!({ "error": e })),
        };
        let scan_roots = match self.store.list_scan_roots() {
            Ok(v) => v,
            Err(e) => return (500, json!({ "error": e })),
        };
        let active_runs = self
            .store
            .list_active_subagent_runs(Some(&ctx.conversation_id))
            .unwrap_or_default();
        let cfg = self.store.config().unwrap_or_default();

        // 安全边界：绝不暴露 agent.cmd / agent.env 或宿主进程环境变量；非 viewer 统一脱敏。
        let (safe_agents, safe_profiles, safe_identities) = if can_view {
            let agents_by_id: HashMap<String, LocalAgent> =
                agents.iter().map(|a| (a.id.clone(), a.clone())).collect();
            let profiles_by_id: HashMap<String, ModelProfile> =
                profiles.iter().map(|p| (p.id.clone(), p.clone())).collect();
            let sa: Vec<Value> = agents
                .into_iter()
                .map(|a| {
                    let eff_mcp = agent_effective_supports_mcp(&a);
                    json!({
                        "id": a.id,
                        "preset": a.preset,
                        "name": a.name,
                        "default_model": a.default_model,
                        "model_options": a.model_options,
                        "supports_mcp": eff_mcp,
                        "supports_supervisor": a.supports_supervisor,
                    })
                })
                .collect();
            let sp: Vec<Value> = profiles
                .iter()
                .map(|p| serialize_model_profile_view(p, &agents_by_id))
                .collect();
            let si: Vec<Value> = identities
                .iter()
                .map(|i| serialize_identity_view(&self.store, i, &profiles_by_id, &agents_by_id))
                .collect();
            self.store.record_identities_seen(&ctx.conversation_id, ver);
            (sa, sp, si)
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };

        let safe_projects: Vec<Value> = projects
            .into_iter()
            .map(|p| {
                json!({
                    "id": p.id,
                    "name": p.name,
                    "path": if can_view { p.path } else { "[redacted]".into() },
                    "description": p.description,
                    "is_favorite": p.is_favorite,
                })
            })
            .collect();

        let safe_roots: Vec<Value> = scan_roots
            .into_iter()
            .map(|r| {
                json!({
                    "id": r.id,
                    "label": r.label,
                    "path": if can_view { r.path } else { "[redacted]".into() },
                })
            })
            .collect();

        let safe_active: Vec<Value> = active_runs
            .into_iter()
            .map(|r| {
                json!({
                    "run_id": r.id,
                    "identity_name": if can_view { r.identity_name } else { String::new() },
                    "profile_name": if can_view { r.profile_name } else { String::new() },
                    "project_name": if can_view { r.project_name } else { "[redacted]".into() },
                    "title": r.title,
                    "status": r.status,
                    "mode": r.mode,
                    "model": if can_view { r.model } else { String::new() },
                    "thinking_actual": if can_view { r.thinking_actual } else { String::new() },
                    "started_at": r.started_at,
                })
            })
            .collect();

        (
            200,
            json!({
                "config_version": ver,
                "agents": safe_agents,
                "profiles": safe_profiles,
                "identities": safe_identities,
                "projects": safe_projects,
                "scan_roots": safe_roots,
                "active_subagents": safe_active,
                "max_parallel_subagents": cfg.max_parallel_subagents,
                "requester_can_operate": ctx.can_operate(),
            }),
        )
    }

    pub fn find_projects(&self, ctx: &ToolCallContext, body: &Value) -> (u16, Value) {
        let query = body.get("query").and_then(Value::as_str).unwrap_or("");
        let allow_scan_roots = body
            .get("allow_scan_roots")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        match crate::security::find_projects(&self.store, query, allow_scan_roots) {
            Ok(mut items) => {
                if !ctx.can_view_paths() {
                    for item in &mut items {
                        item.path = "[redacted]".into();
                    }
                }
                (200, json!({ "projects": items, "count": items.len() }))
            }
            Err(e) => (500, json!({ "error": e })),
        }
    }

    pub fn get_subagent(&self, ctx: &ToolCallContext, body: &Value) -> (u16, Value) {
        if !ctx.can_view_paths() {
            return (403, json!({ "error": "当前用户缺少主机查看权限（需 viewer 及以上）" }));
        }
        let Some(run_id) = extract_run_id(body) else {
            return (400, json!({ "error": "缺少 run_id" }));
        };
        match guardrails::load_scoped_subagent_run(&self.store, ctx, &run_id) {
            Ok(Some(run)) => (200, json!(run)),
            Ok(None) => (404, json!({ "error": format!("未找到子代理：{run_id}") })),
            Err(e) => (500, json!({ "error": e })),
        }
    }

    pub fn read_subagent_output(&self, ctx: &ToolCallContext, body: &Value) -> (u16, Value) {
        if !ctx.can_view_paths() {
            return (403, json!({ "error": "当前用户缺少主机查看权限（需 viewer 及以上）" }));
        }
        let Some(run_id) = extract_run_id(body) else {
            return (400, json!({ "error": "缺少 run_id" }));
        };
        let after_seq = body.get("after_seq").and_then(Value::as_i64);
        let limit = body
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(40)
            .clamp(1, 200) as usize;

        // 轻量防忙等限频：同一 brain_run 对同一 subagent 过度轮询时返回 429，提示等待完成事件唤醒。
        if let Ok(mut polls) = self.polls.lock() {
            let key = (ctx.brain_run_id.clone(), run_id.clone());
            let now = Instant::now();
            let entry = polls.entry(key).or_insert(OutputPollState {
                count: 0,
                last_after_seq: None,
                last_at: now - std::time::Duration::from_secs(10),
            });
            entry.count += 1;
            let same_cursor_burst = entry.count > 1
                && entry.last_after_seq == after_seq
                && now.duration_since(entry.last_at) < std::time::Duration::from_millis(800);
            entry.last_after_seq = after_seq;
            entry.last_at = now;
            if entry.count > MAX_OUTPUT_READS_PER_TURN || same_cursor_burst {
                return (
                    429,
                    json!({
                        "error": "rate_limited",
                        "message": "轮询子代理输出过于频繁；子代理完成后会自动唤醒主管，请先回复用户或等待。"
                    }),
                );
            }
        }

        let run = match guardrails::load_scoped_subagent_run(&self.store, ctx, &run_id) {
            Ok(Some(r)) => r,
            Ok(None) => {
                return (404, json!({ "error": format!("未找到子代理：{run_id}") }))
            }
            Err(e) => return (500, json!({ "error": e })),
        };
        let turns = match self.store.list_subagent_turns(&run_id, after_seq, limit) {
            Ok(t) => t,
            Err(e) => return (500, json!({ "error": e })),
        };
        let last_seq = turns.last().map(|t| t.seq).or(after_seq).unwrap_or(0);
        (
            200,
            json!({
                "run_id": run.id,
                "status": run.status,
                "summary": run.summary,
                "error_text": run.error_text,
                "thinking_requested": run.thinking_requested,
                "thinking_actual": run.thinking_actual,
                "last_seq": last_seq,
                "turns": turns,
            }),
        )
    }

    pub fn read_subagent_diff(&self, ctx: &ToolCallContext, body: &Value) -> (u16, Value) {
        if !ctx.can_view_paths() {
            return (403, json!({ "error": "当前用户缺少主机查看权限（需 viewer 及以上）" }));
        }
        let Some(run_id) = extract_run_id(body) else {
            return (400, json!({ "error": "缺少 run_id" }));
        };
        match guardrails::load_scoped_subagent_run(&self.store, ctx, &run_id) {
            Ok(Some(run)) => (
                200,
                json!({
                    "run_id": run.id,
                    "status": run.status,
                    "project_name": run.project_name,
                    "cwd": run.cwd,
                    "use_worktree": run.use_worktree,
                    "worktree_branch": run.worktree_branch,
                    "baseline_commit": run.baseline_commit,
                    "diff": run.diff,
                }),
            ),
            Ok(None) => (404, json!({ "error": format!("未找到子代理：{run_id}") })),
            Err(e) => (500, json!({ "error": e })),
        }
    }
}

impl ExecutionCapability {
    pub async fn dispatch_subagent(&self, ctx: &ToolCallContext, body: Value) -> (u16, Value) {
        if let Err(err) = guardrails::require_operator(ctx) {
            return err;
        }
        let prompt = body
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if prompt.is_empty() {
            return (400, json!({ "error": "dispatch_subagent 缺少 prompt" }));
        }
        let key = idempotency_key(
            &ctx.brain_run_id,
            "dispatch_subagent",
            body.get("idempotency_key").and_then(Value::as_str),
            &body,
        );
        if let Ok(Some(cached)) = self.store.get_tool_idempotency(&key) {
            if let Some(rid) = cached.get("run_id").and_then(Value::as_str) {
                self.record_run(&ctx.brain_run_id, rid.to_string());
            }
            return (200, cached);
        }

        let cfg = self.store.config().unwrap_or_default();
        let active_count = self
            .store
            .list_active_subagent_runs(None)
            .map(|v| v.len())
            .unwrap_or(0);
        if cfg.max_parallel_subagents > 0 && active_count >= cfg.max_parallel_subagents as usize {
            return (
                409,
                json!({
                    "error": "max_parallel_subagents_reached",
                    "message": format!("当前已有 {active_count} 个运行中的子代理，已达上限 {}", cfg.max_parallel_subagents),
                }),
            );
        }

        match self.hooks.dispatch_subagent(ctx.clone(), body).await {
            Ok(resp) => {
                if let Some(rid) = resp.get("run_id").and_then(Value::as_str) {
                    self.record_run(&ctx.brain_run_id, rid.to_string());
                }
                let _ = self
                    .store
                    .put_tool_idempotency(&key, &ctx.brain_run_id, "dispatch_subagent", &resp);
                (200, resp)
            }
            Err(e) => (400, json!({ "error": e })),
        }
    }

    pub async fn followup_subagent(&self, ctx: &ToolCallContext, body: Value) -> (u16, Value) {
        if let Err(err) = guardrails::require_operator(ctx) {
            return err;
        }
        let Some(run_id) = extract_run_id(&body) else {
            return (400, json!({ "error": "缺少 run_id" }));
        };
        match guardrails::load_scoped_subagent_run(&self.store, ctx, &run_id) {
            Ok(Some(_)) => {}
            Ok(None) => return (404, json!({ "error": format!("未找到子代理：{run_id}") })),
            Err(e) => return (500, json!({ "error": e })),
        }
        let prompt = body
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if prompt.is_empty() {
            return (400, json!({ "error": "followup_subagent 缺少 prompt" }));
        }
        let profile_id = body
            .get("profile_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let profile_name = body
            .get("profile_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let no_fallback = body
            .get("no_fallback")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let model = body
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let thinking = body
            .get("thinking_level")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let key = idempotency_key(&ctx.brain_run_id, "followup_subagent", None, &body);
        if let Ok(Some(cached)) = self.store.get_tool_idempotency(&key) {
            return (200, cached);
        }

        match self
            .hooks
            .followup_subagent_with_profile(
                ctx.clone(),
                run_id.clone(),
                prompt,
                profile_id,
                profile_name,
                no_fallback,
                model,
                thinking,
                Some(body),
            )
            .await
        {
            Ok(resp) => {
                self.record_run(&ctx.brain_run_id, run_id);
                let _ = self
                    .store
                    .put_tool_idempotency(&key, &ctx.brain_run_id, "followup_subagent", &resp);
                (200, resp)
            }
            Err(e) => (400, json!({ "error": e })),
        }
    }

    pub async fn cancel_subagent(&self, ctx: &ToolCallContext, body: Value) -> (u16, Value) {
        if let Err(err) = guardrails::require_operator(ctx) {
            return err;
        }
        let Some(run_id) = extract_run_id(&body) else {
            return (400, json!({ "error": "缺少 run_id" }));
        };
        match guardrails::load_scoped_subagent_run(&self.store, ctx, &run_id) {
            Ok(Some(_)) => {}
            Ok(None) => return (404, json!({ "error": format!("未找到子代理：{run_id}") })),
            Err(e) => return (500, json!({ "error": e })),
        }
        let reason = body
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        match self.hooks.cancel_subagent(ctx.clone(), run_id, reason).await {
            Ok(resp) => (200, resp),
            Err(e) => (400, json!({ "error": e })),
        }
    }

    pub fn schedule_wakeup(&self, ctx: &ToolCallContext, body: &Value) -> (u16, Value) {
        if let Err(err) = guardrails::require_operator(ctx) {
            return err;
        }
        let prompt = body
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if prompt.is_empty() {
            return (400, json!({ "error": "schedule_wakeup 缺少 prompt" }));
        }
        let conv_id = body
            .get("conversation_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&ctx.conversation_id)
            .to_string();
        if let Err(err) =
            guardrails::validate_target_conversation(&self.store, ctx, &conv_id, "schedule_wakeup")
        {
            return err;
        }
        let key = idempotency_key(&ctx.brain_run_id, "schedule_wakeup", None, body);
        if let Ok(Some(cached)) = self.store.get_tool_idempotency(&key) {
            return (200, cached);
        }

        let now = Utc::now();
        if let Err(err) = guardrails::check_active_schedule_cap(&self.store, now) {
            return err;
        }
        let kind = body
            .get("schedule_kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if body.get("cron_expr").and_then(Value::as_str).is_some() {
                    "cron"
                } else if body.get("interval_secs").and_then(Value::as_i64).is_some() {
                    "interval"
                } else {
                    "once"
                }
            })
            .to_string();

        let (interval_secs, cron_expr, next_run_at) = match kind.as_str() {
            "once" => {
                let raw = body
                    .get("run_at")
                    .or_else(|| body.get("at"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let dt = if raw.is_empty() {
                    if let Some(secs) = body.get("interval_secs").and_then(Value::as_i64) {
                        let valid = match guardrails::validate_schedule_interval_secs(secs) {
                            Ok(s) => s,
                            Err(err) => return err,
                        };
                        now + Duration::seconds(valid)
                    } else {
                        return (400, json!({ "error": "once 定时任务需要 RFC3339 格式的 run_at" }));
                    }
                } else {
                    match DateTime::parse_from_rfc3339(raw) {
                        Ok(parsed) => parsed.with_timezone(&Utc),
                        Err(_) => return (400, json!({ "error": "run_at 必须是合法 RFC3339 时间" })),
                    }
                };
                (None, None, dt)
            }
            "interval" => {
                let Some(raw_secs) = body.get("interval_secs").and_then(Value::as_i64) else {
                    return (
                        400,
                        json!({
                            "error": format!(
                                "interval_secs 必须在 {}..={} 之间",
                                guardrails::MIN_SCHEDULE_INTERVAL_SECS,
                                guardrails::MAX_SCHEDULE_INTERVAL_SECS
                            )
                        }),
                    );
                };
                let secs = match guardrails::validate_schedule_interval_secs(raw_secs) {
                    Ok(s) => s,
                    Err(err) => return err,
                };
                (Some(secs), None, now + Duration::seconds(secs))
            }
            "cron" => {
                let expr_str = body
                    .get("cron_expr")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let parsed = match CronExpr::parse(expr_str) {
                    Ok(c) => c,
                    Err(e) => return (400, json!({ "error": format!("cron_expr 无效：{e}") })),
                };
                let Some(next) = parsed.next_after(now) else {
                    return (400, json!({ "error": "cron_expr 无法计算下次触发时间" }));
                };
                (None, Some(expr_str.to_string()), next)
            }
            _ => return (400, json!({ "error": "schedule_kind 仅支持 once / interval / cron" })),
        };

        let expires_at = match guardrails::resolve_schedule_expires_at(body, now, next_run_at) {
            Ok(exp) => exp,
            Err(err) => return err,
        };
        let name = body
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| prompt.chars().take(32).collect());
        let max_runs = body
            .get("max_runs")
            .and_then(Value::as_i64)
            .or_else(|| if kind == "once" { Some(1) } else { None });
        let now_iso = now.to_rfc3339();
        let sched = Schedule {
            id: Uuid::new_v4().to_string(),
            conversation_id: conv_id,
            name,
            schedule_kind: kind.clone(),
            interval_secs,
            cron_expr,
            prompt,
            enabled: true,
            max_runs,
            run_count: 0,
            next_run_at: next_run_at.to_rfc3339(),
            last_run_at: None,
            expires_at: Some(expires_at.clone()),
            created_at: now_iso.clone(),
            updated_at: now_iso,
        };
        if let Err(e) = self.store.upsert_schedule(&sched) {
            return (500, json!({ "error": e }));
        }
        let resp = json!({
            "schedule_id": sched.id,
            "name": sched.name,
            "schedule_kind": sched.schedule_kind,
            "next_run_at": sched.next_run_at,
            "expires_at": expires_at,
            "enabled": sched.enabled,
        });
        let _ = self
            .store
            .put_tool_idempotency(&key, &ctx.brain_run_id, "schedule_wakeup", &resp);
        (200, resp)
    }

    pub async fn delegate_supervisor(&self, ctx: &ToolCallContext, body: Value) -> (u16, Value) {
        if let Err(err) = guardrails::require_operator(ctx) {
            return err;
        }
        let goal = body
            .get("goal")
            .or_else(|| body.get("prompt"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if goal.is_empty() {
            return (400, json!({ "error": "delegate_supervisor 缺少 goal/prompt" }));
        }
        let key = idempotency_key(
            &ctx.brain_run_id,
            "delegate_supervisor",
            body.get("idempotency_key").and_then(Value::as_str),
            &body,
        );
        if let Ok(Some(cached)) = self.store.get_tool_idempotency(&key) {
            return (200, cached);
        }
        match self.hooks.delegate_supervisor(ctx.clone(), body).await {
            Ok(resp) => {
                let _ = self
                    .store
                    .put_tool_idempotency(&key, &ctx.brain_run_id, "delegate_supervisor", &resp);
                (200, resp)
            }
            Err(e) => (400, json!({ "error": e })),
        }
    }

    fn record_run(&self, brain_run_id: &str, run_id: String) {
        if let Ok(mut m) = self.runs.lock() {
            let entry = m.entry(brain_run_id.to_string()).or_default();
            if !entry.contains(&run_id) {
                entry.push(run_id);
            }
        }
    }
}

impl MessagingCapability {
    pub async fn post_message(&self, ctx: &ToolCallContext, body: &Value) -> (u16, Value) {
        let raw = body
            .get("content")
            .or_else(|| body.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let file_path = body
            .get("file_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if raw.is_empty() && file_path.is_none() {
            return (400, json!({ "error": "post_message 缺少 content 或 file_path" }));
        }
        let conv_id = body
            .get("conversation_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&ctx.conversation_id)
            .to_string();
        if let Err(err) =
            guardrails::validate_target_conversation(&self.store, ctx, &conv_id, "post_message")
        {
            return err;
        }
        let explicit_reply_to = body
            .get("reply_to_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let explicit_key = body
            .get("dedupe_key")
            .or_else(|| body.get("tool_call_id"))
            .and_then(Value::as_str);
        let key = idempotency_key(
            &ctx.brain_run_id,
            "post_message",
            explicit_key,
            &json!({ "conversation_id": conv_id, "content": raw, "file_path": file_path, "reply_to_id": explicit_reply_to }),
        );
        if let Ok(Some(cached)) = self.store.get_tool_idempotency(&key) {
            if conv_id == ctx.conversation_id {
                if let Ok(mut m) = self.posted.lock() {
                    m.entry(ctx.brain_run_id.clone()).or_default().posted_to_source = true;
                }
            }
            return (200, cached);
        }
        let stable_call_id = {
            let mut h = Sha256::new();
            h.update(key.as_bytes());
            hex::encode(&h.finalize()[..16])
        };

        // 先校验待发送附件路径（越界/非法文件不消耗额度也不暂存）
        let validated_outbound = if let Some(fp) = file_path {
            let valid_path = match crate::media::validate_outbound_file_path(&self.store, fp) {
                Ok(p) => p,
                Err(e) => {
                    let status = if e.contains("不在已授权") { 403 } else { 400 };
                    return (status, json!({ "error": e }));
                }
            };
            Some(valid_path)
        } else {
            None
        };

        let chunks = if raw.is_empty() {
            vec![String::new()]
        } else {
            split_message_chunks(raw, MAX_MESSAGE_CHARS, MAX_MESSAGE_CHUNKS)
        };
        let is_source_conv = conv_id == ctx.conversation_id;
        let mut quota_guard = match guardrails::reserve_post_message_quota(
            Arc::clone(&self.posted),
            &ctx.brain_run_id,
            chunks.len() as u32,
            is_source_conv,
        ) {
            Ok(g) => g,
            Err(err) => return err,
        };

        // 额度预留通过后再暂存待发送附件（严格限制在已授权项目工作区、子代理目录或暂存目录内）
        let staged_outbound = if let Some(valid_path) = validated_outbound {
            let fname = valid_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("attachment")
                .to_string();
            let mime = crate::media::guess_mime_from_path(&valid_path);
            let protected = self.store.list_protected_staged_paths();
            let soft_protected = self.store.list_prefetched_staged_paths();
            let (staged_path, _) = match crate::media::stage_file_copy_preserving_with_soft(
                &self.store.data_dir,
                &valid_path,
                &fname,
                &protected,
                &soft_protected,
            ) {
                Ok(v) => v,
                Err(e) => return (400, json!({ "error": e })),
            };
            Some((staged_path.to_string_lossy().into_owned(), fname, mime))
        } else {
            None
        };

        let mut refs: Vec<Value> = Vec::new();
        if let Some(ids) = body.get("subagent_run_ids").and_then(Value::as_array) {
            for id_val in ids.iter().take(20) {
                if let Some(rid) = id_val.as_str() {
                    if let Ok(Some(run)) =
                        guardrails::load_scoped_subagent_run(&self.store, ctx, rid)
                    {
                        refs.push(run.to_ref(&ctx.host_id));
                    }
                }
            }
        }

        let waiting_echo = is_source_conv
            && !ctx.source_client_msg_id.is_empty()
            && ctx.source_server_msg_id.is_none()
            && explicit_reply_to.is_none();
        let reply_to_server = explicit_reply_to.or_else(|| {
            if is_source_conv {
                ctx.source_server_msg_id.clone()
            } else {
                None
            }
        });

        let last_idx = chunks.len().saturating_sub(1);
        let now_iso = Utc::now().to_rfc3339();
        let mut replies = Vec::with_capacity(chunks.len());
        for (idx, chunk) in chunks.into_iter().enumerate() {
            let chunk_refs = if idx == last_idx && !refs.is_empty() {
                Value::Array(refs.clone())
            } else {
                Value::Null
            };
            let (att_path, att_name, att_mime) = if idx == last_idx {
                match &staged_outbound {
                    Some((p, n, m)) => (Some(p.clone()), Some(n.clone()), Some(m.clone())),
                    None => (None, None, None),
                }
            } else {
                (None, None, None)
            };
            replies.push(PendingReply {
                id: Uuid::new_v4().to_string(),
                conversation_id: conv_id.clone(),
                brain_run_id: (!ctx.brain_run_id.is_empty()).then(|| ctx.brain_run_id.clone()),
                source_client_msg_id: if is_source_conv {
                    ctx.source_client_msg_id.clone()
                } else {
                    String::new()
                },
                reply_to_server_msg_id: if idx == 0 {
                    reply_to_server.clone()
                } else {
                    None
                },
                server_msg_id: None,
                reply_client_msg_id: format!("sup-tool-{stable_call_id}-{idx}"),
                content: chunk,
                subagent_refs: chunk_refs,
                attachment_path: att_path,
                attachment_name: att_name,
                attachment_mime: att_mime,
                attachment_id: None,
                status: if waiting_echo {
                    "waiting_echo".into()
                } else {
                    "ready".into()
                },
                error_text: None,
                attempts: 0,
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            });
        }
        let (inserted_indices, resp) = match self.store.persist_post_message_replies(
            &key,
            &ctx.brain_run_id,
            &mut replies,
        ) {
            Ok(v) => v,
            Err(e) => {
                if let Some((ref p, _, _)) = staged_outbound {
                    let _ = std::fs::remove_file(p);
                }
                quota_guard.settle();
                return (500, json!({ "error": e }));
            }
        };
        if let Some((ref p, _, _)) = staged_outbound {
            if !inserted_indices.contains(&last_idx) {
                let _ = std::fs::remove_file(p);
            }
        }
        for _ in 0..inserted_indices.len() {
            quota_guard.record_enqueued();
        }
        quota_guard.settle();
        if is_source_conv && inserted_indices.is_empty() {
            if let Ok(mut m) = self.posted.lock() {
                m.entry(ctx.brain_run_id.clone()).or_default().posted_to_source = true;
            }
        }
        for idx in inserted_indices {
            if let Some(reply) = replies.get(idx).cloned() {
                self.hooks.on_local_reply(reply).await;
            }
        }
        (200, resp)
    }

    pub async fn request_approval(&self, ctx: &ToolCallContext, body: &Value) -> (u16, Value) {
        if let Err(err) = guardrails::require_operator(ctx) {
            return err;
        }
        let title = body
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let preview = body
            .get("command_preview")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if title.is_empty() || preview.is_empty() {
            return (
                400,
                json!({ "error": "request_approval 需要 title 和 command_preview" }),
            );
        }
        let cfg = self.store.config().unwrap_or_default();
        let timeout_secs = body
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(cfg.approval_timeout_secs.max(60))
            .clamp(30, 3600);
        let now = Utc::now();
        let expires_at = (now + Duration::seconds(timeout_secs as i64)).to_rfc3339();
        let subagent_run_id = body
            .get("subagent_run_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let run_meta = match subagent_run_id.as_deref() {
            Some(rid) => match guardrails::load_scoped_subagent_run(&self.store, ctx, rid) {
                Ok(run) => run,
                Err(e) => return (500, json!({ "error": e })),
            },
            None => None,
        };
        let scoped_subagent_run_id = run_meta.as_ref().map(|r| r.id.clone());
        let appr = ApprovalRequest {
            id: Uuid::new_v4().to_string(),
            server_approval_id: None,
            sync_uncertain: false,
            conversation_id: ctx.conversation_id.clone(),
            subagent_run_id: scoped_subagent_run_id,
            identity_id: run_meta.as_ref().and_then(|r| r.identity_id.clone()),
            identity_name: body
                .get("identity_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| run_meta.as_ref().map(|r| r.identity_name.clone()))
                .unwrap_or_else(|| "子代理".into()),
            project_name: body
                .get("project_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| run_meta.as_ref().map(|r| r.project_name.clone()))
                .unwrap_or_default(),
            cwd: run_meta.as_ref().map(|r| r.cwd.clone()).unwrap_or_default(),
            tool_kind: body
                .get("tool_kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("execute")
                .to_string(),
            tool_title: title.to_string(),
            normalized_cmd: normalize_command_for_rule(preview),
            command_preview: preview.chars().take(500).collect(),
            status: "pending".into(),
            decided_by: None,
            expires_at: Some(expires_at.clone()),
            created_at: now.to_rfc3339(),
            decided_at: None,
        };
        if let Err(e) = self.store.upsert_approval(&appr) {
            return (500, json!({ "error": e }));
        }
        let id = appr.id.clone();
        self.hooks.on_approval_created(appr).await;
        // 非阻塞：立即返回 pending，绝不挂起主管本轮！
        (
            200,
            json!({
                "approval_id": id,
                "status": "pending",
                "expires_at": expires_at,
                "non_blocking": true,
            }),
        )
    }

    pub async fn report_progress(&self, body: &Value) -> (u16, Value) {
        let kind = body
            .get("kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if !matches!(kind, "milestone" | "question" | "blocker") {
            return (
                400,
                json!({ "error": "kind 必须是 milestone / question / blocker" }),
            );
        }
        let summary = body
            .get("summary")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if summary.is_empty() {
            return (400, json!({ "error": "report_progress 缺少 summary" }));
        }
        let run_id = extract_run_id(body).unwrap_or_default();
        self.hooks
            .on_worker_progress(run_id, kind.to_string(), summary.chars().take(1000).collect())
            .await;
        (200, json!({ "ok": true }))
    }
}

/// 归一化命令字符串，用于 `permission_rules` 精确/前缀匹配（折叠连续空白）。
pub fn normalize_command_for_rule(cmd: &str) -> String {
    cmd.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 按段落边界切分长消息；单段超 `max_chars` 时按字符切分，最多保留 `max_chunks` 条（超限末尾附加截断提示）。
pub fn split_message_chunks(content: &str, max_chars: usize, max_chunks: usize) -> Vec<String> {
    let trimmed = content.trim();
    if trimmed.is_empty() || max_chars == 0 || max_chunks == 0 {
        return Vec::new();
    }
    let mut pieces: Vec<String> = Vec::new();
    for para in trimmed.split("\n\n") {
        let p = para.trim();
        if p.is_empty() {
            continue;
        }
        if p.chars().count() <= max_chars {
            pieces.push(p.to_string());
        } else {
            let chars: Vec<char> = p.chars().collect();
            for slice in chars.chunks(max_chars) {
                pieces.push(slice.iter().collect());
            }
        }
    }

    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut truncated = false;
    for piece in pieces {
        let cur_len = cur.chars().count();
        let piece_len = piece.chars().count();
        if !cur.is_empty() && cur_len + 2 + piece_len > max_chars {
            out.push(cur);
            cur = String::new();
            if out.len() >= max_chunks {
                truncated = true;
                break;
            }
        }
        if !cur.is_empty() {
            cur.push_str("\n\n");
        }
        cur.push_str(&piece);
    }
    if !cur.is_empty() {
        if out.len() < max_chunks {
            out.push(cur);
        } else {
            truncated = true;
        }
    }
    if truncated {
        if let Some(last) = out.last_mut() {
            let suffix = "\n…(内容过长已截断)";
            let suffix_len = suffix.chars().count();
            let keep = max_chars.saturating_sub(suffix_len);
            let mut s: String = last.chars().take(keep).collect();
            s.push_str(suffix);
            *last = s;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{LocalAgent, Project, SubagentRun, SubagentTurn};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingHooks {
        dispatches: AtomicUsize,
        replies: Mutex<Vec<PendingReply>>,
        approvals: Mutex<Vec<ApprovalRequest>>,
    }

    impl CountingHooks {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                dispatches: AtomicUsize::new(0),
                replies: Default::default(),
                approvals: Default::default(),
            })
        }
    }

    impl SubagentRuntimeHooks for CountingHooks {
        fn on_step(&self, _: StepEvent) -> BoxFuture<'static, ()> {
            Box::pin(async {})
        }
        fn dispatch_subagent(
            &self,
            _: ToolCallContext,
            _: Value,
        ) -> BoxFuture<'static, Result<Value, String>> {
            let n = self.dispatches.fetch_add(1, Ordering::SeqCst) + 1;
            Box::pin(async move { Ok(json!({ "run_id": format!("run-{n}"), "status": "running" })) })
        }
        fn followup_subagent(
            &self,
            _: ToolCallContext,
            run_id: String,
            _: String,
            _: Option<String>,
            _: Option<String>,
        ) -> BoxFuture<'static, Result<Value, String>> {
            Box::pin(async move { Ok(json!({ "run_id": run_id, "status": "running" })) })
        }
        fn cancel_subagent(
            &self,
            _: ToolCallContext,
            run_id: String,
            _: Option<String>,
        ) -> BoxFuture<'static, Result<Value, String>> {
            Box::pin(async move { Ok(json!({ "run_id": run_id, "status": "cancelled" })) })
        }
        fn delegate_supervisor(
            &self,
            _: ToolCallContext,
            _: Value,
        ) -> BoxFuture<'static, Result<Value, String>> {
            Box::pin(async { Ok(json!({ "delegation_id": "del-1", "state": "pending" })) })
        }
        fn on_local_reply(&self, r: PendingReply) -> BoxFuture<'static, ()> {
            self.replies.lock().unwrap().push(r);
            Box::pin(async {})
        }
        fn on_approval_created(&self, a: ApprovalRequest) -> BoxFuture<'static, ()> {
            self.approvals.lock().unwrap().push(a);
            Box::pin(async {})
        }
        fn on_worker_progress(&self, _: String, _: String, _: String) -> BoxFuture<'static, ()> {
            Box::pin(async {})
        }
    }

    fn temp_store(tag: &str) -> (PathBuf, Arc<HostStore>) {
        let dir = std::env::temp_dir().join(format!(
            "chat-tools-test-{}-{}",
            tag,
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(HostStore::open(&dir).unwrap());
        (dir, store)
    }

    fn sample_ctx(role: Option<&str>, server_msg_id: Option<&str>) -> ToolCallContext {
        ToolCallContext {
            brain_run_id: "br-1".into(),
            conversation_id: "conv-1".into(),
            conv_type: "dm".into(),
            source_client_msg_id: "cm-1".into(),
            source_server_msg_id: server_msg_id.map(str::to_owned),
            requester_user_id: "u-1".into(),
            requester_host_role: role.map(str::to_owned),
            trigger_kind: "chat_message".into(),
            host_id: "host-1".into(),
            attachments: Vec::new(),
            ai_context: None,
        }
    }

    #[tokio::test]
    async fn capabilities_hides_cmd_env_and_redacts_paths() {
        let (dir, store) = temp_store("caps");
        let mut secret_env = HashMap::new();
        secret_env.insert("API_KEY".into(), "super-secret-token".into());
        store
            .upsert_agent(&LocalAgent {
                id: "ag-1".into(),
                preset: "codex".into(),
                name: "Codex".into(),
                cmd: "codex-acp --secret-flag".into(),
                env: secret_env,
                default_model: Some("gpt-6.2-astra".into()),
                model_options: vec!["gpt-6.2-astra".into()],
                supports_mcp: true,
                supports_supervisor: false,
                created_at: Utc::now().to_rfc3339(),
                updated_at: Utc::now().to_rfc3339(),
                ..Default::default()
            })
            .unwrap();
        store
            .upsert_project(&Project {
                id: "p-1".into(),
                name: "chat".into(),
                path: dir.to_string_lossy().into_owned(),
                description: "demo".into(),
                is_favorite: true,
                created_at: Utc::now().to_rfc3339(),
                updated_at: Utc::now().to_rfc3339(),
            })
            .unwrap();
        let exec = LocalToolExecutor::new(store, CountingHooks::new());
        let (code, body) = exec
            .handle_http(
                &sample_ctx(None, Some("sm-1")),
                "POST",
                "/v1/supervisor-tools/list-capabilities",
                json!({}),
            )
            .await;
        assert_eq!(code, 200);
        let serialized = body.to_string();
        assert!(!serialized.contains("super-secret-token"));
        assert!(!serialized.contains("secret-flag"));
        assert_eq!(body["projects"][0]["path"], "[redacted]");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dispatch_idempotency_persists_in_sqlite_and_blocks_viewer() {
        let (dir, store) = temp_store("idem");
        let hooks = CountingHooks::new();
        let exec1 = LocalToolExecutor::new(store.clone(), hooks.clone());
        let (c_deny, _) = exec1
            .handle_http(
                &sample_ctx(Some("viewer"), Some("sm-1")),
                "POST",
                "/v1/supervisor-tools/dispatch-subagent",
                json!({ "prompt": "review repo" }),
            )
            .await;
        assert_eq!(c_deny, 403);

        let owner = sample_ctx(Some("owner"), Some("sm-1"));
        let (c1, b1) = exec1
            .handle_http(
                &owner,
                "POST",
                "/v1/supervisor-tools/dispatch-subagent",
                json!({ "prompt": "review repo", "title": "review" }),
            )
            .await;
        assert_eq!(c1, 200);
        assert_eq!(b1["run_id"], "run-1");

        // 模拟冷启动重建执行器后，同 brain_run_id 相同参数不重复派发。
        let exec2 = LocalToolExecutor::new(store.clone(), hooks.clone());
        let (c2, b2) = exec2
            .handle_http(
                &owner,
                "POST",
                "/v1/supervisor-tools/dispatch-subagent",
                json!({ "title": "review", "prompt": "review repo" }),
            )
            .await;
        assert_eq!(c2, 200);
        assert_eq!(b2["run_id"], "run-1");
        assert_eq!(hooks.dispatches.load(Ordering::SeqCst), 1);
        assert_eq!(exec2.dispatched_run_ids("br-1"), vec!["run-1"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn post_message_splits_persists_and_sets_waiting_echo() {
        let (dir, store) = temp_store("post");
        store
            .upsert_subagent_run(&SubagentRun {
                id: "run-9".into(),
                conversation_id: "conv-1".into(),
                identity_name: "代码审查官".into(),
                agent_name: "Codex".into(),
                project_name: "chat".into(),
                title: "review".into(),
                status: "completed".into(),
                diff: Value::Null,
                ..Default::default()
            })
            .unwrap();
        let hooks = CountingHooks::new();
        let exec = LocalToolExecutor::new(store.clone(), hooks.clone());
        let big = "a".repeat(25_000);
        let (code, body) = exec
            .handle_http(
                &sample_ctx(Some("owner"), None),
                "POST",
                "/v1/supervisor-tools/post-message",
                json!({ "content": big, "subagent_run_ids": ["run-9"] }),
            )
            .await;
        assert_eq!(code, 200);
        assert_eq!(body["status"], "waiting_echo");
        assert_eq!(body["posted_count"], 5);
        assert!(exec.posted_to_source_conv("br-1"));
        let rows = store.list_pending_replies(Some("conv-1"), Some("waiting_echo")).unwrap();
        assert_eq!(rows.len(), 5);
        assert!(rows.iter().all(|r| r.content.chars().count() <= 4000));
        assert_eq!(rows[4].subagent_refs[0]["run_id"], "run-9");
        assert_eq!(hooks.replies.lock().unwrap().len(), 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn approval_schedule_output_and_unknown_tool() {
        let (dir, store) = temp_store("misc");
        store
            .upsert_subagent_run(&SubagentRun {
                id: "r1".into(),
                conversation_id: "conv-1".into(),
                status: "running".into(),
                diff: json!([]),
                ..Default::default()
            })
            .unwrap();
        store
            .upsert_subagent_turn(&SubagentTurn {
                id: "t1".into(),
                session_id: "r1".into(),
                seq: 1,
                role: "assistant".into(),
                status: "done".into(),
                payload: json!({ "text": "hello" }),
                created_at: Utc::now().to_rfc3339(),
                updated_at: Utc::now().to_rfc3339(),
            })
            .unwrap();
        let hooks = CountingHooks::new();
        let exec = LocalToolExecutor::new(store.clone(), hooks.clone());
        let ctx = sample_ctx(Some("owner"), Some("sm-1"));

        let (c_out, b_out) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/read-subagent-output",
                json!({ "run_id": "r1" }),
            )
            .await;
        assert_eq!(c_out, 200);
        assert_eq!(b_out["turns"].as_array().unwrap().len(), 1);
        // Immediate same-cursor burst triggers 429 rate limit
        let (c_burst, _) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/read-subagent-output",
                json!({ "run_id": "r1" }),
            )
            .await;
        assert_eq!(c_burst, 429);

        let (c_app, b_app) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/request-approval",
                json!({ "title": "运行测试", "command_preview": "cargo   test" }),
            )
            .await;
        assert_eq!(c_app, 200);
        assert_eq!(b_app["status"], "pending");
        assert_eq!(store.list_approvals(Some("conv-1"), true).unwrap().len(), 1);
        assert_eq!(hooks.approvals.lock().unwrap()[0].normalized_cmd, "cargo test");

        let (c_sched, b_sched) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/schedule-wakeup",
                json!({ "schedule_kind": "cron", "cron_expr": "*/5 * * * *", "prompt": "check CI" }),
            )
            .await;
        assert_eq!(c_sched, 200);
        assert!(b_sched["schedule_id"].as_str().is_some());
        assert_eq!(store.list_schedules(Some("conv-1")).unwrap().len(), 1);

        let (c_bad, _) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/propose-memory",
                json!({}),
            )
            .await;
        assert_eq!(c_bad, 404);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn list_identities_and_capabilities_enforce_viewer_redaction_and_version() {
        use crate::store::{CustomMcpServer, IdentityProfileBinding};

        let (dir, store) = temp_store("list-ident");
        let mut secret_env = HashMap::new();
        secret_env.insert("API_KEY".into(), "top-secret-env".into());
        store
            .upsert_agent(&LocalAgent {
                id: "ag-cx".into(),
                preset: "codex".into(),
                name: "Codex".into(),
                cmd: "codex-acp --secret-arg".into(),
                env: secret_env,
                default_model: Some("gpt-6.2".into()),
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            })
            .unwrap();
        store
            .upsert_model_profile(&ModelProfile {
                id: "p-cx".into(),
                name: "Codex 深度".into(),
                agent_id: "ag-cx".into(),
                model: "gpt-6.2".into(),
                thinking_level: "max".into(),
                ..Default::default()
            })
            .unwrap();
        store
            .upsert_identity(&SubagentIdentity {
                id: "id-dev".into(),
                name: "开发".into(),
                description: "全栈开发".into(),
                mode: "write".into(),
                permission_policy: "auto_read".into(),
                system_prompt: "TOP_SECRET_SYSTEM_PROMPT".into(),
                profiles: vec![IdentityProfileBinding {
                    profile_id: "p-cx".into(),
                    preference: "负责后端开发".into(),
                }],
                custom_mcp_servers: vec![CustomMcpServer {
                    name: "db".into(),
                    transport: "stdio".into(),
                    command: Some("secret-mcp-bin".into()),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();

        // 插入一条活跃子代理运行记录，确认非 viewer 在 list_capabilities 中也无法读到 identity_name
        store
            .upsert_subagent_run(&SubagentRun {
                id: "run-active-secret".into(),
                conversation_id: "conv-1".into(),
                identity_id: Some("id-dev".into()),
                identity_name: "开发".into(),
                profile_name: "Codex 深度".into(),
                project_name: "secret-proj".into(),
                status: "running".into(),
                model: "gpt-6.2".into(),
                thinking_actual: "max".into(),
                ..Default::default()
            })
            .unwrap();
        let exec = LocalToolExecutor::new(store.clone(), CountingHooks::new());
        // 非 viewer：list_identities 返回 403，list_capabilities 脱敏返回空列表且隐藏活跃 run 的 identity_name
        let (c_deny, _) = exec
            .handle_http(
                &sample_ctx(None, Some("sm-1")),
                "POST",
                "/v1/supervisor-tools/list-identities",
                json!({}),
            )
            .await;
        assert_eq!(c_deny, 403);
        let (c_cap_anon, b_cap_anon) = exec
            .handle_http(
                &sample_ctx(None, Some("sm-1")),
                "POST",
                "/v1/supervisor-tools/list-capabilities",
                json!({}),
            )
            .await;
        assert_eq!(c_cap_anon, 200);
        assert_eq!(b_cap_anon["identities"].as_array().unwrap().len(), 0);
        assert_eq!(b_cap_anon["profiles"].as_array().unwrap().len(), 0);
        assert_eq!(b_cap_anon["agents"].as_array().unwrap().len(), 0);
        assert_eq!(b_cap_anon["active_subagents"][0]["identity_name"], "");
        assert_eq!(b_cap_anon["active_subagents"][0]["profile_name"], "");

        // viewer：返回有序 profiles 与 preference，但绝不泄露 cmd/env/system_prompt/MCP command
        let (c_ok, b_ok) = exec
            .handle_http(
                &sample_ctx(Some("viewer"), Some("sm-1")),
                "POST",
                "/v1/supervisor-tools/list-identities",
                json!({}),
            )
            .await;
        assert_eq!(c_ok, 200);
        let dump = b_ok.to_string();
        assert!(!dump.contains("top-secret-env"));
        assert!(!dump.contains("secret-arg"));
        assert!(!dump.contains("TOP_SECRET_SYSTEM_PROMPT"));
        assert!(!dump.contains("secret-mcp-bin"));
        assert_eq!(b_ok["identities"][0]["name"], "开发");
        assert_eq!(b_ok["identities"][0]["profiles"][0]["profile_name"], "Codex 深度");
        assert_eq!(b_ok["identities"][0]["profiles"][0]["preference"], "负责后端开发");
        assert!(!store.identities_stale_for("conv-1"));

        // 配置变更后标记陈旧：按单身份过滤查询不应推进整个会话版本，仅全量查询才清除过期标记
        store.bump_config_version();
        assert!(store.identities_stale_for("conv-1"));
        let (c_filtered, _) = exec
            .handle_http(
                &sample_ctx(Some("viewer"), Some("sm-2")),
                "POST",
                "/v1/supervisor-tools/list-identities",
                json!({ "identity_name": "开发" }),
            )
            .await;
        assert_eq!(c_filtered, 200);
        assert!(
            store.identities_stale_for("conv-1"),
            "filtered list_identities must not clear whole-conversation staleness"
        );
        let (c_full, _) = exec
            .handle_http(
                &sample_ctx(Some("viewer"), Some("sm-3")),
                "POST",
                "/v1/supervisor-tools/list-identities",
                json!({}),
            )
            .await;
        assert_eq!(c_full, 200);
        assert!(!store.identities_stale_for("conv-1"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn post_message_with_file_path_validates_workspace_and_allows_empty_caption() {
        let dir = std::env::temp_dir().join(format!("chat-tools-file-{}", Uuid::new_v4()));
        let proj_dir = dir.join("proj");
        let outside_dir = dir.join("outside");
        std::fs::create_dir_all(&proj_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        let allowed_file = proj_dir.join("diagram.png");
        let outside_file = outside_dir.join("secret.txt");
        std::fs::write(&allowed_file, b"\x89PNG\r\n\x1a\nfake").unwrap();
        std::fs::write(&outside_file, b"secret").unwrap();

        let store = Arc::new(HostStore::open(&dir.join("store")).unwrap());
        store
            .upsert_project(&Project {
                id: "p-1".into(),
                name: "proj".into(),
                path: proj_dir.to_string_lossy().into_owned(),
                ..Default::default()
            })
            .unwrap();
        let exec = LocalToolExecutor::new(store.clone(), CountingHooks::new());
        let ctx = sample_ctx(Some("operator"), Some("sm-1"));

        // 越界文件必须返回 403
        let (code_deny, body_deny) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/post-message",
                json!({
                    "content": "here is secret",
                    "file_path": outside_file.to_string_lossy(),
                }),
            )
            .await;
        assert_eq!(code_deny, 403, "outside file must be rejected: {body_deny}");

        // 允许项目目录内的文件且支持空文本附带附件
        let (code_ok, body_ok) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/post-message",
                json!({
                    "content": "",
                    "file_path": allowed_file.to_string_lossy(),
                }),
            )
            .await;
        assert_eq!(code_ok, 200, "allowed file should succeed: {body_ok}");
        let replies = store.list_pending_replies(Some("conv-1"), None).unwrap();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].content, "");
        assert_eq!(replies[0].attachment_name.as_deref(), Some("diagram.png"));
        assert_eq!(replies[0].attachment_mime.as_deref(), Some("image/png"));
        let staged = replies[0].attachment_path.as_deref().expect("staged path");
        assert!(std::path::Path::new(staged).exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn guardrails_enforce_target_chat_locking_and_notify_conv_allowlist() {
        let (dir, store) = temp_store("guard-target");
        store
            .put_kv(
                "remote_supervisor_meta",
                &json!({ "notify_conv_ids": ["conv-notify"] }).to_string(),
            )
            .unwrap();
        let exec = LocalToolExecutor::new(store.clone(), CountingHooks::new());

        // 1) Chat trigger locks post_message and schedule_wakeup to ctx.conversation_id
        let chat_ctx = sample_ctx(Some("owner"), Some("sm-1"));
        let (c_pm_other, _) = exec
            .handle_http(
                &chat_ctx,
                "POST",
                "/v1/supervisor-tools/post-message",
                json!({ "conversation_id": "conv-notify", "content": "cross-chat leak" }),
            )
            .await;
        assert_eq!(c_pm_other, 403);

        let (c_sw_other, _) = exec
            .handle_http(
                &chat_ctx,
                "POST",
                "/v1/supervisor-tools/schedule-wakeup",
                json!({
                    "conversation_id": "conv-notify",
                    "schedule_kind": "interval",
                    "interval_secs": 120,
                    "prompt": "ping"
                }),
            )
            .await;
        assert_eq!(c_sw_other, 403);

        // 2) Background trigger allows source conv or notify_conv_ids, rejects others
        let mut bg_ctx = sample_ctx(Some("owner"), None);
        bg_ctx.brain_run_id = "br-bg".into();
        bg_ctx.trigger_kind = "cron".into();

        let (c_bg_deny, _) = exec
            .handle_http(
                &bg_ctx,
                "POST",
                "/v1/supervisor-tools/post-message",
                json!({ "conversation_id": "conv-unlisted", "content": "nope" }),
            )
            .await;
        assert_eq!(c_bg_deny, 403);

        let (c_bg_sched_deny, _) = exec
            .handle_http(
                &bg_ctx,
                "POST",
                "/v1/supervisor-tools/schedule-wakeup",
                json!({
                    "conversation_id": "conv-unlisted",
                    "schedule_kind": "interval",
                    "interval_secs": 120,
                    "prompt": "nope"
                }),
            )
            .await;
        assert_eq!(c_bg_sched_deny, 403);

        let (c_bg_ok, _) = exec
            .handle_http(
                &bg_ctx,
                "POST",
                "/v1/supervisor-tools/post-message",
                json!({ "conversation_id": "conv-notify", "content": "allowed alert" }),
            )
            .await;
        assert_eq!(c_bg_ok, 200);
        assert!(
            !exec.posted_to_source_conv("br-bg"),
            "posting only to notify_conv_id must not mark source conv as posted"
        );

        let (c_bg_sched_ok, _) = exec
            .handle_http(
                &bg_ctx,
                "POST",
                "/v1/supervisor-tools/schedule-wakeup",
                json!({
                    "conversation_id": "conv-notify",
                    "schedule_kind": "interval",
                    "interval_secs": 120,
                    "prompt": "allowed schedule"
                }),
            )
            .await;
        assert_eq!(c_bg_sched_ok, 200);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn followup_subagent_forwards_media_args_to_hooks() {
        struct CaptureFollowupHooks {
            captured_args: Mutex<Option<Value>>,
        }
        impl SubagentRuntimeHooks for CaptureFollowupHooks {
            fn on_step(&self, _: StepEvent) -> BoxFuture<'static, ()> {
                Box::pin(async {})
            }
            fn dispatch_subagent(
                &self,
                _: ToolCallContext,
                _: Value,
            ) -> BoxFuture<'static, Result<Value, String>> {
                Box::pin(async { Ok(json!({ "status": "running" })) })
            }
            fn followup_subagent(
                &self,
                _: ToolCallContext,
                run_id: String,
                _: String,
                _: Option<String>,
                _: Option<String>,
            ) -> BoxFuture<'static, Result<Value, String>> {
                Box::pin(async move { Ok(json!({ "run_id": run_id, "status": "running" })) })
            }
            fn followup_subagent_with_profile(
                &self,
                _: ToolCallContext,
                run_id: String,
                _: String,
                _: Option<String>,
                _: Option<String>,
                _: bool,
                _: Option<String>,
                _: Option<String>,
                media_args: Option<Value>,
            ) -> BoxFuture<'static, Result<Value, String>> {
                *self.captured_args.lock().unwrap() = media_args;
                Box::pin(async move { Ok(json!({ "run_id": run_id, "status": "running" })) })
            }
            fn cancel_subagent(
                &self,
                _: ToolCallContext,
                run_id: String,
                _: Option<String>,
            ) -> BoxFuture<'static, Result<Value, String>> {
                Box::pin(async move { Ok(json!({ "run_id": run_id, "status": "cancelled" })) })
            }
            fn delegate_supervisor(
                &self,
                _: ToolCallContext,
                _: Value,
            ) -> BoxFuture<'static, Result<Value, String>> {
                Box::pin(async { Ok(json!({ "state": "pending" })) })
            }
            fn on_local_reply(&self, _: PendingReply) -> BoxFuture<'static, ()> {
                Box::pin(async {})
            }
            fn on_approval_created(&self, _: ApprovalRequest) -> BoxFuture<'static, ()> {
                Box::pin(async {})
            }
            fn on_worker_progress(&self, _: String, _: String, _: String) -> BoxFuture<'static, ()> {
                Box::pin(async {})
            }
        }

        let (dir, store) = temp_store("followup-media");
        store
            .upsert_subagent_run(&SubagentRun {
                id: "run-42".into(),
                conversation_id: "conv-1".into(),
                status: "completed".into(),
                ..Default::default()
            })
            .unwrap();
        let hooks = Arc::new(CaptureFollowupHooks {
            captured_args: Mutex::new(None),
        });
        let exec = LocalToolExecutor::new(store, hooks.clone());
        let ctx = sample_ctx(Some("operator"), Some("sm-1"));
        let (code, body) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/followup-subagent",
                json!({
                    "run_id": "run-42",
                    "prompt": "check the chart",
                    "files": ["src/main.rs"],
                    "attachments": ["chart.png"],
                    "forward_attachments": false,
                }),
            )
            .await;
        assert_eq!(code, 200, "body={body}");
        let captured = hooks.captured_args.lock().unwrap().clone().expect("media_args forwarded");
        assert_eq!(captured["files"], json!(["src/main.rs"]));
        assert_eq!(captured["attachments"], json!(["chart.png"]));
        assert_eq!(captured["forward_attachments"], json!(false));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn guardrails_prevent_cross_chat_subagent_metadata_leak_and_enforce_approval_role() {
        let (dir, store) = temp_store("guard-cross-subagent");
        store
            .upsert_subagent_run(&SubagentRun {
                id: "run-secret-other".into(),
                conversation_id: "conv-other".into(),
                identity_id: Some("id-secret".into()),
                identity_name: "SecretIdentity".into(),
                project_name: "SecretProject".into(),
                cwd: "/secret/path".into(),
                title: "secret work".into(),
                status: "completed".into(),
                ..Default::default()
            })
            .unwrap();
        let hooks = CountingHooks::new();
        let exec = LocalToolExecutor::new(store.clone(), hooks.clone());
        let owner_ctx = sample_ctx(Some("owner"), Some("sm-1"));

        // ReadOnlyCapability rejects cross-chat run_id
        for ep in [
            "/v1/supervisor-tools/get-subagent",
            "/v1/supervisor-tools/read-subagent-output",
            "/v1/supervisor-tools/read-subagent-diff",
        ] {
            let (code, _) = exec
                .handle_http(&owner_ctx, "POST", ep, json!({ "run_id": "run-secret-other" }))
                .await;
            assert_eq!(code, 404, "endpoint {ep} must not expose cross-chat run");
        }

        // post_message omits cross-chat subagent_run_ids
        let (c_pm, _) = exec
            .handle_http(
                &owner_ctx,
                "POST",
                "/v1/supervisor-tools/post-message",
                json!({ "content": "hi", "subagent_run_ids": ["run-secret-other"] }),
            )
            .await;
        assert_eq!(c_pm, 200);
        let replies = hooks.replies.lock().unwrap().clone();
        assert_eq!(replies.len(), 1);
        assert!(replies[0].subagent_refs.is_null());

        // request_approval rejects non-operator roles with 403
        for role in [None, Some("viewer")] {
            let (c_deny, _) = exec
                .handle_http(
                    &sample_ctx(role, Some("sm-1")),
                    "POST",
                    "/v1/supervisor-tools/request-approval",
                    json!({ "title": "run", "command_preview": "ls" }),
                )
                .await;
            assert_eq!(c_deny, 403);
        }

        // request_approval with cross-chat subagent_run_id does not leak its metadata
        let (c_appr, _) = exec
            .handle_http(
                &owner_ctx,
                "POST",
                "/v1/supervisor-tools/request-approval",
                json!({
                    "title": "run",
                    "command_preview": "cargo test",
                    "subagent_run_id": "run-secret-other"
                }),
            )
            .await;
        assert_eq!(c_appr, 200);
        let apprs = hooks.approvals.lock().unwrap().clone();
        assert_eq!(apprs.len(), 1);
        assert!(apprs[0].subagent_run_id.is_none());
        assert!(apprs[0].identity_id.is_none());
        assert_ne!(apprs[0].identity_name, "SecretIdentity");
        assert_ne!(apprs[0].project_name, "SecretProject");
        assert_ne!(apprs[0].cwd, "/secret/path");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn guardrails_cap_post_message_at_five_and_preserve_idempotency_replay() {
        let (dir, store) = temp_store("guard-msg-cap");
        let exec = LocalToolExecutor::new(store.clone(), CountingHooks::new());
        let ctx = sample_ctx(Some("owner"), Some("sm-1"));

        for i in 1..=5 {
            let (code, _) = exec
                .handle_http(
                    &ctx,
                    "POST",
                    "/v1/supervisor-tools/post-message",
                    json!({ "content": format!("msg-{i}") }),
                )
                .await;
            assert_eq!(code, 200, "message {i} should succeed");
        }
        assert!(exec.posted_to_source_conv(&ctx.brain_run_id));

        // Idempotency replay of msg-1 succeeds and does not hit 429 or double-count
        let (c_replay, _) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/post-message",
                json!({ "content": "msg-1" }),
            )
            .await;
        assert_eq!(c_replay, 200);

        // 6th distinct message fails with 429
        let (c_sixth, b_sixth) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/post-message",
                json!({ "content": "msg-6" }),
            )
            .await;
        assert_eq!(c_sixth, 429);
        assert_eq!(b_sixth["error"], "max_messages_per_wakeup_exceeded");
        assert!(exec.posted_to_source_conv(&ctx.brain_run_id));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn guardrails_enforce_schedule_interval_min_active_cap_and_bounded_ttl() {
        let (dir, store) = temp_store("guard-sched");
        let exec = LocalToolExecutor::new(store.clone(), CountingHooks::new());
        let ctx = sample_ctx(Some("owner"), Some("sm-1"));

        // interval_secs < 60 rejected with 400
        let (c_short, _) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/schedule-wakeup",
                json!({ "schedule_kind": "interval", "interval_secs": 30, "prompt": "too fast" }),
            )
            .await;
        assert_eq!(c_short, 400);

        let (c_once_short, _) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/schedule-wakeup",
                json!({ "schedule_kind": "once", "interval_secs": 30, "prompt": "too soon" }),
            )
            .await;
        assert_eq!(c_once_short, 400);

        // Create 20 valid active schedules; each must have non-null expires_at
        for i in 0..20 {
            let (code, body) = exec
                .handle_http(
                    &ctx,
                    "POST",
                    "/v1/supervisor-tools/schedule-wakeup",
                    json!({
                        "schedule_kind": "interval",
                        "interval_secs": 60,
                        "prompt": format!("check-{i}")
                    }),
                )
                .await;
            assert_eq!(code, 200, "schedule {i} should succeed");
            assert!(
                body["expires_at"].as_str().is_some_and(|s| !s.is_empty()),
                "schedule response must include non-null expires_at"
            );
        }
        let stored = store.list_schedules(Some("conv-1")).unwrap();
        assert_eq!(stored.len(), 20);
        assert!(stored.iter().all(|s| s.expires_at.is_some()));

        // 21st active schedule fails with 429
        let (c_cap, b_cap) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/schedule-wakeup",
                json!({
                    "schedule_kind": "interval",
                    "interval_secs": 60,
                    "prompt": "check-21"
                }),
            )
            .await;
        assert_eq!(c_cap, 429);
        assert_eq!(b_cap["error"], "max_active_schedules_reached");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn guardrails_post_message_quota_counts_chunks_and_serializes_concurrent_calls() {
        let (dir, store) = temp_store("guard-msg-chunks");
        let exec = Arc::new(LocalToolExecutor::new(store.clone(), CountingHooks::new()));
        let ctx = sample_ctx(Some("owner"), Some("sm-1"));

        // A single long message that splits into 3 chunks consumes 3 slots
        let three_chunks = "a".repeat(MAX_MESSAGE_CHARS * 2 + 100);
        let (c1, b1) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/post-message",
                json!({ "content": three_chunks }),
            )
            .await;
        assert_eq!(c1, 200);
        assert_eq!(b1["posted_count"], 3);

        // Another 3-chunk message must be rejected with 429 (3 + 3 > 5) without enqueuing partial chunks
        let three_chunks_2 = "b".repeat(MAX_MESSAGE_CHARS * 2 + 100);
        let (c2, b2) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/post-message",
                json!({ "content": three_chunks_2 }),
            )
            .await;
        assert_eq!(c2, 429);
        assert_eq!(b2["error"], "max_messages_per_wakeup_exceeded");

        // A 2-chunk message fits in the remaining 2 slots (3 + 2 == 5)
        let two_chunks = "c".repeat(MAX_MESSAGE_CHARS + 100);
        let (c3, b3) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/post-message",
                json!({ "content": two_chunks }),
            )
            .await;
        assert_eq!(c3, 200);
        assert_eq!(b3["posted_count"], 2);

        // Concurrent calls on a fresh brain_run_id cannot exceed 5 total messages
        let mut ctx2 = sample_ctx(Some("owner"), Some("sm-2"));
        ctx2.brain_run_id = "br-concurrent".into();
        let mut handles = Vec::new();
        for i in 0..8 {
            let ex = Arc::clone(&exec);
            let c = ctx2.clone();
            handles.push(tokio::spawn(async move {
                ex.handle_http(
                    &c,
                    "POST",
                    "/v1/supervisor-tools/post-message",
                    json!({ "content": format!("concurrent-msg-{i}") }),
                )
                .await
                .0
            }));
        }
        let mut ok_count = 0;
        let mut limit_count = 0;
        for h in handles {
            match h.await.unwrap() {
                200 => ok_count += 1,
                429 => limit_count += 1,
                other => panic!("unexpected status {other}"),
            }
        }
        assert_eq!(ok_count, 5);
        assert_eq!(limit_count, 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn guardrails_followup_and_cancel_subagent_enforce_conversation_scope() {
        let (dir, store) = temp_store("guard-followup-cancel-scope");
        let exec = LocalToolExecutor::new(store.clone(), CountingHooks::new());
        let make_run = |id: &str, conv: &str| SubagentRun {
            id: id.into(),
            conversation_id: conv.into(),
            status: "running".into(),
            diff: Value::Null,
            ..Default::default()
        };
        store.upsert_subagent_run(&make_run("run-own", "conv-1")).unwrap();
        store.upsert_subagent_run(&make_run("run-foreign", "conv-2")).unwrap();

        let ctx = sample_ctx(Some("owner"), Some("sm-1"));

        // Cross-conversation followup and cancel must return 404
        let (c_fu_foreign, _) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/followup-subagent",
                json!({ "run_id": "run-foreign", "prompt": "hijack" }),
            )
            .await;
        assert_eq!(c_fu_foreign, 404);

        let (c_cancel_foreign, _) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/cancel-subagent",
                json!({ "run_id": "run-foreign", "reason": "hijack" }),
            )
            .await;
        assert_eq!(c_cancel_foreign, 404);

        // Same-conversation followup and cancel succeed
        let (c_fu_own, _) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/followup-subagent",
                json!({ "run_id": "run-own", "prompt": "continue" }),
            )
            .await;
        assert_eq!(c_fu_own, 200);

        let (c_cancel_own, _) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/cancel-subagent",
                json!({ "run_id": "run-own", "reason": "done" }),
            )
            .await;
        assert_eq!(c_cancel_own, 200);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn guardrails_schedule_wakeup_rejects_expires_at_before_next_run_at() {
        let (dir, store) = temp_store("guard-sched-exp");
        let exec = LocalToolExecutor::new(store.clone(), CountingHooks::new());
        let ctx = sample_ctx(Some("owner"), Some("sm-1"));

        // ttl_secs shorter than interval_secs -> expires_at <= next_run_at -> 400
        let (c1, _) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/schedule-wakeup",
                json!({
                    "schedule_kind": "interval",
                    "interval_secs": 300,
                    "ttl_secs": 60,
                    "prompt": "dead schedule"
                }),
            )
            .await;
        assert_eq!(c1, 400);

        // once run_at beyond MAX_SCHEDULE_TTL_DAYS -> default_exp clamped <= next_run_at -> 400
        let too_far = (Utc::now() + Duration::days(guardrails::MAX_SCHEDULE_TTL_DAYS + 5)).to_rfc3339();
        let (c2, _) = exec
            .handle_http(
                &ctx,
                "POST",
                "/v1/supervisor-tools/schedule-wakeup",
                json!({
                    "schedule_kind": "once",
                    "run_at": too_far,
                    "prompt": "too far in future"
                }),
            )
            .await;
        assert_eq!(c2, 400);

        // Ensure neither dead schedule was persisted
        assert!(store.list_schedules(Some("conv-1")).unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
