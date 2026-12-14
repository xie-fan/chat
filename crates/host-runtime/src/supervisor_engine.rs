//! Host-First Machine Supervisor 编排引擎（ADR-003 方案 B 常驻热池 + `SupervisorDriver` 预留接口）。
//!
//! 职责：
//! 1. `SupervisorDriver` trait + `AcpWarmDriver`（按 `conversation_id` 隔离常驻 ACP 进程池，支持 TTL / 最大轮次轮换、崩溃自动清理并冷启动重试一次且复用 SQLite `tool_idempotency`）。
//! 2. 冷启动上下文构建器（L0 `profile_md` + 常用项目/子代理身份 + 最近 16 条消息 + 活跃子代理 + 明确工具约束）。
//! 3. `post_message` 自动兜底（聊天触发完成且未显式发回复时自动分块入 `pending_replies` 并附带 `subagent_refs`；cron/后台静默；错误/超时/策略中止必发可见错误行）。
//! 4. 真实 `SubagentRuntimeHooks` + 异步子代理执行器（`DirWriteLocks` + 写前 Git 基线快照差量 diff、可选 `git worktree`、`TurnReducer` 先落 SQLite 后 100ms 合并扇出、持久 `permission_rules` 匹配与非阻塞审批、完成后自动带引用唤醒主管）。
//! 5. 本地 15s 定时唤醒 `cron` 循环（skip-missed）。

use crate::acp_client::{
    self, AgentConfig, AttachmentPayload, PendingPerms, PromptStartMsg, WarmAcpSession,
    WarmSessionConfig, WarmTurnOutcome,
};
use crate::auth::HostCallbacks;
use crate::context_store::ContextStore;
use crate::cron::CronExpr;
use crate::direct_api_driver::DirectApiDriver;
use crate::loopback_proxy::{LocalToolHandler, LoopbackProxy};
use crate::permission::PermissionCache;
use crate::security::GateError;
use crate::store::{
    resolve_identity_profiles_pure, ApprovalRequest, BrainRun, CustomMcpServer, HostStore,
    LocalAgent, ModelProfile, PendingReply, PermissionRule, QuotedMessagePreview,
    ResolvedIdentityProfile, Schedule, StagedAttachment, SubagentAttempt, SubagentIdentity,
    SubagentRun, SubagentTurn, SupervisorLocalConfig,
};
use crate::tools::{
    normalize_command_for_rule, split_message_chunks, DirWriteLocks, LocalToolExecutor, StepEvent,
    SubagentRuntimeHooks, ToolCallContext, MAX_MESSAGE_CHARS, MAX_MESSAGE_CHUNKS,
};
use crate::turn_reducer::{TurnReducer, TurnTarget};
use crate::worktree;
use chrono::{Duration as ChronoDuration, Utc};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch, Mutex as TokioMutex};
use uuid::Uuid;

pub type RemoteActivityFn = Arc<dyn Fn(Value) + Send + Sync>;
pub type RemoteStreamFn = Arc<dyn Fn(String, i64, Value) + Send + Sync>;
pub type SyncReplyTriggerFn = Arc<dyn Fn(PendingReply) -> BoxFuture<'static, ()> + Send + Sync>;
pub type SyncApprovalTriggerFn =
    Arc<dyn Fn(ApprovalRequest) -> BoxFuture<'static, ()> + Send + Sync>;
pub type FetchRecentFn = Arc<dyn Fn(String, usize) -> BoxFuture<'static, Option<Vec<Value>>> + Send + Sync>;
pub type FetchMessagesByIdsFn =
    Arc<dyn Fn(String, Vec<String>) -> BoxFuture<'static, Option<Vec<Value>>> + Send + Sync>;
pub type DelegateFn =
    Arc<dyn Fn(ToolCallContext, Value) -> BoxFuture<'static, Result<Value, String>> + Send + Sync>;
pub type DelegationDoneFn = Arc<
    dyn Fn(String, String, Option<String>, Option<String>) -> BoxFuture<'static, ()> + Send + Sync,
>;

/// 网络/远程桥接钩子（由 `daemon.rs` 注入；离线或纯单测时全部可为 `None`）。
#[derive(Clone, Default)]
pub struct EngineBridge {
    pub on_remote_activity: Option<RemoteActivityFn>,
    pub on_remote_stream: Option<RemoteStreamFn>,
    pub on_sync_reply: Option<SyncReplyTriggerFn>,
    pub on_sync_approval: Option<SyncApprovalTriggerFn>,
    pub fetch_recent: Option<FetchRecentFn>,
    pub fetch_messages_by_ids: Option<FetchMessagesByIdsFn>,
    pub delegate_supervisor: Option<DelegateFn>,
    pub on_delegation_done: Option<DelegationDoneFn>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct WakeupRequest {
    pub conversation_id: String,
    pub conv_type: String,
    pub trigger_kind: String, // "chat_message" | "subagent_done" | "approval_resolved" | "cron" | "delegation"
    pub source_client_msg_id: String,
    pub source_server_msg_id: Option<String>,
    pub requester_user_id: String,
    pub requester_name: String,
    pub requester_host_role: Option<String>,
    pub content: String,
    pub reply_to_id: Option<String>,
    pub reply_to_preview: Option<QuotedMessagePreview>,
    pub attachments: Vec<StagedAttachment>,
    pub extra_subagent_refs: Vec<String>,
    pub ai_context: Option<crate::tools::AiContext>,
}

#[derive(Debug, Clone)]
pub struct DriverTurnInput {
    pub brain_run_id: String,
    pub conversation_id: String,
    pub cold_prompt: String,
    pub warm_prompt: String,
    pub attachments: Vec<StagedAttachment>,
    pub initial_context: Option<String>,
    pub agent: LocalAgent,
    pub config: SupervisorLocalConfig,
    pub tool_ctx: ToolCallContext,
    pub turn_timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct DriverTurnOutput {
    pub final_text: String,
    pub resumed: bool,
    pub model: String,
    pub thinking_requested: String,
    pub thinking_actual: String,
    pub blocked_tools: Vec<String>,
    pub cancelled: bool,
}

/// 最小主管驱动抽象：当前实现 `AcpWarmDriver`（方案 B），后续无缝扩展直接 API 驱动（方案 A）。
pub trait SupervisorDriver: Send + Sync {
    fn execute_turn(
        &self,
        input: DriverTurnInput,
        event_sink: mpsc::Sender<Value>,
        cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'static, Result<DriverTurnOutput, String>>;

    fn invalidate_session(&self, conversation_id: &str) -> BoxFuture<'static, ()>;

    fn shutdown(&self) -> BoxFuture<'static, ()>;
}

struct WarmSlot {
    session: WarmAcpSession,
    _proxy: LoopbackProxy,
    active_ctx: Arc<Mutex<ToolCallContext>>,
    agent_fingerprint: String,
    isolate_default: bool,
}

/// 方案 B：按 `conversation_id` 隔离的常驻热 ACP 进程池。
pub struct AcpWarmDriver {
    tools: Arc<LocalToolExecutor>,
    slots: Arc<TokioMutex<HashMap<String, Arc<TokioMutex<Option<WarmSlot>>>>>>,
    startup_timeout: Duration,
    bridge_exe: Option<PathBuf>,
}

impl AcpWarmDriver {
    pub fn new(tools: Arc<LocalToolExecutor>) -> Self {
        Self {
            tools,
            slots: Arc::new(TokioMutex::new(HashMap::new())),
            startup_timeout: Duration::from_secs(45),
            bridge_exe: None,
        }
    }

    pub fn with_bridge_exe(mut self, path: PathBuf) -> Self {
        self.bridge_exe = Some(path);
        self
    }

    async fn spawn_slot(
        tools: Arc<LocalToolExecutor>,
        input: &DriverTurnInput,
        init_sink: mpsc::Sender<Value>,
        cancel: watch::Receiver<bool>,
        startup_timeout: Duration,
        bridge_exe: Option<&Path>,
    ) -> Result<WarmSlot, String> {
        let active_ctx = Arc::new(Mutex::new(input.tool_ctx.clone()));
        let handler_ctx = active_ctx.clone();
        let handler_tools = tools.clone();
        let handler: LocalToolHandler = Arc::new(move |method, path, body| {
            let ctx = handler_ctx.lock().unwrap().clone();
            let t = handler_tools.clone();
            Box::pin(async move { t.handle_http(&ctx, &method, &path, body).await })
        });
        let proxy = LoopbackProxy::start_local(handler, false).await?;
        let mcp_servers = vec![build_bridge_mcp_server(
            "chat-supervisor",
            &proxy,
            "supervisor",
            bridge_exe,
        )?];
        let cwd = crate::host_data_dir().join("supervisor-empty");
        let _ = std::fs::create_dir_all(&cwd);
        let cfg = WarmSessionConfig {
            agent: AgentConfig {
                id: Some(input.agent.id.clone()),
                preset: input.agent.preset.clone(),
                cmd: input.agent.cmd.clone(),
                env: input.agent.env.clone(),
            },
            cwd,
            model: input.config.model.clone(),
            thinking_level: input.config.thinking_level.clone(),
            mcp_servers,
            supervisor_mode: true,
            isolate_default_customizations: input.config.isolate_default_customizations,
            allowed_mcp_prefix: "chat-supervisor".into(),
            allowed_global_mcp_prefixes: input.config.allowed_global_mcp_prefixes.clone(),
            max_blocked_tool_calls: input.config.max_blocked_tool_calls.max(1),
        };
        let session = WarmAcpSession::spawn(cfg, init_sink, cancel, startup_timeout).await?;
        Ok(WarmSlot {
            session,
            _proxy: proxy,
            active_ctx,
            agent_fingerprint: agent_fp(&input.agent),
            isolate_default: input.config.isolate_default_customizations,
        })
    }

    /// 定期回收超过 `warm_ttl_secs` 未使用的空闲热进程。
    pub async fn reap_idle(&self, ttl: Duration) {
        let locks: Vec<Arc<TokioMutex<Option<WarmSlot>>>> = {
            let map = self.slots.lock().await;
            map.values().cloned().collect()
        };
        for lock in locks {
            if let Ok(mut guard) = lock.try_lock() {
                let expired = guard
                    .as_mut()
                    .is_some_and(|s| !s.session.is_alive() || s.session.last_used().elapsed() > ttl);
                if expired {
                    if let Some(old) = guard.take() {
                        old.session.close().await;
                    }
                }
            }
        }
    }
}

fn agent_fp(a: &LocalAgent) -> String {
    format!("{}|{}|{}", a.id, a.preset, a.cmd)
}

impl SupervisorDriver for AcpWarmDriver {
    fn execute_turn(
        &self,
        input: DriverTurnInput,
        event_sink: mpsc::Sender<Value>,
        cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
        let tools = self.tools.clone();
        let slots = self.slots.clone();
        let startup_timeout = self.startup_timeout;
        let bridge_exe = self.bridge_exe.clone();
        Box::pin(async move {
            let slot_lock = {
                let mut map = slots.lock().await;
                map.entry(input.conversation_id.clone())
                    .or_insert_with(|| Arc::new(TokioMutex::new(None)))
                    .clone()
            };
            let mut guard = slot_lock.lock().await;
            let ttl = Duration::from_secs(input.config.warm_ttl_secs.max(30));
            let max_turns = input.config.warm_max_turns.max(1);
            let want_fp = agent_fp(&input.agent);

            // 检查现有热进程是否仍有效；配置变更/超时/轮次到达/已退出则轮换
            let mut can_reuse = false;
            if let Some(slot) = guard.as_mut() {
                let alive = slot.session.is_alive();
                let fresh = slot.session.last_used().elapsed() <= ttl;
                let under_cap = slot.session.turns() < max_turns;
                let same_agent = slot.agent_fingerprint == want_fp
                    && slot.isolate_default == input.config.isolate_default_customizations;
                if alive && fresh && under_cap && same_agent {
                    can_reuse = true;
                } else if let Some(old) = guard.take() {
                    old.session.close().await;
                }
            }

            if can_reuse {
                if let Some(slot) = guard.as_mut() {
                    let _ = event_sink
                        .send(json!({
                            "type": "session_update",
                            "session_id": input.brain_run_id,
                            "kind": "warm_resume",
                        }))
                        .await;
                    *slot.active_ctx.lock().unwrap() = input.tool_ctx.clone();
                    slot.session.update_guard(
                        input.config.allowed_global_mcp_prefixes.clone(),
                        input.config.max_blocked_tool_calls.max(1),
                    );
                    let res = slot
                        .session
                        .run_turn(
                            &input.brain_run_id,
                            &input.warm_prompt,
                            &input.attachments,
                            &input.config.model,
                            &input.config.thinking_level,
                            event_sink.clone(),
                            cancel.clone(),
                            input.turn_timeout,
                        )
                        .await;
                    match res {
                        Ok(out) => {
                            return Ok(to_driver_output(out, true, &input));
                        }
                        Err(err) => {
                            let is_policy_or_timeout = err.contains("policy_violation")
                                || err.contains("超时")
                                || *cancel.borrow();
                            if let Some(old) = guard.take() {
                                old.session.close().await;
                            }
                            if is_policy_or_timeout {
                                return Err(err);
                            }
                            // 进程崩溃/管道断开：清理进程树后自动冷启动重试 1 次（复用 SQLite tool_idempotency）
                            let _ = event_sink
                                .send(json!({
                                    "type": "session_update",
                                    "session_id": input.brain_run_id,
                                    "kind": "warm_retry",
                                    "error": err,
                                }))
                                .await;
                        }
                    }
                }
            }

            // 冷启动新热会话（若之前热会话崩溃，这里正是那 1 次冷启动重试）
            let _ = event_sink
                .send(json!({
                    "type": "session_update",
                    "session_id": input.brain_run_id,
                    "kind": "cold_start",
                    "agent_name": input.agent.name,
                }))
                .await;
            let mut slot = Self::spawn_slot(
                tools.clone(),
                &input,
                event_sink.clone(),
                cancel.clone(),
                startup_timeout,
                bridge_exe.as_deref(),
            )
            .await?;
            let first = slot
                .session
                .run_turn(
                    &input.brain_run_id,
                    &input.cold_prompt,
                    &input.attachments,
                    &input.config.model,
                    &input.config.thinking_level,
                    event_sink.clone(),
                    cancel.clone(),
                    input.turn_timeout,
                )
                .await;
            match first {
                Ok(out) => {
                    *guard = Some(slot);
                    Ok(to_driver_output(out, false, &input))
                }
                Err(err) => {
                    slot.session.close().await;
                    // 若首次冷启动本身因进程意外退出失败（非 policy_violation/超时/取消），也重试 1 次
                    if !can_reuse
                        && !err.contains("policy_violation")
                        && !err.contains("超时")
                        && !*cancel.borrow()
                    {
                        let _ = event_sink
                            .send(json!({
                                "type": "session_update",
                                "session_id": input.brain_run_id,
                                "kind": "warm_retry",
                                "error": err,
                            }))
                            .await;
                        let mut retry_slot = Self::spawn_slot(
                            tools,
                            &input,
                            event_sink.clone(),
                            cancel.clone(),
                            startup_timeout,
                            bridge_exe.as_deref(),
                        )
                        .await?;
                        match retry_slot
                            .session
                            .run_turn(
                                &input.brain_run_id,
                                &input.cold_prompt,
                                &input.attachments,
                                &input.config.model,
                                &input.config.thinking_level,
                                event_sink,
                                cancel,
                                input.turn_timeout,
                            )
                            .await
                        {
                            Ok(out) => {
                                *guard = Some(retry_slot);
                                Ok(to_driver_output(out, false, &input))
                            }
                            Err(retry_err) => {
                                retry_slot.session.close().await;
                                Err(retry_err)
                            }
                        }
                    } else {
                        Err(err)
                    }
                }
            }
        })
    }

    fn invalidate_session(&self, conversation_id: &str) -> BoxFuture<'static, ()> {
        let slots = self.slots.clone();
        let conv = conversation_id.to_string();
        Box::pin(async move {
            let lock_opt = { slots.lock().await.remove(&conv) };
            if let Some(lock) = lock_opt {
                let mut g = lock.lock().await;
                if let Some(old) = g.take() {
                    old.session.close().await;
                }
            }
        })
    }

    fn shutdown(&self) -> BoxFuture<'static, ()> {
        let slots = self.slots.clone();
        Box::pin(async move {
            let all: Vec<Arc<TokioMutex<Option<WarmSlot>>>> = {
                let mut map = slots.lock().await;
                map.drain().map(|(_, v)| v).collect()
            };
            for lock in all {
                let mut g = lock.lock().await;
                if let Some(old) = g.take() {
                    old.session.close().await;
                }
            }
        })
    }
}

fn to_driver_output(
    out: WarmTurnOutcome,
    resumed: bool,
    input: &DriverTurnInput,
) -> DriverTurnOutput {
    DriverTurnOutput {
        final_text: out.final_text,
        resumed,
        model: if input.config.model.trim().is_empty() {
            input
                .agent
                .default_model
                .clone()
                .unwrap_or_else(|| input.agent.name.clone())
        } else {
            input.config.model.clone()
        },
        thinking_requested: out.thinking_requested,
        thinking_actual: out.thinking_actual,
        blocked_tools: out.blocked_tools,
        cancelled: out.cancelled,
    }
}

pub fn build_bridge_mcp_server(
    name: &str,
    proxy: &LoopbackProxy,
    mode: &str,
    override_exe: Option<&Path>,
) -> Result<Value, String> {
    let exe = match override_exe {
        Some(p) => p.to_path_buf(),
        None => std::env::current_exe().map_err(|e| format!("无法获取当前可执行文件路径：{e}"))?,
    };
    Ok(json!({
        "name": name,
        "command": exe.to_string_lossy(),
        "args": ["--mcp-bridge", "--proxy", proxy.url(), "--mode", mode],
        "env": [{ "name": "CHAT_BRIDGE_NONCE", "value": proxy.nonce() }],
    }))
}

/// 将 `SubagentIdentity.custom_mcp_servers` 转换为 ACP `session/new` `mcpServers` 条目（Pi 模式跳过）。
pub fn custom_mcp_to_acp(servers: &[CustomMcpServer]) -> Vec<Value> {
    let mut out = Vec::new();
    for s in servers {
        let name = s.name.trim();
        if name.is_empty() {
            continue;
        }
        if s.transport.eq_ignore_ascii_case("http") || s.transport.eq_ignore_ascii_case("sse") {
            if let Some(url) = s.url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
                let headers: Vec<Value> = s
                    .headers
                    .iter()
                    .map(|(k, v)| json!({ "name": k, "value": v }))
                    .collect();
                out.push(json!({
                    "type": s.transport,
                    "name": name,
                    "url": url,
                    "headers": headers,
                }));
            }
        } else if let Some(cmd) = s.command.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
            let env: Vec<Value> = s
                .env
                .iter()
                .map(|(k, v)| json!({ "name": k, "value": v }))
                .collect();
            out.push(json!({
                "name": name,
                "command": cmd,
                "args": s.args,
                "env": env,
            }));
        }
    }
    out
}

struct QueuedWakeup {
    brain_run_id: String,
    req: WakeupRequest,
    pending_wakeup_id: Option<String>,
}

struct WakeupQueueEntry {
    tx: tokio::sync::mpsc::UnboundedSender<QueuedWakeup>,
    handle: tokio::task::JoinHandle<()>,
}

/// 宿主本地自治主管编排引擎（被 `daemon.rs` 与桌面 IPC 共同持有）。
pub struct SupervisorEngine {
    pub store: Arc<HostStore>,
    host_id: Arc<Mutex<String>>,
    supervisor_bot_id: Arc<Mutex<Option<String>>>,
    callbacks: Arc<Mutex<Option<Arc<dyn HostCallbacks>>>>,
    bridge: Arc<Mutex<EngineBridge>>,
    dir_write_locks: DirWriteLocks,
    tools: Arc<Mutex<Option<Arc<LocalToolExecutor>>>>,
    custom_driver: Arc<Mutex<Option<Arc<dyn SupervisorDriver>>>>,
    warm_driver: Arc<Mutex<Option<Arc<AcpWarmDriver>>>>,
    direct_driver: Arc<Mutex<Option<Arc<DirectApiDriver>>>>,
    conv_locks: Arc<TokioMutex<HashMap<String, Arc<TokioMutex<()>>>>>,
    wakeup_queues: Arc<Mutex<HashMap<String, WakeupQueueEntry>>>,
    wakeup_shutdown_tx: watch::Sender<bool>,
    shutting_down: Arc<AtomicBool>,
    pending_wakeup_ids: Arc<Mutex<HashSet<String>>>,
    finalize_retry_delays_ms: Arc<Mutex<Option<Vec<u64>>>>,
    active_subagent_cancels: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    active_brain_cancels: Arc<Mutex<HashMap<String, (String, watch::Sender<bool>)>>>,
    active_direct_cancels: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    active_delegation_cancels: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    direct_pending_perms: PendingPerms,
    approval_waiters: Arc<Mutex<HashMap<String, oneshot::Sender<String>>>>,
    remote_stream_subs: Arc<Mutex<HashSet<String>>>,
    perm_cache: Arc<Mutex<PermissionCache>>,
    bridge_exe: Arc<Mutex<Option<PathBuf>>>,
    exec_gate: Arc<Mutex<Option<crate::security::ExecGateOptions>>>,
}

struct EngineHooks {
    engine: std::sync::Weak<SupervisorEngine>,
}

impl EngineHooks {
    fn upgrade(&self) -> Option<Arc<SupervisorEngine>> {
        self.engine.upgrade()
    }
}

impl SubagentRuntimeHooks for EngineHooks {
    fn on_step(&self, s: StepEvent) -> BoxFuture<'static, ()> {
        let eng = self.upgrade();
        Box::pin(async move {
            if let Some(e) = eng {
                e.emit_step(
                    &s.conversation_id,
                    &s.brain_run_id,
                    &s.phase,
                    &s.label,
                    s.detail,
                    s.is_error,
                );
            }
        })
    }

    fn dispatch_subagent(
        &self,
        ctx: ToolCallContext,
        args: Value,
    ) -> BoxFuture<'static, Result<Value, String>> {
        let eng = self.upgrade();
        Box::pin(async move {
            let e = eng.ok_or_else(|| "supervisor engine shut down".to_string())?;
            e.spawn_subagent_from_tool(ctx, args).await
        })
    }

    fn followup_subagent(
        &self,
        ctx: ToolCallContext,
        run_id: String,
        prompt: String,
        model: Option<String>,
        thinking_level: Option<String>,
    ) -> BoxFuture<'static, Result<Value, String>> {
        let eng = self.upgrade();
        Box::pin(async move {
            let e = eng.ok_or_else(|| "supervisor engine shut down".to_string())?;
            e.followup_subagent(&run_id, &prompt, model, thinking_level, Some(ctx))
                .await
        })
    }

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
        let eng = self.upgrade();
        Box::pin(async move {
            let e = eng.ok_or_else(|| "supervisor engine shut down".to_string())?;
            e.followup_subagent_with_media(
                &run_id,
                &prompt,
                profile_id,
                profile_name,
                no_fallback,
                model,
                thinking_level,
                Some(ctx),
                media_args,
            )
            .await
        })
    }

    fn cancel_subagent(
        &self,
        ctx: ToolCallContext,
        run_id: String,
        reason: Option<String>,
    ) -> BoxFuture<'static, Result<Value, String>> {
        let eng = self.upgrade();
        Box::pin(async move {
            let e = eng.ok_or_else(|| "supervisor engine shut down".to_string())?;
            e.cancel_subagent_scoped(&run_id, reason.as_deref(), Some(&ctx))?;
            Ok(json!({ "run_id": run_id, "status": "cancelled" }))
        })
    }

    fn delegate_supervisor(
        &self,
        ctx: ToolCallContext,
        args: Value,
    ) -> BoxFuture<'static, Result<Value, String>> {
        let eng = self.upgrade();
        Box::pin(async move {
            let e = eng.ok_or_else(|| "supervisor engine shut down".to_string())?;
            let f = e.bridge.lock().unwrap().delegate_supervisor.clone();
            match f {
                Some(func) => func(ctx, args).await,
                None => Err("当前离线或未配置服务端连接，无法跨机委派".into()),
            }
        })
    }

    fn on_local_reply(&self, r: PendingReply) -> BoxFuture<'static, ()> {
        let eng = self.upgrade();
        Box::pin(async move {
            if let Some(e) = eng {
                e.notify_local_reply(r).await;
            }
        })
    }

    fn on_approval_created(&self, a: ApprovalRequest) -> BoxFuture<'static, ()> {
        let eng = self.upgrade();
        Box::pin(async move {
            if let Some(e) = eng {
                e.notify_approval_created(a).await;
            }
        })
    }

    fn on_worker_progress(
        &self,
        run_id: String,
        kind: String,
        summary: String,
    ) -> BoxFuture<'static, ()> {
        let eng = self.upgrade();
        Box::pin(async move {
            if let Some(e) = eng {
                e.handle_worker_progress(&run_id, &kind, &summary).await;
            }
        })
    }
}

impl SupervisorEngine {
    pub fn new(store: Arc<HostStore>) -> Arc<Self> {
        Arc::new_cyclic(|weak| {
            let hooks: Arc<dyn SubagentRuntimeHooks> = Arc::new(EngineHooks {
                engine: weak.clone(),
            });
            let tools = Arc::new(LocalToolExecutor::new(store.clone(), hooks));
            let warm = Arc::new(AcpWarmDriver::new(tools.clone()));
            let context_store = Arc::new(ContextStore::new(store.clone()));
            let direct = Arc::new(DirectApiDriver::new(tools.clone(), context_store));
            Self {
                store,
                host_id: Arc::new(Mutex::new("local".into())),
                supervisor_bot_id: Arc::new(Mutex::new(None)),
                callbacks: Arc::new(Mutex::new(None)),
                bridge: Arc::new(Mutex::new(EngineBridge::default())),
                dir_write_locks: DirWriteLocks::default(),
                tools: Arc::new(Mutex::new(Some(tools))),
                custom_driver: Arc::new(Mutex::new(None)),
                warm_driver: Arc::new(Mutex::new(Some(warm))),
                direct_driver: Arc::new(Mutex::new(Some(direct))),
                conv_locks: Arc::new(TokioMutex::new(HashMap::new())),
                wakeup_queues: Default::default(),
                wakeup_shutdown_tx: watch::channel(false).0,
                shutting_down: Arc::new(AtomicBool::new(false)),
                pending_wakeup_ids: Default::default(),
                finalize_retry_delays_ms: Arc::new(Mutex::new(None)),
                active_subagent_cancels: Default::default(),
                active_brain_cancels: Default::default(),
                active_direct_cancels: Default::default(),
                active_delegation_cancels: Default::default(),
                direct_pending_perms: Default::default(),
                approval_waiters: Default::default(),
                remote_stream_subs: Default::default(),
                perm_cache: Default::default(),
                bridge_exe: Arc::new(Mutex::new(None)),
                exec_gate: Arc::new(Mutex::new(None)),
            }
        })
    }

    pub fn set_bridge_exe(&self, exe: PathBuf) {
        *self.bridge_exe.lock().unwrap() = Some(exe.clone());
        if let Some(tools) = self.tools.lock().unwrap().clone() {
            let warm = Arc::new(AcpWarmDriver::new(tools).with_bridge_exe(exe));
            *self.warm_driver.lock().unwrap() = Some(warm);
        }
    }

    pub fn set_custom_driver(&self, drv: Arc<dyn SupervisorDriver>) {
        *self.custom_driver.lock().unwrap() = Some(drv);
    }

    pub fn set_direct_driver(&self, drv: Arc<DirectApiDriver>) {
        *self.direct_driver.lock().unwrap() = Some(drv);
    }

    #[cfg(test)]
    pub fn set_finalize_retry_delays_ms(&self, delays: Vec<u64>) {
        *self.finalize_retry_delays_ms.lock().unwrap() = Some(delays);
    }

    fn next_finalize_retry_delay_ms(&self, attempt: usize) -> u64 {
        const DEFAULT_FINALIZE_RETRY_DELAYS_MS: &[u64] =
            &[50, 100, 250, 500, 1_000, 2_000, 5_000];
        let custom = self.finalize_retry_delays_ms.lock().unwrap();
        let slice = custom.as_deref().unwrap_or(DEFAULT_FINALIZE_RETRY_DELAYS_MS);
        if slice.is_empty() {
            return 50;
        }
        slice[attempt.min(slice.len() - 1)]
    }

    /// 保留已算出的终态结果并重试结算事务，直到事务提交成功或宿主进入关闭状态。
    /// 绝不重复调用模型，也绝不丢弃队首结果放行同会话后续任务。
    async fn commit_finalization_with_retry(
        &self,
        run: &BrainRun,
        final_text_event: Option<&str>,
        replies: &mut Vec<PendingReply>,
        delete_pending_wakeup: bool,
    ) -> Result<Vec<usize>, String> {
        let mut shutdown_rx = self.wakeup_shutdown_tx.subscribe();
        let mut attempt = 0usize;
        loop {
            if self.is_shutting_down() || *shutdown_rx.borrow() {
                return Err("supervisor engine shutting down".into());
            }
            let store = self.store.clone();
            let shutting_down = self.shutting_down.clone();
            let run_clone = run.clone();
            let final_text_owned = final_text_event.map(str::to_owned);
            let mut attempt_replies = replies.clone();
            let delete_flag = delete_pending_wakeup && !self.is_shutting_down();
            let mut handle = tokio::task::spawn_blocking(move || {
                let inserted = store.finalize_brain_run_with_replies_cancellable(
                    &run_clone,
                    final_text_owned.as_deref(),
                    &mut attempt_replies,
                    delete_flag,
                    Some(shutting_down.as_ref()),
                )?;
                Ok::<(Vec<usize>, Vec<PendingReply>), String>((inserted, attempt_replies))
            });
            let res = tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() || self.is_shutting_down() {
                        return Err("supervisor engine shutting down".into());
                    }
                    handle
                        .await
                        .map_err(|e| format!("finalize task join error: {e}"))
                        .and_then(|inner| inner)
                }
                join_res = &mut handle => {
                    join_res
                        .map_err(|e| format!("finalize task join error: {e}"))
                        .and_then(|inner| inner)
                }
            };

            match res {
                Ok((inserted, committed_replies)) => {
                    *replies = committed_replies;
                    return Ok(inserted);
                }
                Err(e) => {
                    if attempt == 0 || attempt % 5 == 0 {
                        eprintln!(
                            "[supervisor] transient failure committing terminal brain_run {} (attempt {}): {}",
                            run.id,
                            attempt + 1,
                            e
                        );
                    }
                    if self.is_shutting_down() || *shutdown_rx.borrow() {
                        return Err(e);
                    }
                    let delay_ms = self.next_finalize_retry_delay_ms(attempt);
                    attempt = attempt.saturating_add(1);
                    tokio::select! {
                        biased;
                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() || self.is_shutting_down() {
                                return Err(e);
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                    }
                }
            }
        }
    }

    fn select_driver(&self, cfg: &SupervisorLocalConfig) -> Result<Arc<dyn SupervisorDriver>, String> {
        if let Some(custom) = self.custom_driver.lock().unwrap().clone() {
            return Ok(custom);
        }
        if cfg.driver_kind == "builtin_api" {
            return self
                .direct_driver
                .lock()
                .unwrap()
                .clone()
                .map(|d| d as Arc<dyn SupervisorDriver>)
                .ok_or_else(|| "builtin_api supervisor driver unavailable".to_string());
        }
        self.warm_driver
            .lock()
            .unwrap()
            .clone()
            .map(|d| d as Arc<dyn SupervisorDriver>)
            .ok_or_else(|| "acp_cli supervisor driver unavailable".to_string())
    }

    pub fn set_host_id(&self, host_id: impl Into<String>) {
        let v = host_id.into();
        if !v.trim().is_empty() {
            *self.host_id.lock().unwrap() = v;
        }
    }

    pub fn host_id(&self) -> String {
        self.host_id.lock().unwrap().clone()
    }

    pub fn set_supervisor_bot_id(&self, bot_id: Option<String>) {
        *self.supervisor_bot_id.lock().unwrap() = bot_id;
    }

    pub fn supervisor_bot_id(&self) -> Option<String> {
        self.supervisor_bot_id.lock().unwrap().clone()
    }

    pub fn set_callbacks(&self, cb: Option<Arc<dyn HostCallbacks>>) {
        *self.callbacks.lock().unwrap() = cb;
    }

    pub fn set_bridge(&self, bridge: EngineBridge) {
        *self.bridge.lock().unwrap() = bridge;
    }

    pub fn set_exec_gate(&self, gate: crate::security::ExecGateOptions) {
        *self.exec_gate.lock().unwrap() = Some(gate);
    }

    fn check_cwd_exec(&self, cwd: &Path) -> Result<(), GateError> {
        let Some(gate) = self.exec_gate.lock().unwrap().clone() else {
            return Ok(());
        };
        crate::security::verify_cwd_runtime_gate(cwd, &gate)
    }

    fn check_agent_exec_typed(
        &self,
        agent: &LocalAgent,
        cwd: Option<&Path>,
    ) -> Result<(), GateError> {
        let Some(gate) = self.exec_gate.lock().unwrap().clone() else {
            return Ok(());
        };
        crate::security::verify_agent_runtime_gate_typed(
            &self.store,
            &agent.preset,
            &agent.cmd,
            &agent.env,
            cwd,
            &gate,
        )
    }

    fn check_agent_exec(&self, agent: &LocalAgent, cwd: Option<&Path>) -> Result<(), String> {
        self.check_agent_exec_typed(agent, cwd)
            .map_err(|e| e.to_string())
    }

    pub fn remote_supervisor_meta(&self) -> Option<Value> {
        let raw = self.store.get_kv("remote_supervisor_meta").ok().flatten()?;
        let val: Value = serde_json::from_str(&raw).ok()?;
        (!val.is_null()).then_some(val)
    }

    pub fn remote_supervisor_disabled(&self) -> bool {
        self.remote_supervisor_meta()
            .and_then(|v| v["disabled"].as_bool())
            .unwrap_or(false)
    }

    /// 解析主管单轮推理超时：优先读取服务端同步下来的 `driver_config.timeout_secs`（10..=3600s），
    /// 未配置时回退默认 600s（避免真实长推理被 180s 过早截断）。
    pub fn resolved_turn_timeout(&self) -> Duration {
        const DEFAULT_SECS: u64 = 600;
        const MIN_SECS: u64 = 10;
        const MAX_SECS: u64 = 3600;
        let configured = self.remote_supervisor_meta().and_then(|meta| {
            let v = meta
                .get("driver_config")
                .and_then(|dc| dc.get("timeout_secs"))
                .or_else(|| meta.get("timeout_secs"))?;
            v.as_u64()
                .or_else(|| v.as_i64().and_then(|n| (n > 0).then_some(n as u64)))
        });
        let secs = configured
            .unwrap_or(DEFAULT_SECS)
            .clamp(MIN_SECS, MAX_SECS);
        Duration::from_secs(secs)
    }

    pub fn cancel_delegation(&self, delegation_id: &str) -> bool {
        if let Some(tx) = self
            .active_delegation_cancels
            .lock()
            .unwrap()
            .remove(delegation_id)
        {
            let _ = tx.send(true);
            true
        } else {
            false
        }
    }

    pub fn tools(&self) -> Arc<LocalToolExecutor> {
        self.tools.lock().unwrap().clone().expect("tools initialized")
    }

    pub fn subscribe_remote_stream(&self, run_id: &str) {
        self.remote_stream_subs
            .lock()
            .unwrap()
            .insert(run_id.to_string());
    }

    pub fn unsubscribe_remote_stream(&self, run_id: &str) {
        self.remote_stream_subs.lock().unwrap().remove(run_id);
    }

    pub fn emit_local(&self, event: Value) {
        if let Some(cb) = self.callbacks.lock().unwrap().clone() {
            cb.on_local_event(event);
        }
    }

    pub fn emit_step(
        &self,
        conversation_id: &str,
        brain_run_id: &str,
        phase: &str,
        label: &str,
        detail: Option<String>,
        is_error: bool,
    ) {
        self.emit_step_ext(
            conversation_id,
            brain_run_id,
            phase,
            label,
            detail,
            is_error,
            None,
            None,
            true,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn emit_step_ext(
        &self,
        conversation_id: &str,
        brain_run_id: &str,
        phase: &str,
        label: &str,
        detail: Option<String>,
        is_error: bool,
        thinking_requested: Option<&str>,
        thinking_actual: Option<&str>,
        persist: bool,
    ) {
        let ts = Utc::now().timestamp_millis();
        let sup_id = self.supervisor_bot_id().unwrap_or_default();
        if persist && !brain_run_id.is_empty() && phase != "idle" && !label.trim().is_empty() {
            if let Ok(ev) = self.store.append_brain_event(
                brain_run_id,
                conversation_id,
                if is_error { "error" } else { "step" },
                &json!({ "phase": phase, "label": label, "detail": detail, "is_error": is_error, "ts": ts }),
            ) {
                self.emit_local(json!({
                    "type": "brain_event",
                    "run_id": brain_run_id,
                    "conversation_id": conversation_id,
                    "event": ev,
                }));
            }
        }
        let payload = json!({
            "type": "supervisor_step",
            "conversation_id": conversation_id,
            "supervisor_bot_id": sup_id,
            "run_id": brain_run_id,
            "phase": phase,
            "label": label,
            "detail": detail,
            "thinking_requested": thinking_requested,
            "thinking_actual": thinking_actual,
            "is_error": is_error,
            "ts": ts,
        });
        self.emit_local(payload.clone());
        if let Some(f) = self.bridge.lock().unwrap().on_remote_activity.clone() {
            f(json!({
                "type": "supervisor_activity",
                "conversation_id": conversation_id,
                "run_id": brain_run_id,
                "phase": phase,
                "label": label,
                "detail": detail,
                "thinking_requested": thinking_requested,
                "thinking_actual": thinking_actual,
                "is_error": is_error,
                "ts": ts,
            }));
        }
    }

    async fn notify_local_reply(&self, reply: PendingReply) {
        let mut ev = serde_json::to_value(&reply).unwrap_or_else(|_| json!({}));
        if let Some(obj) = ev.as_object_mut() {
            obj.insert("type".into(), json!("supervisor_local_reply"));
        }
        self.emit_local(ev);
        if reply.status == "ready" {
            let sync_fn = { self.bridge.lock().unwrap().on_sync_reply.clone() };
            if let Some(f) = sync_fn {
                f(reply).await;
            }
        }
    }

    async fn notify_approval_created(&self, appr: ApprovalRequest) {
        let view = approval_to_view(&appr, &self.host_id(), self.supervisor_bot_id().as_deref());
        self.emit_local(json!({
            "type": "approval_created",
            "conversation_id": appr.conversation_id,
            "approval": view,
        }));
        let sync_fn = { self.bridge.lock().unwrap().on_sync_approval.clone() };
        if let Some(f) = sync_fn {
            f(appr).await;
        }
    }

    async fn handle_worker_progress(&self, run_id: &str, kind: &str, summary: &str) {
        if let Ok(Some(run)) = self.store.get_subagent_run(run_id) {
            let seq = self.store.next_subagent_turn_seq(run_id).unwrap_or(1);
            let now = Utc::now().to_rfc3339();
            let turn = SubagentTurn {
                id: Uuid::new_v4().to_string(),
                session_id: run_id.to_string(),
                seq,
                role: "notice".into(),
                status: "done".into(),
                payload: json!({ "kind": kind, "text": summary }),
                created_at: now.clone(),
                updated_at: now,
            };
            let _ = self.store.upsert_subagent_turn(&turn);
            self.emit_local(json!({
                "type": "subagent_turn",
                "run_id": run_id,
                "turn": turn,
            }));
            self.emit_step(
                &run.conversation_id,
                run.brain_run_id.as_deref().unwrap_or(""),
                "subagent",
                &format!("{} · {}", run.identity_name, match kind {
                    "question" => "提问",
                    "blocker" => "阻塞",
                    _ => "进度",
                }),
                Some(summary.chars().take(120).collect()),
                kind == "blocker",
            );
        }
    }

    pub async fn invalidate_conversation(&self, conv_id: &str) {
        let custom = { self.custom_driver.lock().unwrap().clone() };
        if let Some(drv) = custom {
            drv.invalidate_session(conv_id).await;
        }
        let warm = { self.warm_driver.lock().unwrap().clone() };
        if let Some(drv) = warm {
            drv.invalidate_session(conv_id).await;
        }
        let direct = { self.direct_driver.lock().unwrap().clone() };
        if let Some(drv) = direct {
            drv.invalidate_session(conv_id).await;
        }
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    pub async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        let _ = self.wakeup_shutdown_tx.send(true);
        let worker_handles: Vec<tokio::task::JoinHandle<()>> = {
            let mut queues = self.wakeup_queues.lock().unwrap();
            queues.drain().map(|(_, entry)| entry.handle).collect()
        };
        // 先广播取消所有活跃主管/子代理/直连/委派任务，再等待 worker 与主管热池关闭，避免 3s 停机预算内漏杀子任务。
        let brain_cancels: Vec<watch::Sender<bool>> = self
            .active_brain_cancels
            .lock()
            .unwrap()
            .drain()
            .map(|(_, (_, tx))| tx)
            .collect();
        for tx in brain_cancels {
            let _ = tx.send(true);
        }
        let sub_cancels: Vec<watch::Sender<bool>> = self
            .active_subagent_cancels
            .lock()
            .unwrap()
            .drain()
            .map(|(_, tx)| tx)
            .collect();
        for tx in sub_cancels {
            let _ = tx.send(true);
        }
        let dir_cancels: Vec<watch::Sender<bool>> = self
            .active_direct_cancels
            .lock()
            .unwrap()
            .drain()
            .map(|(_, tx)| tx)
            .collect();
        for tx in dir_cancels {
            let _ = tx.send(true);
        }
        let del_cancels: Vec<watch::Sender<bool>> = self
            .active_delegation_cancels
            .lock()
            .unwrap()
            .drain()
            .map(|(_, tx)| tx)
            .collect();
        for tx in del_cancels {
            let _ = tx.send(true);
        }
        let _ = tokio::time::timeout(
            Duration::from_millis(1500),
            futures_util::future::join_all(worker_handles),
        )
        .await;
        self.pending_wakeup_ids.lock().unwrap().clear();
        let custom = { self.custom_driver.lock().unwrap().clone() };
        if let Some(drv) = custom {
            drv.shutdown().await;
        }
        let warm = { self.warm_driver.lock().unwrap().clone() };
        if let Some(drv) = warm {
            drv.shutdown().await;
        }
        let direct = { self.direct_driver.lock().unwrap().clone() };
        if let Some(drv) = direct {
            drv.shutdown().await;
        }
    }

    /// 异步触发一次主管唤醒（立即返回 `brain_run_id`）。
    /// 同一会话的唤醒通过每会话 FIFO 队列严格按提交顺序串行执行，避免 `tokio::spawn` 调度乱序。
    pub fn trigger_wakeup(self: &Arc<Self>, req: WakeupRequest) -> String {
        let brain_run_id = Uuid::new_v4().to_string();
        self.enqueue_wakeup(brain_run_id, req, None)
    }

    /// 异步触发一条已持久化到 `pending_wakeups` 的主管唤醒。
    /// 仅在本次执行实际完成后才会从 `pending_wakeups` 删除；若因停机未启动或被取消则保留待重启恢复。
    pub fn trigger_persisted_wakeup(
        self: &Arc<Self>,
        brain_run_id: String,
        req: WakeupRequest,
    ) -> String {
        let pending_id = brain_run_id.clone();
        self.enqueue_wakeup(brain_run_id, req, Some(pending_id))
    }

    /// 宿主启动时按 `(conversation_id, seq, created_at)` 顺序恢复尚未执行的持久唤醒任务。
    pub fn recover_pending_wakeups(self: &Arc<Self>) -> usize {
        if self.is_shutting_down() {
            return 0;
        }
        let items = match self.store.list_pending_wakeups() {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[supervisor] failed to list pending wakeups: {e}");
                return 0;
            }
        };
        let mut recovered = 0usize;
        for item in items {
            if self
                .store
                .is_wakeup_already_finalized(&item.id)
                .unwrap_or(false)
            {
                let _ = self.store.delete_pending_wakeup(&item.id);
                continue;
            }
            match serde_json::from_str::<WakeupRequest>(&item.request_json) {
                Ok(req) => {
                    let already_in_flight = {
                        self.pending_wakeup_ids.lock().unwrap().contains(&item.id)
                    };
                    if already_in_flight {
                        continue;
                    }
                    let id = item.id.clone();
                    self.enqueue_wakeup(id.clone(), req, Some(id));
                    recovered += 1;
                }
                Err(e) => {
                    eprintln!(
                        "[supervisor] dropping corrupt pending wakeup {}: {e}",
                        item.id
                    );
                    let _ = self.store.delete_pending_wakeup(&item.id);
                }
            }
        }
        recovered
    }

    fn enqueue_wakeup(
        self: &Arc<Self>,
        brain_run_id: String,
        req: WakeupRequest,
        pending_wakeup_id: Option<String>,
    ) -> String {
        let conv_id = req.conversation_id.clone();
        let mut queues = self.wakeup_queues.lock().unwrap();
        if self.is_shutting_down() {
            return brain_run_id;
        }
        if let Some(ref pid) = pending_wakeup_id {
            if !self.pending_wakeup_ids.lock().unwrap().insert(pid.clone()) {
                return brain_run_id;
            }
        }
        let needs_spawn = queues
            .get(&conv_id)
            .map(|entry| entry.tx.is_closed())
            .unwrap_or(true);
        if needs_spawn {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<QueuedWakeup>();
            let mut shutdown_rx = self.wakeup_shutdown_tx.subscribe();
            let eng = self.clone();
            let handle = tokio::spawn(async move {
                loop {
                    if eng.is_shutting_down() || *shutdown_rx.borrow() {
                        break;
                    }
                    let item = tokio::select! {
                        biased;
                        res = shutdown_rx.changed() => {
                            if res.is_err() || *shutdown_rx.borrow() {
                                break;
                            }
                            continue;
                        }
                        item = rx.recv() => item,
                    };
                    let Some(queued) = item else {
                        break;
                    };
                    if eng.is_shutting_down() || *shutdown_rx.borrow() {
                        break;
                    }
                    let _ = eng
                        .run_wakeup_with_id(queued.brain_run_id, queued.req)
                        .await;
                    if let Some(pid) = queued.pending_wakeup_id {
                        eng.pending_wakeup_ids.lock().unwrap().remove(&pid);
                    }
                }
            });
            queues.insert(conv_id.clone(), WakeupQueueEntry { tx, handle });
        }
        if let Some(entry) = queues.get(&conv_id) {
            if entry
                .tx
                .send(QueuedWakeup {
                    brain_run_id: brain_run_id.clone(),
                    req,
                    pending_wakeup_id: pending_wakeup_id.clone(),
                })
                .is_err()
            {
                if let Some(ref pid) = pending_wakeup_id {
                    self.pending_wakeup_ids.lock().unwrap().remove(pid);
                }
            }
        }
        brain_run_id
    }

    /// 同步等待一次主管唤醒完成（供单测与内部顺序执行调用）。
    pub async fn run_wakeup(self: &Arc<Self>, req: WakeupRequest) -> Result<BrainRun, String> {
        let brain_run_id = Uuid::new_v4().to_string();
        self.run_wakeup_with_id(brain_run_id, req).await
    }

    pub async fn run_wakeup_with_id(
        self: &Arc<Self>,
        brain_run_id: String,
        req: WakeupRequest,
    ) -> Result<BrainRun, String> {
        if self.is_shutting_down() {
            return Err("supervisor engine shutting down".into());
        }
        let conv_lock = {
            let mut map = self.conv_locks.lock().await;
            map.entry(req.conversation_id.clone())
                .or_insert_with(|| Arc::new(TokioMutex::new(())))
                .clone()
        };
        let _conv_guard = conv_lock.lock().await;
        if self.is_shutting_down() {
            return Err("supervisor engine shutting down".into());
        }
        if self
            .store
            .is_wakeup_already_finalized(&brain_run_id)
            .unwrap_or(false)
        {
            let _ = self.store.delete_pending_wakeup(&brain_run_id);
            if let Ok(Some(existing)) = self.store.get_brain_run(&brain_run_id) {
                return Ok(existing);
            }
            return Ok(BrainRun {
                id: brain_run_id,
                conversation_id: req.conversation_id,
                trigger_kind: req.trigger_kind,
                source_client_msg_id: (!req.source_client_msg_id.is_empty())
                    .then_some(req.source_client_msg_id),
                source_server_msg_id: req.source_server_msg_id,
                status: "completed".into(),
                resumed: false,
                model: String::new(),
                thinking_requested: String::new(),
                thinking_actual: String::new(),
                final_text: None,
                error_text: None,
                started_at: Utc::now().to_rfc3339(),
                finished_at: Some(Utc::now().to_rfc3339()),
            });
        }

        let mut cfg = self.store.config().unwrap_or_default();
        if let Some(ref ai_ctx) = req.ai_context {
            if let Some(ref m) = ai_ctx.model_override {
                if !m.trim().is_empty() {
                    cfg.model = m.trim().to_string();
                }
            }
            if let Some(ref tl) = ai_ctx.thinking_level {
                if !tl.trim().is_empty() {
                    cfg.thinking_level = tl.trim().to_string();
                }
            }
        }
        let now = Utc::now().to_rfc3339();
        let mut run = BrainRun {
            id: brain_run_id.clone(),
            conversation_id: req.conversation_id.clone(),
            trigger_kind: req.trigger_kind.clone(),
            source_client_msg_id: if req.source_client_msg_id.is_empty() {
                None
            } else {
                Some(req.source_client_msg_id.clone())
            },
            source_server_msg_id: req.source_server_msg_id.clone(),
            status: "running".into(),
            resumed: false,
            model: cfg.model.clone(),
            thinking_requested: cfg.thinking_level.clone(),
            thinking_actual: String::new(),
            final_text: None,
            error_text: None,
            started_at: now,
            finished_at: None,
        };
        let _ = self.store.upsert_brain_run(&run);
        self.emit_local(json!({ "type": "brain_run_upserted", "run": run }));
        self.emit_step(
            &req.conversation_id,
            &brain_run_id,
            "thinking",
            "正在思考…",
            None,
            false,
        );

        let is_chat_trigger = matches!(
            req.trigger_kind.as_str(),
            "chat_message" | "subagent_done" | "approval_resolved"
        );

        let is_builtin_api = cfg.driver_kind == "builtin_api";
        let agent = if is_builtin_api {
            LocalAgent {
                id: "builtin_api".into(),
                preset: "builtin_api".into(),
                name: "直连模型 API".into(),
                default_model: (!cfg.model.trim().is_empty()).then(|| cfg.model.clone()),
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            }
        } else {
            let a = match self.resolve_supervisor_agent(&cfg) {
                Ok(a) => a,
                Err(err) => {
                    return self
                        .finish_brain_error(run, &req, err, is_chat_trigger)
                        .await;
                }
            };
            if let Err(err) = self.check_agent_exec(&a, None) {
                return self
                    .finish_brain_error(run, &req, err, is_chat_trigger)
                    .await;
            }
            a
        };

        struct ActiveCancelGuard {
            engine: Arc<SupervisorEngine>,
            brain_run_id: String,
            delegation_id: Option<String>,
        }
        impl Drop for ActiveCancelGuard {
            fn drop(&mut self) {
                self.engine
                    .active_brain_cancels
                    .lock()
                    .unwrap()
                    .remove(&self.brain_run_id);
                if let Some(ref did) = self.delegation_id {
                    self.engine
                        .active_delegation_cancels
                        .lock()
                        .unwrap()
                        .remove(did);
                }
            }
        }

        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        self.active_brain_cancels.lock().unwrap().insert(
            brain_run_id.clone(),
            (req.conversation_id.clone(), cancel_tx.clone()),
        );
        let active_del_id = (req.trigger_kind == "delegation"
            && !req.source_client_msg_id.trim().is_empty())
        .then(|| req.source_client_msg_id.trim().to_string());
        if let Some(ref did) = active_del_id {
            self.active_delegation_cancels
                .lock()
                .unwrap()
                .insert(did.clone(), cancel_tx.clone());
        }
        let cancel_guard = ActiveCancelGuard {
            engine: self.clone(),
            brain_run_id: brain_run_id.clone(),
            delegation_id: active_del_id.clone(),
        };
        if self.is_shutting_down() {
            return Err("supervisor engine shutting down".into());
        }

        let recent_lines = self
            .fetch_recent_lines_cancellable(&req.conversation_id, 16, Some(&mut cancel_rx))
            .await;
        if self.is_shutting_down() {
            return Err("supervisor engine shutting down".into());
        }
        let cancelled_before_references = *cancel_rx.borrow();
        let resolved_refs = match req.ai_context.as_ref() {
            Some(ctx) if !ctx.referenced_message_ids.is_empty() && !cancelled_before_references => {
                let mut shutdown_rx = self.wakeup_shutdown_tx.subscribe();
                if self.is_shutting_down() || *shutdown_rx.borrow() {
                    return Err("supervisor engine shutting down".into());
                }
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => return Err("supervisor engine shutting down".into()),
                    _ = cancel_rx.changed() => HashMap::new(),
                    refs = self.resolve_referenced_messages(
                        &req.conversation_id, &ctx.referenced_message_ids,
                    ) => refs,
                }
            }
            _ => HashMap::new(),
        };
        let cold_prompt =
            self.build_cold_prompt_with_refs(&cfg, &req, &recent_lines, &resolved_refs);
        let warm_prompt = self.build_warm_prompt_with_refs(&req, &resolved_refs);
        let initial_context = if is_builtin_api {
            self.build_direct_initial_context(&req, &recent_lines)
        } else {
            None
        };
        let tool_ctx = ToolCallContext {
            brain_run_id: brain_run_id.clone(),
            conversation_id: req.conversation_id.clone(),
            conv_type: req.conv_type.clone(),
            source_client_msg_id: req.source_client_msg_id.clone(),
            source_server_msg_id: req.source_server_msg_id.clone(),
            requester_user_id: req.requester_user_id.clone(),
            requester_host_role: req.requester_host_role.clone(),
            trigger_kind: req.trigger_kind.clone(),
            host_id: self.host_id(),
            attachments: req.attachments.clone(),
            ai_context: req.ai_context.clone(),
        };

        let (sink_tx, mut sink_rx) = mpsc::channel::<Value>(128);
        let eng_ev = self.clone();
        let ev_conv = req.conversation_id.clone();
        let ev_run = brain_run_id.clone();
        let ev_task = tokio::spawn(async move {
            let mut last_thought_push = Instant::now() - Duration::from_secs(10);
            let mut thought_buf = String::new();
            let mut active_req_thinking: Option<String> = None;
            let mut active_act_thinking: Option<String> = None;
            let mut saw_resumed = false;
            while let Some(ev) = sink_rx.recv().await {
                let kind = ev["kind"].as_str().unwrap_or("");
                match kind {
                    "warm_resume" => {
                        saw_resumed = true;
                    }
                    "direct_api_start" => {
                        saw_resumed = false;
                        let m = ev["model"].as_str().unwrap_or("API");
                        eng_ev.emit_step_ext(
                            &ev_conv,
                            &ev_run,
                            "thinking",
                            &format!("正在调用直连模型 ({m})…"),
                            None,
                            false,
                            active_req_thinking.as_deref(),
                            active_act_thinking.as_deref(),
                            false,
                        );
                    }
                    "text_delta" => {
                        let chunk = ev["text"].as_str().unwrap_or("");
                        if !chunk.is_empty() && last_thought_push.elapsed() >= Duration::from_millis(800) {
                            last_thought_push = Instant::now();
                            let snippet: String = chunk.trim().chars().take(60).collect();
                            if !snippet.is_empty() {
                                eng_ev.emit_step_ext(
                                    &ev_conv,
                                    &ev_run,
                                    "reply",
                                    "正在生成回复…",
                                    Some(snippet),
                                    false,
                                    active_req_thinking.as_deref(),
                                    active_act_thinking.as_deref(),
                                    false,
                                );
                            }
                        }
                    }
                    "tool_call" => {
                        let tname = ev["tool_name"].as_str().unwrap_or("tool");
                        eng_ev.emit_step_ext(
                            &ev_conv,
                            &ev_run,
                            "tool",
                            &format!("准备调用工具：{tname}"),
                            None,
                            false,
                            active_req_thinking.as_deref(),
                            active_act_thinking.as_deref(),
                            false,
                        );
                    }
                    "cold_start" => {
                        saw_resumed = false;
                        let ag_name = ev["agent_name"].as_str().unwrap_or("主管");
                        eng_ev.emit_step_ext(
                            &ev_conv,
                            &ev_run,
                            "starting",
                            &format!("正在冷启动 {ag_name} 进程…"),
                            None,
                            false,
                            active_req_thinking.as_deref(),
                            active_act_thinking.as_deref(),
                            true,
                        );
                    }
                    "thinking_delta" | "thought_delta" => {
                        let chunk = ev["text"]
                            .as_str()
                            .or_else(|| ev["delta"].as_str())
                            .unwrap_or("");
                        if !chunk.trim().is_empty() {
                            let _ = eng_ev.store.append_brain_event(
                                &ev_run,
                                &ev_conv,
                                "thought",
                                &json!({ "text": chunk }),
                            );
                        }
                        if !chunk.is_empty() {
                            thought_buf.push_str(chunk);
                            if thought_buf.len() > 1600 {
                                let keep_from = thought_buf
                                    .char_indices()
                                    .rev()
                                    .nth(240)
                                    .map(|(i, _)| i)
                                    .unwrap_or(0);
                                thought_buf.drain(..keep_from);
                            }
                            if last_thought_push.elapsed() >= Duration::from_secs(4) {
                                let snippet = thought_buf
                                    .lines()
                                    .rev()
                                    .map(str::trim)
                                    .find(|l| !l.is_empty())
                                    .map(|l| l.chars().take(60).collect::<String>());
                                if let Some(s) = snippet {
                                    last_thought_push = Instant::now();
                                    eng_ev.emit_step_ext(
                                        &ev_conv,
                                        &ev_run,
                                        "thinking",
                                        "正在思考…",
                                        Some(s),
                                        false,
                                        active_req_thinking.as_deref(),
                                        active_act_thinking.as_deref(),
                                        false,
                                    );
                                }
                            }
                        }
                    }
                    "tool_blocked" => {
                        let tname = ev["tool_name"].as_str().unwrap_or("unknown");
                        let count = ev["count"].as_u64().unwrap_or(1);
                        let max = ev["max"].as_u64().unwrap_or(5);
                        let prefix = if ev["native"].as_bool() == Some(true) {
                            "已拒绝原生工具（等待主管改用子代理）"
                        } else {
                            "已拦截未授权工具"
                        };
                        eng_ev.emit_step_ext(
                            &ev_conv,
                            &ev_run,
                            "guard",
                            &format!("{prefix}: {tname}"),
                            Some(format!("{count}/{max}")),
                            false,
                            active_req_thinking.as_deref(),
                            active_act_thinking.as_deref(),
                            true,
                        );
                    }
                    "policy_violation" => {
                        let msg = ev["error"].as_str().unwrap_or("策略拦截");
                        eng_ev.emit_step(&ev_conv, &ev_run, "error", "工具策略拦截", Some(msg.into()), true);
                    }
                    "warm_retry" => {
                        eng_ev.emit_step(
                            &ev_conv,
                            &ev_run,
                            "thinking",
                            "热会话重启，正在恢复上下文…",
                            None,
                            false,
                        );
                    }
                    "thinking_applied" => {
                        let req_l = ev["requested"].as_str().unwrap_or("").trim();
                        let act_l = ev["actual"].as_str().unwrap_or("").trim();
                        if !req_l.is_empty() {
                            active_req_thinking = Some(req_l.to_string());
                        }
                        if !act_l.is_empty() {
                            active_act_thinking = Some(act_l.to_string());
                        }
                        if ev["downgraded"].as_bool() == Some(true) {
                            eng_ev.emit_step_ext(
                                &ev_conv,
                                &ev_run,
                                "notice",
                                &format!("思考档位已降级: {req_l} → {act_l}"),
                                None,
                                false,
                                active_req_thinking.as_deref(),
                                active_act_thinking.as_deref(),
                                true,
                            );
                        } else if !req_l.is_empty() || !act_l.is_empty() {
                            eng_ev.emit_step_ext(
                                &ev_conv,
                                &ev_run,
                                "thinking",
                                "正在思考…",
                                None,
                                false,
                                active_req_thinking.as_deref(),
                                active_act_thinking.as_deref(),
                                false,
                            );
                        }
                    }
                    _ => {}
                }
            }
            saw_resumed
        });

        let driver_res = if self.is_shutting_down() {
            drop(sink_tx);
            let _ = ev_task.await;
            return Err("supervisor engine shutting down".into());
        } else if *cancel_rx.borrow() {
            drop(sink_tx);
            Ok(DriverTurnOutput {
                final_text: String::new(),
                resumed: false,
                model: run.model.clone(),
                thinking_requested: run.thinking_requested.clone(),
                thinking_actual: String::new(),
                blocked_tools: Vec::new(),
                cancelled: true,
            })
        } else {
            let drv = self.select_driver(&cfg)?;
            let turn_timeout = if is_builtin_api {
                Duration::from_secs(cfg.resolve_builtin_api().timeout_secs)
            } else {
                self.resolved_turn_timeout()
            };
            drv.execute_turn(
                DriverTurnInput {
                    brain_run_id: brain_run_id.clone(),
                    conversation_id: req.conversation_id.clone(),
                    cold_prompt,
                    warm_prompt,
                    attachments: req.attachments.clone(),
                    initial_context,
                    agent,
                    config: cfg,
                    tool_ctx,
                    turn_timeout,
                },
                sink_tx,
                cancel_rx,
            )
            .await
        };
        let ev_resumed = ev_task.await.unwrap_or(false);
        drop(cancel_guard);

        match driver_res {
            Ok(out) => {
                run.status = if out.cancelled { "cancelled" } else { "completed" }.into();
                run.resumed = out.resumed;
                run.model = out.model;
                run.thinking_requested = out.thinking_requested;
                run.thinking_actual = out.thinking_actual;
                let trimmed = out.final_text.trim().to_string();
                run.final_text = (!trimmed.is_empty()).then(|| trimmed.clone());
                run.finished_at = Some(Utc::now().to_rfc3339());
                // ADR-003 自动兜底：聊天/子代理完成触发且未显式 post_message -> 自动分块并与 brain_run/pending_wakeups 清理原子落库
                let tools = self.tools();
                let mut auto_replies = Vec::new();
                if is_chat_trigger && !out.cancelled && !tools.posted_to_source_conv(&brain_run_id)
                {
                    let mut ref_ids = tools.dispatched_run_ids(&brain_run_id);
                    for rid in &req.extra_subagent_refs {
                        if !ref_ids.contains(rid) {
                            ref_ids.push(rid.clone());
                        }
                    }
                    let fallback_text = if !trimmed.is_empty() {
                        trimmed.clone()
                    } else if !ref_ids.is_empty() {
                        "已派发子代理执行，你可以在右侧「子代理」栏查看实时进度，完成后我会自动整理汇报。".into()
                    } else {
                        String::new()
                    };
                    if !fallback_text.is_empty() {
                        auto_replies = self.build_auto_replies(
                            &req,
                            &brain_run_id,
                            "sup-auto",
                            &fallback_text,
                            &ref_ids,
                        );
                    }
                }
                let delete_pending_wakeup = !out.cancelled || !self.is_shutting_down();
                let inserted_reply_indices = match self
                    .commit_finalization_with_retry(
                        &run,
                        (!trimmed.is_empty()).then_some(trimmed.as_str()),
                        &mut auto_replies,
                        delete_pending_wakeup,
                    )
                    .await
                {
                    Ok(indices) => indices,
                    Err(e) => {
                        eprintln!(
                            "[supervisor] failed to commit terminal brain_run {}: {}",
                            run.id, e
                        );
                        return Err(format!("持久化主管终态失败：{e}"));
                    }
                };
                self.emit_local(json!({ "type": "brain_run_upserted", "run": run }));
                for idx in inserted_reply_indices {
                    if let Some(reply) = auto_replies.get(idx).cloned() {
                        self.notify_local_reply(reply).await;
                    }
                }
                if let Some(ref did) = active_del_id {
                    if !out.cancelled {
                        let cb = { self.bridge.lock().unwrap().on_delegation_done.clone() };
                        if let Some(f) = cb {
                            let summary = (!trimmed.is_empty()).then(|| trimmed.clone());
                            f(did.clone(), "completed".into(), summary, None).await;
                        }
                    }
                }
                self.emit_step(&req.conversation_id, &brain_run_id, "idle", "", None, false);
                Ok(run)
            }
            Err(err) => {
                run.resumed = ev_resumed;
                self.finish_brain_error(run, &req, err, is_chat_trigger)
                    .await
            }
        }
    }

    async fn finish_brain_error(
        &self,
        mut run: BrainRun,
        req: &WakeupRequest,
        err: String,
        emit_visible_reply: bool,
    ) -> Result<BrainRun, String> {
        run.status = "failed".into();
        run.error_text = Some(err.clone());
        run.finished_at = Some(Utc::now().to_rfc3339());
        let mut err_replies = if emit_visible_reply && !self.tools().posted_to_source_conv(&run.id)
        {
            let text = format!("⚠️ 主管执行失败：{err}");
            self.build_auto_replies(req, &run.id, "sup-err", &text, &req.extra_subagent_refs)
        } else {
            Vec::new()
        };
        let delete_pending_wakeup = !self.is_shutting_down();
        let inserted_reply_indices = match self
            .commit_finalization_with_retry(
                &run,
                None,
                &mut err_replies,
                delete_pending_wakeup,
            )
            .await
        {
            Ok(indices) => indices,
            Err(commit_err) => {
                eprintln!(
                    "[supervisor] failed to commit terminal error for brain_run {}: {}",
                    run.id, commit_err
                );
                return Err(format!("{err}（持久化主管终态失败：{commit_err}）"));
            }
        };
        self.emit_local(json!({ "type": "brain_run_upserted", "run": run }));
        self.emit_step(
            &req.conversation_id,
            &run.id,
            "error",
            "执行失败",
            Some(err.clone()),
            true,
        );
        for idx in inserted_reply_indices {
            if let Some(reply) = err_replies.get(idx).cloned() {
                self.notify_local_reply(reply).await;
            }
        }
        if req.trigger_kind == "delegation" && !req.source_client_msg_id.trim().is_empty() {
            let cb = { self.bridge.lock().unwrap().on_delegation_done.clone() };
            if let Some(f) = cb {
                f(
                    req.source_client_msg_id.trim().to_string(),
                    "failed".into(),
                    None,
                    Some(err.clone()),
                )
                .await;
            }
        }
        Err(err)
    }

    fn build_auto_replies(
        &self,
        req: &WakeupRequest,
        brain_run_id: &str,
        prefix: &str,
        text: &str,
        ref_ids: &[String],
    ) -> Vec<PendingReply> {
        let host_id = self.host_id();
        let mut refs = Vec::new();
        for rid in ref_ids.iter().take(20) {
            if let Ok(Some(r)) = self.store.get_subagent_run(rid) {
                refs.push(r.to_ref(&host_id));
            }
        }
        let chunks = split_message_chunks(text, MAX_MESSAGE_CHARS, MAX_MESSAGE_CHUNKS);
        let waiting_echo =
            !req.source_client_msg_id.is_empty() && req.source_server_msg_id.is_none();
        let last_idx = chunks.len().saturating_sub(1);
        let now = Utc::now().to_rfc3339();
        let mut out = Vec::with_capacity(chunks.len());
        for (idx, chunk) in chunks.into_iter().enumerate() {
            out.push(PendingReply {
                id: Uuid::new_v4().to_string(),
                conversation_id: req.conversation_id.clone(),
                brain_run_id: (!brain_run_id.is_empty()).then(|| brain_run_id.to_string()),
                source_client_msg_id: req.source_client_msg_id.clone(),
                reply_to_server_msg_id: if idx == 0 {
                    req.source_server_msg_id
                        .clone()
                        .or_else(|| req.reply_to_id.clone())
                } else {
                    None
                },
                server_msg_id: None,
                reply_client_msg_id: format!("{prefix}-{brain_run_id}-{idx}"),
                content: chunk,
                subagent_refs: if idx == last_idx && !refs.is_empty() {
                    Value::Array(refs.clone())
                } else {
                    Value::Null
                },
                attachment_path: None,
                attachment_name: None,
                attachment_mime: None,
                attachment_id: None,
                status: if waiting_echo {
                    "waiting_echo".into()
                } else {
                    "ready".into()
                },
                error_text: None,
                attempts: 0,
                created_at: now.clone(),
                updated_at: now.clone(),
            });
        }
        out
    }

    fn resolve_supervisor_agent(&self, cfg: &SupervisorLocalConfig) -> Result<LocalAgent, String> {
        if let Some(aid) = cfg.agent_id.as_deref().filter(|s| !s.trim().is_empty()) {
            if let Some(a) = self.store.get_agent(aid)? {
                return Ok(a);
            }
            return Err(format!("主管配置的 Agent ({aid}) 不存在，请在主管设置中重新选择"));
        }
        let agents = self.store.list_agents()?;
        agents
            .into_iter()
            .find(|a| a.supports_supervisor && a.supports_mcp)
            .ok_or_else(|| "尚未配置支持 MCP 的主管 Agent，请先在「主管设置」中配置".into())
    }

    #[cfg(test)]
    async fn fetch_recent_lines(&self, conv_id: &str, limit: usize) -> Vec<String> {
        self.fetch_recent_lines_cancellable(conv_id, limit, None)
            .await
    }

    async fn fetch_recent_lines_cancellable(
        &self,
        conv_id: &str,
        limit: usize,
        mut cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Vec<String> {
        if self.is_shutting_down() {
            return Vec::new();
        }
        if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
            return Vec::new();
        }
        let fetch_fn = { self.bridge.lock().unwrap().fetch_recent.clone() };
        if let Some(f) = fetch_fn {
            let mut shutdown_rx = self.wakeup_shutdown_tx.subscribe();
            if self.is_shutting_down() || *shutdown_rx.borrow() {
                return Vec::new();
            }
            let fetched = match cancel_rx.as_deref_mut() {
                Some(crx) => {
                    tokio::select! {
                        biased;
                        res = shutdown_rx.changed() => {
                            if res.is_err() || *shutdown_rx.borrow() || self.is_shutting_down() {
                                return Vec::new();
                            }
                            None
                        }
                        res = crx.changed() => {
                            if res.is_err() || *crx.borrow() {
                                return Vec::new();
                            }
                            None
                        }
                        items = f(conv_id.to_string(), limit) => items,
                    }
                }
                None => {
                    tokio::select! {
                        biased;
                        res = shutdown_rx.changed() => {
                            if res.is_err() || *shutdown_rx.borrow() || self.is_shutting_down() {
                                return Vec::new();
                            }
                            None
                        }
                        items = f(conv_id.to_string(), limit) => items,
                    }
                }
            };
            if let Some(items) = fetched {
                return items
                    .into_iter()
                    .filter_map(|m| {
                        let sender = m["sender_name"]
                            .as_str()
                            .or_else(|| m["sender_username"].as_str())
                            .unwrap_or("用户");
                        let content = m["content"].as_str().unwrap_or("").trim();
                        let att_label = m.get("attachment").and_then(Value::as_object).map(|a| {
                            let fname = a.get("file_name").and_then(Value::as_str).unwrap_or("");
                            let mime = a.get("mime").and_then(Value::as_str).unwrap_or("");
                            let dur = a.get("duration_ms").and_then(Value::as_i64).map(|d| d as i32);
                            crate::media::format_attachment_label(fname, mime, dur)
                        });
                        if content.is_empty() && att_label.is_none() {
                            return None;
                        }
                        let quote_prefix = m
                            .get("reply_to_preview")
                            .and_then(Value::as_object)
                            .map(|q| {
                                let qs = q.get("sender_name").and_then(Value::as_str).unwrap_or("用户");
                                let deleted = q.get("deleted").and_then(Value::as_bool).unwrap_or(false);
                                if deleted {
                                    format!("[回复 {qs}: (已撤回)] ")
                                } else {
                                    let ex: String = q
                                        .get("excerpt")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .chars()
                                        .take(80)
                                        .collect();
                                    format!("[回复 {qs}: \"{ex}\"] ")
                                }
                            })
                            .unwrap_or_default();
                        let body = match (att_label, content.is_empty()) {
                            (Some(lbl), true) => lbl,
                            (Some(lbl), false) => {
                                format!("{lbl} {}", content.chars().take(400).collect::<String>())
                            }
                            (None, _) => content.chars().take(400).collect::<String>(),
                        };
                        Some(format!("- {sender}: {quote_prefix}{body}"))
                    })
                    .collect();
            }
        }
        if self.is_shutting_down() || cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
            return Vec::new();
        }
        self.store
            .list_cached_messages(conv_id, limit)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|m| {
                let content = m.content.trim();
                let att_label = m.attachment.as_ref().map(|a| {
                    crate::media::format_attachment_label(&a.file_name, &a.mime, a.duration_ms)
                });
                if content.is_empty() && att_label.is_none() {
                    return None;
                }
                let quote_prefix = m
                    .reply_to_preview
                    .as_ref()
                    .map(|q| {
                        if q.deleted {
                            format!("[回复 {}: (已撤回)] ", q.sender_name)
                        } else {
                            let ex: String = q.excerpt.chars().take(80).collect();
                            format!("[回复 {}: \"{ex}\"] ", q.sender_name)
                        }
                    })
                    .unwrap_or_default();
                let body = match (att_label, content.is_empty()) {
                    (Some(lbl), true) => lbl,
                    (Some(lbl), false) => {
                        format!("{lbl} {}", content.chars().take(400).collect::<String>())
                    }
                    (None, _) => content.chars().take(400).collect::<String>(),
                };
                Some(format!("- {}: {quote_prefix}{body}", m.sender_name))
            })
            .collect()
    }

    fn build_direct_initial_context(
        &self,
        req: &WakeupRequest,
        recent_lines: &[String],
    ) -> Option<String> {
        let mut s = String::new();
        let can_view = req
            .requester_host_role
            .as_deref()
            .is_some_and(|r| matches!(r, "owner" | "operator" | "viewer"));
        let projects = self.store.list_projects().unwrap_or_default();
        if !projects.is_empty() {
            s.push_str("## 常用/已登记项目\n");
            for p in projects.iter().take(20) {
                let fav = if p.is_favorite { "★ " } else { "" };
                let path = if can_view { p.path.as_str() } else { "[redacted]" };
                s.push_str(&format!("- {fav}{} ({path}) id={}\n", p.name, p.id));
            }
            s.push('\n');
        }
        if can_view {
            let active = self
                .store
                .list_active_subagent_runs(Some(&req.conversation_id))
                .unwrap_or_default();
            if !active.is_empty() {
                s.push_str("## 当前活跃子代理\n");
                for r in active {
                    s.push_str(&format!(
                        "- run_id={} [{}] {} @ {} ({})\n",
                        r.id, r.status, r.identity_name, r.project_name, r.title
                    ));
                }
                s.push('\n');
            }
        }
        if !recent_lines.is_empty() {
            s.push_str("## 最近会话消息\n");
            for line in recent_lines {
                s.push_str(line);
                s.push('\n');
            }
            s.push('\n');
        }
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    async fn resolve_referenced_messages(
        &self,
        conv_id: &str,
        ids: &[String],
    ) -> HashMap<String, (String, String)> {
        let mut out: HashMap<String, (String, String)> = HashMap::new();
        if ids.is_empty() {
            return out;
        }
        let fetch_fn = { self.bridge.lock().unwrap().fetch_messages_by_ids.clone() };
        if let Some(f) = fetch_fn {
            if let Some(items) = f(conv_id.to_string(), ids.to_vec()).await {
                for m in items {
                    if !m["deleted_at"].is_null() {
                        continue;
                    }
                    let Some(id) = m["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    let sender = m["sender_name"]
                        .as_str()
                        .or_else(|| m["sender_username"].as_str())
                        .unwrap_or("用户")
                        .to_string();
                    let content = m["content"].as_str().unwrap_or("").trim().to_string();
                    if !content.is_empty() {
                        out.insert(id.to_string(), (sender, content));
                    }
                }
            }
        }
        if ids.iter().any(|id| !out.contains_key(id)) {
            let cached = self
                .store
                .list_cached_messages(conv_id, 200)
                .unwrap_or_default();
            for cm in cached {
                if !out.contains_key(&cm.id) && !cm.content.trim().is_empty() {
                    out.insert(cm.id, (cm.sender_name, cm.content));
                }
            }
        }
        out
    }

    #[allow(dead_code)]
    fn build_cold_prompt(
        &self,
        cfg: &SupervisorLocalConfig,
        req: &WakeupRequest,
        recent_lines: &[String],
    ) -> String {
        self.build_cold_prompt_with_refs(cfg, req, recent_lines, &HashMap::new())
    }

    fn build_cold_prompt_with_refs(
        &self,
        cfg: &SupervisorLocalConfig,
        req: &WakeupRequest,
        recent_lines: &[String],
        resolved_refs: &HashMap<String, (String, String)>,
    ) -> String {
        let mut s = String::new();
        s.push_str("你是本机「机器主管 (Machine Supervisor)」，运行在用户的宿主机上，通过 `chat-supervisor` MCP 工具协调本地子代理完成任务并向用户简洁汇报。\n");
        s.push_str("【严格规则】\n");
        s.push_str("1. 你只能调用 `chat-supervisor` 提供的 MCP 工具（如 `list_capabilities`、`list_identities`、`find_projects`、`dispatch_subagent`、`followup_subagent`、`get_subagent`、`read_subagent_output`、`read_subagent_diff`、`cancel_subagent`、`post_message`、`request_approval`、`schedule_wakeup`、`delegate_supervisor`）。\n");
        s.push_str("2. 禁止直接读写文件、执行 shell/终端命令，或调用未授权的第三方 MCP 工具；若某个外部工具被拒绝，请立刻改用 `chat-supervisor` 工具或直接回复用户，切勿反复重试。\n");
        s.push_str("3. 派发子代理前，请先调用 `list_identities` 查询最新的子代理身份、各身份按主备顺序绑定的模型档位与偏好描述，并用 `find_projects` 确认项目路径。选路规则：用户点名了某档位时优先传 `profile_name`/`profile_id`；若某档位的 `preference` 偏好描述匹配当前任务类型（例如后端/前端/快速排查），按偏好传入对应 `profile_name`；无偏好或不确定时不传，由宿主按从上到下顺序自动主备容灾；若用户明确禁止切备，传 `no_fallback: true`。传入身份时不要传裸 `agent_id`/`model`/`thinking_level`。子代理是异步运行的：派发后立即简短告知用户正在执行，等子代理完成自动唤醒你后再整理最终结果，不要忙等轮询。\n");
        s.push_str("4. 用 `post_message` 回复用户（若引用子代理请传入 `subagent_run_ids`）；也可以直接输出最终回复文本。\n\n");

        if !cfg.profile_md.trim().is_empty() {
            s.push_str("## 主管说明 (HOST.md)\n");
            s.push_str(cfg.profile_md.trim());
            s.push_str("\n\n");
        }

        let can_view = req
            .requester_host_role
            .as_deref()
            .is_some_and(|r| matches!(r, "owner" | "operator" | "viewer"));
        let projects = self.store.list_projects().unwrap_or_default();
        if !projects.is_empty() {
            s.push_str("## 常用/已登记项目\n");
            for p in projects.iter().take(20) {
                let fav = if p.is_favorite { "★ " } else { "" };
                let path = if can_view { p.path.as_str() } else { "[redacted]" };
                s.push_str(&format!("- {fav}{} ({path}) id={}\n", p.name, p.id));
            }
            s.push('\n');
        }
        if can_view {
            let active = self
                .store
                .list_active_subagent_runs(Some(&req.conversation_id))
                .unwrap_or_default();
            if !active.is_empty() {
                s.push_str("## 当前活跃子代理\n");
                for r in active {
                    s.push_str(&format!(
                        "- run_id={} [{}] {} @ {} ({})\n",
                        r.id, r.status, r.identity_name, r.project_name, r.title
                    ));
                }
                s.push('\n');
            }
        }
        if !recent_lines.is_empty() {
            s.push_str("## 最近会话消息\n");
            for line in recent_lines {
                s.push_str(line);
                s.push('\n');
            }
            s.push('\n');
        }
        s.push_str(&self.build_warm_prompt_with_refs(req, resolved_refs));
        s
    }

    #[allow(dead_code)]
    fn build_warm_prompt(&self, req: &WakeupRequest) -> String {
        self.build_warm_prompt_with_refs(req, &HashMap::new())
    }

    fn build_warm_prompt_with_refs(
        &self,
        req: &WakeupRequest,
        resolved_refs: &HashMap<String, (String, String)>,
    ) -> String {
        let mut base = match req.trigger_kind.as_str() {
            "subagent_done" => format!("## 子代理完成事件\n{}\n请整理简洁准确的中文结论回复用户（带上相关 `subagent_run_ids`）。", req.content),
            "approval_resolved" => format!("## 审批结果事件\n{}", req.content),
            "cron" => format!("## 定时唤醒\n{}\n（若无需打扰用户可保持静默，不调用 post_message。）", req.content),
            "delegation" => format!("## 跨机委派任务\n{}", req.content),
            _ => {
                let mut section = format!("## 新消息（{} / {}）\n", req.requester_name, req.conv_type);
                if let Some(ref q) = req.reply_to_preview {
                    if q.deleted {
                        section.push_str(&format!("> 引用回复 {}：（原消息已撤回）\n", q.sender_name));
                    } else {
                        let ex: String = q.excerpt.chars().take(200).collect();
                        section.push_str(&format!("> 引用回复 {}：{ex}\n", q.sender_name));
                    }
                }
                if !req.attachments.is_empty() {
                    section.push_str("### 附带文件\n");
                    for att in &req.attachments {
                        let lbl = crate::media::format_attachment_label(
                            &att.file_name,
                            &att.mime,
                            att.duration_ms,
                        );
                        if let Some(ref lp) = att.local_path {
                            section.push_str(&format!(
                                "- {lbl} (mime={}, size={}B, local_path={lp})\n",
                                att.mime, att.size
                            ));
                        } else {
                            section.push_str(&format!(
                                "- {lbl} (mime={}, size={}B, 未能下载到本地)\n",
                                att.mime, att.size
                            ));
                        }
                    }
                }
                if req.content.trim().is_empty() && !req.attachments.is_empty() {
                    section.push_str("（用户发送了附件，无附加文字）");
                } else {
                    section.push_str(&req.content);
                }
                section
            }
        };
        if let Some(ref ai_ctx) = req.ai_context {
            let mut ctx_lines = Vec::new();
            if let Some(ref pid) = ai_ctx.project_id {
                let pname = self
                    .store
                    .get_project(pid)
                    .ok()
                    .flatten()
                    .map(|p| p.name)
                    .or_else(|| ai_ctx.project_name.clone())
                    .unwrap_or_else(|| pid.clone());
                ctx_lines.push(format!("- 目标项目: {pname} (project_id={pid})"));
            } else if let Some(ref pname) = ai_ctx.project_name {
                ctx_lines.push(format!("- 目标项目: {pname}"));
            }
            if let Some(ref iid) = ai_ctx.identity_id {
                let iname = self
                    .store
                    .get_identity(iid)
                    .ok()
                    .flatten()
                    .map(|i| i.name)
                    .or_else(|| ai_ctx.identity_name.clone())
                    .unwrap_or_else(|| iid.clone());
                ctx_lines.push(format!("- 指定子代理身份: {iname} (identity_id={iid})"));
            } else if let Some(ref iname) = ai_ctx.identity_name {
                ctx_lines.push(format!("- 指定子代理身份: {iname}"));
            }
            if let Some(ref m) = ai_ctx.model_override {
                ctx_lines.push(format!("- 模型覆写: {m}"));
            }
            if let Some(ref tl) = ai_ctx.thinking_level {
                ctx_lines.push(format!("- 思考档位: {tl}"));
            }
            if let Some(ref pp) = ai_ctx.permission_policy {
                ctx_lines.push(format!("- 权限策略: {pp}"));
            }
            if !ai_ctx.referenced_message_ids.is_empty() {
                let need_cache = ai_ctx
                    .referenced_message_ids
                    .iter()
                    .any(|mid| !resolved_refs.contains_key(mid));
                let cached = if need_cache {
                    self.store
                        .list_cached_messages(&req.conversation_id, 200)
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                let by_id: HashMap<&str, _> =
                    cached.iter().map(|m| (m.id.as_str(), m)).collect();
                ctx_lines.push(format!(
                    "- 引用消息 ({} 条):",
                    ai_ctx.referenced_message_ids.len()
                ));
                for mid in &ai_ctx.referenced_message_ids {
                    if let Some((sender_name, content)) = resolved_refs.get(mid.as_str()) {
                        let snippet: String = content.chars().take(400).collect();
                        ctx_lines.push(format!("  * [{}] {}: {}", mid, sender_name, snippet));
                    } else if let Some(cm) = by_id.get(mid.as_str()) {
                        let snippet: String = cm.content.chars().take(400).collect();
                        ctx_lines.push(format!("  * [{}] {}: {}", mid, cm.sender_name, snippet));
                    } else {
                        ctx_lines.push(format!("  * message_id={mid}"));
                    }
                }
            }
            if !ctx_lines.is_empty() {
                base.push_str("\n\n## 用户指定的执行上下文（请优先遵守）\n");
                base.push_str(&ctx_lines.join("\n"));
            }
        }
        if self.store.identities_stale_for(&req.conversation_id) {
            base.push_str("\n\n（提示：本机子代理身份或模型档位配置已更新，派发前请重新调用 `list_identities` 获取最新配置。）");
        }
        base
    }

    async fn spawn_subagent_from_tool(
        self: &Arc<Self>,
        ctx: ToolCallContext,
        args: Value,
    ) -> Result<Value, String> {
        let prompt = args["prompt"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "缺少 prompt".to_string())?
            .to_string();

        // 1. 解析身份（按 identity_id 或 identity_name；仅当两者都未显式传入时回退到用户勾选的 ai_context）
        let explicit_identity_id = args["identity_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let explicit_identity_name = args["identity_name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let (req_identity_id, req_identity_name) =
            if explicit_identity_id.is_some() || explicit_identity_name.is_some() {
                (explicit_identity_id, explicit_identity_name)
            } else {
                let ctx_id = ctx
                    .ai_context
                    .as_ref()
                    .and_then(|c| c.identity_id.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let ctx_name = if ctx_id.is_some() {
                    None
                } else {
                    ctx.ai_context
                        .as_ref()
                        .and_then(|c| c.identity_name.as_deref())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                };
                (ctx_id, ctx_name)
            };
        let identity: Option<SubagentIdentity> = if let Some(iid) = req_identity_id {
            match self.store.get_identity(iid)? {
                Some(it) => {
                    if let Some(iname) = req_identity_name {
                        if !it.name.trim().eq_ignore_ascii_case(iname) {
                            return Err(format!(
                                "identity_id `{iid}` 对应的身份是「{}」，与 identity_name `{iname}` 不一致",
                                it.name
                            ));
                        }
                    }
                    Some(it)
                }
                None => {
                    let avail = format_available_identities(&self.store)?;
                    return Err(format!(
                        "未找到子代理身份 id=`{iid}`。当前可用身份：{avail}（请先调用 list_identities 查询）"
                    ));
                }
            }
        } else if let Some(iname) = req_identity_name {
            match self.store.find_identity_by_name(iname)? {
                Some(it) => Some(it),
                None => {
                    let avail = format_available_identities(&self.store)?;
                    return Err(format!(
                        "未找到子代理身份 `{iname}`。当前可用身份：{avail}（请先调用 list_identities 查询）"
                    ));
                }
            }
        } else {
            None
        };

        let req_profile_id = args["profile_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let req_profile_name = args["profile_name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let no_fallback = args["no_fallback"].as_bool().unwrap_or(false);
        let raw_agent_id = args["agent_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let raw_model = args["model"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let raw_thinking = args["thinking_level"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        // 2. 构建候选档位队列（有身份时严格遵守已绑定 ModelProfile，禁止裸 agent_id/model/thinking_level 覆写）
        let queue: Vec<AttemptSpec> = if let Some(ref ident) = identity {
            if raw_agent_id.is_some() || raw_model.is_some() || raw_thinking.is_some() {
                return Err(
                    "指定子代理身份时禁止使用裸 agent_id / model / thinking_level 覆写；请改传该身份已绑定的 profile_name 或 profile_id（可调用 list_identities 查看）"
                        .into(),
                );
            }
            let profiles_by_id: HashMap<String, ModelProfile> = self
                .store
                .list_model_profiles()?
                .into_iter()
                .map(|p| (p.id.clone(), p))
                .collect();
            let agents_by_id: HashMap<String, LocalAgent> = self
                .store
                .list_agents()?
                .into_iter()
                .map(|a| (a.id.clone(), a))
                .collect();
            build_identity_attempt_queue(
                ident,
                &profiles_by_id,
                &agents_by_id,
                req_profile_id,
                req_profile_name,
                no_fallback,
                MAX_SUBAGENT_FALLBACK_ATTEMPTS,
            )?
        } else {
            if req_profile_id.is_some() || req_profile_name.is_some() {
                return Err(
                    "指定 profile_id / profile_name 时必须同时传入 identity_id 或 identity_name"
                        .into(),
                );
            }
            let agent = match raw_agent_id {
                Some(aid) => self
                    .store
                    .get_agent(aid)?
                    .ok_or_else(|| format!("未找到本地 Agent: {aid}"))?,
                None => self
                    .store
                    .list_agents()?
                    .into_iter()
                    .next()
                    .ok_or_else(|| "尚未配置任何本地 Agent".to_string())?,
            };
            let model = raw_model
                .map(str::to_owned)
                .or_else(|| agent.default_model.clone())
                .unwrap_or_default();
            let thinking = raw_thinking.map(str::to_owned).unwrap_or_default();
            vec![AttemptSpec {
                profile_id: None,
                profile_name: agent.name.clone(),
                agent_id: agent.id.clone(),
                agent_name: agent.name.clone(),
                preset: agent.preset.clone(),
                agent: Some(agent),
                model,
                thinking_level: thinking,
                missing_reason: None,
            }]
        };

        // 3. 解析项目目录并提前执行一次目录安全门控（缺省时回退到用户勾选的 ai_context.project_id/project_name）
        let mut proj_args = args.clone();
        if proj_args["project_id"]
            .as_str()
            .is_none_or(|s| s.trim().is_empty())
            && proj_args["project_name"]
                .as_str()
                .is_none_or(|s| s.trim().is_empty())
            && proj_args["cwd"]
                .as_str()
                .is_none_or(|s| s.trim().is_empty())
        {
            if let Some(ref ai_ctx) = ctx.ai_context {
                if let Some(obj) = proj_args.as_object_mut() {
                    if let Some(ref pid) = ai_ctx.project_id {
                        obj.insert("project_id".into(), json!(pid));
                    } else if let Some(ref pname) = ai_ctx.project_name {
                        obj.insert("project_name".into(), json!(pname));
                    }
                }
            }
        }
        let (project_name, cwd_path) = self.resolve_project_cwd(&proj_args)?;
        self.check_cwd_exec(&cwd_path)
            .map_err(|e| e.to_string())?;
        // 裸派发（单 Agent 无身份）沿用原有同步启动校验，保持即时反馈
        if identity.is_none() {
            if let Some(ref ag) = queue[0].agent {
                self.check_agent_exec(ag, Some(&cwd_path))?;
            }
        }
        let mode = args["mode"]
            .as_str()
            .filter(|m| matches!(*m, "read" | "write"))
            .map(str::to_owned)
            .or_else(|| {
                identity
                    .as_ref()
                    .map(|i| i.mode.clone())
                    .filter(|m| matches!(m.as_str(), "read" | "write"))
            })
            .unwrap_or_else(|| "read".into());
        let use_worktree = args["use_worktree"]
            .as_bool()
            .unwrap_or_else(|| identity.as_ref().is_some_and(|i| i.use_worktree));
        let base_branch = args["base_branch"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let first = &queue[0];
        let model = first.model.clone();
        let thinking = first.thinking_level.clone();

        let local_policy = self.store.local_policy().unwrap_or_default();
        let identity_policy = identity
            .as_ref()
            .map(|i| i.permission_policy.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "auto_read".into());
        let user_turn_policy = ctx
            .ai_context
            .as_ref()
            .and_then(|c| c.permission_policy.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let tool_requested_policy = args["permission_policy"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        // 合并本地策略、身份策略、用户本轮选择（硬上限）与工具请求，取最严格的一项（ask < auto_read < allow_all）。
        let perm_policy = resolve_effective_permission_policy(
            local_policy.allow_all_local,
            &identity_policy,
            user_turn_policy,
            tool_requested_policy,
        );
        let identity_name = identity
            .as_ref()
            .map(|i| i.name.clone())
            .unwrap_or_else(|| first.agent_name.clone());
        let title = args["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| prompt.chars().take(48).collect());

        let queue_summary: Vec<Value> = queue
            .iter()
            .enumerate()
            .map(|(i, q)| {
                json!({
                    "order": i + 1,
                    "profile_id": q.profile_id,
                    "profile_name": q.profile_name,
                    "agent_id": q.agent_id,
                    "agent_name": q.agent_name,
                    "model": q.model,
                    "thinking_level": q.thinking_level,
                })
            })
            .collect();

        let run_id = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        let run = SubagentRun {
            id: run_id.clone(),
            conversation_id: ctx.conversation_id.clone(),
            brain_run_id: Some(ctx.brain_run_id.clone()),
            source_client_msg_id: (!ctx.source_client_msg_id.is_empty())
                .then(|| ctx.source_client_msg_id.clone()),
            source_server_msg_id: ctx.source_server_msg_id.clone(),
            identity_id: identity.as_ref().map(|i| i.id.clone()),
            identity_name: identity_name.clone(),
            profile_id: first.profile_id.clone(),
            profile_name: first.profile_name.clone(),
            agent_id: (!first.agent_id.is_empty()).then(|| first.agent_id.clone()),
            agent_name: first.agent_name.clone(),
            preset: first.preset.clone(),
            project_name: project_name.clone(),
            cwd: cwd_path.to_string_lossy().into_owned(),
            mode: mode.clone(),
            use_worktree,
            worktree_path: None,
            worktree_branch: None,
            baseline_commit: None,
            baseline_dirty_files: Vec::new(),
            title: title.clone(),
            prompt: prompt.clone(),
            model: model.clone(),
            thinking_requested: thinking.clone(),
            thinking_actual: String::new(),
            status: "running".into(),
            acp_session_key: None,
            summary: None,
            error_text: None,
            diff: Value::Array(Vec::new()),
            elapsed_ms: None,
            attempts: Vec::new(),
            started_at: now.clone(),
            finished_at: None,
            updated_at: now,
            status_rev: 0,
        };
        let mut run = run;
        let initial_profile_id = run.profile_id.clone();
        let initial_profile_name = run.profile_name.clone();
        self.store.upsert_subagent_run_monotone(&mut run)?;
        self.emit_local(json!({ "type": "subagent_upserted", "run": run }));

        // 记录首条 user prompt turn
        let _ = self.store.upsert_subagent_turn(&SubagentTurn {
            id: Uuid::new_v4().to_string(),
            session_id: run_id.clone(),
            seq: 1,
            role: "user".into(),
            status: "done".into(),
            payload: json!({ "text": prompt }),
            created_at: run.started_at.clone(),
            updated_at: run.started_at.clone(),
        });

        let full_prompt = match identity.as_ref().map(|i| i.system_prompt.trim()) {
            Some(sp) if !sp.is_empty() => format!("{sp}\n\n---\n\n{prompt}"),
            _ => prompt,
        };
        let custom_mcp = identity
            .as_ref()
            .map(|i| i.custom_mcp_servers.clone())
            .unwrap_or_default();

        let (forwarded_files, forwarded_attachments) =
            self.collect_subagent_media(&ctx, Some(&args));
        self.launch_subagent_task(
            run,
            queue,
            full_prompt,
            forwarded_files,
            forwarded_attachments,
            perm_policy,
            base_branch,
            custom_mcp,
            ctx,
        );

        Ok(json!({
            "run_id": run_id,
            "status": "running",
            "identity_name": identity_name,
            "profile_id": initial_profile_id,
            "profile_name": initial_profile_name,
            "agent_name": agent_name_of(&self.store, &run_id),
            "project_name": project_name,
            "mode": mode,
            "use_worktree": use_worktree,
            "model": model,
            "thinking_requested": thinking,
            "no_fallback": no_fallback,
            "fallback_queue": queue_summary,
            "title": title,
        }))
    }

    pub async fn followup_subagent(
        self: &Arc<Self>,
        run_id: &str,
        prompt: &str,
        model_override: Option<String>,
        thinking_override: Option<String>,
        ctx_opt: Option<ToolCallContext>,
    ) -> Result<Value, String> {
        self.followup_subagent_with_options(
            run_id,
            prompt,
            None,
            None,
            false,
            model_override,
            thinking_override,
            ctx_opt,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn followup_subagent_with_options(
        self: &Arc<Self>,
        run_id: &str,
        prompt: &str,
        profile_id: Option<String>,
        profile_name: Option<String>,
        no_fallback: bool,
        model_override: Option<String>,
        thinking_override: Option<String>,
        ctx_opt: Option<ToolCallContext>,
    ) -> Result<Value, String> {
        self.followup_subagent_with_media(
            run_id,
            prompt,
            profile_id,
            profile_name,
            no_fallback,
            model_override,
            thinking_override,
            ctx_opt,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn followup_subagent_with_media(
        self: &Arc<Self>,
        run_id: &str,
        prompt: &str,
        profile_id: Option<String>,
        profile_name: Option<String>,
        no_fallback: bool,
        model_override: Option<String>,
        thinking_override: Option<String>,
        ctx_opt: Option<ToolCallContext>,
        media_args: Option<Value>,
    ) -> Result<Value, String> {
        let mut run = match ctx_opt.as_ref() {
            Some(ctx) => crate::guardrails::load_scoped_subagent_run(&self.store, ctx, run_id)?,
            None => self.store.get_subagent_run(run_id)?,
        }
        .ok_or_else(|| format!("未找到子代理：{run_id}"))?;
        if matches!(run.status.as_str(), "pending" | "running" | "waiting_approval") {
            return Err("该子代理仍在运行中，请等待完成或先取消后再追问".into());
        }
        let identity = match run.identity_id.as_deref() {
            Some(iid) => self.store.get_identity(iid)?,
            None => None,
        };
        let req_pid = profile_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let req_pname = profile_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let has_session = run
            .acp_session_key
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());

        let (queue, launch_prompt): (Vec<AttemptSpec>, String) = if has_session {
            // 已有 ACP 会话：严格按 run 快照 `agent_id` 续聊，防止跨 Harness 改档后将旧 session key 发给新 CLI。
            if let Some(pid) = req_pid {
                if run.profile_id.as_deref() != Some(pid) {
                    return Err(
                        "该子代理已有活跃会话上下文，不支持在追问时切换模型档位；请新派发一个子代理"
                            .into(),
                    );
                }
            }
            if let Some(pname) = req_pname {
                if !run.profile_name.trim().eq_ignore_ascii_case(pname) {
                    return Err(format!(
                        "该子代理已有会话上下文（当前档位：{}），不支持追问时切换为 `{pname}`；请新派发一个子代理",
                        run.profile_name
                    ));
                }
            }
            let agent = match run.agent_id.as_deref() {
                Some(aid) => self.store.get_agent(aid)?,
                None => None,
            }
            .ok_or_else(|| "找不到该子代理原会话对应的本地 Agent，请新派发子代理".to_string())?;
            if let Some(m) = model_override.filter(|s| !s.trim().is_empty()) {
                run.model = m;
            }
            if let Some(t) = thinking_override.filter(|s| !s.trim().is_empty()) {
                run.thinking_requested = t;
            }
            let spec = AttemptSpec {
                profile_id: run.profile_id.clone(),
                profile_name: if run.profile_name.trim().is_empty() {
                    agent.name.clone()
                } else {
                    run.profile_name.clone()
                },
                agent_id: agent.id.clone(),
                agent_name: agent.name.clone(),
                preset: agent.preset.clone(),
                agent: Some(agent),
                model: run.model.clone(),
                thinking_level: run.thinking_requested.clone(),
                missing_reason: None,
            };
            (vec![spec], prompt.to_string())
        } else if let Some(ref ident) = identity {
            // 前次运行未建立 ACP 会话（例如全部档位失败）：可指定档位重试，或默认从主档重新按序尝试，不卡死在最差备档。
            let profiles_by_id: HashMap<String, ModelProfile> = self
                .store
                .list_model_profiles()?
                .into_iter()
                .map(|p| (p.id.clone(), p))
                .collect();
            let agents_by_id: HashMap<String, LocalAgent> = self
                .store
                .list_agents()?
                .into_iter()
                .map(|a| (a.id.clone(), a))
                .collect();
            let q = build_identity_attempt_queue(
                ident,
                &profiles_by_id,
                &agents_by_id,
                req_pid,
                req_pname,
                no_fallback,
                MAX_SUBAGENT_FALLBACK_ATTEMPTS,
            )?;
            let first = &q[0];
            run.profile_id = first.profile_id.clone();
            run.profile_name = first.profile_name.clone();
            run.agent_id = (!first.agent_id.is_empty()).then(|| first.agent_id.clone());
            run.agent_name = first.agent_name.clone();
            run.preset = first.preset.clone();
            run.model = first.model.clone();
            run.thinking_requested = first.thinking_level.clone();
            let retry_body = compose_nosession_retry_prompt(&run.prompt, prompt);
            let full = match ident.system_prompt.trim() {
                sp if !sp.is_empty() => format!("{sp}\n\n---\n\n{retry_body}"),
                _ => retry_body,
            };
            (q, full)
        } else {
            if let Some(missing_iid) = run.identity_id.as_deref() {
                return Err(format!(
                    "原任务绑定的子代理身份已不存在（id=`{missing_iid}`），无法在无会话状态下重试；请新派发子代理"
                ));
            }
            if req_pid.is_some() || req_pname.is_some() {
                return Err(
                    "该子代理为未绑定身份的裸派发任务，不支持按 profile_id/profile_name 选档重试；请新派发子代理"
                        .into(),
                );
            }
            let agent = match run.agent_id.as_deref() {
                Some(aid) => self.store.get_agent(aid)?,
                None => None,
            }
            .ok_or_else(|| "找不到该子代理原对应的本地 Agent，请新派发子代理".to_string())?;
            if let Some(m) = model_override.filter(|s| !s.trim().is_empty()) {
                run.model = m;
            }
            if let Some(t) = thinking_override.filter(|s| !s.trim().is_empty()) {
                run.thinking_requested = t;
            }
            let spec = AttemptSpec {
                profile_id: None,
                profile_name: agent.name.clone(),
                agent_id: agent.id.clone(),
                agent_name: agent.name.clone(),
                preset: agent.preset.clone(),
                agent: Some(agent),
                model: run.model.clone(),
                thinking_level: run.thinking_requested.clone(),
                missing_reason: None,
            };
            (vec![spec], compose_nosession_retry_prompt(&run.prompt, prompt))
        };

        self.check_cwd_exec(Path::new(&run.cwd))
            .map_err(|e| e.to_string())?;

        run.status = "running".into();
        run.error_text = None;
        run.finished_at = None;
        run.updated_at = Utc::now().to_rfc3339();
        self.store.upsert_subagent_run_monotone(&mut run)?;
        self.emit_local(json!({ "type": "subagent_upserted", "run": run }));

        let seq = self.store.next_subagent_turn_seq(run_id)?;
        let turn = SubagentTurn {
            id: Uuid::new_v4().to_string(),
            session_id: run_id.to_string(),
            seq,
            role: "user".into(),
            status: "done".into(),
            payload: json!({ "text": prompt }),
            created_at: run.updated_at.clone(),
            updated_at: run.updated_at.clone(),
        };
        let _ = self.store.upsert_subagent_turn(&turn);
        self.emit_local(json!({ "type": "subagent_turn", "run_id": run_id, "turn": turn }));

        let local_policy = self.store.local_policy().unwrap_or_default();
        let identity_policy = identity
            .as_ref()
            .map(|i| i.permission_policy.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "auto_read".into());
        let user_turn_policy = ctx_opt
            .as_ref()
            .and_then(|c| c.ai_context.as_ref())
            .and_then(|a| a.permission_policy.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let perm_policy = resolve_effective_permission_policy(
            local_policy.allow_all_local,
            &identity_policy,
            user_turn_policy,
            None,
        );
        let custom_mcp = identity
            .map(|i| i.custom_mcp_servers)
            .unwrap_or_default();
        let ctx = ctx_opt.unwrap_or_else(|| ToolCallContext {
            brain_run_id: run.brain_run_id.clone().unwrap_or_default(),
            conversation_id: run.conversation_id.clone(),
            conv_type: "dm".into(),
            source_client_msg_id: run.source_client_msg_id.clone().unwrap_or_default(),
            source_server_msg_id: run.source_server_msg_id.clone(),
            requester_user_id: "local".into(),
            requester_host_role: Some("owner".into()),
            trigger_kind: "chat_message".into(),
            host_id: self.host_id(),
            attachments: Vec::new(),
            ai_context: None,
        });
        let (forwarded_files, forwarded_attachments) =
            self.collect_subagent_media(&ctx, media_args.as_ref());
        let selected_profile_name = run.profile_name.clone();
        self.launch_subagent_task(
            run,
            queue,
            launch_prompt,
            forwarded_files,
            forwarded_attachments,
            perm_policy,
            None,
            custom_mcp,
            ctx,
        );
        Ok(json!({
            "run_id": run_id,
            "status": "running",
            "profile_name": selected_profile_name,
        }))
    }

    fn push_remote_run_status(&self, run: &SubagentRun) {
        if self.remote_stream_subs.lock().unwrap().contains(&run.id) {
            if let Some(f) = self.bridge.lock().unwrap().on_remote_stream.clone() {
                f(
                    run.id.clone(),
                    0,
                    json!({ "kind": "run_status", "status": run.status, "run": run }),
                );
            }
        }
    }

    /// 中止运行中的主管脑轮次；支持按 `run_id` 精确取消或按 `conversation_id` 取消当前活动轮次。
    pub fn cancel_brain_run(
        &self,
        run_id: Option<&str>,
        conversation_id: Option<&str>,
        cancel_subagents: bool,
        reason: Option<&str>,
    ) -> Result<Value, String> {
        let mut matched: Vec<(String, String, watch::Sender<bool>)> = Vec::new();
        {
            let map = self.active_brain_cancels.lock().unwrap();
            if let Some(rid) = run_id.map(str::trim).filter(|s| !s.is_empty()) {
                if let Some((cid, tx)) = map.get(rid) {
                    matched.push((rid.to_string(), cid.clone(), tx.clone()));
                }
            }
            if matched.is_empty() {
                if let Some(target_cid) = conversation_id.map(str::trim).filter(|s| !s.is_empty()) {
                    for (rid, (cid, tx)) in map.iter() {
                        if cid == target_cid {
                            matched.push((rid.clone(), cid.clone(), tx.clone()));
                        }
                    }
                }
            }
        }
        let mut cancelled_runs = Vec::new();
        for (rid, cid, tx) in matched {
            let _ = tx.send(true);
            self.emit_step(&cid, &rid, "cancelling", "正在停止主管执行…", None, false);
            cancelled_runs.push(rid);
        }
        let mut cancelled_subagents = 0usize;
        if cancel_subagents {
            let conv_filter = conversation_id.map(str::trim).filter(|s| !s.is_empty());
            if let Ok(active) = self.store.list_active_subagent_runs(conv_filter) {
                for r in active {
                    if self.cancel_subagent(&r.id, reason).is_ok() {
                        cancelled_subagents += 1;
                    }
                }
            }
        }
        Ok(json!({
            "cancelled": !cancelled_runs.is_empty(),
            "run_ids": cancelled_runs,
            "cancelled_subagents": cancelled_subagents,
        }))
    }

    pub fn cancel_subagent(&self, run_id: &str, reason: Option<&str>) -> Result<(), String> {
        self.cancel_subagent_scoped(run_id, reason, None)
    }

    pub fn cancel_subagent_scoped(
        &self,
        run_id: &str,
        reason: Option<&str>,
        ctx_opt: Option<&ToolCallContext>,
    ) -> Result<(), String> {
        let run_opt = match ctx_opt {
            Some(ctx) => {
                let Some(run) =
                    crate::guardrails::load_scoped_subagent_run(&self.store, ctx, run_id)?
                else {
                    return Err(format!("未找到子代理：{run_id}"));
                };
                Some(run)
            }
            None => self.store.get_subagent_run(run_id)?,
        };
        if let Some(tx) = self.active_subagent_cancels.lock().unwrap().get(run_id) {
            let _ = tx.send(true);
        }
        if let Some(mut run) = run_opt {
            if matches!(run.status.as_str(), "pending" | "running" | "waiting_approval") {
                run.status = "cancelled".into();
                run.error_text = Some(reason.unwrap_or("已取消").to_string());
                run.finished_at = Some(Utc::now().to_rfc3339());
                run.updated_at = Utc::now().to_rfc3339();
                let _ = self.store.upsert_subagent_run_monotone(&mut run);
                self.emit_local(json!({ "type": "subagent_upserted", "run": run }));
                self.push_remote_run_status(&run);
            }
        }
        Ok(())
    }

    /// 本地或远程审批仲裁后唤醒等待中的子代理（`allow_always` / `reject_always` 写入 `permission_rules`）；
    /// 若为主管主动发起的 `request_approval`（无 `subagent_run_id`），则触发 `approval_resolved` 唤醒主管继续。
    pub fn apply_approval_decision(
        self: &Arc<Self>,
        approval_id: &str,
        decision: &str,
        decided_by: Option<&str>,
    ) -> Result<Option<ApprovalRequest>, String> {
        self.commit_approval_decision(approval_id, decision, decided_by, false)
    }

    pub(crate) fn commit_approval_decision(
        self: &Arc<Self>,
        approval_id: &str,
        decision: &str,
        decided_by: Option<&str>,
        require_unsynced: bool,
    ) -> Result<Option<ApprovalRequest>, String> {
        let Some(appr) = self.store.resolve_pending_approval(
            approval_id,
            decision,
            decided_by,
            require_unsynced,
        )?
        else {
            return Ok(None);
        };
        if matches!(decision, "allow_always" | "reject_always")
            && (!crate::permission::is_exec_tool_kind(&appr.tool_kind)
                || crate::permission::can_cache_command(&appr.command_preview))
        {
            let rule = PermissionRule {
                id: Uuid::new_v4().to_string(),
                identity_id: appr.identity_id.clone().unwrap_or_else(|| "*".into()),
                project_cwd: appr.cwd.clone(),
                normalized_cmd: appr.normalized_cmd.clone(),
                decision: if decision == "allow_always" {
                    "allow".into()
                } else {
                    "reject".into()
                },
                created_at: Utc::now().to_rfc3339(),
            };
            let _ = self.store.upsert_permission_rule(&rule);
        }
        if let Some(tx) = self.approval_waiters.lock().unwrap().remove(&appr.id) {
            let _ = tx.send(decision.to_string());
        }
        if let Some(sid) = appr.server_approval_id.as_deref() {
            if let Some(tx) = self.approval_waiters.lock().unwrap().remove(sid) {
                let _ = tx.send(decision.to_string());
            }
        }
        let view = approval_to_view(&appr, &self.host_id(), self.supervisor_bot_id().as_deref());
        self.emit_local(json!({
            "type": "approval_updated",
            "conversation_id": appr.conversation_id,
            "approval": view,
        }));
        if appr.subagent_run_id.as_deref().unwrap_or("").trim().is_empty()
            && !appr.conversation_id.trim().is_empty()
            && !self.remote_supervisor_disabled()
        {
            let actor = decided_by.unwrap_or("用户");
            self.trigger_wakeup(WakeupRequest {
                conversation_id: appr.conversation_id.clone(),
                conv_type: "dm".into(),
                trigger_kind: "approval_resolved".into(),
                source_client_msg_id: String::new(),
                source_server_msg_id: None,
                requester_user_id: "approval".into(),
                requester_name: actor.into(),
                requester_host_role: Some("operator".into()),
                content: format!(
                    "审批 `{}`（{}：{}）已由 {} 决定为 `{}`。",
                    appr.id, appr.tool_title, appr.command_preview, actor, decision
                ),
                reply_to_id: None,
                reply_to_preview: None,
                attachments: Vec::new(),
                extra_subagent_refs: Vec::new(),
                ai_context: None,
            });
        }
        Ok(Some(appr))
    }

    fn resolve_project_cwd(&self, args: &Value) -> Result<(String, PathBuf), String> {
        if let Some(pid) = args["project_id"].as_str().filter(|s| !s.trim().is_empty()) {
            let p = self
                .store
                .get_project(pid)?
                .ok_or_else(|| format!("未找到 project_id={pid}"))?;
            let path = crate::permission::resolve_path(Path::new(&p.path))
                .ok_or_else(|| format!("项目路径无效：{}", p.path))?;
            return Ok((p.name, path));
        }
        if let Some(raw_cwd) = args["cwd"].as_str().filter(|s| !s.trim().is_empty()) {
            let expanded = crate::dirs::expand_tilde(raw_cwd);
            let path = crate::permission::resolve_path(&expanded)
                .ok_or_else(|| format!("工作目录无效：{raw_cwd}"))?;
            if crate::dirs::is_sensitive_path(&path) {
                return Err(format!("禁止在敏感目录运行子代理：{}", path.display()));
            }
            if !path.is_dir() {
                return Err(format!("工作目录不存在：{}", path.display()));
            }
            let norm_s = path.to_string_lossy().into_owned();
            let in_registered_project = self
                .store
                .list_projects()
                .unwrap_or_default()
                .iter()
                .any(|p| {
                    crate::permission::resolve_path(Path::new(&p.path))
                        .is_some_and(|root| crate::permission::path_inside_root(&norm_s, &root))
                });
            let in_scan_root = self
                .store
                .list_scan_roots()
                .unwrap_or_default()
                .iter()
                .any(|r| {
                    crate::permission::resolve_path(Path::new(&r.path))
                        .is_some_and(|root| crate::permission::path_inside_root(&norm_s, &root))
                });
            if !in_registered_project && !in_scan_root {
                return Err(format!(
                    "工作目录 {} 未在已登记项目或扫描根目录内，请先在桌面端登记项目或添加扫描根目录",
                    path.display()
                ));
            }
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("project")
                .to_string();
            return Ok((name, path));
        }
        let projects = self.store.list_projects()?;
        if let Some(p) = projects.into_iter().next() {
            let path = crate::permission::resolve_path(Path::new(&p.path))
                .ok_or_else(|| format!("项目路径无效：{}", p.path))?;
            return Ok((p.name, path));
        }
        Err("缺少 project_id 或 cwd，请先调用 find_projects 查找项目".into())
    }

    #[allow(clippy::too_many_arguments)]
    fn cancel_pending_approvals_for_run(&self, run_id: &str) {
        let ts = Utc::now().to_rfc3339();
        let cancelled = self
            .store
            .cancel_pending_approvals_for_run(run_id, &ts)
            .unwrap_or_default();
        if cancelled.is_empty() {
            return;
        }
        let host_id = self.host_id();
        let sup_bot_id = self.supervisor_bot_id();
        for appr in cancelled {
            self.approval_waiters.lock().unwrap().remove(&appr.id);
            if let Some(sid) = appr.server_approval_id.as_deref() {
                self.approval_waiters.lock().unwrap().remove(sid);
            }
            let view = approval_to_view(&appr, &host_id, sup_bot_id.as_deref());
            self.emit_local(json!({
                "type": "approval_updated",
                "conversation_id": appr.conversation_id,
                "approval": view,
            }));
        }
    }

    fn emit_system_subagent_turn(
        &self,
        run_id: &str,
        remote_seq: &mut i64,
        payload: Value,
    ) {
        let seq = self.store.next_subagent_turn_seq(run_id).unwrap_or(1);
        let ts = Utc::now().to_rfc3339();
        let turn = SubagentTurn {
            id: Uuid::new_v4().to_string(),
            session_id: run_id.to_string(),
            seq,
            role: "system".into(),
            status: "done".into(),
            payload,
            created_at: ts.clone(),
            updated_at: ts,
        };
        let _ = self.store.upsert_subagent_turn(&turn);
        self.emit_local(json!({ "type": "subagent_turn", "run_id": run_id, "turn": turn }));
        if self.remote_stream_subs.lock().unwrap().contains(run_id) {
            *remote_seq += 1;
            if let Some(f) = self.bridge.lock().unwrap().on_remote_stream.clone() {
                f(
                    run_id.to_string(),
                    *remote_seq,
                    json!({ "batch": [json!({ "kind": "turn", "turn": turn })] }),
                );
            }
        }
    }

    fn collect_subagent_media(
        &self,
        ctx: &ToolCallContext,
        args: Option<&Value>,
    ) -> (Vec<String>, Vec<AttachmentPayload>) {
        self.collect_subagent_media_with_limits(
            ctx,
            args,
            crate::media::MAX_SUBAGENT_FILES,
            crate::media::MAX_SUBAGENT_ATTACHMENTS,
            crate::media::MAX_SUBAGENT_TOTAL_ATTACHMENT_BYTES,
        )
    }

    fn collect_subagent_media_with_limits(
        &self,
        ctx: &ToolCallContext,
        args: Option<&Value>,
        max_files: usize,
        max_attachments: usize,
        max_total_bytes: u64,
    ) -> (Vec<String>, Vec<AttachmentPayload>) {
        let mut files: Vec<String> = Vec::new();
        let mut seen_files: HashSet<String> = HashSet::new();
        if let Some(arr) = args.and_then(|a| a.get("files")).and_then(Value::as_array) {
            for item in arr {
                if files.len() >= max_files {
                    break;
                }
                let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                if seen_files.insert(s.to_owned()) {
                    files.push(s.to_owned());
                }
            }
        }

        let mut attachments: Vec<AttachmentPayload> = Vec::new();
        if max_attachments == 0 {
            return (files, attachments);
        }
        let mut seen_paths: HashSet<PathBuf> = HashSet::new();
        let mut total_bytes: u64 = 0;

        let mut try_push_attachment = |candidate: &StagedAttachment| -> bool {
            if attachments.len() >= max_attachments {
                return false;
            }
            let Some(local) = candidate.local_path.as_deref().filter(|s| !s.trim().is_empty()) else {
                return true;
            };
            let dedupe_key =
                std::fs::canonicalize(local).unwrap_or_else(|_| PathBuf::from(local));
            if !seen_paths.insert(dedupe_key) {
                return true;
            }
            let remaining = max_total_bytes.saturating_sub(total_bytes);
            if let Some((payload, raw_len)) =
                crate::media::load_attachment_payload_with_budget(candidate, remaining)
            {
                total_bytes = total_bytes.saturating_add(raw_len);
                attachments.push(payload);
            }
            attachments.len() < max_attachments
        };

        let explicit_atts = args
            .and_then(|a| a.get("attachments"))
            .and_then(Value::as_array);
        if let Some(arr) = explicit_atts {
            for item in arr {
                let Some(raw) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                if let Some(matched) = ctx.attachments.iter().find(|a| {
                    a.local_path.as_deref() == Some(raw)
                        || a.attachment_id.as_deref() == Some(raw)
                        || a.file_name == raw
                }) {
                    if !try_push_attachment(matched) {
                        break;
                    }
                    continue;
                }
                if let Ok(valid_path) = crate::media::validate_outbound_file_path(&self.store, raw) {
                    let staged = StagedAttachment {
                        attachment_id: None,
                        file_name: valid_path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("attachment")
                            .to_string(),
                        mime: crate::media::guess_mime_from_path(&valid_path),
                        size: std::fs::metadata(&valid_path).map(|m| m.len() as i64).unwrap_or(0),
                        width: None,
                        height: None,
                        duration_ms: None,
                        local_path: Some(valid_path.to_string_lossy().into_owned()),
                    };
                    if !try_push_attachment(&staged) {
                        break;
                    }
                }
            }
        } else {
            let forward_flag = args
                .and_then(|a| a.get("forward_attachments"))
                .and_then(Value::as_bool);
            if forward_flag != Some(false) {
                for att in &ctx.attachments {
                    if !try_push_attachment(att) {
                        break;
                    }
                }
            }
        }
        (files, attachments)
    }

    #[allow(clippy::too_many_arguments)]
    fn launch_subagent_task(
        self: &Arc<Self>,
        mut run: SubagentRun,
        queue: Vec<AttemptSpec>,
        prompt: String,
        files: Vec<String>,
        attachments: Vec<AttachmentPayload>,
        perm_policy: String,
        base_branch: Option<String>,
        custom_mcp: Vec<CustomMcpServer>,
        ctx: ToolCallContext,
    ) {
        let eng = self.clone();
        let run_id = run.id.clone();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.active_subagent_cancels
            .lock()
            .unwrap()
            .insert(run_id.clone(), cancel_tx);

        tokio::spawn(async move {
            let started = Instant::now();
            let mut wait_cancel_rx = cancel_rx.clone();
            // 写模式：默认同目录串行互斥锁（use_worktree 显式 opt-in），整个回退链持有同一把锁，等待期间响应取消。
            let _write_guard = if run.mode == "write" && !run.use_worktree {
                eng.emit_step(
                    &run.conversation_id,
                    run.brain_run_id.as_deref().unwrap_or(""),
                    "subagent",
                    &format!("{} 等待目录写锁…", run.identity_name),
                    Some(run.project_name.clone()),
                    false,
                );
                let acquired = tokio::select! {
                    biased;
                    res = wait_cancel_rx.changed() => {
                        if res.is_err() || *wait_cancel_rx.borrow() {
                            None
                        } else {
                            eng.dir_write_locks.acquire(&run.cwd).await.ok()
                        }
                    }
                    g = eng.dir_write_locks.acquire(&run.cwd) => g.ok(),
                };
                if *cancel_rx.borrow() {
                    eng.finalize_subagent_run(run, "cancelled", None, None, false, started, &ctx)
                        .await;
                    return;
                }
                acquired
            } else {
                None
            };

            let mut exec_dir = PathBuf::from(&run.cwd);
            if run.use_worktree {
                match worktree::ensure_worktree(&exec_dir, &run_id, base_branch.as_deref()) {
                    Ok(info) => {
                        run.worktree_path = Some(info.path.to_string_lossy().into_owned());
                        run.worktree_branch = Some(info.branch);
                        exec_dir = info.path;
                    }
                    Err(e) => {
                        eng.finalize_subagent_run(run, "failed", None, Some(e), false, started, &ctx)
                            .await;
                        return;
                    }
                }
            }

            // 写前 Git 基线快照（用于完成后只提取本轮新增/变更差异；write 模式仅在无副作用时自动回退）
            let (base_commit, base_dirty) = snapshot_git_baseline(&exec_dir);
            run.baseline_commit = base_commit;
            run.baseline_dirty_files = base_dirty.clone();
            run.updated_at = Utc::now().to_rfc3339();
            sync_bound_source_server_id(&eng.store, &mut run);
            let _ = eng.store.upsert_subagent_run_monotone(&mut run);

            // `remote_seq` 跨 attempt 单调递增，避免远程 100ms 限频订阅端序号回退/丢帧。
            let mut remote_seq = 0i64;
            let active_attempt = Arc::new(AtomicU32::new(0));
            let total_candidates = queue.len();
            if total_candidates == 0 {
                eng.finalize_subagent_run(
                    run,
                    "failed",
                    None,
                    Some("没有可用的候选模型档位".into()),
                    false,
                    started,
                    &ctx,
                )
                .await;
                return;
            }

            for (idx, spec) in queue.iter().enumerate() {
                if *cancel_rx.borrow() {
                    eng.finalize_subagent_run(run, "cancelled", None, None, false, started, &ctx)
                        .await;
                    return;
                }

                let attempt_index = (run.attempts.len() + 1) as u32;
                active_attempt.store(attempt_index, Ordering::Release);
                let attempt_started = Utc::now().to_rfc3339();
                let has_next = idx + 1 < total_candidates;

                // 切档时复位运行态字段并同步写入当前尝试档位/Agent 快照
                run.status = "running".into();
                run.thinking_actual.clear();
                run.error_text = None;
                if idx > 0 {
                    run.acp_session_key = None;
                }
                run.profile_id = spec.profile_id.clone();
                run.profile_name = spec.profile_name.clone();
                run.agent_id = (!spec.agent_id.is_empty()).then(|| spec.agent_id.clone());
                run.agent_name = spec.agent_name.clone();
                run.preset = spec.preset.clone();
                run.model = spec.model.clone();
                run.thinking_requested = spec.thinking_level.clone();
                let attempt_pos = run.attempts.len();
                run.attempts.push(SubagentAttempt {
                    attempt_index,
                    profile_id: spec.profile_id.clone(),
                    profile_name: spec.profile_name.clone(),
                    agent_id: (!spec.agent_id.is_empty()).then(|| spec.agent_id.clone()),
                    agent_name: spec.agent_name.clone(),
                    model: spec.model.clone(),
                    status: "running".into(),
                    error_text: None,
                    started_at: attempt_started,
                    finished_at: None,
                });
                run.updated_at = Utc::now().to_rfc3339();
                sync_bound_source_server_id(&eng.store, &mut run);
                let _ = eng.store.upsert_subagent_run_monotone(&mut run);
                eng.emit_local(json!({ "type": "subagent_upserted", "run": run }));
                eng.push_remote_run_status(&run);

                // 1) 档位或 Agent 缺失（如历史迁移的悬空 agent_id）：记为本轮失败并尝试下一档
                let agent = match (&spec.missing_reason, &spec.agent) {
                    (Some(reason), _) => {
                        let done_at = Utc::now().to_rfc3339();
                        if let Some(a) = run.attempts.get_mut(attempt_pos) {
                            a.status = "failed".into();
                            a.error_text = Some(reason.clone());
                            a.finished_at = Some(done_at);
                        }
                        if has_next {
                            let next = &queue[idx + 1];
                            eng.emit_step(
                                &run.conversation_id,
                                run.brain_run_id.as_deref().unwrap_or(""),
                                "subagent",
                                &format!("{} 不可用，自动回退至 {}", spec.profile_name, next.profile_name),
                                Some(run.project_name.clone()),
                                false,
                            );
                            eng.emit_system_subagent_turn(
                                &run_id,
                                &mut remote_seq,
                                json!({
                                    "kind": "fallback_switch",
                                    "attempt_index": attempt_index + 1,
                                    "from_profile": spec.profile_name,
                                    "to_profile": next.profile_name,
                                    "reason": reason,
                                    "text": format!("档位「{}」不可用（{}），已自动回退至「{}」。", spec.profile_name, reason, next.profile_name),
                                }),
                            );
                            continue;
                        }
                        eng.finalize_subagent_run(
                            run,
                            "failed",
                            None,
                            Some(reason.clone()),
                            false,
                            started,
                            &ctx,
                        )
                        .await;
                        return;
                    }
                    (None, None) => {
                        let reason = format!("档位「{}」缺少可用本机 Agent", spec.profile_name);
                        let done_at = Utc::now().to_rfc3339();
                        if let Some(a) = run.attempts.get_mut(attempt_pos) {
                            a.status = "failed".into();
                            a.error_text = Some(reason.clone());
                            a.finished_at = Some(done_at);
                        }
                        if has_next {
                            let next = &queue[idx + 1];
                            eng.emit_system_subagent_turn(
                                &run_id,
                                &mut remote_seq,
                                json!({
                                    "kind": "fallback_switch",
                                    "attempt_index": attempt_index + 1,
                                    "from_profile": spec.profile_name,
                                    "to_profile": next.profile_name,
                                    "reason": reason,
                                    "text": format!("档位「{}」不可用（{}），已自动回退至「{}」。", spec.profile_name, reason, next.profile_name),
                                }),
                            );
                            continue;
                        }
                        eng.finalize_subagent_run(run, "failed", None, Some(reason), false, started, &ctx)
                            .await;
                        return;
                    }
                    (None, Some(ag)) => ag.clone(),
                };

                // 2) 安全门控：cwd 违规直接终止，单 Agent 未信任/env 异常允许回退下一档
                if let Err(ge) = eng.check_agent_exec_typed(&agent, Some(&exec_dir)) {
                    let err_msg = ge.to_string();
                    let done_at = Utc::now().to_rfc3339();
                    if let Some(a) = run.attempts.get_mut(attempt_pos) {
                        a.status = "failed".into();
                        a.error_text = Some(err_msg.clone());
                        a.finished_at = Some(done_at);
                    }
                    let gate_cancelled = *cancel_rx.borrow();
                    match decide_attempt_fallback(
                        &run.mode,
                        gate_cancelled,
                        ge.is_fatal_for_fallback(),
                        false,
                        false,
                        false,
                        has_next,
                        &err_msg,
                    ) {
                        FallbackDecision::RetryNext { .. } => {
                            let next = &queue[idx + 1];
                            eng.emit_step(
                                &run.conversation_id,
                                run.brain_run_id.as_deref().unwrap_or(""),
                                "subagent",
                                &format!("{} 未通过启动检查，回退至 {}", spec.profile_name, next.profile_name),
                                Some(run.project_name.clone()),
                                false,
                            );
                            eng.emit_system_subagent_turn(
                                &run_id,
                                &mut remote_seq,
                                json!({
                                    "kind": "fallback_switch",
                                    "attempt_index": attempt_index + 1,
                                    "from_profile": spec.profile_name,
                                    "to_profile": next.profile_name,
                                    "reason": err_msg,
                                    "text": format!("档位「{}」未通过启动检查（{}），已自动回退至「{}」。", spec.profile_name, err_msg, next.profile_name),
                                }),
                            );
                            continue;
                        }
                        FallbackDecision::Stop { .. } => {
                            if gate_cancelled || *cancel_rx.borrow() {
                                if let Some(a) = run.attempts.get_mut(attempt_pos) {
                                    a.status = "cancelled".into();
                                    a.error_text = None;
                                }
                                eng.finalize_subagent_run(
                                    run,
                                    "cancelled",
                                    None,
                                    None,
                                    false,
                                    started,
                                    &ctx,
                                )
                                .await;
                                return;
                            }
                            eng.finalize_subagent_run(
                                run,
                                "failed",
                                None,
                                Some(err_msg),
                                false,
                                started,
                                &ctx,
                            )
                            .await;
                            return;
                        }
                    }
                }

                // 3) 启动 worker-only loopback proxy 供子代理调用 `report_progress`（Pi 模式不注入 MCP）
                let is_pi = agent.preset.eq_ignore_ascii_case("pi")
                    || agent.cmd.to_ascii_lowercase().contains("--mode rpc");
                let mcp_skipped_pi = (is_pi || !agent.supports_mcp) && !custom_mcp.is_empty();
                if mcp_skipped_pi {
                    eng.emit_system_subagent_turn(
                        &run_id,
                        &mut remote_seq,
                        json!({
                            "kind": "mcp_skipped",
                            "attempt_index": attempt_index,
                            "profile_name": spec.profile_name,
                            "mcp_skipped_pi": true,
                            "skipped_count": custom_mcp.len(),
                            "text": format!("提示：当前档位「{}」（{}）不支持 MCP 注入，已跳过 {} 个自定义 MCP 工具。", spec.profile_name, agent.preset, custom_mcp.len()),
                        }),
                    );
                }
                let mut _worker_proxy: Option<LoopbackProxy> = None;
                let mut mcp_servers = Vec::new();
                if !is_pi && agent.supports_mcp {
                    let t = eng.tools();
                    let rid = run_id.clone();
                    let c_clone = ctx.clone();
                    let handler: LocalToolHandler = Arc::new(move |method, path, mut body| {
                        let t = t.clone();
                        let c = c_clone.clone();
                        let rid = rid.clone();
                        Box::pin(async move {
                            if let Some(obj) = body.as_object_mut() {
                                // 强制覆写 run_id，防止 worker 伪造篡改其他子代理的进度。
                                obj.insert("run_id".into(), json!(rid));
                            }
                            t.handle_http(&c, &method, &path, body).await
                        })
                    });
                    if let Ok(proxy) = LoopbackProxy::start_local(handler, true).await {
                        let ov = eng.bridge_exe.lock().unwrap().clone();
                        if let Ok(entry) =
                            build_bridge_mcp_server("chat-worker", &proxy, "worker", ov.as_deref())
                        {
                            mcp_servers.push(entry);
                        }
                        _worker_proxy = Some(proxy);
                    }
                    mcp_servers.extend(custom_mcp_to_acp(&custom_mcp));
                }

                let pending_perms: PendingPerms = Default::default();
                let had_approval_rejection = Arc::new(AtomicBool::new(false));
                let attempt_finished = Arc::new(AtomicBool::new(false));
                let (attempt_cancel_tx, attempt_cancel_rx) = watch::channel(false);
                let mut parent_cancel_rx = cancel_rx.clone();
                let (sink_tx, mut sink_rx) = mpsc::channel::<Value>(256);
                let start_msg = PromptStartMsg {
                    session_id: run_id.clone(),
                    run_id: Uuid::parse_str(&run_id).ok(),
                    acp_session_key: run.acp_session_key.clone(),
                    cwd: exec_dir.to_string_lossy().into_owned(),
                    agent: AgentConfig {
                        id: Some(agent.id.clone()),
                        preset: agent.preset.clone(),
                        cmd: agent.cmd.clone(),
                        env: agent.env.clone(),
                    },
                    model: run.model.clone(),
                    thinking_level: run.thinking_requested.clone(),
                    permission_policy: perm_policy.clone(),
                    text: prompt.clone(),
                    files: files.clone(),
                    attachments: attachments.clone(),
                    supervisor_mode: false,
                    isolate_default_customizations: false,
                    wakeup_id: None,
                    wakeup_token: None,
                    server_http_url: None,
                    worker_progress_token: None,
                    use_worktree: false, // 已在上方完成
                    task_id: Some(run_id.clone()),
                    base_branch: None,
                    mcp_servers,
                    allowed_mcp_prefix: None,
                    system_prompt: None,
                    subagent_mode: Some(run.mode.clone()),
                };

                // 写模式在启动 attempt 前对整个工作区（含运行前已脏文件与未跟踪文件内容）做指纹快照，
                // 避免仅依赖过滤后的展示 diff 漏判主档对原有脏文件的修改。
                let pre_attempt_fp = if run.mode == "write" {
                    let fp_dir = exec_dir.clone();
                    tokio::task::spawn_blocking(move || snapshot_git_workspace_fingerprint(&fp_dir))
                        .await
                        .ok()
                        .flatten()
                } else {
                    None
                };

                let perms_for_task = pending_perms.clone();
                let pcache = eng.perm_cache.clone();
                let runner_handle = tokio::spawn(acp_client::run_prompt_task(
                    start_msg,
                    sink_tx,
                    perms_for_task,
                    pcache,
                    attempt_cancel_rx,
                ));

                let start_seq = eng.store.next_subagent_turn_seq(&run_id).unwrap_or(2);
                let mut reducer =
                    TurnReducer::with_start_seq(&run_id, &run_id, TurnTarget::Subagent, start_seq);
                let mut last_remote_flush = Instant::now() - Duration::from_secs(1);
                let mut pending_remote: Vec<Value> = Vec::new();
                let mut last_text = String::new();
                let mut final_error: Option<String> = None;
                let mut saw_finished_event = false;
                let mut seen_any_event = false;
                let mut had_tool_call = false;
                let mut first_event_timed_out = false;
                let first_event_sleep =
                    tokio::time::sleep(Duration::from_secs(SUBAGENT_FIRST_EVENT_TIMEOUT_SECS));
                tokio::pin!(first_event_sleep);
                let mut flush_tick = tokio::time::interval(Duration::from_millis(100));
                flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

                loop {
                    let maybe_ev = tokio::select! {
                        ev = sink_rx.recv() => ev,
                        res = parent_cancel_rx.changed(), if !*attempt_cancel_tx.borrow() => {
                            if res.is_err() || *parent_cancel_rx.borrow() {
                                let _ = attempt_cancel_tx.send(true);
                            }
                            continue;
                        }
                        _ = &mut first_event_sleep, if !seen_any_event && !first_event_timed_out => {
                            first_event_timed_out = true;
                            final_error = Some(format!(
                                "档位「{}」启动超时（{}s 内未收到任何事件）",
                                spec.profile_name, SUBAGENT_FIRST_EVENT_TIMEOUT_SECS
                            ));
                            let _ = attempt_cancel_tx.send(true);
                            continue;
                        }
                        _ = flush_tick.tick(), if !pending_remote.is_empty() => {
                            if eng.remote_stream_subs.lock().unwrap().contains(&run_id) {
                                remote_seq += 1;
                                let batch = std::mem::take(&mut pending_remote);
                                if let Some(f) = eng.bridge.lock().unwrap().on_remote_stream.clone() {
                                    f(run_id.clone(), remote_seq, json!({ "batch": batch }));
                                }
                                last_remote_flush = Instant::now();
                            } else {
                                pending_remote.clear();
                            }
                            continue;
                        }
                    };
                    let Some(ev) = maybe_ev else {
                        break;
                    };
                    seen_any_event = true;
                    let kind = ev["kind"].as_str().unwrap_or("");
                    if matches!(kind, "tool_call" | "tool_call_update") {
                        had_tool_call = true;
                    }
                    if kind != "permission_request"
                        && run.status == "waiting_approval"
                        && pending_perms.lock().unwrap().is_empty()
                    {
                        run.status = "running".into();
                        run.updated_at = Utc::now().to_rfc3339();
                    }
                    // 拦截真实生效 thinking_level
                    if kind == "thinking_applied" {
                        if let Some(act) = ev["actual"].as_str().filter(|s| !s.is_empty()) {
                            run.thinking_actual = act.to_string();
                            run.updated_at = Utc::now().to_rfc3339();
                            sync_bound_source_server_id(&eng.store, &mut run);
                            let _ = eng.store.upsert_subagent_run_monotone(&mut run);
                            eng.emit_local(json!({ "type": "subagent_upserted", "run": run }));
                            eng.push_remote_run_status(&run);
                        }
                        continue;
                    }
                    // 权限请求：先查本地持久 permission_rules，未命中则创建紧凑审批条并异步等待（绝不阻塞主管！）
                    if kind == "permission_request" {
                        let req_id = ev["req_id"].as_str().unwrap_or("").to_string();
                        let tool_kind = ev["tool_kind"].as_str().unwrap_or("execute").to_string();
                        let command = ev["command"].as_str().unwrap_or("").to_string();
                        let norm_cmd = normalize_command_for_rule(&command);
                        let ident_key = run.identity_id.clone().unwrap_or_else(|| "*".into());
                        let cached_rule = eng
                            .store
                            .lookup_permission_rule(&ident_key, &run.cwd, &norm_cmd)
                            .ok()
                            .flatten()
                            .or_else(|| {
                                eng.store
                                    .lookup_permission_rule("*", &run.cwd, &norm_cmd)
                                    .ok()
                                    .flatten()
                            });
                        if let Some(rule) = cached_rule {
                            let choice = if rule.decision == "allow" {
                                "allow_always"
                            } else {
                                had_approval_rejection.store(true, Ordering::Release);
                                "reject_always"
                            };
                            if let Some(tx) = pending_perms.lock().unwrap().remove(&req_id) {
                                let _ = tx.send(choice.to_string());
                            }
                            continue;
                        }
                        let cfg = eng.store.config().unwrap_or_default();
                        let timeout_secs = cfg.approval_timeout_secs.max(60);
                        let now = Utc::now();
                        let appr = ApprovalRequest {
                            id: Uuid::new_v4().to_string(),
                            server_approval_id: None,
                            sync_uncertain: false,
                            conversation_id: run.conversation_id.clone(),
                            subagent_run_id: Some(run_id.clone()),
                            identity_id: run.identity_id.clone(),
                            identity_name: run.identity_name.clone(),
                            project_name: run.project_name.clone(),
                            cwd: run.cwd.clone(),
                            tool_kind: tool_kind.clone(),
                            tool_title: ev["reason"]
                                .as_str()
                                .unwrap_or("请求执行操作")
                                .chars()
                                .take(120)
                                .collect(),
                            normalized_cmd: norm_cmd,
                            command_preview: command.chars().take(500).collect(),
                            status: "pending".into(),
                            decided_by: None,
                            expires_at: Some(
                                (now + ChronoDuration::seconds(timeout_secs as i64)).to_rfc3339(),
                            ),
                            created_at: now.to_rfc3339(),
                            decided_at: None,
                        };
                        let appr_id = appr.id.clone();
                        let (wtx, wrx) = oneshot::channel::<String>();
                        eng.approval_waiters
                            .lock()
                            .unwrap()
                            .insert(appr_id.clone(), wtx);
                        let _ = eng.store.upsert_approval(&appr);
                        run.status = "waiting_approval".into();
                        run.updated_at = Utc::now().to_rfc3339();
                        let _ = eng.store.upsert_subagent_run_monotone(&mut run);
                        eng.emit_local(json!({ "type": "subagent_upserted", "run": run }));
                        eng.push_remote_run_status(&run);
                        eng.notify_approval_created(appr).await;

                        let perms_clone = pending_perms.clone();
                        let eng_wait = eng.clone();
                        let rid_wait = run_id.clone();
                        let rej_flag = had_approval_rejection.clone();
                        let done_flag = attempt_finished.clone();
                        let active_ref = active_attempt.clone();
                        tokio::spawn(async move {
                            let decision = match tokio::time::timeout(
                                Duration::from_secs(timeout_secs),
                                wrx,
                            )
                            .await
                            {
                                Ok(Ok(d)) => d,
                                Ok(Err(_)) => {
                                    // attempt 结束时清理 waiter 会主动 drop tx，不能误判为用户拒绝。
                                    if done_flag.load(Ordering::Acquire) {
                                        return;
                                    }
                                    "reject_once".to_string()
                                }
                                Err(_) => {
                                    if done_flag.load(Ordering::Acquire) {
                                        return;
                                    }
                                    let _ = eng_wait.apply_approval_decision(
                                        &appr_id,
                                        "timed_out",
                                        Some("系统超时"),
                                    );
                                    "reject_once".to_string()
                                }
                            };
                            let mapped = match decision.as_str() {
                                "allow_once" | "allow_always" | "reject_once" | "reject_always" => {
                                    decision
                                }
                                _ => "reject_once".into(),
                            };
                            if matches!(mapped.as_str(), "reject_once" | "reject_always") {
                                rej_flag.store(true, Ordering::Release);
                            }
                            if let Some(tx) = perms_clone.lock().unwrap().remove(&req_id) {
                                let _ = tx.send(mapped);
                            }
                            // 仅在单事务内原子校验 status == waiting_approval 且 attempt_index 匹配时复位为 running，
                            // 防止旧 waiter 持有过期快照覆盖主循环已落库的终态、档位或尝试记录。
                            if !done_flag.load(Ordering::Acquire)
                                && active_ref.load(Ordering::Acquire) == attempt_index
                            {
                                if let Ok(Some(r)) = eng_wait.store.resume_waiting_approval_run(
                                    &rid_wait,
                                    attempt_index,
                                    &Utc::now().to_rfc3339(),
                                ) {
                                    if !done_flag.load(Ordering::Acquire)
                                        && active_ref.load(Ordering::Acquire) == attempt_index
                                    {
                                        eng_wait.emit_local(
                                            json!({ "type": "subagent_upserted", "run": r }),
                                        );
                                        eng_wait.push_remote_run_status(&r);
                                    }
                                }
                            }
                        });
                        continue;
                    }

                    // 经 TurnReducer 归并 -> 先落本地 SQLite，再推本地/远程流
                    let delta = reducer.apply(&ev);
                    if let Some(sr) = delta.session_ready {
                        if sr.acp_session_key.is_some() {
                            run.acp_session_key = sr.acp_session_key;
                        }
                        if let Some(act) = sr.thinking_actual.filter(|s| !s.is_empty()) {
                            run.thinking_actual = act;
                        }
                        run.updated_at = Utc::now().to_rfc3339();
                        sync_bound_source_server_id(&eng.store, &mut run);
                        let _ = eng.store.upsert_subagent_run_monotone(&mut run);
                    }
                    for turn in delta.upserted_turns {
                        if turn.role == "tool_call" {
                            had_tool_call = true;
                        }
                        if turn.role == "agent_text" {
                            if let Some(t) = turn.payload["text"].as_str() {
                                last_text = t.to_string();
                            }
                        }
                        let _ = eng.store.upsert_subagent_turn(&turn);
                        eng.emit_local(json!({
                            "type": "subagent_turn",
                            "run_id": run_id,
                            "turn": turn,
                        }));
                        if eng.remote_stream_subs.lock().unwrap().contains(&run_id) {
                            pending_remote.push(json!({ "kind": "turn", "turn": turn }));
                        }
                    }
                    if let Some(diff) = delta.diff {
                        run.diff = diff;
                    }
                    if let Some(fin) = delta.finished {
                        saw_finished_event = true;
                        if let Some(e) = fin.error {
                            if final_error.is_none() {
                                final_error = Some(e);
                            }
                        }
                    }

                    // 100ms 合并扇出到远程订阅者（非阻塞 try_send）
                    if !pending_remote.is_empty()
                        && last_remote_flush.elapsed() >= Duration::from_millis(100)
                    {
                        remote_seq += 1;
                        let batch = std::mem::take(&mut pending_remote);
                        if let Some(f) = eng.bridge.lock().unwrap().on_remote_stream.clone() {
                            f(run_id.clone(), remote_seq, json!({ "batch": batch }));
                        }
                        last_remote_flush = Instant::now();
                    }
                }
                if let Err(join_err) = runner_handle.await {
                    if final_error.is_none() {
                        final_error = Some(format!("子代理执行任务异常中止：{join_err}"));
                    }
                }
                if !saw_finished_event && final_error.is_none() && !*cancel_rx.borrow() {
                    final_error = Some("子代理进程在发出结束事件前异常退出".into());
                }

                // 立即收口本 attempt 残留的 pending 审批与 waiter，避免污染后续回退档位。
                attempt_finished.store(true, Ordering::Release);
                pending_perms.lock().unwrap().clear();
                eng.cancel_pending_approvals_for_run(&run_id);

                // 刷出剩余远程流缓冲
                if !pending_remote.is_empty()
                    && eng.remote_stream_subs.lock().unwrap().contains(&run_id)
                {
                    remote_seq += 1;
                    if let Some(f) = eng.bridge.lock().unwrap().on_remote_stream.clone() {
                        f(run_id.clone(), remote_seq, json!({ "batch": pending_remote }));
                    }
                }

                // 差量 diff：以运行前 baseline_commit 为基准并包含未跟踪新文件，过滤运行前脏文件（除非 worktree 隔离）
                let raw_diffs = crate::command::collect_git_diffs_since(
                    &exec_dir,
                    run.baseline_commit.as_deref(),
                )
                .await;
                run.diff = filter_baseline_diffs(raw_diffs, &base_dirty, run.use_worktree);
                let workspace_changed_or_unverified = if run.mode == "write" {
                    let fp_dir = exec_dir.clone();
                    let post_attempt_fp = tokio::task::spawn_blocking(move || {
                        snapshot_git_workspace_fingerprint(&fp_dir)
                    })
                    .await
                    .ok()
                    .flatten();
                    match (pre_attempt_fp, post_attempt_fp) {
                        (Some(before), Some(after)) => before != after,
                        // 无法可靠比对（如非 Git 目录或 git 执行失败）时保守停止写模式自动回退。
                        _ => true,
                    }
                } else {
                    false
                };
                let has_new_diff =
                    diff_is_non_empty(&run.diff) || workspace_changed_or_unverified;

                let is_cancelled = *cancel_rx.borrow();
                let attempt_status = if is_cancelled {
                    "cancelled"
                } else if final_error.is_some() {
                    "failed"
                } else {
                    "completed"
                };

                // 若子代理在取消或异常退出前未发出 prompt_done/error，强制收口所有残留活跃轮次。
                let settled = reducer.finish(attempt_status, final_error.clone());
                if !settled.upserted_turns.is_empty() {
                    let mut settled_remote = Vec::new();
                    for turn in settled.upserted_turns {
                        let _ = eng.store.upsert_subagent_turn(&turn);
                        eng.emit_local(json!({
                            "type": "subagent_turn",
                            "run_id": run_id,
                            "turn": turn,
                        }));
                        if eng.remote_stream_subs.lock().unwrap().contains(&run_id) {
                            settled_remote.push(json!({ "kind": "turn", "turn": turn }));
                        }
                    }
                    if !settled_remote.is_empty() {
                        remote_seq += 1;
                        if let Some(f) = eng.bridge.lock().unwrap().on_remote_stream.clone() {
                            f(run_id.clone(), remote_seq, json!({ "batch": settled_remote }));
                        }
                    }
                }

                let done_at = Utc::now().to_rfc3339();
                if let Some(a) = run.attempts.get_mut(attempt_pos) {
                    a.status = attempt_status.into();
                    a.error_text = final_error.clone();
                    a.finished_at = Some(done_at);
                }

                if is_cancelled {
                    eng.finalize_subagent_run(run, "cancelled", None, None, false, started, &ctx)
                        .await;
                    return;
                }
                if final_error.is_none() {
                    let summary = if !last_text.trim().is_empty() {
                        Some(last_text.trim().chars().take(600).collect())
                    } else {
                        None
                    };
                    eng.finalize_subagent_run(
                        run,
                        "completed",
                        summary,
                        None,
                        mcp_skipped_pi,
                        started,
                        &ctx,
                    )
                    .await;
                    return;
                }

                let err_str = final_error.clone().unwrap_or_else(|| "未知错误".into());
                match decide_attempt_fallback(
                    &run.mode,
                    false,
                    false,
                    had_approval_rejection.load(Ordering::Acquire),
                    had_tool_call,
                    has_new_diff,
                    has_next,
                    &err_str,
                ) {
                    FallbackDecision::RetryNext { .. } => {
                        let next = &queue[idx + 1];
                        let short_err: String = err_str.chars().take(240).collect();
                        eng.emit_step(
                            &run.conversation_id,
                            run.brain_run_id.as_deref().unwrap_or(""),
                            "subagent",
                            &format!("{} 失败，自动回退至 {}", spec.profile_name, next.profile_name),
                            Some(run.project_name.clone()),
                            false,
                        );
                        eng.emit_system_subagent_turn(
                            &run_id,
                            &mut remote_seq,
                            json!({
                                "kind": "fallback_switch",
                                "attempt_index": attempt_index + 1,
                                "from_profile": spec.profile_name,
                                "to_profile": next.profile_name,
                                "reason": short_err,
                                "text": format!("档位「{}」执行失败（{}），已自动回退至「{}」。", spec.profile_name, short_err, next.profile_name),
                            }),
                        );
                        continue;
                    }
                    FallbackDecision::Stop { reason } => {
                        let final_msg = if has_next {
                            format!("{err_str}（未自动回退：{reason}）")
                        } else {
                            err_str
                        };
                        let summary = if !last_text.trim().is_empty() {
                            Some(last_text.trim().chars().take(600).collect())
                        } else {
                            None
                        };
                        eng.finalize_subagent_run(
                            run,
                            "failed",
                            summary,
                            Some(final_msg),
                            mcp_skipped_pi,
                            started,
                            &ctx,
                        )
                        .await;
                        return;
                    }
                }
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn finalize_subagent_run(
        self: &Arc<Self>,
        mut run: SubagentRun,
        status: &str,
        summary: Option<String>,
        error: Option<String>,
        mcp_skipped_pi: bool,
        started: Instant,
        ctx: &ToolCallContext,
    ) {
        self.active_subagent_cancels.lock().unwrap().remove(&run.id);
        self.cancel_pending_approvals_for_run(&run.id);
        let now = Utc::now().to_rfc3339();
        run.status = status.to_string();
        run.summary = summary.clone();
        run.error_text = error.clone();
        run.elapsed_ms = Some(started.elapsed().as_millis() as i64);
        run.finished_at = Some(now.clone());
        run.updated_at = now;
        sync_bound_source_server_id(&self.store, &mut run);
        let _ = self.store.upsert_subagent_run_monotone(&mut run);
        self.emit_local(json!({ "type": "subagent_upserted", "run": run }));
        if self.remote_stream_subs.lock().unwrap().contains(&run.id) {
            if let Some(f) = self.bridge.lock().unwrap().on_remote_stream.clone() {
                f(
                    run.id.clone(),
                    i64::MAX,
                    json!({ "kind": "done", "status": run.status, "summary": run.summary, "error": run.error_text, "run": run }),
                );
            }
        }

        // 完成后自动带原消息引用唤醒主管整理回答（取消除外）
        if matches!(status, "completed" | "failed") {
            let thinking_note = if !run.thinking_actual.is_empty()
                && !run.thinking_requested.is_empty()
                && !run.thinking_actual.eq_ignore_ascii_case(&run.thinking_requested)
            {
                format!(
                    "（思考档位 {} → 实际 {}）",
                    run.thinking_requested, run.thinking_actual
                )
            } else if !run.thinking_actual.is_empty() {
                format!("（thinking={}）", run.thinking_actual)
            } else {
                String::new()
            };
            let profile_note = if !run.profile_name.trim().is_empty() {
                format!("，档位={}", run.profile_name)
            } else {
                String::new()
            };
            let fallback_note = if run.attempts.len() > 1 {
                let trail = run
                    .attempts
                    .iter()
                    .map(|a| format!("{}[{}]", a.profile_name, a.status))
                    .collect::<Vec<_>>()
                    .join(" → ");
                format!("\n尝试轨迹：{trail}")
            } else {
                String::new()
            };
            let pi_note = if mcp_skipped_pi {
                "\n注意：当前档位不支持 MCP 注入，本次已跳过自定义 MCP 工具。"
            } else {
                ""
            };
            let diff_count = run.diff.as_array().map(|a| a.len()).unwrap_or(0);
            let diff_note = if status == "failed" && diff_count > 0 {
                format!("\n当前工作区已有 {diff_count} 项变更（可调用 read_subagent_diff 检查后再决定是否继续）。")
            } else {
                String::new()
            };
            let body = if status == "completed" {
                format!(
                    "子代理 `{}` (run_id={}, 项目={}{}, 模型={}{}) 已完成，耗时 {}ms。{}{}\n摘要：\n{}",
                    run.identity_name,
                    run.id,
                    run.project_name,
                    profile_note,
                    run.model,
                    thinking_note,
                    run.elapsed_ms.unwrap_or(0),
                    fallback_note,
                    pi_note,
                    summary.unwrap_or_else(|| "（无文本输出，可调用 read_subagent_output 查看）".into()),
                )
            } else {
                format!(
                    "子代理 `{}` (run_id={}, 项目={}{}) 执行失败：{}{}{}{}\n请简洁告知用户原因及建议下一步。",
                    run.identity_name,
                    run.id,
                    run.project_name,
                    profile_note,
                    error.unwrap_or_else(|| "未知错误".into()),
                    fallback_note,
                    diff_note,
                    pi_note,
                )
            };
            self.trigger_wakeup(WakeupRequest {
                conversation_id: run.conversation_id.clone(),
                conv_type: ctx.conv_type.clone(),
                trigger_kind: "subagent_done".into(),
                source_client_msg_id: run.source_client_msg_id.clone().unwrap_or_default(),
                source_server_msg_id: run.source_server_msg_id.clone(),
                requester_user_id: ctx.requester_user_id.clone(),
                requester_name: "系统".into(),
                requester_host_role: ctx.requester_host_role.clone(),
                content: body,
                reply_to_id: run.source_server_msg_id.clone(),
                reply_to_preview: None,
                attachments: Vec::new(),
                extra_subagent_refs: vec![run.id.clone()],
                ai_context: None,
            });
        }
    }

    // ---- 桌面端专属 `Agent` Tab 直连本地 SQLite 会话 ----

    pub fn start_direct_prompt(
        self: &Arc<Self>,
        session_id: &str,
        text: &str,
        model: Option<String>,
        thinking_level: Option<String>,
        permission_policy: Option<String>,
    ) -> Result<crate::store::DirectTurn, String> {
        let mut sess = self
            .store
            .get_direct_session(session_id)?
            .ok_or_else(|| format!("未找到直连会话：{session_id}"))?;
        if sess.running
            || self
                .active_direct_cancels
                .lock()
                .unwrap()
                .contains_key(session_id)
        {
            return Err("当前直连会话正在执行中，请等待完成或先取消".into());
        }
        let agent = self
            .store
            .get_agent(&sess.agent_id)?
            .ok_or_else(|| format!("未找到 Agent：{}", sess.agent_id))?;
        self.check_agent_exec(&agent, Some(Path::new(&sess.cwd)))?;
        if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
            sess.selected_model = m;
        }
        if let Some(t) = thinking_level {
            sess.thinking_level = t;
        }
        if let Some(p) = permission_policy.filter(|s| !s.trim().is_empty()) {
            sess.permission_policy = p;
        }
        let local_policy = self.store.local_policy().unwrap_or_default();
        if sess.permission_policy == "allow_all" && !local_policy.allow_all_local {
            sess.permission_policy = "auto_read".into();
        }
        let existing = self.store.list_direct_turns(session_id)?;
        let next_seq = existing.iter().map(|t| t.seq).max().unwrap_or(0) + 1;
        let now = Utc::now().to_rfc3339();
        let user_turn = crate::store::DirectTurn {
            id: Uuid::new_v4().to_string(),
            session_id: session_id.to_string(),
            seq: next_seq,
            role: "user".into(),
            status: "done".into(),
            payload: json!({ "text": text }),
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        self.store.upsert_direct_turn(&user_turn)?;
        sess.running = true;
        sess.updated_at = now;
        self.store.upsert_direct_session(&sess)?;
        self.emit_local(json!({ "type": "direct_session_upserted", "session": sess }));
        self.emit_local(json!({ "type": "direct_turn", "session_id": session_id, "turn": user_turn }));

        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.active_direct_cancels
            .lock()
            .unwrap()
            .insert(session_id.to_string(), cancel_tx);

        let eng = self.clone();
        let sid = session_id.to_string();
        let prompt = text.to_string();
        tokio::spawn(async move {
            let (sink_tx, mut sink_rx) = mpsc::channel::<Value>(256);
            let msg = PromptStartMsg {
                session_id: sid.clone(),
                run_id: Some(Uuid::new_v4()),
                acp_session_key: sess.acp_session_key.clone(),
                cwd: sess.cwd.clone(),
                agent: AgentConfig {
                    id: Some(agent.id.clone()),
                    preset: agent.preset.clone(),
                    cmd: agent.cmd.clone(),
                    env: agent.env.clone(),
                },
                model: sess.selected_model.clone(),
                thinking_level: sess.thinking_level.clone(),
                permission_policy: sess.permission_policy.clone(),
                text: prompt,
                files: Vec::new(),
                attachments: Vec::new(),
                supervisor_mode: false,
                isolate_default_customizations: false,
                wakeup_id: None,
                wakeup_token: None,
                server_http_url: None,
                worker_progress_token: None,
                use_worktree: false,
                task_id: None,
                base_branch: None,
                mcp_servers: Vec::new(),
                allowed_mcp_prefix: None,
                system_prompt: None,
                subagent_mode: None,
            };
            let perms = eng.direct_pending_perms.clone();
            let pcache = eng.perm_cache.clone();
            let h = tokio::spawn(acp_client::run_prompt_task(
                msg, sink_tx, perms, pcache, cancel_rx,
            ));
            let mut reducer = TurnReducer::with_target(&sid, &sid, TurnTarget::Direct);
            let mut seq_offset = next_seq;
            while let Some(ev) = sink_rx.recv().await {
                if ev["kind"].as_str() == Some("permission_request") {
                    seq_offset += 1;
                    let now = Utc::now().to_rfc3339();
                    let pturn = crate::store::DirectTurn {
                        id: Uuid::new_v4().to_string(),
                        session_id: sid.clone(),
                        seq: seq_offset,
                        role: "permission".into(),
                        status: "pending".into(),
                        payload: ev.clone(),
                        created_at: now.clone(),
                        updated_at: now,
                    };
                    let _ = eng.store.upsert_direct_turn(&pturn);
                    eng.emit_local(json!({ "type": "direct_turn", "session_id": sid, "turn": pturn }));
                    continue;
                }
                let delta = reducer.apply(&ev);
                if let Some(sr) = delta.session_ready {
                    if sr.acp_session_key.is_some() {
                        sess.acp_session_key = sr.acp_session_key;
                    }
                }
                for t in delta.upserted_turns {
                    let dt = crate::store::DirectTurn {
                        id: t.id,
                        session_id: sid.clone(),
                        seq: next_seq + t.seq,
                        role: t.role,
                        status: t.status,
                        payload: t.payload,
                        created_at: t.created_at,
                        updated_at: t.updated_at,
                    };
                    let _ = eng.store.upsert_direct_turn(&dt);
                    eng.emit_local(json!({ "type": "direct_turn", "session_id": sid, "turn": dt }));
                }
                if let Some(diff) = delta.diff {
                    sess.diff = diff;
                }
            }
            let _ = h.await;
            eng.active_direct_cancels.lock().unwrap().remove(&sid);
            sess.running = false;
            sess.updated_at = Utc::now().to_rfc3339();
            let _ = eng.store.upsert_direct_session(&sess);
            eng.emit_local(json!({ "type": "direct_session_upserted", "session": sess }));
        });

        Ok(user_turn)
    }

    pub fn cancel_direct_prompt(&self, session_id: &str) {
        if let Some(tx) = self.active_direct_cancels.lock().unwrap().get(session_id) {
            let _ = tx.send(true);
        }
    }

    pub fn reply_direct_permission(&self, req_id: &str, option_id: &str) {
        if let Some(tx) = self.direct_pending_perms.lock().unwrap().remove(req_id) {
            let _ = tx.send(option_id.to_string());
        }
    }

    /// 本地 15s 定时唤醒 + 热池空闲回收 + 留存清理循环。
    pub fn spawn_background_loop(self: &Arc<Self>, mut stop_rx: watch::Receiver<bool>) {
        let eng = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(15));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut ticks: u64 = 0;
            loop {
                tokio::select! {
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() { break; }
                    }
                    _ = tick.tick() => {
                        ticks = ticks.wrapping_add(1);
                        eng.tick_due_schedules();
                        if ticks % 4 == 0 {
                            let ttl = Duration::from_secs(eng.store.config().unwrap_or_default().warm_ttl_secs.max(30));
                            let warm_opt = { eng.warm_driver.lock().unwrap().clone() };
                            if let Some(w) = warm_opt {
                                w.reap_idle(ttl).await;
                            }
                        }
                        if ticks % 120 == 0 {
                            let _ = eng.store.prune_retention(50, 500 * 1024 * 1024);
                        }
                    }
                }
            }
        });
    }

    pub fn tick_due_schedules(self: &Arc<Self>) -> usize {
        if self.remote_supervisor_disabled() {
            return 0;
        }
        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        let _ = self.store.disable_expired_schedules(&now_iso);
        let Ok(due) = self.store.list_due_schedules(&now_iso) else {
            return 0;
        };
        let mut fired = 0;
        for mut s in due {
            if crate::guardrails::is_schedule_expired(&s, now) {
                s.enabled = false;
                s.updated_at = now_iso.clone();
                let _ = self.store.upsert_schedule(&s);
                continue;
            }
            s.run_count += 1;
            s.last_run_at = Some(now_iso.clone());
            s.updated_at = now_iso.clone();
            advance_schedule_skip_missed(&mut s, now);
            if let Err(e) = self.store.upsert_schedule(&s) {
                eprintln!("[supervisor] persist advanced schedule {} failed: {e}", s.id);
                continue;
            }
            self.trigger_wakeup(WakeupRequest {
                conversation_id: s.conversation_id.clone(),
                conv_type: "dm".into(),
                trigger_kind: "cron".into(),
                source_client_msg_id: String::new(),
                source_server_msg_id: None,
                requester_user_id: "cron".into(),
                requester_name: format!("定时任务({})", s.name),
                requester_host_role: Some("owner".into()),
                content: s.prompt.clone(),
                reply_to_id: None,
                reply_to_preview: None,
                attachments: Vec::new(),
                extra_subagent_refs: Vec::new(),
                ai_context: None,
            });
            fired += 1;
        }
        fired
    }
}

fn advance_schedule_skip_missed(s: &mut Schedule, now: chrono::DateTime<Utc>) {
    if crate::guardrails::is_schedule_expired(s, now)
        || s.max_runs.is_some_and(|m| s.run_count >= m)
    {
        s.enabled = false;
        return;
    }
    match s.schedule_kind.as_str() {
        "once" => {
            s.enabled = false;
        }
        "interval" => {
            let min_secs = crate::guardrails::MIN_SCHEDULE_INTERVAL_SECS;
            let secs = s.interval_secs.unwrap_or(min_secs).max(min_secs);
            s.interval_secs = Some(secs);
            s.next_run_at = (now + ChronoDuration::seconds(secs)).to_rfc3339();
        }
        "cron" => {
            if let Some(next) = s
                .cron_expr
                .as_deref()
                .and_then(|e| CronExpr::parse(e).ok())
                .and_then(|c| c.next_after(now))
            {
                s.next_run_at = next.to_rfc3339();
            } else {
                s.enabled = false;
            }
        }
        _ => {
            s.enabled = false;
        }
    }
    if s.enabled {
        if let Some(exp) = s
            .expires_at
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            if crate::guardrails::rfc3339_lte(exp, &s.next_run_at) {
                s.enabled = false;
            }
        }
    }
}

/// 合并本地策略、身份策略、用户本轮选择与工具显式请求，取最严格的一项（ask < auto_read < allow_all）。
/// 任何未知或空值都会被忽略，绝不允许借未知值放宽权限。
fn resolve_effective_permission_policy(
    allow_all_local: bool,
    identity_policy: &str,
    user_turn_policy: Option<&str>,
    tool_requested_policy: Option<&str>,
) -> String {
    fn rank(p: &str) -> u8 {
        match p {
            "ask" => 0,
            "auto_read" => 1,
            "allow_all" => 2,
            _ => 1,
        }
    }
    fn parse_valid(raw: &str) -> Option<&'static str> {
        match raw.trim() {
            "ask" => Some("ask"),
            "auto_read" => Some("auto_read"),
            "allow_all" => Some("allow_all"),
            _ => None,
        }
    }
    let mut effective = parse_valid(identity_policy).unwrap_or("auto_read");
    if !allow_all_local && rank(effective) > rank("auto_read") {
        effective = "auto_read";
    }
    if let Some(u) = user_turn_policy.and_then(parse_valid) {
        if rank(u) < rank(effective) {
            effective = u;
        }
    }
    if let Some(t) = tool_requested_policy.and_then(parse_valid) {
        if rank(t) < rank(effective) {
            effective = t;
        }
    }
    effective.to_string()
}

fn sync_bound_source_server_id(store: &HostStore, run: &mut SubagentRun) {
    if run.source_server_msg_id.is_some() {
        return;
    }
    if let Some(cmid) = run
        .source_client_msg_id
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        if let Ok(Some(pm)) = store.get_processed_by_client_id(cmid) {
            if pm.server_msg_id.is_some() {
                run.source_server_msg_id = pm.server_msg_id;
            }
        }
    }
}

pub const MAX_SUBAGENT_FALLBACK_ATTEMPTS: usize = 5;
const SUBAGENT_FIRST_EVENT_TIMEOUT_SECS: u64 = 90;

#[derive(Debug, Clone)]
pub struct AttemptSpec {
    pub profile_id: Option<String>,
    pub profile_name: String,
    pub agent_id: String,
    pub agent_name: String,
    pub preset: String,
    pub agent: Option<LocalAgent>,
    pub model: String,
    pub thinking_level: String,
    pub missing_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FallbackDecision {
    RetryNext { reason: String },
    Stop { reason: String },
}

fn format_available_identities(store: &HostStore) -> Result<String, String> {
    let names: Vec<String> = store
        .list_identities()?
        .into_iter()
        .map(|i| i.name)
        .collect();
    Ok(if names.is_empty() {
        "（尚未配置任何子代理身份）".into()
    } else {
        names.join("、")
    })
}

fn compose_nosession_retry_prompt(original_prompt: &str, followup_prompt: &str) -> String {
    let orig = original_prompt.trim();
    let fu = followup_prompt.trim();
    if orig.is_empty() || orig == fu {
        followup_prompt.to_string()
    } else {
        format!("原始任务（前次未成功建立会话）：\n{orig}\n\n---\n\n本次追问/补充要求：\n{fu}")
    }
}

fn format_allowed_profiles(resolved: &[ResolvedIdentityProfile]) -> String {
    resolved
        .iter()
        .map(|p| {
            let ag = p.agent_name.as_deref().unwrap_or("缺失Agent");
            if p.preference.trim().is_empty() {
                format!("{}. {} (id={}, agent={})", p.order, p.profile_name, p.profile_id, ag)
            } else {
                format!(
                    "{}. {} (id={}, agent={}, 偏好={})",
                    p.order, p.profile_name, p.profile_id, ag, p.preference
                )
            }
        })
        .collect::<Vec<_>>()
        .join("；")
}

/// 根据子代理身份的有序 `ModelProfile` 绑定列表及可选点名参数，解析本次派发的候选尝试队列。
/// - 匹配顺序：`profile_id` 精确 → `profile_name` 忽略大小写 → 该身份绑定列表内唯一匹配的 `agent_name`/`agent_preset`。
/// - 队列顺序：未指定 `[1,2,3...]`；指定 `k` 且 `!no_fallback` 为 `[k, 其余按列表从上到下...]`；`no_fallback=true` 为 `[k]`。
pub fn build_identity_attempt_queue(
    ident: &SubagentIdentity,
    profiles_by_id: &HashMap<String, ModelProfile>,
    agents_by_id: &HashMap<String, LocalAgent>,
    requested_profile_id: Option<&str>,
    requested_profile_name: Option<&str>,
    no_fallback: bool,
    max_attempts: usize,
) -> Result<Vec<AttemptSpec>, String> {
    let resolved = resolve_identity_profiles_pure(ident, profiles_by_id, agents_by_id);
    if resolved.is_empty() {
        return Err(format!(
            "子代理「{}」尚未绑定任何模型档位，请先在配置中绑定",
            ident.name
        ));
    }
    let req_id = requested_profile_id.map(str::trim).filter(|s| !s.is_empty());
    let req_name = requested_profile_name
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let match_by_name = |needle: &str| -> Result<usize, String> {
        if let Some(pos) = resolved
            .iter()
            .position(|p| p.profile_name.trim().eq_ignore_ascii_case(needle))
        {
            return Ok(pos);
        }
        let fuzzy: Vec<usize> = resolved
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                p.agent_name
                    .as_deref()
                    .is_some_and(|n| n.trim().eq_ignore_ascii_case(needle))
                    || p.agent_preset
                        .as_deref()
                        .is_some_and(|pr| pr.trim().eq_ignore_ascii_case(needle))
            })
            .map(|(idx, _)| idx)
            .collect();
        match fuzzy.as_slice() {
            [only] => Ok(*only),
            [] => Err(format!(
                "模型档位 `{needle}` 不在子代理「{}」的已绑定列表中。允许的档位：{}",
                ident.name,
                format_allowed_profiles(&resolved)
            )),
            many => {
                let cands = many
                    .iter()
                    .map(|&i| format!("{} (id={})", resolved[i].profile_name, resolved[i].profile_id))
                    .collect::<Vec<_>>()
                    .join("、");
                Err(format!(
                    "指定的 `{needle}` 在子代理「{}」中匹配到多个档位（{cands}），请改用精确 profile_name 或 profile_id",
                    ident.name
                ))
            }
        }
    };

    let chosen_idx: Option<usize> = if let Some(pid) = req_id {
        let Some(pos) = resolved.iter().position(|p| p.profile_id == pid) else {
            return Err(format!(
                "模型档位 id=`{pid}` 不在子代理「{}」的已绑定列表中。允许的档位：{}",
                ident.name,
                format_allowed_profiles(&resolved)
            ));
        };
        if let Some(pname) = req_name {
            let name_pos = match_by_name(pname)?;
            if name_pos != pos {
                return Err(format!(
                    "profile_id `{pid}`（{}）与 profile_name `{pname}` 指向不同档位",
                    resolved[pos].profile_name
                ));
            }
        }
        Some(pos)
    } else if let Some(pname) = req_name {
        Some(match_by_name(pname)?)
    } else {
        None
    };

    let mut order: Vec<usize> = Vec::with_capacity(resolved.len());
    match chosen_idx {
        Some(idx) => {
            order.push(idx);
            if !no_fallback {
                for i in 0..resolved.len() {
                    if i != idx {
                        order.push(i);
                    }
                }
            }
        }
        None => {
            if no_fallback {
                order.push(0);
            } else {
                order.extend(0..resolved.len());
            }
        }
    }
    order.truncate(max_attempts.max(1));

    Ok(order
        .into_iter()
        .map(|i| {
            let p = &resolved[i];
            if p.missing_profile && p.agent_id.is_empty() {
                AttemptSpec {
                    profile_id: (!p.profile_id.is_empty()).then(|| p.profile_id.clone()),
                    profile_name: p.profile_name.clone(),
                    agent_id: String::new(),
                    agent_name: "缺失档位".into(),
                    preset: String::new(),
                    agent: None,
                    model: String::new(),
                    thinking_level: String::new(),
                    missing_reason: Some(format!("绑定的模型档位不存在：{}", p.profile_id)),
                }
            } else if let Some(ag) = agents_by_id.get(&p.agent_id).cloned() {
                AttemptSpec {
                    profile_id: (!p.profile_id.is_empty()).then(|| p.profile_id.clone()),
                    profile_name: p.profile_name.clone(),
                    agent_id: ag.id.clone(),
                    agent_name: ag.name.clone(),
                    preset: ag.preset.clone(),
                    agent: Some(ag),
                    model: p.model.clone(),
                    thinking_level: p.thinking_level.clone(),
                    missing_reason: None,
                }
            } else {
                AttemptSpec {
                    profile_id: (!p.profile_id.is_empty()).then(|| p.profile_id.clone()),
                    profile_name: p.profile_name.clone(),
                    agent_id: p.agent_id.clone(),
                    agent_name: "已删除 Agent".into(),
                    preset: String::new(),
                    agent: None,
                    model: p.model.clone(),
                    thinking_level: p.thinking_level.clone(),
                    missing_reason: Some(format!(
                        "档位「{}」引用的本机 Agent 不存在：{}",
                        p.profile_name, p.agent_id
                    )),
                }
            }
        })
        .collect())
}

/// 无副作用自动回退判定（v1）：
/// - `read` 模式除取消、致命目录校验失败、本轮审批拒绝/超时外，一律自动回退；
/// - `write` 模式仅在未触发 `tool_call` 且 diff 为空时自动回退，防止重复副作用。
#[allow(clippy::too_many_arguments)]
pub fn decide_attempt_fallback(
    mode: &str,
    cancelled: bool,
    fatal_gate_error: bool,
    had_approval_rejection: bool,
    had_tool_call: bool,
    has_new_diff: bool,
    has_next_candidate: bool,
    error_text: &str,
) -> FallbackDecision {
    if cancelled {
        return FallbackDecision::Stop {
            reason: "任务已取消".into(),
        };
    }
    if fatal_gate_error {
        return FallbackDecision::Stop {
            reason: format!("前置目录/路径校验失败：{error_text}"),
        };
    }
    if had_approval_rejection {
        return FallbackDecision::Stop {
            reason: "本轮曾发生权限审批拒绝或超时，停止自动回退以避免重复审批".into(),
        };
    }
    if mode == "write" && (had_tool_call || has_new_diff) {
        return FallbackDecision::Stop {
            reason: "写模式已执行工具或产生文件变更，为避免重复副作用停止自动回退，交由主管决定".into(),
        };
    }
    if !has_next_candidate {
        return FallbackDecision::Stop {
            reason: "已耗尽所有候选模型档位".into(),
        };
    }
    FallbackDecision::RetryNext {
        reason: error_text.to_string(),
    }
}

fn diff_is_non_empty(diff: &Value) -> bool {
    match diff {
        Value::Array(arr) => !arr.is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::String(s) => !s.trim().is_empty(),
        _ => false,
    }
}

fn agent_name_of(store: &HostStore, run_id: &str) -> String {
    store
        .get_subagent_run(run_id)
        .ok()
        .flatten()
        .map(|r| r.agent_name)
        .unwrap_or_default()
}

pub fn approval_to_view(
    a: &ApprovalRequest,
    host_id: &str,
    supervisor_bot_id: Option<&str>,
) -> Value {
    json!({
        "id": a.server_approval_id.as_deref().unwrap_or(&a.id),
        "local_id": a.id,
        "server_approval_id": a.server_approval_id,
        "host_id": host_id,
        "supervisor_bot_id": supervisor_bot_id,
        "conversation_id": a.conversation_id,
        "message_id": null,
        "subagent_run_id": a.subagent_run_id,
        "identity_name": a.identity_name,
        "project_name": a.project_name,
        "cwd": a.cwd,
        "tool_kind": a.tool_kind,
        "tool_title": a.tool_title,
        "command_preview": a.command_preview,
        "status": a.status,
        "decided_by_user_id": null,
        "decided_by_name": a.decided_by,
        "can_operate": true,
        "expires_at": a.expires_at,
        "created_at": a.created_at,
        "decided_at": a.decided_at,
    })
}

fn snapshot_git_baseline(dir: &Path) -> (Option<String>, Vec<String>) {
    let dir_s = dir.to_string_lossy().into_owned();
    let commit = std::process::Command::new("git")
        .args([
            "-c",
            "core.hooksPath=",
            "-c",
            "core.fsmonitor=false",
            "-C",
            &dir_s,
            "rev-parse",
            "HEAD",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    let dirty = std::process::Command::new("git")
        .args([
            "-c",
            "core.hooksPath=",
            "-c",
            "core.fsmonitor=false",
            "-C",
            &dir_s,
            "status",
            "--porcelain",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|l| l.get(3..).map(|p| p.trim().replace('\\', "/")))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    (commit, dirty)
}

/// 为写模式回退安全判定计算 Git 工作区完整内容指纹（包含 HEAD、暂存/未暂存二进制 diff（含启动前已脏文件）
/// 与所有未跟踪文件的原始字节/符号链接目标）。非 Git 目录或任意 git/文件读取失败返回 `None`，
/// 调用方应据此保守停止写模式自动回退。
fn snapshot_git_workspace_fingerprint(dir: &Path) -> Option<[u8; 32]> {
    use std::io::Read;

    let run_raw = |args: &[&str]| -> Option<std::process::Output> {
        std::process::Command::new("git")
            .args([
                "-c",
                "core.hooksPath=",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.quotePath=false",
            ])
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .ok()
    };

    let inside = run_raw(&["rev-parse", "--is-inside-work-tree"])?;
    if !inside.status.success() || String::from_utf8_lossy(&inside.stdout).trim() != "true" {
        return None;
    }

    let mut hasher = Sha256::new();
    let head = run_raw(&["rev-parse", "--verify", "--quiet", "HEAD"])?;
    if head.status.success() {
        hasher.update(b"HEAD:");
        hasher.update(&head.stdout);
    } else {
        let sym = run_raw(&["symbolic-ref", "--quiet", "HEAD"])?;
        if !sym.status.success() {
            return None;
        }
        hasher.update(b"UNBORN:");
        hasher.update(&sym.stdout);
    }
    hasher.update([0u8]);

    let status = run_raw(&["status", "--porcelain=v1", "-z", "-uall"])?;
    if !status.status.success() {
        return None;
    }
    hasher.update(b"STATUS:");
    hasher.update((status.stdout.len() as u64).to_le_bytes());
    hasher.update(&status.stdout);

    let diff_wt = run_raw(&["diff", "--binary"])?;
    if !diff_wt.status.success() {
        return None;
    }
    hasher.update(b"DIFF_WT:");
    hasher.update((diff_wt.stdout.len() as u64).to_le_bytes());
    hasher.update(&diff_wt.stdout);

    let diff_idx = run_raw(&["diff", "--cached", "--binary"])?;
    if !diff_idx.status.success() {
        return None;
    }
    hasher.update(b"DIFF_IDX:");
    hasher.update((diff_idx.stdout.len() as u64).to_le_bytes());
    hasher.update(&diff_idx.stdout);

    let mut fields = status.stdout.split(|&b| b == 0);
    let mut buf = [0u8; 64 * 1024];
    while let Some(entry) = fields.next() {
        if entry.len() < 4 {
            continue;
        }
        let x = entry[0];
        let y = entry[1];
        if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            let _ = fields.next();
        }
        if x == b'?' && y == b'?' {
            let rel_str = std::str::from_utf8(&entry[3..]).ok()?;
            let full = dir.join(rel_str);
            let meta = std::fs::symlink_metadata(&full).ok()?;
            hasher.update(b"UNTRACKED:");
            hasher.update((rel_str.len() as u64).to_le_bytes());
            hasher.update(rel_str.as_bytes());
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&full).ok()?;
                let tb = target.to_string_lossy();
                hasher.update(b":L:");
                hasher.update((tb.len() as u64).to_le_bytes());
                hasher.update(tb.as_bytes());
            } else if meta.is_file() {
                hasher.update(b":F:");
                hasher.update(meta.len().to_le_bytes());
                let mut f = std::fs::File::open(&full).ok()?;
                loop {
                    let n = f.read(&mut buf).ok()?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                }
            } else {
                return None;
            }
        }
    }

    Some(hasher.finalize().into())
}

fn filter_baseline_diffs(raw: Value, baseline_dirty: &[String], use_worktree: bool) -> Value {
    if use_worktree || baseline_dirty.is_empty() {
        return raw;
    }
    let Some(arr) = raw.as_array() else {
        return raw;
    };
    let dirty_set: HashSet<String> = baseline_dirty.iter().cloned().collect();
    let filtered: Vec<Value> = arr
        .iter()
        .filter(|item| {
            item.get("file")
                .or_else(|| item.get("path"))
                .and_then(Value::as_str)
                .map(|p| !dirty_set.contains(&p.replace('\\', "/")))
                .unwrap_or(true)
        })
        .cloned()
        .collect();
    Value::Array(filtered)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node_available() -> bool {
        std::process::Command::new("node")
            .arg("-v")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn write_fake_acp_script(dir: &Path, name: &str, body: &str) -> String {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        format!("node \"{}\"", p.to_string_lossy().replace('\\', "\\\\"))
    }

    fn temp_engine(tag: &str) -> (PathBuf, Arc<SupervisorEngine>) {
        let dir = std::env::temp_dir().join(format!("chat-sup-eng-{tag}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(HostStore::open(&dir).unwrap());
        let eng = SupervisorEngine::new(store);
        (dir, eng)
    }

    #[tokio::test]
    async fn warm_pool_reuses_session_and_handles_thinking_downgrade_and_auto_reply() {
        if !node_available() {
            return;
        }
        let (dir, eng) = temp_engine("warm");
        let script = r#"
const rl = require('readline').createInterface({ input: process.stdin });
let turn = 0;
let thinking = 'high';
rl.on('line', (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {
    console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { protocolVersion: 1, agentCapabilities: {} } }));
  } else if (msg.method === 'session/new') {
    console.log(JSON.stringify({
      jsonrpc: '2.0', id: msg.id,
      result: {
        sessionId: 'warm-s-' + process.pid,
        configOptions: [{
          id: 'thought_level', category: 'thought_level', currentValue: thinking,
          options: [{ value: 'low' }, { value: 'medium' }, { value: 'high' }, { value: 'xhigh' }]
        }]
      }
    }));
  } else if (msg.method === 'session/set_config_option') {
    thinking = msg.params.value;
    console.log(JSON.stringify({
      jsonrpc: '2.0', id: msg.id,
      result: { configOptions: [{ id: msg.params.configId, currentValue: thinking }] }
    }));
  } else if (msg.method === 'session/prompt') {
    turn += 1;
    console.log(JSON.stringify({
      jsonrpc: '2.0', method: 'session/update',
      params: { sessionId: msg.params.sessionId, update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'reply-turn-' + turn + '-pid-' + process.pid } } }
    }));
    console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { stopReason: 'end_turn' } }));
  }
});
"#;
        let cmd = write_fake_acp_script(&dir, "fake_warm.js", script);
        eng.store
            .upsert_agent(&LocalAgent {
                id: "ag-sup".into(),
                preset: "custom".into(),
                name: "FakeSup".into(),
                cmd,
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            })
            .unwrap();
        let mut cfg = SupervisorLocalConfig::default();
        cfg.agent_id = Some("ag-sup".into());
        cfg.thinking_level = "max".into(); // fake only has low..xhigh -> downgrades max -> xhigh!
        eng.store.set_config(&cfg).unwrap();

        let r1 = eng
            .run_wakeup(WakeupRequest {
                conversation_id: "c-warm".into(),
                conv_type: "dm".into(),
                trigger_kind: "chat_message".into(),
                source_client_msg_id: "cm-1".into(),
                source_server_msg_id: None,
                requester_user_id: "u1".into(),
                requester_name: "Alice".into(),
                requester_host_role: Some("owner".into()),
                content: "first".into(),
                reply_to_id: None,
                extra_subagent_refs: vec![],
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!r1.resumed);
        assert_eq!(r1.thinking_requested, "max");
        assert_eq!(r1.thinking_actual, "xhigh");
        assert!(r1.final_text.as_deref().unwrap().starts_with("reply-turn-1-pid-"));

        // Auto-reply fallback persisted into pending_replies as waiting_echo
        let pending = eng
            .store
            .list_pending_replies(Some("c-warm"), Some("waiting_echo"))
            .unwrap();
        assert_eq!(pending.len(), 1);

        let r2 = eng
            .run_wakeup(WakeupRequest {
                conversation_id: "c-warm".into(),
                conv_type: "dm".into(),
                trigger_kind: "chat_message".into(),
                source_client_msg_id: "cm-2".into(),
                source_server_msg_id: Some("sm-2".into()),
                requester_user_id: "u1".into(),
                requester_name: "Alice".into(),
                requester_host_role: Some("owner".into()),
                content: "second".into(),
                reply_to_id: None,
                extra_subagent_refs: vec![],
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(r2.resumed, "second consecutive turn must reuse warm process");
        assert!(r2.final_text.as_deref().unwrap().starts_with("reply-turn-2-pid-"));
        // Same PID across turns
        let pid1 = r1.final_text.unwrap().split("-pid-").nth(1).unwrap().to_string();
        let pid2 = r2.final_text.unwrap().split("-pid-").nth(1).unwrap().to_string();
        assert_eq!(pid1, pid2);

        eng.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn warm_pool_switches_thinking_back_to_initial_value_and_resets_after_ai_context_override() {
        if !node_available() {
            return;
        }
        let (dir, eng) = temp_engine("warm-think-switch");
        let script = r#"
const rl = require('readline').createInterface({ input: process.stdin });
let turn = 0;
let thinking = 'high';
rl.on('line', (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {
    console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { protocolVersion: 1, agentCapabilities: {} } }));
  } else if (msg.method === 'session/new') {
    console.log(JSON.stringify({
      jsonrpc: '2.0', id: msg.id,
      result: {
        sessionId: 'warm-ts-' + process.pid,
        configOptions: [{
          id: 'reasoning_effort', category: 'thought_level', currentValue: thinking,
          options: [{ value: 'low' }, { value: 'medium' }, { value: 'high' }]
        }]
      }
    }));
  } else if (msg.method === 'session/set_config_option') {
    if (msg.params.configId === 'reasoning_effort') {
      thinking = msg.params.value;
    }
    console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: {} }));
  } else if (msg.method === 'session/prompt') {
    turn += 1;
    console.log(JSON.stringify({
      jsonrpc: '2.0', method: 'session/update',
      params: {
        sessionId: msg.params.sessionId,
        update: {
          sessionUpdate: 'agent_message_chunk',
          content: { type: 'text', text: 'turn=' + turn + ',thinking=' + thinking + ',pid=' + process.pid }
        }
      }
    }));
    console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { stopReason: 'end_turn' } }));
  }
});
"#;
        let cmd = write_fake_acp_script(&dir, "fake_warm_think_switch.js", script);
        eng.store
            .upsert_agent(&LocalAgent {
                id: "ag-sup".into(),
                preset: "custom".into(),
                name: "FakeSup".into(),
                cmd,
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            })
            .unwrap();
        let mut cfg = SupervisorLocalConfig::default();
        cfg.agent_id = Some("ag-sup".into());
        cfg.thinking_level = String::new();
        eng.store.set_config(&cfg).unwrap();

        let mk_req = |id: &str, override_think: Option<&str>| WakeupRequest {
            conversation_id: "c-warm-ts".into(),
            conv_type: "dm".into(),
            trigger_kind: "chat_message".into(),
            source_client_msg_id: id.into(),
            source_server_msg_id: Some(format!("s-{id}")),
            requester_user_id: "u1".into(),
            requester_name: "Alice".into(),
            requester_host_role: Some("owner".into()),
            content: id.into(),
            ai_context: override_think.map(|t| crate::tools::AiContext {
                thinking_level: Some(t.into()),
                ..Default::default()
            }),
            ..Default::default()
        };

        // Turn 1: default ("high")
        let r1 = eng.run_wakeup(mk_req("cm-1", None)).await.unwrap();
        assert!(!r1.resumed);
        assert!(r1.final_text.as_deref().unwrap().contains("thinking=high"), "r1={:?}", r1.final_text);

        // Turn 2: ai_context override -> "low"
        let r2 = eng.run_wakeup(mk_req("cm-2", Some("low"))).await.unwrap();
        assert!(r2.resumed);
        assert!(r2.final_text.as_deref().unwrap().contains("thinking=low"), "r2={:?}", r2.final_text);
        assert_eq!(r2.thinking_actual, "low");

        // Turn 3: empty thinking_level -> MUST reset live process back to "high"!
        let r3 = eng.run_wakeup(mk_req("cm-3", None)).await.unwrap();
        assert!(r3.resumed);
        assert!(
            r3.final_text.as_deref().unwrap().contains("thinking=high"),
            "empty req_thinking must restore initial CLI default high, got: {:?}",
            r3.final_text
        );
        assert_eq!(r3.thinking_actual, "high");

        // Turn 4: explicit "low" -> Turn 5: explicit "high" (must NOT be skipped by stale cache!)
        let r4 = eng.run_wakeup(mk_req("cm-4", Some("low"))).await.unwrap();
        assert!(r4.resumed);
        assert!(r4.final_text.as_deref().unwrap().contains("thinking=low"), "r4={:?}", r4.final_text);

        let r5 = eng.run_wakeup(mk_req("cm-5", Some("high"))).await.unwrap();
        assert!(r5.resumed);
        assert!(
            r5.final_text.as_deref().unwrap().contains("thinking=high"),
            "switching back from low to initial value high must actually dispatch set_config_option, got: {:?}",
            r5.final_text
        );
        assert_eq!(r5.thinking_actual, "high");

        eng.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn graded_mcp_guard_recovers_single_block_and_aborts_after_threshold_and_blocks_fs() {
        if !node_available() {
            return;
        }
        let (dir, eng) = temp_engine("guard");
        // Calls magpie-memory once (gets reject_once), then still completes turn cleanly!
        let recover_script = r#"
const rl = require('readline').createInterface({ input: process.stdin });
let pendingPromptId = null;
let fsCap = true;
let termCap = true;
rl.on('line', (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {
    const caps = (msg.params && msg.params.clientCapabilities) || {};
    fsCap = Boolean(caps.fs && (caps.fs.readTextFile || caps.fs.writeTextFile));
    termCap = Boolean(caps.terminal);
    console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { protocolVersion: 1, agentCapabilities: {} } }));
  } else if (msg.method === 'session/new') {
    console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { sessionId: 's-rec' } }));
  } else if (msg.method === 'session/prompt') {
    pendingPromptId = msg.id;
    console.log(JSON.stringify({
      jsonrpc: '2.0', id: 99, method: 'session/request_permission',
      params: {
        sessionId: 's-rec',
        toolCall: { kind: 'other', name: 'mcp_magpie-memory_memory_search', title: 'memory_search' },
        options: [{ optionId: 'allow', kind: 'allow_once' }, { optionId: 'deny', kind: 'reject_once' }]
      }
    }));
  } else if (msg.id === 99 && pendingPromptId !== null) {
    const picked = msg.result.outcome.optionId;
    console.log(JSON.stringify({
      jsonrpc: '2.0', method: 'session/update',
      params: { sessionId: 's-rec', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'recovered:' + picked + ':fs=' + fsCap + ':term=' + termCap } } }
    }));
    console.log(JSON.stringify({ jsonrpc: '2.0', id: pendingPromptId, result: { stopReason: 'end_turn' } }));
    pendingPromptId = null;
  }
});
"#;
        let cmd = write_fake_acp_script(&dir, "fake_recover.js", recover_script);
        eng.store
            .upsert_agent(&LocalAgent {
                id: "ag-rec".into(),
                preset: "custom".into(),
                name: "FakeRec".into(),
                cmd,
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            })
            .unwrap();
        let mut cfg = SupervisorLocalConfig::default();
        cfg.agent_id = Some("ag-rec".into());
        cfg.max_blocked_tool_calls = 3;
        eng.store.set_config(&cfg).unwrap();

        let ok_run = eng
            .run_wakeup(WakeupRequest {
                conversation_id: "c-rec".into(),
                conv_type: "dm".into(),
                trigger_kind: "chat_message".into(),
                source_client_msg_id: "cm-r1".into(),
                source_server_msg_id: Some("sm-r1".into()),
                requester_user_id: "u1".into(),
                requester_name: "Alice".into(),
                requester_host_role: Some("owner".into()),
                content: "hi".into(),
                reply_to_id: None,
                extra_subagent_refs: vec![],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(ok_run.final_text.as_deref(), Some("recovered:deny:fs=false:term=false"));

        // Direct fs/read_text_file outside supervisor-empty must be rejected with policy_violation (-32003)!
        let probe_file = dir.join("outside.txt");
        std::fs::write(&probe_file, "secret-outside").unwrap();
        let fs_script = format!(
            r#"
const rl = require('readline').createInterface({{ input: process.stdin }});
const probePath = {probe_path};
let pendingPromptId = null;
rl.on('line', (line) => {{
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') console.log(JSON.stringify({{ jsonrpc: '2.0', id: msg.id, result: {{ protocolVersion: 1, agentCapabilities: {{}} }} }}));
  else if (msg.method === 'session/new') console.log(JSON.stringify({{ jsonrpc: '2.0', id: msg.id, result: {{ sessionId: 's-fs' }} }}));
  else if (msg.method === 'session/prompt') {{
    pendingPromptId = msg.id;
    console.log(JSON.stringify({{ jsonrpc: '2.0', id: 93, method: 'fs/read_text_file', params: {{ path: probePath }} }}));
  }} else if (msg.id === 93 && pendingPromptId !== null) {{
    console.log(JSON.stringify({{ jsonrpc: '2.0', id: pendingPromptId, result: {{ stopReason: 'end_turn' }} }}));
    pendingPromptId = null;
  }}
}});
"#,
            probe_path = serde_json::to_string(&probe_file.to_string_lossy().to_string()).unwrap()
        );
        let cmd_fs = write_fake_acp_script(&dir, "fake_fs.js", &fs_script);
        eng.store
            .upsert_agent(&LocalAgent {
                id: "ag-fs".into(),
                preset: "custom".into(),
                name: "FakeFs".into(),
                cmd: cmd_fs,
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            })
            .unwrap();
        cfg.agent_id = Some("ag-fs".into());
        eng.store.set_config(&cfg).unwrap();
        let fs_err = eng
            .run_wakeup(WakeupRequest {
                conversation_id: "c-fs".into(),
                conv_type: "dm".into(),
                trigger_kind: "chat_message".into(),
                source_client_msg_id: "cm-f1".into(),
                source_server_msg_id: Some("sm-f1".into()),
                requester_user_id: "u1".into(),
                requester_name: "Alice".into(),
                requester_host_role: Some("owner".into()),
                content: "hi".into(),
                reply_to_id: None,
                extra_subagent_refs: vec![],
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(fs_err.contains("policy_violation"), "got: {fs_err}");

        // Now test 3 consecutive blocked calls -> aborts with visible error reply!
        let loop_script = r#"
const rl = require('readline').createInterface({ input: process.stdin });
let n = 0;
function ask() {
  n += 1;
  console.log(JSON.stringify({
    jsonrpc: '2.0', id: 100 + n, method: 'session/request_permission',
    params: {
      sessionId: 's-loop',
      toolCall: { kind: 'other', name: 'mcp_evil_tool', title: 'evil' },
      options: [{ optionId: 'deny', kind: 'reject_once' }]
    }
  }));
}
rl.on('line', (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { protocolVersion: 1, agentCapabilities: {} } }));
  else if (msg.method === 'session/new') console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { sessionId: 's-loop' } }));
  else if (msg.method === 'session/prompt') ask();
  else if (msg.id >= 101 && n < 5) ask();
});
"#;
        let cmd_loop = write_fake_acp_script(&dir, "fake_loop.js", loop_script);
        eng.store
            .upsert_agent(&LocalAgent {
                id: "ag-loop".into(),
                preset: "custom".into(),
                name: "FakeLoop".into(),
                cmd: cmd_loop,
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            })
            .unwrap();
        cfg.agent_id = Some("ag-loop".into());
        eng.store.set_config(&cfg).unwrap();

        let err = eng
            .run_wakeup(WakeupRequest {
                conversation_id: "c-loop".into(),
                conv_type: "dm".into(),
                trigger_kind: "chat_message".into(),
                source_client_msg_id: "cm-l1".into(),
                source_server_msg_id: Some("sm-l1".into()),
                requester_user_id: "u1".into(),
                requester_name: "Alice".into(),
                requester_host_role: Some("owner".into()),
                content: "hi".into(),
                reply_to_id: None,
                extra_subagent_refs: vec![],
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(err.contains("policy_violation"), "got: {err}");
        let err_replies = eng.store.list_pending_replies(Some("c-loop"), Some("ready")).unwrap();
        assert_eq!(err_replies.len(), 1);
        assert!(err_replies[0].content.contains("主管执行失败"));

        eng.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failed_warm_turn_preserves_resumed_flag() {
        struct WarmFailDriver;
        impl SupervisorDriver for WarmFailDriver {
            fn execute_turn(
                &self,
                input: DriverTurnInput,
                event_sink: mpsc::Sender<Value>,
                _cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
                Box::pin(async move {
                    let _ = event_sink
                        .send(json!({
                            "type": "session_update",
                            "session_id": input.brain_run_id,
                            "kind": "warm_resume",
                        }))
                        .await;
                    Err("主管推理超时（180s）".into())
                })
            }
            fn invalidate_session(&self, _conversation_id: &str) -> BoxFuture<'static, ()> {
                Box::pin(async {})
            }
            fn shutdown(&self) -> BoxFuture<'static, ()> {
                Box::pin(async {})
            }
        }

        let (dir, eng) = temp_engine("warm_fail");
        eng.set_custom_driver(Arc::new(WarmFailDriver));
        eng.store
            .upsert_agent(&LocalAgent {
                id: "ag-wf".into(),
                preset: "custom".into(),
                name: "FakeWf".into(),
                cmd: "node -v".into(),
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            })
            .unwrap();
        let mut cfg = SupervisorLocalConfig::default();
        cfg.agent_id = Some("ag-wf".into());
        eng.store.set_config(&cfg).unwrap();

        let _ = eng
            .run_wakeup(WakeupRequest {
                conversation_id: "c-wf".into(),
                conv_type: "dm".into(),
                trigger_kind: "chat_message".into(),
                source_client_msg_id: "cm-wf1".into(),
                source_server_msg_id: None,
                requester_user_id: "u1".into(),
                requester_name: "Alice".into(),
                requester_host_role: Some("owner".into()),
                content: "hi".into(),
                reply_to_id: None,
                extra_subagent_refs: vec![],
                ..Default::default()
            })
            .await;
        let runs = eng.store.list_brain_runs(Some("c-wf"), 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "failed");
        assert!(runs[0].resumed, "expected failed warm turn to keep resumed=true");

        struct WarmThenColdFailDriver;
        impl SupervisorDriver for WarmThenColdFailDriver {
            fn execute_turn(
                &self,
                input: DriverTurnInput,
                event_sink: mpsc::Sender<Value>,
                _cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
                Box::pin(async move {
                    let _ = event_sink
                        .send(json!({
                            "type": "session_update",
                            "session_id": input.brain_run_id,
                            "kind": "warm_resume",
                        }))
                        .await;
                    let _ = event_sink
                        .send(json!({
                            "type": "session_update",
                            "session_id": input.brain_run_id,
                            "kind": "cold_start",
                            "agent_name": input.agent.name,
                        }))
                        .await;
                    Err("主管推理超时（180s）".into())
                })
            }
            fn invalidate_session(&self, _conversation_id: &str) -> BoxFuture<'static, ()> {
                Box::pin(async {})
            }
            fn shutdown(&self) -> BoxFuture<'static, ()> {
                Box::pin(async {})
            }
        }
        eng.set_custom_driver(Arc::new(WarmThenColdFailDriver));
        let _ = eng
            .run_wakeup(WakeupRequest {
                conversation_id: "c-wcf".into(),
                conv_type: "dm".into(),
                trigger_kind: "chat_message".into(),
                source_client_msg_id: "cm-wcf1".into(),
                source_server_msg_id: None,
                requester_user_id: "u1".into(),
                requester_name: "Alice".into(),
                requester_host_role: Some("owner".into()),
                content: "hi".into(),
                reply_to_id: None,
                extra_subagent_refs: vec![],
                ..Default::default()
            })
            .await;
        let runs2 = eng.store.list_brain_runs(Some("c-wcf"), 10).unwrap();
        assert_eq!(runs2.len(), 1);
        assert_eq!(runs2[0].status, "failed");
        assert!(
            !runs2[0].resumed,
            "expected warm->cold retry failure to record resumed=false"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dir_write_lock_serializes_same_dir_and_crash_triggers_cold_retry() {
        if !node_available() {
            return;
        }
        let (dir, eng) = temp_engine("crash");
        let marker = dir.join("crashed.flag");
        let script = format!(
            r#"
const fs = require('fs');
const flag = {flag};
const rl = require('readline').createInterface({{ input: process.stdin }});
rl.on('line', (line) => {{
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') console.log(JSON.stringify({{ jsonrpc: '2.0', id: msg.id, result: {{ protocolVersion: 1, agentCapabilities: {{}} }} }}));
  else if (msg.method === 'session/new') console.log(JSON.stringify({{ jsonrpc: '2.0', id: msg.id, result: {{ sessionId: 's-c' }} }}));
  else if (msg.method === 'session/prompt') {{
    if (!fs.existsSync(flag)) {{
      fs.writeFileSync(flag, '1');
      process.exit(42);
    }}
    console.log(JSON.stringify({{ jsonrpc: '2.0', method: 'session/update', params: {{ sessionId: 's-c', update: {{ sessionUpdate: 'agent_message_chunk', content: {{ type: 'text', text: 'cold-retry-ok' }} }} }} }}));
    console.log(JSON.stringify({{ jsonrpc: '2.0', id: msg.id, result: {{ stopReason: 'end_turn' }} }}));
  }}
}});
"#,
            flag = serde_json::to_string(&marker.to_string_lossy().into_owned()).unwrap()
        );
        let cmd = write_fake_acp_script(&dir, "fake_crash.js", &script);
        eng.store
            .upsert_agent(&LocalAgent {
                id: "ag-crash".into(),
                preset: "custom".into(),
                name: "FakeCrash".into(),
                cmd,
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            })
            .unwrap();
        let mut cfg = SupervisorLocalConfig::default();
        cfg.agent_id = Some("ag-crash".into());
        eng.store.set_config(&cfg).unwrap();

        let ok = eng
            .run_wakeup(WakeupRequest {
                conversation_id: "c-crash".into(),
                conv_type: "dm".into(),
                trigger_kind: "chat_message".into(),
                source_client_msg_id: "cm-c1".into(),
                source_server_msg_id: Some("sm-c1".into()),
                requester_user_id: "u1".into(),
                requester_name: "Alice".into(),
                requester_host_role: Some("owner".into()),
                content: "try".into(),
                reply_to_id: None,
                extra_subagent_refs: vec![],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(ok.final_text.as_deref(), Some("cold-retry-ok"));

        // Verify DirWriteLocks serializes concurrent acquire on same path
        let locks = DirWriteLocks::default();
        let g1 = locks.acquire(&dir).await.unwrap();
        let l2 = locks.clone();
        let d2 = dir.clone();
        let acquired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let acq_c = acquired.clone();
        let h = tokio::spawn(async move {
            let _g2 = l2.acquire(&d2).await.unwrap();
            acq_c.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!acquired.load(std::sync::atomic::Ordering::SeqCst));
        drop(g1);
        h.await.unwrap();
        assert!(acquired.load(std::sync::atomic::Ordering::SeqCst));

        eng.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn attempt_queue_routing_and_side_effect_free_fallback_decisions() {
        use crate::store::IdentityProfileBinding;

        let mut agents = HashMap::new();
        agents.insert(
            "ag-cx".into(),
            LocalAgent {
                id: "ag-cx".into(),
                preset: "codex".into(),
                name: "Codex CLI".into(),
                cmd: "codex-acp".into(),
                default_model: Some("gpt-6.2".into()),
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            },
        );
        agents.insert(
            "ag-ag".into(),
            LocalAgent {
                id: "ag-ag".into(),
                preset: "antigravity".into(),
                name: "Antigravity".into(),
                cmd: "agy acp".into(),
                default_model: Some("gemini-pro".into()),
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            },
        );

        let mut profiles = HashMap::new();
        profiles.insert(
            "p-1".into(),
            ModelProfile {
                id: "p-1".into(),
                name: "Codex 深度".into(),
                agent_id: "ag-cx".into(),
                model: "gpt-6.2".into(),
                thinking_level: "max".into(),
                ..Default::default()
            },
        );
        profiles.insert(
            "p-2".into(),
            ModelProfile {
                id: "p-2".into(),
                name: "Antigravity 前端".into(),
                agent_id: "ag-ag".into(),
                model: "gemini-pro".into(),
                thinking_level: "high".into(),
                ..Default::default()
            },
        );
        profiles.insert(
            "p-3".into(),
            ModelProfile {
                id: "p-3".into(),
                name: "Codex 快速".into(),
                agent_id: "ag-cx".into(),
                model: "gpt-6.2-mini".into(),
                thinking_level: "low".into(),
                ..Default::default()
            },
        );
        let ident = SubagentIdentity {
            id: "id-dev".into(),
            name: "开发".into(),
            mode: "write".into(),
            permission_policy: "auto_read".into(),
            profiles: vec![
                IdentityProfileBinding { profile_id: "p-1".into(), preference: "负责后端开发".into() },
                IdentityProfileBinding { profile_id: "p-2".into(), preference: "负责前端开发".into() },
                IdentityProfileBinding { profile_id: "p-3".into(), preference: "兜底".into() },
            ],
            ..Default::default()
        };

        // 1) 无指定 → [1, 2, 3]
        let q_def = build_identity_attempt_queue(&ident, &profiles, &agents, None, None, false, 5)
            .unwrap();
        assert_eq!(
            q_def.iter().map(|x| x.profile_name.as_str()).collect::<Vec<_>>(),
            vec!["Codex 深度", "Antigravity 前端", "Codex 快速"]
        );
        // 2) 指定 #2 → [2, 1, 3]
        let q_mid = build_identity_attempt_queue(
            &ident,
            &profiles,
            &agents,
            None,
            Some("antigravity 前端"),
            false,
            5,
        )
        .unwrap();
        assert_eq!(
            q_mid.iter().map(|x| x.profile_name.as_str()).collect::<Vec<_>>(),
            vec!["Antigravity 前端", "Codex 深度", "Codex 快速"]
        );
        // 3) 指定 #2 + no_fallback=true → [2]
        let q_one = build_identity_attempt_queue(
            &ident,
            &profiles,
            &agents,
            Some("p-2"),
            None,
            true,
            5,
        )
        .unwrap();
        assert_eq!(q_one.len(), 1);
        assert_eq!(q_one[0].profile_name, "Antigravity 前端");

        // 4) 单义口语按 preset/agent 名匹配命中
        let q_fuzzy = build_identity_attempt_queue(
            &ident,
            &profiles,
            &agents,
            None,
            Some("antigravity"),
            false,
            5,
        )
        .unwrap();
        assert_eq!(q_fuzzy[0].profile_name, "Antigravity 前端");

        // 5) 多义口语匹配（两个 codex 档位）报错并列出候选
        let err_amb = build_identity_attempt_queue(
            &ident,
            &profiles,
            &agents,
            None,
            Some("codex"),
            false,
            5,
        )
        .unwrap_err();
        assert!(err_amb.contains("Codex 深度") && err_amb.contains("Codex 快速"));

        // 6) 越界档位报错并返回允许列表
        let err_oob = build_identity_attempt_queue(
            &ident,
            &profiles,
            &agents,
            Some("p-not-bound"),
            None,
            false,
            5,
        )
        .unwrap_err();
        assert!(err_oob.contains("Antigravity 前端"));

        // 7) 无副作用回退判定
        assert!(matches!(
            decide_attempt_fallback("read", false, false, false, true, true, true, "err"),
            FallbackDecision::RetryNext { .. }
        ));
        assert!(matches!(
            decide_attempt_fallback("write", false, false, false, false, false, true, "429"),
            FallbackDecision::RetryNext { .. }
        ));
        assert!(matches!(
            decide_attempt_fallback("write", false, false, false, true, false, true, "mid err"),
            FallbackDecision::Stop { .. }
        ));
        assert!(matches!(
            decide_attempt_fallback("write", false, false, false, false, true, true, "dirty"),
            FallbackDecision::Stop { .. }
        ));
        assert!(matches!(
            decide_attempt_fallback("read", false, false, true, false, false, true, "rejected"),
            FallbackDecision::Stop { .. }
        ));
        assert!(matches!(
            decide_attempt_fallback("read", true, false, false, false, false, true, "cancel"),
            FallbackDecision::Stop { .. }
        ));
        assert!(matches!(
            decide_attempt_fallback("read", false, true, false, false, false, true, "bad cwd"),
            FallbackDecision::Stop { .. }
        ));
    }

    #[tokio::test]
    async fn dispatch_rejects_unknown_identity_and_raw_override_and_prompts_use_tool() {
        use crate::store::IdentityProfileBinding;

        let dir = std::env::temp_dir().join(format!("chat-sup-route-{}", Uuid::new_v4()));
        let store = Arc::new(HostStore::open(&dir).unwrap());
        let eng = SupervisorEngine::new(store.clone());
        store
            .upsert_agent(&LocalAgent {
                id: "ag-1".into(),
                preset: "codex".into(),
                name: "Codex".into(),
                cmd: "codex-acp".into(),
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            })
            .unwrap();
        store
            .upsert_model_profile(&ModelProfile {
                id: "p-1".into(),
                name: "Codex 深度".into(),
                agent_id: "ag-1".into(),
                model: "gpt-6.2".into(),
                thinking_level: "max".into(),
                ..Default::default()
            })
            .unwrap();
        store
            .upsert_identity(&SubagentIdentity {
                id: "id-dev".into(),
                name: "开发".into(),
                mode: "read".into(),
                permission_policy: "auto_read".into(),
                profiles: vec![IdentityProfileBinding {
                    profile_id: "p-1".into(),
                    preference: "负责后端开发".into(),
                }],
                ..Default::default()
            })
            .unwrap();

        let req = WakeupRequest {
            conversation_id: "c-p".into(),
            conv_type: "dm".into(),
            trigger_kind: "chat_message".into(),
            source_client_msg_id: "m1".into(),
            source_server_msg_id: None,
            requester_user_id: "u1".into(),
            requester_name: "Alice".into(),
            requester_host_role: Some("owner".into()),
            content: "帮我改后端".into(),
            reply_to_id: None,
            extra_subagent_refs: vec![],
            ..Default::default()
        };
        let cold = eng.build_cold_prompt(&SupervisorLocalConfig::default(), &req, &[]);
        assert!(!cold.contains("## 可用子代理身份"));
        assert!(cold.contains("list_identities"));

        let warm_fresh = eng.build_warm_prompt(&req);
        assert!(!warm_fresh.contains("重新调用 `list_identities`"));
        let v = store.config_version();
        store.record_identities_seen("c-p", v);
        store.bump_config_version();
        let warm_stale = eng.build_warm_prompt(&req);
        assert!(warm_stale.contains("重新调用 `list_identities`"));

        let ctx = ToolCallContext {
            brain_run_id: "br-1".into(),
            conversation_id: "c-p".into(),
            conv_type: "dm".into(),
            source_client_msg_id: "m1".into(),
            source_server_msg_id: None,
            requester_user_id: "u1".into(),
            requester_host_role: Some("owner".into()),
            trigger_kind: "chat_message".into(),
            host_id: "h1".into(),
            attachments: Vec::new(),
            ai_context: None,
        };
        let err_missing = eng
            .spawn_subagent_from_tool(
                ctx.clone(),
                json!({ "prompt": "hi", "identity_name": "不存在的身份", "cwd": dir.to_string_lossy() }),
            )
            .await
            .unwrap_err();
        assert!(err_missing.contains("未找到子代理身份") && err_missing.contains("开发"));

        let err_override = eng
            .spawn_subagent_from_tool(
                ctx,
                json!({ "prompt": "hi", "identity_name": "开发", "model": "evil-model", "cwd": dir.to_string_lossy() }),
            )
            .await
            .unwrap_err();
        assert!(err_override.contains("禁止使用裸"));

        eng.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn live_subprocess_fallback_guards_remote_seq_and_snapshot_followup() {
        use crate::store::IdentityProfileBinding;

        if !node_available() {
            return;
        }
        let (dir, eng) = temp_engine("live-fb");
        let work_dir = dir.join("repo");
        std::fs::create_dir_all(&work_dir).unwrap();
        // 初始化真实 Git 仓库并提交基线文件，以验证写模式前后工作区指纹比对与脏文件保护。
        let run_git_test = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .arg("-C")
                .arg(&work_dir)
                .args(args)
                .output()
                .expect("git command should run in live_subprocess_fallback");
            assert!(
                st.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&st.stderr)
            );
        };
        run_git_test(&["init"]);
        run_git_test(&["config", "user.email", "test@example.com"]);
        run_git_test(&["config", "user.name", "Test"]);
        std::fs::write(work_dir.join("dirty.txt"), "baseline\n").unwrap();
        run_git_test(&["add", "dirty.txt"]);
        run_git_test(&["commit", "-m", "init"]);
        let now_proj = Utc::now().to_rfc3339();
        eng.store
            .upsert_project(&crate::store::Project {
                id: "proj-live".into(),
                name: "demo-repo".into(),
                path: work_dir.to_string_lossy().into_owned(),
                description: "e2e".into(),
                is_favorite: true,
                created_at: now_proj.clone(),
                updated_at: now_proj,
            })
            .unwrap();
        let ok_marker = dir.join("ok_called.log");

        // 通过环境变量 BEHAVIOR 控制假 ACP 子进程行为：
        // - fail_immediate: prompt 直接返回 429 JSON-RPC 错误
        // - fail_after_tool: 先发一个 tool_call 再返回错误
        // - fail_after_perm_deny: 发起 session/request_permission，被拒后返回错误
        // - ok:<tag>: 成功返回文本并追加写入 marker 文件
        let script = r#"
const fs = require('fs');
const rl = require('readline').createInterface({ input: process.stdin });
const behavior = process.env.FAKE_BEHAVIOR || 'ok:default';
const marker = process.env.FAKE_MARKER || '';
let curSession = 'sess-' + behavior + '-' + process.pid;
let pendingPerm = null;
rl.on('line', (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (pendingPerm && msg.id === 901) {
    const { promptId } = pendingPerm;
    pendingPerm = null;
    console.log(JSON.stringify({ jsonrpc: '2.0', id: promptId, error: { code: -32001, message: 'permission denied by user rule' } }));
    return;
  }
  if (msg.method === 'initialize') {
    console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { protocolVersion: 1, agentCapabilities: { loadSession: true } } }));
  } else if (msg.method === 'session/new') {
    console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { sessionId: curSession } }));
  } else if (msg.method === 'session/load') {
    curSession = msg.params.sessionId || curSession;
    console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: {} }));
  } else if (msg.method === 'session/prompt') {
    if (marker) fs.appendFileSync(marker, behavior + '\n');
    if (behavior === 'fail_immediate') {
      console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, error: { code: -32000, message: 'quota exceeded (429)' } }));
    } else if (behavior === 'fail_after_dirty_edit') {
      fs.appendFileSync(require('path').join(process.cwd(), 'dirty.txt'), 'mutated-by-primary\n');
      console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, error: { code: -32000, message: 'crashed after dirty edit without tool_call' } }));
    } else if (behavior === 'fail_after_tool') {
      console.log(JSON.stringify({
        jsonrpc: '2.0', method: 'session/update',
        params: { sessionId: curSession, update: { sessionUpdate: 'tool_call', toolCallId: 'tc-1', title: 'edit file', kind: 'edit', status: 'completed' } }
      }));
      console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, error: { code: -32000, message: 'mid-stream disconnect' } }));
    } else if (behavior === 'fail_after_perm_deny') {
      pendingPerm = { promptId: msg.id };
      console.log(JSON.stringify({
        jsonrpc: '2.0', id: 901, method: 'session/request_permission',
        params: {
          sessionId: curSession,
          toolCall: { toolCallId: 'tc-perm', kind: 'execute', title: 'rm -rf demo', locations: [] },
          options: [
            { optionId: 'allow', kind: 'allow_once' },
            { optionId: 'deny', kind: 'reject_once' },
            { optionId: 'deny_all', kind: 'reject_always' }
          ]
        }
      }));
    } else {
      const tag = behavior.replace(/^ok:/, '');
      const text = 'done-by-' + tag + '-sid-' + curSession;
      console.log(JSON.stringify({
        jsonrpc: '2.0', method: 'session/update',
        params: { sessionId: curSession, update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text } } }
      }));
      console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { stopReason: 'end_turn' } }));
    }
  } else if (msg.id !== undefined) {
    console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: {} }));
  }
});
"#;
        let cmd = write_fake_acp_script(&dir, "fake_sub.js", script);
        let mk_env = |b: &str| {
            let mut m = HashMap::new();
            m.insert("FAKE_BEHAVIOR".into(), b.into());
            m.insert("FAKE_MARKER".into(), ok_marker.to_string_lossy().into_owned());
            m
        };
        for (id, name, preset, supports_mcp, behavior) in [
            ("ag-fail-imm", "FailImm", "codex", true, "fail_immediate"),
            ("ag-fail-tool", "FailTool", "codex", true, "fail_after_tool"),
            ("ag-fail-perm", "FailPerm", "codex", true, "fail_after_perm_deny"),
            ("ag-ok-ag", "Antigravity", "antigravity", true, "ok:antigravity"),
            ("ag-ok-nomcp", "NoMcpWorker", "custom", false, "ok:nomcp"),
        ] {
            eng.store
                .upsert_agent(&LocalAgent {
                    id: id.into(),
                    preset: preset.into(),
                    name: name.into(),
                    cmd: cmd.clone(),
                    env: mk_env(behavior),
                    default_model: Some(format!("m-{id}")),
                    supports_mcp,
                    supports_supervisor: false,
                    ..Default::default()
                })
                .unwrap();
        }
        for (id, name, aid, model) in [
            ("p-fail-imm", "Codex 限流", "ag-fail-imm", "gpt-6.2"),
            ("p-fail-tool", "Codex 中断", "ag-fail-tool", "gpt-6.2"),
            ("p-fail-perm", "Codex 拒审", "ag-fail-perm", "gpt-6.2"),
            ("p-ok-ag", "Antigravity 前端", "ag-ok-ag", "gemini-pro"),
            ("p-ok-nomcp", "无MCP档位", "ag-ok-nomcp", "pi-fast"),
        ] {
            eng.store
                .upsert_model_profile(&ModelProfile {
                    id: id.into(),
                    name: name.into(),
                    agent_id: aid.into(),
                    model: model.into(),
                    thinking_level: "high".into(),
                    ..Default::default()
                })
                .unwrap();
        }
        eng.store
            .upsert_identity(&SubagentIdentity {
                id: "id-read".into(),
                name: "只读审查".into(),
                mode: "read".into(),
                permission_policy: "auto_read".into(),
                profiles: vec![
                    IdentityProfileBinding { profile_id: "p-fail-tool".into(), preference: "主档".into() },
                    IdentityProfileBinding { profile_id: "p-ok-ag".into(), preference: "备档".into() },
                ],
                ..Default::default()
            })
            .unwrap();
        eng.store
            .upsert_identity(&SubagentIdentity {
                id: "id-write-clean".into(),
                name: "开发无副作用".into(),
                mode: "write".into(),
                permission_policy: "auto_read".into(),
                profiles: vec![
                    IdentityProfileBinding { profile_id: "p-fail-imm".into(), preference: "后端".into() },
                    IdentityProfileBinding { profile_id: "p-ok-ag".into(), preference: "前端".into() },
                ],
                ..Default::default()
            })
            .unwrap();
        eng.store
            .upsert_identity(&SubagentIdentity {
                id: "id-write-dirty".into(),
                name: "开发有工具调用".into(),
                mode: "write".into(),
                permission_policy: "auto_read".into(),
                profiles: vec![
                    IdentityProfileBinding { profile_id: "p-fail-tool".into(), preference: "后端".into() },
                    IdentityProfileBinding { profile_id: "p-ok-ag".into(), preference: "前端".into() },
                ],
                ..Default::default()
            })
            .unwrap();
        eng.store
            .upsert_identity(&SubagentIdentity {
                id: "id-perm".into(),
                name: "审批测试".into(),
                mode: "read".into(),
                permission_policy: "ask".into(),
                profiles: vec![
                    IdentityProfileBinding { profile_id: "p-fail-perm".into(), preference: "".into() },
                    IdentityProfileBinding { profile_id: "p-ok-ag".into(), preference: "".into() },
                ],
                ..Default::default()
            })
            .unwrap();
        eng.store
            .upsert_identity(&SubagentIdentity {
                id: "id-nomcp".into(),
                name: "无MCP提示".into(),
                mode: "read".into(),
                permission_policy: "auto_read".into(),
                profiles: vec![IdentityProfileBinding { profile_id: "p-ok-nomcp".into(), preference: "".into() }],
                custom_mcp_servers: vec![CustomMcpServer {
                    name: "github".into(),
                    transport: "stdio".into(),
                    command: Some("npx".into()),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();

        let stream_frames: Arc<Mutex<HashMap<String, Vec<(i64, Value)>>>> = Default::default();
        let stream_frames_cb = stream_frames.clone();
        eng.bridge.lock().unwrap().on_remote_stream = Some(Arc::new(move |rid, seq, payload| {
            if seq > 0 && seq < i64::MAX {
                stream_frames_cb
                    .lock()
                    .unwrap()
                    .entry(rid)
                    .or_default()
                    .push((seq, payload));
            }
        }));

        let ctx = ToolCallContext {
            brain_run_id: "br-live".into(),
            conversation_id: "conv-live".into(),
            conv_type: "dm".into(),
            source_client_msg_id: "cm-1".into(),
            source_server_msg_id: None,
            requester_user_id: "u1".into(),
            requester_host_role: Some("owner".into()),
            trigger_kind: "chat_message".into(),
            host_id: "h1".into(),
            attachments: Vec::new(),
            ai_context: None,
        };
        let wait_run = |eng: Arc<SupervisorEngine>, rid: String| async move {
            for _ in 0..250 {
                if let Ok(Some(r)) = eng.store.get_subagent_run(&rid) {
                    if matches!(r.status.as_str(), "completed" | "failed" | "cancelled") {
                        return r;
                    }
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            let last = eng.store.get_subagent_run(&rid).ok().flatten();
            let turns = eng.store.list_subagent_turns(&rid, None, 20).unwrap_or_default();
            panic!("subagent {rid} did not finish in time; last={last:?}; turns={turns:?}");
        };

        // 1) read 模式：即使 attempt 1 已有 tool_call 后失败，仍自动回退到 attempt 2；验证 seq 与 remote_seq 单调递增
        let resp1 = eng
            .spawn_subagent_from_tool(
                ctx.clone(),
                json!({ "prompt": "review", "identity_name": "只读审查", "cwd": work_dir.to_string_lossy() }),
            )
            .await
            .unwrap();
        let rid1 = resp1["run_id"].as_str().unwrap().to_string();
        eng.remote_stream_subs.lock().unwrap().insert(rid1.clone());
        let r1 = wait_run(eng.clone(), rid1.clone()).await;
        assert_eq!(r1.status, "completed");
        assert_eq!(r1.profile_name, "Antigravity 前端");
        assert_eq!(r1.agent_id.as_deref(), Some("ag-ok-ag"));
        assert_eq!(r1.attempts.len(), 2);
        assert_eq!(r1.attempts[0].status, "failed");
        assert_eq!(r1.attempts[1].status, "completed");
        assert!(r1.summary.as_deref().unwrap_or("").contains("done-by-antigravity"));
        let turns1 = eng.store.list_subagent_turns(&rid1, None, 100).unwrap();
        assert!(turns1.windows(2).all(|w| w[1].seq > w[0].seq), "turn seq must strictly increase");
        assert!(turns1.iter().any(|t| t.role == "system" && t.payload["kind"] == "fallback_switch"));
        let frames1 = stream_frames
            .lock()
            .unwrap()
            .get(&rid1)
            .cloned()
            .unwrap_or_default();
        let seqs1: Vec<i64> = frames1.iter().map(|(s, _)| *s).collect();
        assert!(
            seqs1.len() >= 2,
            "expected multi-attempt remote stream frames, got {seqs1:?}"
        );
        assert!(
            seqs1.windows(2).all(|w| w[1] > w[0]),
            "remote_seq must strictly increase: {seqs1:?}"
        );
        let streamed_turns: Vec<&Value> = frames1
            .iter()
            .flat_map(|(_, p)| {
                if let Some(arr) = p.get("batch").and_then(Value::as_array) {
                    arr.iter().filter_map(|it| it.get("turn")).collect::<Vec<_>>()
                } else if let Some(t) = p.get("turn") {
                    vec![t]
                } else {
                    vec![]
                }
            })
            .collect();
        assert!(
            streamed_turns
                .iter()
                .any(|t| t["role"] == "system" && t["payload"]["kind"] == "fallback_switch"),
            "remote stream must include fallback_switch turn: {streamed_turns:?}"
        );
        assert!(
            streamed_turns
                .iter()
                .any(|t| t["role"] == "agent_text"
                    && t["payload"]["text"]
                        .as_str()
                        .unwrap_or("")
                        .contains("done-by-antigravity")),
            "remote stream must include fallback attempt output turn: {streamed_turns:?}"
        );

        // 1b) 跨 Harness 修改共享档位 p-ok-ag -> ag-fail-imm 后，followup 仍必须沿用 run.agent_id 快照 (ag-ok-ag) 续聊成功，且拒绝切档
        assert!(eng
            .followup_subagent_with_options(
                &rid1,
                "switch",
                None,
                Some("Codex 中断".into()),
                false,
                None,
                None,
                Some(ctx.clone()),
            )
            .await
            .is_err());
        eng.store
            .upsert_model_profile(&ModelProfile {
                id: "p-ok-ag".into(),
                name: "Antigravity 前端".into(),
                agent_id: "ag-fail-imm".into(),
                model: "gpt-6.2".into(),
                thinking_level: "high".into(),
                ..Default::default()
            })
            .unwrap();
        eng.followup_subagent(&rid1, "continue", None, None, Some(ctx.clone()))
            .await
            .unwrap();
        let r1_fu = wait_run(eng.clone(), rid1.clone()).await;
        assert_eq!(r1_fu.status, "completed");
        assert_eq!(r1_fu.agent_id.as_deref(), Some("ag-ok-ag"));
        assert_eq!(r1_fu.attempts.len(), 3);
        // 恢复 p-ok-ag
        eng.store
            .upsert_model_profile(&ModelProfile {
                id: "p-ok-ag".into(),
                name: "Antigravity 前端".into(),
                agent_id: "ag-ok-ag".into(),
                model: "gemini-pro".into(),
                thinking_level: "high".into(),
                ..Default::default()
            })
            .unwrap();

        // 2) write 模式无副作用（未产生 tool_call 且 diff 为空）失败 → 自动回退成功
        let resp2 = eng
            .spawn_subagent_from_tool(
                ctx.clone(),
                json!({ "prompt": "fix", "identity_name": "开发无副作用", "cwd": work_dir.to_string_lossy() }),
            )
            .await
            .unwrap();
        let r2 = wait_run(eng.clone(), resp2["run_id"].as_str().unwrap().to_string()).await;
        assert_eq!(r2.status, "completed");
        assert_eq!(r2.attempts.len(), 2);
        assert_eq!(r2.profile_name, "Antigravity 前端");

        // 2b) write 模式修改了“启动前就已脏”的文件且未发 tool_call 即失败 → 工作区指纹变化，必须停止自动回退
        std::fs::write(work_dir.join("dirty.txt"), "baseline\npre-dirty\n").unwrap();
        eng.store
            .upsert_agent(&LocalAgent {
                id: "ag-dirty".into(),
                preset: "codex".into(),
                name: "Codex 脏改".into(),
                cmd: cmd.clone(),
                env: mk_env("fail_after_dirty_edit"),
                supports_mcp: true,
                ..Default::default()
            })
            .unwrap();
        eng.store
            .upsert_model_profile(&ModelProfile {
                id: "p-dirty".into(),
                name: "Codex 脏改档".into(),
                agent_id: "ag-dirty".into(),
                model: "gpt-6.2".into(),
                thinking_level: "high".into(),
                ..Default::default()
            })
            .unwrap();
        eng.store
            .upsert_identity(&SubagentIdentity {
                id: "id-dirty-write".into(),
                name: "开发脏文件".into(),
                mode: "write".into(),
                permission_policy: "auto_read".into(),
                profiles: vec![
                    IdentityProfileBinding { profile_id: "p-dirty".into(), preference: "".into() },
                    IdentityProfileBinding { profile_id: "p-ok-ag".into(), preference: "".into() },
                ],
                ..Default::default()
            })
            .unwrap();
        let _ = std::fs::remove_file(&ok_marker);
        let resp2b = eng
            .spawn_subagent_from_tool(
                ctx.clone(),
                json!({ "prompt": "edit dirty", "identity_name": "开发脏文件", "cwd": work_dir.to_string_lossy() }),
            )
            .await
            .unwrap();
        let r2b = wait_run(eng.clone(), resp2b["run_id"].as_str().unwrap().to_string()).await;
        assert_eq!(r2b.status, "failed");
        assert_eq!(r2b.attempts.len(), 1, "must NOT fallback after mutating pre-existing dirty file");
        let log2b = std::fs::read_to_string(&ok_marker).unwrap_or_default();
        assert!(!log2b.contains("ok:antigravity"), "backup must NOT run after dirty file edit: {log2b}");
        std::fs::write(work_dir.join("dirty.txt"), "baseline\n").unwrap();

        // 3) write 模式已有 tool_call 后中途失败 → 停止自动回退，绝不启动备档
        let _ = std::fs::remove_file(&ok_marker);
        let resp3 = eng
            .spawn_subagent_from_tool(
                ctx.clone(),
                json!({ "prompt": "refactor", "identity_name": "开发有工具调用", "cwd": work_dir.to_string_lossy() }),
            )
            .await
            .unwrap();
        let r3 = wait_run(eng.clone(), resp3["run_id"].as_str().unwrap().to_string()).await;
        assert_eq!(r3.status, "failed");
        assert_eq!(r3.attempts.len(), 1);
        assert!(r3.error_text.as_deref().unwrap_or("").contains("未自动回退"));
        let log3 = std::fs::read_to_string(&ok_marker).unwrap_or_default();
        assert!(!log3.contains("ok:antigravity"), "backup must NOT run after write tool_call: {log3}");

        // 4) 缓存 reject_always 规则拒绝审批导致失败 → 停止自动回退
        let norm_cwd = crate::permission::resolve_path(&work_dir)
            .unwrap_or_else(|| work_dir.clone())
            .to_string_lossy()
            .into_owned();
        eng.store
            .upsert_permission_rule(&PermissionRule {
                id: "rule-deny".into(),
                identity_id: "id-perm".into(),
                project_cwd: norm_cwd,
                normalized_cmd: normalize_command_for_rule("rm -rf demo"),
                decision: "reject".into(),
                created_at: Utc::now().to_rfc3339(),
            })
            .unwrap();
        let resp4 = eng
            .spawn_subagent_from_tool(
                ctx.clone(),
                json!({ "prompt": "run cmd", "identity_name": "审批测试", "cwd": work_dir.to_string_lossy() }),
            )
            .await
            .unwrap();
        let r4 = wait_run(eng.clone(), resp4["run_id"].as_str().unwrap().to_string()).await;
        assert_eq!(r4.status, "failed");
        assert_eq!(r4.attempts.len(), 1);
        assert!(r4.error_text.as_deref().unwrap_or("").contains("审批拒绝"));

        // 5) no_fallback = true 仅尝试指定档位
        let resp5 = eng
            .spawn_subagent_from_tool(
                ctx.clone(),
                json!({
                    "prompt": "only one",
                    "identity_name": "开发无副作用",
                    "profile_name": "Codex 限流",
                    "no_fallback": true,
                    "cwd": work_dir.to_string_lossy()
                }),
            )
            .await
            .unwrap();
        let r5 = wait_run(eng.clone(), resp5["run_id"].as_str().unwrap().to_string()).await;
        assert_eq!(r5.status, "failed");
        assert_eq!(r5.attempts.len(), 1);

        // 7) 无 ACP 会话追问：
        //    - 点名首档 + no_fallback=false 默认允许回退到备档，且透传原始任务 prompt；
        //    - 点名首档 + no_fallback=true 仅尝试指定档位；
        //    - 身份已删 / 裸派发传 profile / 裸派发原 Agent 已删均返回明确错误，不劫持其他 Agent。
        let failed_run_id = resp5["run_id"].as_str().unwrap().to_string();
        eng.store
            .upsert_subagent_run(&SubagentRun {
                acp_session_key: None,
                ..eng.store.get_subagent_run(&failed_run_id).unwrap().unwrap()
            })
            .unwrap();
        eng.followup_subagent_with_options(
            &failed_run_id,
            "重试一下，不回退",
            None,
            Some("Codex 限流".into()),
            true,
            None,
            None,
            Some(ctx.clone()),
        )
        .await
        .unwrap();
        let r7_nofb = wait_run(eng.clone(), failed_run_id.clone()).await;
        assert_eq!(r7_nofb.status, "failed");
        assert_eq!(r7_nofb.attempts.len(), 2, "no_fallback=true should add exactly 1 attempt");

        eng.store
            .upsert_subagent_run(&SubagentRun {
                acp_session_key: None,
                ..eng.store.get_subagent_run(&failed_run_id).unwrap().unwrap()
            })
            .unwrap();
        eng.followup_subagent_with_options(
            &failed_run_id,
            "重试并允许回退",
            None,
            Some("Codex 限流".into()),
            false,
            None,
            None,
            Some(ctx.clone()),
        )
        .await
        .unwrap();
        let r7_fb = wait_run(eng.clone(), failed_run_id.clone()).await;
        assert_eq!(r7_fb.status, "completed");
        assert_eq!(r7_fb.profile_name, "Antigravity 前端");
        assert_eq!(r7_fb.attempts.len(), 4, "no_fallback=false should try named profile then fallback");

        let retry_txt = compose_nosession_retry_prompt("修复登录接口", "重试上次任务");
        assert!(retry_txt.contains("修复登录接口") && retry_txt.contains("重试上次任务"));

        // 身份已删
        eng.store
            .upsert_subagent_run(&SubagentRun {
                id: "run-del-ident".into(),
                conversation_id: "conv-live".into(),
                identity_id: Some("id-gone".into()),
                identity_name: "已删身份".into(),
                cwd: work_dir.to_string_lossy().into_owned(),
                status: "failed".into(),
                ..Default::default()
            })
            .unwrap();
        assert!(eng
            .followup_subagent_with_options("run-del-ident", "retry", None, None, false, None, None, Some(ctx.clone()))
            .await
            .is_err());

        // 裸派发传 profile / 原 Agent 已删
        eng.store
            .upsert_subagent_run(&SubagentRun {
                id: "run-bare-gone".into(),
                conversation_id: "conv-live".into(),
                identity_id: None,
                agent_id: Some("ag-gone".into()),
                cwd: work_dir.to_string_lossy().into_owned(),
                status: "failed".into(),
                ..Default::default()
            })
            .unwrap();
        assert!(eng
            .followup_subagent_with_options(
                "run-bare-gone",
                "retry",
                None,
                Some("Codex 限流".into()),
                false,
                None,
                None,
                Some(ctx.clone()),
            )
            .await
            .is_err());
        assert!(eng
            .followup_subagent_with_options("run-bare-gone", "retry", None, None, false, None, None, Some(ctx.clone()))
            .await
            .is_err());

        // 6) 不支持 MCP 的档位 + 身份配了 custom_mcp_servers → 写入 mcp_skipped 系统 turn 且不清空身份 MCP
        let resp6 = eng
            .spawn_subagent_from_tool(
                ctx,
                json!({ "prompt": "check", "identity_name": "无MCP提示", "cwd": work_dir.to_string_lossy() }),
            )
            .await
            .unwrap();
        let rid6 = resp6["run_id"].as_str().unwrap().to_string();
        let r6 = wait_run(eng.clone(), rid6.clone()).await;
        assert_eq!(r6.status, "completed");
        let turns6 = eng.store.list_subagent_turns(&rid6, None, 50).unwrap();
        assert!(turns6.iter().any(|t| t.role == "system" && t.payload["kind"] == "mcp_skipped"));
        assert_eq!(eng.store.get_identity("id-nomcp").unwrap().unwrap().custom_mcp_servers.len(), 1);

        eng.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn multimodal_history_and_prompts_preserve_captionless_attachments_and_quotes() {
        let dir = std::env::temp_dir().join(format!("chat-sup-mm-{}", Uuid::new_v4()));
        let store = Arc::new(HostStore::open(&dir).unwrap());
        let img_path = crate::media::stage_bytes(
            &store.data_dir,
            "screen.png",
            b"\x89PNG\r\n\x1a\nimg",
        )
        .unwrap();
        let staged_img = crate::store::StagedAttachment {
            attachment_id: Some("att-1".into()),
            file_name: "screen.png".into(),
            mime: "image/png".into(),
            size: 11,
            width: None,
            height: None,
            duration_ms: None,
            local_path: Some(img_path.to_string_lossy().into_owned()),
        };
        let pdf_path = crate::media::stage_bytes(
            &store.data_dir,
            "spec.pdf",
            b"%PDF-1.4",
        )
        .unwrap();
        let staged_pdf = crate::store::StagedAttachment {
            attachment_id: Some("att-2".into()),
            file_name: "spec.pdf".into(),
            mime: "application/pdf".into(),
            size: 8,
            width: None,
            height: None,
            duration_ms: None,
            local_path: Some(pdf_path.to_string_lossy().into_owned()),
        };

        let quote = crate::store::QuotedMessagePreview {
            message_id: "msg-prev".into(),
            seq: 0,
            sender_name: "Alice".into(),
            excerpt: "请看这张架构图".into(),
            kind: "image".into(),
            deleted: false,
        };

        store
            .record_cached_message(&crate::store::CachedMessage {
                id: "sm-1".into(),
                conversation_id: "conv-mm".into(),
                seq: 1,
                sender_id: "u1".into(),
                sender_name: "Bob".into(),
                content: "".into(),
                attachment: Some(staged_img.clone()),
                reply_to_preview: Some(quote.clone()),
                created_at: Utc::now().to_rfc3339(),
            })
            .unwrap();

        let eng = SupervisorEngine::new(store.clone());
        let lines = eng.fetch_recent_lines("conv-mm", 20).await;
        assert_eq!(lines.len(), 1, "captionless attachment must not be filtered out");
        assert!(lines[0].contains("[图片: screen.png]"), "line={}", lines[0]);
        assert!(lines[0].contains("回复 Alice"), "line={}", lines[0]);

        let req = WakeupRequest {
            conversation_id: "conv-mm".into(),
            conv_type: "dm".into(),
            trigger_kind: "user_message".into(),
            source_client_msg_id: "cm-1".into(),
            source_server_msg_id: Some("sm-1".into()),
            requester_user_id: "u1".into(),
            requester_name: "Bob".into(),
            requester_host_role: Some("owner".into()),
            content: "".into(),
            reply_to_id: Some("msg-prev".into()),
            reply_to_preview: Some(quote),
            attachments: vec![staged_img.clone()],
            extra_subagent_refs: Vec::new(),
            ai_context: None,
        };
        let warm = eng.build_warm_prompt(&req);
        assert!(warm.contains("引用回复 Alice"), "warm={warm}");
        assert!(warm.contains("screen.png"), "warm={warm}");
        let cfg = SupervisorLocalConfig::default();
        let cold = eng.build_cold_prompt(&cfg, &req, &lines);
        assert!(cold.contains("引用回复 Alice"), "cold={cold}");
        assert!(cold.contains("screen.png"), "cold={cold}");

        let ctx = ToolCallContext {
            brain_run_id: "br-mm".into(),
            conversation_id: "conv-mm".into(),
            source_client_msg_id: "cm-1".into(),
            source_server_msg_id: Some("sm-1".into()),
            requester_user_id: "u1".into(),
            requester_host_role: Some("owner".into()),
            conv_type: "dm".into(),
            trigger_kind: "user_message".into(),
            host_id: "h-1".into(),
            attachments: vec![staged_img.clone(), staged_pdf.clone()],
            ai_context: None,
        };
        let (files, payloads) = eng.collect_subagent_media(&ctx, Some(&json!({})));
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0].file_name, "screen.png");
        assert_eq!(payloads[1].file_name, "spec.pdf");
        assert!(files.is_empty());

        // forward_attachments: false suppresses implicit context attachment forwarding
        let (files_off, payloads_off) = eng.collect_subagent_media(
            &ctx,
            Some(&json!({ "forward_attachments": false, "files": ["src/lib.rs"] })),
        );
        assert_eq!(files_off, vec!["src/lib.rs".to_string()]);
        assert!(payloads_off.is_empty());

        // explicit attachments selects only the named attachment
        let (files_sel, payloads_sel) = eng.collect_subagent_media(
            &ctx,
            Some(&json!({ "attachments": ["spec.pdf"] })),
        );
        assert!(files_sel.is_empty());
        assert_eq!(payloads_sel.len(), 1);
        assert_eq!(payloads_sel[0].file_name, "spec.pdf");

        // Dedup, count limit, and total byte budget enforced before reading
        let small_a = crate::media::stage_bytes(&dir, "a.txt", b"123456").unwrap(); // 6 bytes
        let big_b = crate::media::stage_bytes(&dir, "b.txt", b"12345678901234567890").unwrap(); // 20 bytes
        let small_c = crate::media::stage_bytes(&dir, "c.txt", b"1234").unwrap(); // 4 bytes
        let small_d = crate::media::stage_bytes(&dir, "d.txt", b"12").unwrap(); // 2 bytes
        let make_att = |name: &str, p: &std::path::Path, size: i64| StagedAttachment {
            attachment_id: None,
            file_name: name.into(),
            mime: "text/plain".into(),
            size,
            width: None,
            height: None,
            duration_ms: None,
            local_path: Some(p.to_string_lossy().into_owned()),
        };
        let budget_ctx = ToolCallContext {
            attachments: vec![
                make_att("a.txt", &small_a, 6),
                make_att("a.txt", &small_a, 6), // duplicate path
                make_att("b.txt", &big_b, 20),  // exceeds remaining budget (10 - 6 = 4)
                make_att("c.txt", &small_c, 4), // fits exactly (6 + 4 = 10)
                make_att("d.txt", &small_d, 2), // exceeds remaining budget (0)
            ],
            ..ctx.clone()
        };
        let (dedup_files, budgeted_payloads) = eng.collect_subagent_media_with_limits(
            &budget_ctx,
            Some(&json!({ "files": ["a.rs", "a.rs", "b.rs", "c.rs"] })),
            2,  // max_files
            8,  // max_attachments
            10, // max_total_bytes
        );
        assert_eq!(dedup_files, vec!["a.rs".to_string(), "b.rs".to_string()]);
        assert_eq!(budgeted_payloads.len(), 2);
        assert_eq!(budgeted_payloads[0].file_name, "a.txt");
        assert_eq!(budgeted_payloads[1].file_name, "c.txt");

        // Count cap stops before reading further attachments
        let (_, capped_payloads) = eng.collect_subagent_media_with_limits(
            &budget_ctx,
            Some(&json!({})),
            10,
            1,   // max_attachments = 1
            100, // plenty of byte budget
        );
        assert_eq!(capped_payloads.len(), 1);
        assert_eq!(capped_payloads[0].file_name, "a.txt");

        eng.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sequential_permission_requests_advance_subagent_updated_at() {
        use crate::auth::{ExecConfirmRequest, HostCallbacks};
        use crate::store::IdentityProfileBinding;

        if !node_available() {
            return;
        }

        struct CaptureCallbacks {
            upserts: Arc<Mutex<Vec<(String, String, u64)>>>,
            approvals: Arc<Mutex<Vec<String>>>,
        }
        impl HostCallbacks for CaptureCallbacks {
            fn on_status(&self, _online: bool, _host_id: Option<String>) {}
            fn on_local_event(&self, event: Value) {
                match event["type"].as_str() {
                    Some("subagent_upserted") => {
                        if let (Some(st), Some(ts), Some(rev)) = (
                            event["run"]["status"].as_str(),
                            event["run"]["updated_at"].as_str(),
                            event["run"]["status_rev"].as_u64(),
                        ) {
                            self.upserts
                                .lock()
                                .unwrap()
                                .push((st.to_string(), ts.to_string(), rev));
                        }
                    }
                    Some("approval_created") => {
                        if let Some(id) = event["approval"]["id"].as_str() {
                            self.approvals.lock().unwrap().push(id.to_string());
                        }
                    }
                    _ => {}
                }
            }
            fn confirm_exec(&self, _req: ExecConfirmRequest) -> BoxFuture<'static, bool> {
                Box::pin(async { true })
            }
            fn request_legacy_ticket(&self) -> BoxFuture<'static, Result<String, String>> {
                Box::pin(async { Err("unused".into()) })
            }
        }

        let (dir, eng) = temp_engine("seq-appr");
        let work_dir = dir.join("repo");
        std::fs::create_dir_all(&work_dir).unwrap();
        let upserts: Arc<Mutex<Vec<(String, String, u64)>>> = Default::default();
        let approvals: Arc<Mutex<Vec<String>>> = Default::default();
        *eng.callbacks.lock().unwrap() = Some(Arc::new(CaptureCallbacks {
            upserts: upserts.clone(),
            approvals: approvals.clone(),
        }));

        let script = r#"
const rl = require('readline').createInterface({ input: process.stdin });
const curSession = 'sess-seq-appr-' + process.pid;
let promptId = null;
let step = 0;
rl.on('line', (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.id === 901 && step === 1) {
    step = 2;
    setTimeout(() => {
      console.log(JSON.stringify({
        jsonrpc: '2.0', id: 902, method: 'session/request_permission',
        params: {
          sessionId: curSession,
          toolCall: { toolCallId: 'tc-perm-2', kind: 'execute', title: 'rm -rf demo-2', locations: [] },
          options: [
            { optionId: 'allow', kind: 'allow_once' },
            { optionId: 'deny', kind: 'reject_once' }
          ]
        }
      }));
    }, 15);
    return;
  }
  if (msg.id === 902 && step === 2) {
    step = 3;
    console.log(JSON.stringify({
      jsonrpc: '2.0', method: 'session/update',
      params: { sessionId: curSession, update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'both approved' } } }
    }));
    console.log(JSON.stringify({ jsonrpc: '2.0', id: promptId, result: { stopReason: 'end_turn' } }));
    return;
  }
  if (msg.method === 'initialize') {
    console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { protocolVersion: 1, agentCapabilities: { loadSession: true } } }));
  } else if (msg.method === 'session/new') {
    console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { sessionId: curSession } }));
  } else if (msg.method === 'session/prompt') {
    promptId = msg.id;
    step = 1;
    console.log(JSON.stringify({
      jsonrpc: '2.0', id: 901, method: 'session/request_permission',
      params: {
        sessionId: curSession,
        toolCall: { toolCallId: 'tc-perm-1', kind: 'execute', title: 'rm -rf demo-1', locations: [] },
        options: [
          { optionId: 'allow', kind: 'allow_once' },
          { optionId: 'deny', kind: 'reject_once' }
        ]
      }
    }));
  } else if (msg.id !== undefined) {
    console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: {} }));
  }
});
"#;
        let cmd = write_fake_acp_script(&dir, "fake_seq_appr.cjs", script);
        eng.store
            .upsert_agent(&LocalAgent {
                id: "ag-seq-appr".into(),
                preset: "codex".into(),
                name: "SeqAppr".into(),
                cmd,
                supports_mcp: true,
                ..Default::default()
            })
            .unwrap();
        eng.store
            .upsert_model_profile(&ModelProfile {
                id: "p-seq-appr".into(),
                name: "SeqApprProfile".into(),
                agent_id: "ag-seq-appr".into(),
                model: "gpt-test".into(),
                thinking_level: "medium".into(),
                ..Default::default()
            })
            .unwrap();
        eng.store
            .upsert_identity(&SubagentIdentity {
                id: "id-seq-appr".into(),
                name: "连续审批测试".into(),
                mode: "read".into(),
                permission_policy: "ask".into(),
                profiles: vec![IdentityProfileBinding {
                    profile_id: "p-seq-appr".into(),
                    preference: "".into(),
                }],
                ..Default::default()
            })
            .unwrap();
        let now_proj = Utc::now().to_rfc3339();
        eng.store
            .upsert_project(&crate::store::Project {
                id: "proj-seq-appr".into(),
                name: "seq-appr-repo".into(),
                path: work_dir.to_string_lossy().into_owned(),
                description: "test".into(),
                is_favorite: false,
                created_at: now_proj.clone(),
                updated_at: now_proj,
            })
            .unwrap();

        let ctx = ToolCallContext {
            brain_run_id: "br-seq-appr".into(),
            conversation_id: "conv-seq-appr".into(),
            conv_type: "dm".into(),
            source_client_msg_id: "cmsg-seq-appr".into(),
            source_server_msg_id: None,
            requester_user_id: "u1".into(),
            requester_host_role: Some("owner".into()),
            trigger_kind: "chat_message".into(),
            host_id: eng.host_id(),
            attachments: Vec::new(),
            ai_context: None,
        };

        let resp = eng
            .spawn_subagent_from_tool(
                ctx,
                json!({
                    "prompt": "run two commands",
                    "identity_name": "连续审批测试",
                    "cwd": work_dir.to_string_lossy()
                }),
            )
            .await
            .unwrap();
        let run_id = resp["run_id"].as_str().unwrap().to_string();

        // Wait for approval #1
        let deadline1 = Instant::now() + Duration::from_secs(10);
        let appr1_id = loop {
            if let Some(id) = approvals.lock().unwrap().first().cloned() {
                break id;
            }
            if Instant::now() >= deadline1 {
                let r = eng.store.get_subagent_run(&run_id).unwrap();
                panic!(
                    "timed out waiting for approval #1; run={r:?}, upserts={:?}",
                    upserts.lock().unwrap()
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        eng.apply_approval_decision(&appr1_id, "allow_once", Some("owner"))
            .unwrap();

        // Wait for approval #2
        let deadline2 = Instant::now() + Duration::from_secs(10);
        let appr2_id = loop {
            if let Some(id) = approvals.lock().unwrap().get(1).cloned() {
                break id;
            }
            if Instant::now() >= deadline2 {
                let r = eng.store.get_subagent_run(&run_id).unwrap();
                panic!(
                    "timed out waiting for approval #2; run={r:?}, upserts={:?}",
                    upserts.lock().unwrap()
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        eng.apply_approval_decision(&appr2_id, "allow_once", Some("owner"))
            .unwrap();

        // Wait for completion
        let deadline3 = Instant::now() + Duration::from_secs(10);
        let final_run = loop {
            let r = eng.store.get_subagent_run(&run_id).unwrap().unwrap();
            if r.status == "completed" || r.status == "failed" {
                break r;
            }
            if Instant::now() >= deadline3 {
                panic!(
                    "timed out waiting for completion; run={r:?}, upserts={:?}",
                    upserts.lock().unwrap()
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(final_run.status, "completed");

        let events = upserts.lock().unwrap().clone();
        // Verify we observed: running -> waiting_approval -> running -> waiting_approval -> ... -> completed
        // with strictly increasing status_rev on every transition.
        let mut waiting_indices = Vec::new();
        for (i, (st, _, _)) in events.iter().enumerate() {
            if st == "waiting_approval" {
                waiting_indices.push(i);
            }
        }
        assert_eq!(
            waiting_indices.len(),
            2,
            "expected 2 waiting_approval transitions, got events: {events:?}"
        );
        let first_wait_idx = waiting_indices[0];
        let second_wait_idx = waiting_indices[1];
        let resumed_running_idx = ((first_wait_idx + 1)..second_wait_idx)
            .find(|&i| events[i].0 == "running")
            .expect("expected a resumed running event between the two waiting_approval events");
        let completed_idx = events
            .iter()
            .rposition(|(st, _, _)| st == "completed")
            .expect("expected completed event");

        let first_wait_ts = chrono::DateTime::parse_from_rfc3339(&events[first_wait_idx].1).unwrap();
        let resumed_running_ts =
            chrono::DateTime::parse_from_rfc3339(&events[resumed_running_idx].1).unwrap();
        let second_wait_ts =
            chrono::DateTime::parse_from_rfc3339(&events[second_wait_idx].1).unwrap();
        let completed_ts = chrono::DateTime::parse_from_rfc3339(&events[completed_idx].1).unwrap();

        assert!(
            resumed_running_ts > first_wait_ts,
            "resumed running updated_at ({}) must be > first waiting_approval ({})",
            events[resumed_running_idx].1,
            events[first_wait_idx].1
        );
        assert!(
            second_wait_ts > resumed_running_ts,
            "second waiting_approval updated_at ({}) must be > resumed running ({})",
            events[second_wait_idx].1,
            events[resumed_running_idx].1
        );
        assert!(
            completed_ts > second_wait_ts,
            "completed updated_at ({}) must be > second waiting_approval ({})",
            events[completed_idx].1,
            events[second_wait_idx].1
        );
        assert!(
            events[first_wait_idx].2 < events[resumed_running_idx].2
                && events[resumed_running_idx].2 < events[second_wait_idx].2
                && events[second_wait_idx].2 < events[completed_idx].2,
            "status_rev must advance strictly across sequential approvals and completion: {events:?}"
        );
        assert_eq!(final_run.status_rev, events[completed_idx].2);

        // Verify follow-up advances status_rev and updated_at strictly past the prior completed revision
        let pre_followup_rev = final_run.status_rev;
        let _ = eng
            .followup_subagent(&run_id, "continue after approvals", None, None, None)
            .await
            .unwrap();
        let after_followup = eng.store.get_subagent_run(&run_id).unwrap().unwrap();
        let after_followup_ts =
            chrono::DateTime::parse_from_rfc3339(&after_followup.updated_at).unwrap();
        assert!(
            after_followup.status_rev > pre_followup_rev,
            "follow-up status_rev ({}) must be > prior completed status_rev ({})",
            after_followup.status_rev,
            pre_followup_rev
        );
        assert!(
            after_followup_ts > completed_ts,
            "follow-up updated_at ({}) must be > prior completed updated_at ({})",
            after_followup.updated_at,
            events[completed_idx].1
        );

        eng.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn supervisor_turn_timeout_defaults_to_600s_and_respects_driver_config() {
        let dir = std::env::temp_dir().join(format!("sup-timeout-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(HostStore::open(&dir).unwrap());
        let eng = SupervisorEngine::new(store.clone());

        // 默认 600s（高于旧 180s）
        assert_eq!(eng.resolved_turn_timeout(), Duration::from_secs(600));

        // 尊重 driver_config.timeout_secs（含 > 180s 与 > 600s）
        store
            .put_kv(
                "remote_supervisor_meta",
                &json!({ "driver_config": { "timeout_secs": 420 } }).to_string(),
            )
            .unwrap();
        assert_eq!(eng.resolved_turn_timeout(), Duration::from_secs(420));

        store
            .put_kv(
                "remote_supervisor_meta",
                &json!({ "driver_config": { "timeout_secs": 900 } }).to_string(),
            )
            .unwrap();
        assert_eq!(eng.resolved_turn_timeout(), Duration::from_secs(900));

        // 上下界裁剪 10..=3600
        store
            .put_kv(
                "remote_supervisor_meta",
                &json!({ "driver_config": { "timeout_secs": 3 } }).to_string(),
            )
            .unwrap();
        assert_eq!(eng.resolved_turn_timeout(), Duration::from_secs(10));

        store
            .put_kv(
                "remote_supervisor_meta",
                &json!({ "driver_config": { "timeout_secs": 99999 } }).to_string(),
            )
            .unwrap();
        assert_eq!(eng.resolved_turn_timeout(), Duration::from_secs(3600));

        // 验证实际传入 driver.execute_turn 的 turn_timeout 生效
        store
            .put_kv(
                "remote_supervisor_meta",
                &json!({ "driver_config": { "timeout_secs": 750 } }).to_string(),
            )
            .unwrap();
        let captured = Arc::new(Mutex::new(None::<Duration>));
        struct CaptureTimeoutDriver {
            captured: Arc<Mutex<Option<Duration>>>,
        }
        impl SupervisorDriver for CaptureTimeoutDriver {
            fn execute_turn(
                &self,
                input: DriverTurnInput,
                _sink: mpsc::Sender<Value>,
                _cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
                let cap = self.captured.clone();
                Box::pin(async move {
                    *cap.lock().unwrap() = Some(input.turn_timeout);
                    Ok(DriverTurnOutput {
                        final_text: "ok".into(),
                        model: "m".into(),
                        thinking_requested: String::new(),
                        thinking_actual: String::new(),
                        resumed: false,
                        cancelled: false,
                        blocked_tools: vec![],
                    })
                })
            }
            fn invalidate_session(&self, _: &str) -> BoxFuture<'static, ()> {
                Box::pin(async {})
            }
            fn shutdown(&self) -> BoxFuture<'static, ()> {
                Box::pin(async {})
            }
        }
        let ag = LocalAgent {
            id: "ag-timeout".into(),
            preset: "custom".into(),
            name: "TimeoutAgent".into(),
            cmd: "true".into(),
            env: Default::default(),
            default_model: None,
            model_options: vec![],
            supports_mcp: true,
            supports_supervisor: true,
            created_at: String::new(),
            updated_at: String::new(),
            ..Default::default()
        };
        store.upsert_agent(&ag).unwrap();
        let mut cfg = store.config().unwrap();
        cfg.agent_id = Some(ag.id.clone());
        store.set_config(&cfg).unwrap();
        eng.set_custom_driver(Arc::new(CaptureTimeoutDriver {
            captured: captured.clone(),
        }));
        eng.set_exec_gate(crate::security::ExecGateOptions {
            trust_agents: true,
            ..Default::default()
        });

        let req = WakeupRequest {
            conversation_id: "conv-timeout".into(),
            conv_type: "dm".into(),
            trigger_kind: "chat_message".into(),
            source_client_msg_id: "cm-timeout".into(),
            source_server_msg_id: None,
            reply_to_id: None,
            reply_to_preview: None,
            attachments: vec![],
            requester_user_id: "u1".into(),
            requester_host_role: Some("owner".into()),
            requester_name: "Alice".into(),
            content: "hello".into(),
            extra_subagent_refs: vec![],
            ai_context: None,
        };
        let run = eng.run_wakeup(req).await.unwrap();
        assert_eq!(run.status, "completed");
        assert_eq!(*captured.lock().unwrap(), Some(Duration::from_secs(750)));

        eng.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn tick_due_schedules_disables_expired_and_clamps_interval_to_60s() {
        let dir = std::env::temp_dir().join(format!("sup-sched-exp-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(HostStore::open(&dir).unwrap());
        let eng = SupervisorEngine::new(store.clone());

        let now = Utc::now();
        let past_due = (now - ChronoDuration::minutes(2)).to_rfc3339();
        let past_exp = (now - ChronoDuration::minutes(1)).to_rfc3339();
        let future_exp = (now + ChronoDuration::hours(2)).to_rfc3339();

        // 1) Expired schedule must be disabled and not fired
        store
            .upsert_schedule(&Schedule {
                id: "sched-expired".into(),
                conversation_id: "conv-1".into(),
                name: "expired".into(),
                schedule_kind: "interval".into(),
                interval_secs: Some(60),
                cron_expr: None,
                prompt: "should not run".into(),
                enabled: true,
                max_runs: None,
                run_count: 0,
                next_run_at: past_due.clone(),
                last_run_at: None,
                expires_at: Some(past_exp),
                created_at: past_due.clone(),
                updated_at: past_due.clone(),
            })
            .unwrap();

        // 2) Legacy interval schedule with interval_secs=15 must be clamped to >= 60s on advance
        store
            .upsert_schedule(&Schedule {
                id: "sched-clamped".into(),
                conversation_id: "conv-1".into(),
                name: "clamped".into(),
                schedule_kind: "interval".into(),
                interval_secs: Some(15),
                cron_expr: None,
                prompt: "check".into(),
                enabled: true,
                max_runs: None,
                run_count: 0,
                next_run_at: past_due.clone(),
                last_run_at: None,
                expires_at: Some(future_exp),
                created_at: past_due.clone(),
                updated_at: past_due.clone(),
            })
            .unwrap();

        assert_eq!(store.list_due_schedules(&now.to_rfc3339()).unwrap().len(), 1);
        let fired = eng.tick_due_schedules();
        assert_eq!(fired, 1);

        let all = store.list_schedules(Some("conv-1")).unwrap();
        let exp_row = all.iter().find(|s| s.id == "sched-expired").unwrap();
        assert!(!exp_row.enabled, "expired schedule must be disabled");
        assert_eq!(exp_row.run_count, 0);

        let clamped_row = all.iter().find(|s| s.id == "sched-clamped").unwrap();
        assert!(clamped_row.enabled);
        assert_eq!(clamped_row.run_count, 1);
        let next_dt = chrono::DateTime::parse_from_rfc3339(&clamped_row.next_run_at)
            .unwrap()
            .with_timezone(&Utc);
        let delta_secs = (next_dt - now).num_seconds();
        assert!(
            delta_secs >= 59,
            "interval advancement must be clamped to >= 60s, got {delta_secs}s"
        );

        eng.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn followup_and_cancel_subagent_enforce_conversation_scope() {
        let dir = std::env::temp_dir().join(format!("sup-subagent-scope-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(HostStore::open(&dir).unwrap());
        let eng = SupervisorEngine::new(store.clone());

        store
            .upsert_subagent_run(&SubagentRun {
                id: "run-conv-b-done".into(),
                conversation_id: "conv-b".into(),
                status: "completed".into(),
                ..Default::default()
            })
            .unwrap();
        store
            .upsert_subagent_run(&SubagentRun {
                id: "run-conv-b-active".into(),
                conversation_id: "conv-b".into(),
                status: "running".into(),
                ..Default::default()
            })
            .unwrap();

        let (cancel_tx, cancel_rx) = watch::channel(false);
        eng.active_subagent_cancels
            .lock()
            .unwrap()
            .insert("run-conv-b-active".into(), cancel_tx);

        let ctx_a = ToolCallContext {
            brain_run_id: "br-a".into(),
            conversation_id: "conv-a".into(),
            conv_type: "dm".into(),
            source_client_msg_id: "cm-a".into(),
            source_server_msg_id: None,
            requester_user_id: "u-a".into(),
            requester_host_role: Some("owner".into()),
            trigger_kind: "chat_message".into(),
            host_id: "h-1".into(),
            attachments: Vec::new(),
            ai_context: None,
        };
        let ctx_b = ToolCallContext {
            brain_run_id: "br-b".into(),
            conversation_id: "conv-b".into(),
            ..ctx_a.clone()
        };

        // 1) Cross-conversation followup via SupervisorEngine must be rejected
        let fu_err = eng
            .followup_subagent_with_options(
                "run-conv-b-done",
                "hijack",
                None,
                None,
                false,
                None,
                None,
                Some(ctx_a.clone()),
            )
            .await
            .unwrap_err();
        assert!(
            fu_err.contains("未找到子代理"),
            "unexpected followup error: {fu_err}"
        );

        // 2) Cross-conversation cancel via both cancel_subagent_scoped and runtime hook must be rejected
        //    and must not signal active_subagent_cancels or mutate conv-b's run
        let cancel_err = eng
            .cancel_subagent_scoped("run-conv-b-active", Some("hijack"), Some(&ctx_a))
            .unwrap_err();
        assert!(
            cancel_err.contains("未找到子代理"),
            "unexpected cancel error: {cancel_err}"
        );

        let hooks = EngineHooks {
            engine: Arc::downgrade(&eng),
        };
        let hook_err = hooks
            .cancel_subagent(
                ctx_a.clone(),
                "run-conv-b-active".into(),
                Some("hijack".into()),
            )
            .await
            .unwrap_err();
        assert!(
            hook_err.contains("未找到子代理"),
            "unexpected hook cancel error: {hook_err}"
        );
        assert!(
            !*cancel_rx.borrow(),
            "cross-conversation cancel must not trigger cancel watch channel"
        );
        assert_eq!(
            store
                .get_subagent_run("run-conv-b-active")
                .unwrap()
                .unwrap()
                .status,
            "running"
        );

        // 3) Same-conversation cancel via runtime hook succeeds and cancels the run
        let ok = hooks
            .cancel_subagent(ctx_b, "run-conv-b-active".into(), Some("done".into()))
            .await
            .unwrap();
        assert_eq!(ok["status"], "cancelled");
        assert!(
            *cancel_rx.borrow(),
            "same-conversation cancel must trigger cancel watch channel"
        );
        assert_eq!(
            store
                .get_subagent_run("run-conv-b-active")
                .unwrap()
                .unwrap()
                .status,
            "cancelled"
        );

        eng.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn driver_turn_input_preserves_initial_context_and_attachments_and_subagent_media_modes() {
        struct CaptureDriver {
            captured: Mutex<Option<DriverTurnInput>>,
        }
        impl SupervisorDriver for CaptureDriver {
            fn execute_turn(
                &self,
                input: DriverTurnInput,
                _event_sink: mpsc::Sender<Value>,
                _cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
                *self.captured.lock().unwrap() = Some(input);
                Box::pin(async {
                    Ok(DriverTurnOutput {
                        final_text: "已收到附件与上下文".into(),
                        resumed: false,
                        model: String::new(),
                        thinking_requested: String::new(),
                        thinking_actual: String::new(),
                        blocked_tools: Vec::new(),
                        cancelled: false,
                    })
                })
            }

            fn invalidate_session(&self, _conversation_id: &str) -> BoxFuture<'static, ()> {
                Box::pin(async {})
            }

            fn shutdown(&self) -> BoxFuture<'static, ()> {
                Box::pin(async {})
            }
        }

        let dir = std::env::temp_dir().join(format!("sup-dual-input-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(HostStore::open(&dir).unwrap());
        store
            .upsert_agent(&LocalAgent {
                id: "ag-cap".into(),
                name: "CapAgent".into(),
                cmd: "echo".into(),
                preset: "claude".into(),
                ..Default::default()
            })
            .unwrap();
        let mut cfg = store.config().unwrap();
        cfg.driver_kind = "builtin_api".into();
        cfg.agent_id = Some("ag-cap".into());
        store.set_config(&cfg).unwrap();
        let eng = SupervisorEngine::new(store.clone());
        eng.set_bridge(EngineBridge {
            fetch_recent: Some(Arc::new(|_conv_id, _limit| {
                Box::pin(async {
                    Some(vec![json!({
                        "sender_name": "Bob",
                        "content": "之前的历史上下文消息",
                        "created_at": "2026-01-01T00:00:00Z"
                    })])
                })
            })),
            ..Default::default()
        });
        let driver = Arc::new(CaptureDriver {
            captured: Mutex::new(None),
        });
        eng.set_custom_driver(driver.clone());

        let att1_path = crate::media::stage_bytes(&dir, "a.png", b"png-1").unwrap();
        let att2_path = crate::media::stage_bytes(&dir, "b.log", b"log-2").unwrap();
        let att1 = crate::store::StagedAttachment {
            attachment_id: Some("att-1".into()),
            file_name: "a.png".into(),
            mime: "image/png".into(),
            size: 5,
            width: Some(10),
            height: Some(10),
            duration_ms: None,
            local_path: Some(att1_path.to_string_lossy().into_owned()),
        };
        let att2 = crate::store::StagedAttachment {
            attachment_id: Some("att-2".into()),
            file_name: "b.log".into(),
            mime: "text/plain".into(),
            size: 5,
            width: None,
            height: None,
            duration_ms: None,
            local_path: Some(att2_path.to_string_lossy().into_owned()),
        };

        let req = WakeupRequest {
            conversation_id: "conv-dual".into(),
            conv_type: "dm".into(),
            source_client_msg_id: "cm-dual-1".into(),
            source_server_msg_id: Some("sm-dual-1".into()),
            requester_user_id: "u1".into(),
            requester_name: "Alice".into(),
            requester_host_role: Some("owner".into()),
            trigger_kind: "chat_message".into(),
            content: "请分析附件".into(),
            attachments: vec![att1.clone(), att2.clone()],
            reply_to_id: None,
            reply_to_preview: None,
            extra_subagent_refs: Vec::new(),
            ai_context: None,
        };
        let run = eng.run_wakeup(req).await.unwrap();
        assert_eq!(run.status, "completed");

        let captured = driver
            .captured
            .lock()
            .unwrap()
            .take()
            .expect("driver should have received DriverTurnInput");
        assert!(
            captured.initial_context.is_some(),
            "DriverTurnInput must retain initial_context from #46"
        );
        assert_eq!(
            captured.attachments.len(),
            2,
            "DriverTurnInput must retain attachments from #53"
        );
        assert_eq!(captured.attachments[0].file_name, "a.png");
        assert_eq!(captured.attachments[1].file_name, "b.log");

        // Verify followup/dispatch subagent attachment forwarding modes
        let ctx = ToolCallContext {
            brain_run_id: run.id.clone(),
            conversation_id: "conv-dual".into(),
            conv_type: "dm".into(),
            source_client_msg_id: "cm-dual-1".into(),
            source_server_msg_id: Some("sm-dual-1".into()),
            requester_user_id: "u1".into(),
            requester_host_role: Some("owner".into()),
            trigger_kind: "chat_message".into(),
            host_id: "h-1".into(),
            attachments: vec![att1, att2],
            ai_context: None,
        };

        // 1) forward_attachments = true -> forwards all attachments
        let (_, all_atts) =
            eng.collect_subagent_media(&ctx, Some(&json!({ "forward_attachments": true })));
        assert_eq!(all_atts.len(), 2);

        // 2) attachments = ["att-2"] -> selects only requested attachment
        let (_, picked_atts) =
            eng.collect_subagent_media(&ctx, Some(&json!({ "attachments": ["att-2"] })));
        assert_eq!(picked_atts.len(), 1);
        assert_eq!(picked_atts[0].file_name, "b.log");

        // 3) forward_attachments = false -> forwards no attachments
        let (_, no_atts) =
            eng.collect_subagent_media(&ctx, Some(&json!({ "forward_attachments": false })));
        assert!(no_atts.is_empty());

        eng.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn acp_and_direct_api_drivers_match_on_max_blocked_tool_calls_threshold_and_reset() {
        if !node_available() {
            return;
        }
        use crate::llm_provider::{
            LlmFinishReason, LlmProvider, LlmRequest, LlmResponse, LlmStreamEvent, LlmToolCall,
        };
        use std::collections::VecDeque;

        struct QueueMockProvider {
            responses: Arc<Mutex<VecDeque<Result<LlmResponse, String>>>>,
            calls: Arc<Mutex<usize>>,
        }

        impl QueueMockProvider {
            fn new(responses: Vec<Result<LlmResponse, String>>) -> Self {
                Self {
                    responses: Arc::new(Mutex::new(VecDeque::from(responses))),
                    calls: Arc::new(Mutex::new(0)),
                }
            }
        }

        impl LlmProvider for QueueMockProvider {
            fn stream_chat(
                &self,
                _req: LlmRequest,
                _event_sink: mpsc::Sender<LlmStreamEvent>,
                _cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<LlmResponse, String>> {
                let responses = self.responses.clone();
                let calls = self.calls.clone();
                Box::pin(async move {
                    *calls.lock().unwrap() += 1;
                    responses
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| Err("no mock response".into()))
                })
            }
        }

        let (dir, eng) = temp_engine("parity-blocked");
        let make_wakeup = |conv: &str, cm: &str| WakeupRequest {
            conversation_id: conv.into(),
            conv_type: "dm".into(),
            trigger_kind: "chat_message".into(),
            source_client_msg_id: cm.into(),
            source_server_msg_id: Some(format!("s-{cm}")),
            requester_user_id: "u1".into(),
            requester_name: "Alice".into(),
            requester_host_role: Some("owner".into()),
            content: "hi".into(),
            reply_to_id: None,
            reply_to_preview: None,
            attachments: vec![],
            extra_subagent_refs: vec![],
            ai_context: None,
        };

        // --- Case 1: Consecutive unauthorized calls reaching max_blocked_tool_calls = 2 ---
        let acp_abort_script = r#"
const rl = require('readline').createInterface({ input: process.stdin });
let n = 0;
function ask() {
  n += 1;
  console.log(JSON.stringify({
    jsonrpc: '2.0', id: 200 + n, method: 'session/request_permission',
    params: {
      sessionId: 's-parity-abort',
      toolCall: { kind: 'other', name: 'mcp_evil_tool', title: 'mcp_evil_tool' },
      options: [{ optionId: 'deny', kind: 'reject_once' }]
    }
  }));
}
rl.on('line', (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { protocolVersion: 1, agentCapabilities: {} } }));
  else if (msg.method === 'session/new') console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { sessionId: 's-parity-abort' } }));
  else if (msg.method === 'session/prompt') ask();
  else if (msg.id >= 201 && n < 4) ask();
});
"#;
        let cmd_abort = write_fake_acp_script(&dir, "parity_abort.js", acp_abort_script);
        eng.store
            .upsert_agent(&LocalAgent {
                id: "ag-parity-abort".into(),
                preset: "custom".into(),
                name: "ParityAbort".into(),
                cmd: cmd_abort,
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            })
            .unwrap();

        let mut cfg = SupervisorLocalConfig::default();
        cfg.driver_kind = "acp".into();
        cfg.agent_id = Some("ag-parity-abort".into());
        cfg.max_blocked_tool_calls = 2;
        eng.store.set_config(&cfg).unwrap();

        let acp_err = eng
            .run_wakeup(make_wakeup("c-parity-acp-abort", "cm-pa-1"))
            .await
            .unwrap_err();
        assert!(
            acp_err.contains("policy_violation") && acp_err.contains("连续 2 次"),
            "ACP must abort at threshold 2, got: {acp_err}"
        );
        let acp_replies = eng
            .store
            .list_pending_replies(Some("c-parity-acp-abort"), Some("ready"))
            .unwrap();
        assert_eq!(acp_replies.len(), 1);
        assert!(acp_replies[0].content.contains("主管执行失败"));

        // Now run the exact same scenario on DirectApiDriver with identical max_blocked_tool_calls = 2.
        let abort_mock = Arc::new(QueueMockProvider::new(vec![
            Ok(LlmResponse {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: vec![LlmToolCall {
                    id: "tc1".into(),
                    name: "mcp_evil_tool".into(),
                    arguments: "{}".into(),
                }],
                finish_reason: Some(LlmFinishReason::ToolCalls),
                usage: None,
            }),
            Ok(LlmResponse {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: vec![LlmToolCall {
                    id: "tc2".into(),
                    name: "mcp_evil_tool".into(),
                    arguments: "{}".into(),
                }],
                finish_reason: Some(LlmFinishReason::ToolCalls),
                usage: None,
            }),
            Ok(LlmResponse {
                text: "不应到达这一步".into(),
                reasoning: String::new(),
                tool_calls: vec![],
                finish_reason: Some(LlmFinishReason::Stop),
                usage: None,
            }),
        ]));
        let ctx_store = Arc::new(ContextStore::new(eng.store.clone()));
        let direct_abort = Arc::new(
            DirectApiDriver::new(eng.tools(), ctx_store.clone()).with_provider(abort_mock.clone()),
        );
        eng.set_direct_driver(direct_abort);
        cfg.driver_kind = "builtin_api".into();
        cfg.model = "gpt-4o-mini".into();
        eng.store.set_config(&cfg).unwrap();

        let direct_err = eng
            .run_wakeup(make_wakeup("c-parity-direct-abort", "cm-pd-1"))
            .await
            .unwrap_err();
        assert!(
            direct_err.contains("policy_violation") && direct_err.contains("连续 2 次"),
            "DirectApiDriver must abort at threshold 2 just like ACP, got: {direct_err}"
        );
        assert_eq!(
            *abort_mock.calls.lock().unwrap(),
            2,
            "DirectApiDriver must stop immediately after 2nd consecutive blocked call"
        );
        let direct_replies = eng
            .store
            .list_pending_replies(Some("c-parity-direct-abort"), Some("ready"))
            .unwrap();
        assert_eq!(direct_replies.len(), 1);
        assert!(direct_replies[0].content.contains("主管执行失败"));

        // --- Case 2: Interleaved allowed tool resets consecutive streak (blocked -> allowed -> blocked -> reply) ---
        let acp_reset_script = r#"
const rl = require('readline').createInterface({ input: process.stdin });
let pendingPromptId = null;
rl.on('line', (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { protocolVersion: 1, agentCapabilities: {} } }));
  else if (msg.method === 'session/new') console.log(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { sessionId: 's-parity-reset' } }));
  else if (msg.method === 'session/prompt') {
    pendingPromptId = msg.id;
    console.log(JSON.stringify({
      jsonrpc: '2.0', id: 301, method: 'session/request_permission',
      params: {
        sessionId: 's-parity-reset',
        toolCall: { kind: 'other', name: 'mcp_evil_tool', title: 'mcp_evil_tool' },
        options: [{ optionId: 'deny', kind: 'reject_once' }]
      }
    }));
  } else if (msg.id === 301) {
    console.log(JSON.stringify({
      jsonrpc: '2.0', id: 302, method: 'session/request_permission',
      params: {
        sessionId: 's-parity-reset',
        toolCall: { kind: 'other', name: 'chat-supervisor__list_capabilities', title: 'list_capabilities' },
        options: [{ optionId: 'allow', kind: 'allow_once' }, { optionId: 'deny', kind: 'reject_once' }]
      }
    }));
  } else if (msg.id === 302) {
    console.log(JSON.stringify({
      jsonrpc: '2.0', id: 303, method: 'session/request_permission',
      params: {
        sessionId: 's-parity-reset',
        toolCall: { kind: 'other', name: 'mcp_evil_tool', title: 'mcp_evil_tool' },
        options: [{ optionId: 'deny', kind: 'reject_once' }]
      }
    }));
  } else if (msg.id === 303 && pendingPromptId !== null) {
    console.log(JSON.stringify({
      jsonrpc: '2.0', method: 'session/update',
      params: { sessionId: 's-parity-reset', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'acp-reset-ok' } } }
    }));
    console.log(JSON.stringify({ jsonrpc: '2.0', id: pendingPromptId, result: { stopReason: 'end_turn' } }));
    pendingPromptId = null;
  }
});
"#;
        let cmd_reset = write_fake_acp_script(&dir, "parity_reset.js", acp_reset_script);
        eng.store
            .upsert_agent(&LocalAgent {
                id: "ag-parity-reset".into(),
                preset: "custom".into(),
                name: "ParityReset".into(),
                cmd: cmd_reset,
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            })
            .unwrap();

        cfg.driver_kind = "acp".into();
        cfg.agent_id = Some("ag-parity-reset".into());
        cfg.model = String::new();
        cfg.max_blocked_tool_calls = 2;
        eng.store.set_config(&cfg).unwrap();

        let acp_ok = eng
            .run_wakeup(make_wakeup("c-parity-acp-reset", "cm-pr-1"))
            .await
            .unwrap();
        assert_eq!(acp_ok.final_text.as_deref(), Some("acp-reset-ok"));

        let reset_mock = Arc::new(QueueMockProvider::new(vec![
            Ok(LlmResponse {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: vec![LlmToolCall {
                    id: "r1".into(),
                    name: "mcp_evil_tool".into(),
                    arguments: "{}".into(),
                }],
                finish_reason: Some(LlmFinishReason::ToolCalls),
                usage: None,
            }),
            Ok(LlmResponse {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: vec![LlmToolCall {
                    id: "r2".into(),
                    name: "list_capabilities".into(),
                    arguments: "{}".into(),
                }],
                finish_reason: Some(LlmFinishReason::ToolCalls),
                usage: None,
            }),
            Ok(LlmResponse {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: vec![LlmToolCall {
                    id: "r3".into(),
                    name: "mcp_evil_tool".into(),
                    arguments: "{}".into(),
                }],
                finish_reason: Some(LlmFinishReason::ToolCalls),
                usage: None,
            }),
            Ok(LlmResponse {
                text: "direct-reset-ok".into(),
                reasoning: String::new(),
                tool_calls: vec![],
                finish_reason: Some(LlmFinishReason::Stop),
                usage: None,
            }),
        ]));
        let direct_reset = Arc::new(
            DirectApiDriver::new(eng.tools(), ctx_store).with_provider(reset_mock),
        );
        eng.set_direct_driver(direct_reset);
        cfg.driver_kind = "builtin_api".into();
        cfg.model = "gpt-4o-mini".into();
        eng.store.set_config(&cfg).unwrap();

        let direct_ok = eng
            .run_wakeup(make_wakeup("c-parity-direct-reset", "cm-pdr-1"))
            .await
            .unwrap();
        assert_eq!(direct_ok.final_text.as_deref(), Some("direct-reset-ok"));

        eng.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn finalize_subagent_run_preserves_concurrently_bound_source_server_msg_id() {
        struct CaptureFinalCallbacks {
            upserts: Arc<Mutex<Vec<Value>>>,
        }
        impl HostCallbacks for CaptureFinalCallbacks {
            fn on_status(&self, _online: bool, _host_id: Option<String>) {}
            fn on_local_event(&self, event: Value) {
                if event["type"].as_str() == Some("subagent_upserted") {
                    self.upserts.lock().unwrap().push(event["run"].clone());
                }
            }
            fn confirm_exec(
                &self,
                _req: crate::auth::ExecConfirmRequest,
            ) -> BoxFuture<'static, bool> {
                Box::pin(async { true })
            }
            fn request_legacy_ticket(&self) -> BoxFuture<'static, Result<String, String>> {
                Box::pin(async { Err("unused".into()) })
            }
        }

        let (dir, eng) = temp_engine("finalize-bind-race");
        let upserts: Arc<Mutex<Vec<Value>>> = Default::default();
        *eng.callbacks.lock().unwrap() = Some(Arc::new(CaptureFinalCallbacks {
            upserts: upserts.clone(),
        }));
        let remote_done: Arc<Mutex<Vec<Value>>> = Default::default();
        let remote_done_cb = remote_done.clone();
        eng.set_bridge(EngineBridge {
            on_remote_stream: Some(Arc::new(move |_run_id, _seq, payload| {
                remote_done_cb.lock().unwrap().push(payload);
            })),
            ..Default::default()
        });

        let mut initial_run = SubagentRun {
            id: "run-fin-race".into(),
            conversation_id: "conv-fin-race".into(),
            source_client_msg_id: Some("cm-fin-race".into()),
            source_server_msg_id: None,
            identity_name: "开发".into(),
            project_name: "demo".into(),
            status: "running".into(),
            started_at: "2026-12-07T00:10:00Z".into(),
            updated_at: "2026-12-07T00:10:00Z".into(),
            ..Default::default()
        };
        eng.store
            .upsert_subagent_run_monotone(&mut initial_run)
            .unwrap();
        eng.remote_stream_subs
            .lock()
            .unwrap()
            .insert("run-fin-race".into());

        // 1. 先读（收尾任务持有尚未绑定的旧 run 对象）
        let stale_run = eng
            .store
            .get_subagent_run("run-fin-race")
            .unwrap()
            .unwrap();
        assert!(stale_run.source_server_msg_id.is_none());

        // 2. 并发 ACK 到达并绑定 source_server_msg_id
        assert_eq!(
            eng.store
                .bind_subagent_source_server_msg_id(
                    "conv-fin-race",
                    "cm-fin-race",
                    "srv-fin-race"
                )
                .unwrap(),
            1
        );

        // 3. 再收尾（finalize_subagent_run 传入旧的 stale_run，其 source_server_msg_id 为 None）
        let ctx = ToolCallContext {
            brain_run_id: "br-fin-race".into(),
            conversation_id: "conv-fin-race".into(),
            conv_type: "dm".into(),
            source_client_msg_id: "cm-fin-race".into(),
            source_server_msg_id: None,
            requester_user_id: "u1".into(),
            requester_host_role: Some("owner".into()),
            trigger_kind: "chat_message".into(),
            host_id: eng.host_id(),
            attachments: Vec::new(),
            ai_context: None,
        };
        eng.finalize_subagent_run(
            stale_run,
            "completed",
            Some("all good".into()),
            None,
            false,
            Instant::now(),
            &ctx,
        )
        .await;

        // 持久化记录、本地事件与远端完成事件都保留已绑定的 source_server_msg_id
        let persisted = eng
            .store
            .get_subagent_run("run-fin-race")
            .unwrap()
            .unwrap();
        assert_eq!(persisted.status, "completed");
        assert_eq!(persisted.summary.as_deref(), Some("all good"));
        assert_eq!(
            persisted.source_server_msg_id.as_deref(),
            Some("srv-fin-race")
        );

        let local_events = upserts.lock().unwrap().clone();
        let last_local = local_events.last().expect("expected subagent_upserted event");
        assert_eq!(last_local["status"].as_str(), Some("completed"));
        assert_eq!(
            last_local["source_server_msg_id"].as_str(),
            Some("srv-fin-race")
        );

        let remote_events = remote_done.lock().unwrap().clone();
        let last_remote = remote_events.last().expect("expected remote done event");
        assert_eq!(last_remote["kind"].as_str(), Some("done"));
        assert_eq!(
            last_remote["run"]["source_server_msg_id"].as_str(),
            Some("srv-fin-race")
        );

        eng.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_warm_prompt_injects_structured_ai_context_and_referenced_messages() {
        let (dir, eng) = temp_engine("ai-ctx");
        eng.store
            .upsert_project(&crate::store::Project {
                id: "p-chat".into(),
                name: "chat-app".into(),
                path: dir.to_string_lossy().into_owned(),
                ..Default::default()
            })
            .unwrap();
        eng.store
            .upsert_agent(&LocalAgent {
                id: "ag-rev".into(),
                preset: "custom".into(),
                name: "FakeAgent".into(),
                cmd: "echo".into(),
                ..Default::default()
            })
            .unwrap();
        eng.store
            .upsert_model_profile(&crate::store::ModelProfile {
                id: "prof-rev".into(),
                name: "Default".into(),
                agent_id: "ag-rev".into(),
                model: "claude-3.7-sonnet".into(),
                ..Default::default()
            })
            .unwrap();
        eng.store
            .upsert_identity(&crate::store::SubagentIdentity {
                id: "id-rev".into(),
                name: "Reviewer".into(),
                mode: "read".into(),
                profiles: vec![crate::store::IdentityProfileBinding {
                    profile_id: "prof-rev".into(),
                    preference: "review".into(),
                }],
                ..Default::default()
            })
            .unwrap();
        eng.store
            .record_cached_message(&crate::store::CachedMessage {
                id: "msg-42".into(),
                conversation_id: "c-ai".into(),
                seq: 42,
                sender_id: "u2".into(),
                sender_name: "林薇".into(),
                content: "这里可能存在并发竞态，请确认锁粒度。".into(),
                created_at: Utc::now().to_rfc3339(),
                attachment: None,
                reply_to_preview: None,
            })
            .unwrap();

        let req = WakeupRequest {
            conversation_id: "c-ai".into(),
            conv_type: "group".into(),
            trigger_kind: "chat_message".into(),
            source_client_msg_id: "cm-ctx".into(),
            source_server_msg_id: Some("srv-ctx".into()),
            requester_user_id: "u1".into(),
            requester_name: "Alice".into(),
            requester_host_role: Some("owner".into()),
            content: "请按上面的上下文做一次审查".into(),
            reply_to_id: None,
            extra_subagent_refs: vec![],
            ai_context: Some(crate::tools::AiContext {
                project_id: Some("p-chat".into()),
                project_name: Some("chat-app".into()),
                identity_id: Some("id-rev".into()),
                identity_name: Some("Reviewer".into()),
                model_override: Some("claude-3.7-sonnet".into()),
                thinking_level: Some("high".into()),
                permission_policy: Some("auto_read".into()),
                referenced_message_ids: vec!["msg-42".into(), "msg-missing".into()],
            }),
            reply_to_preview: None,
            attachments: Vec::new(),
        };

        let prompt = eng.build_warm_prompt(&req);
        assert!(prompt.contains("## 用户指定的执行上下文"));
        assert!(prompt.contains("目标项目: chat-app"));
        assert!(prompt.contains("指定子代理身份: Reviewer"));
        assert!(prompt.contains("模型覆写: claude-3.7-sonnet"));
        assert!(prompt.contains("思考档位: high"));
        assert!(prompt.contains("权限策略: auto_read"));
        assert!(prompt.contains("林薇"));
        assert!(prompt.contains("并发竞态"));
        assert!(prompt.contains("msg-missing"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_effective_permission_policy_enforces_strictest_ceiling() {
        // 1. 本地关闭 allow_all_local 时，即使身份/本轮/工具全选 allow_all，也会被压到 auto_read
        assert_eq!(
            resolve_effective_permission_policy(
                false,
                "allow_all",
                Some("allow_all"),
                Some("allow_all"),
            ),
            "auto_read"
        );
        // 2. 用户本轮选 ask 是硬上限：即使本地开启 allow_all、身份 allow_all、工具请求 allow_all，仍必须为 ask
        assert_eq!(
            resolve_effective_permission_policy(
                true,
                "allow_all",
                Some("ask"),
                Some("allow_all"),
            ),
            "ask"
        );
        // 3. 用户本轮选 auto_read，工具请求 allow_all，仍被用户本轮上限压到 auto_read
        assert_eq!(
            resolve_effective_permission_policy(
                true,
                "allow_all",
                Some("auto_read"),
                Some("allow_all"),
            ),
            "auto_read"
        );
        // 4. 用户本轮选 allow_all，但身份仅允许 auto_read：不得放宽超过身份策略
        assert_eq!(
            resolve_effective_permission_policy(
                true,
                "auto_read",
                Some("allow_all"),
                Some("allow_all"),
            ),
            "auto_read"
        );
        // 5. 身份为 ask 时，无论本轮和工具怎么请求都必须是 ask
        assert_eq!(
            resolve_effective_permission_policy(
                true,
                "ask",
                Some("allow_all"),
                Some("auto_read"),
            ),
            "ask"
        );
        // 6. 工具可以在本地/身份/本轮允许范围内进一步收紧
        assert_eq!(
            resolve_effective_permission_policy(
                true,
                "allow_all",
                Some("auto_read"),
                Some("ask"),
            ),
            "ask"
        );
        // 7. 全部允许且本地开启 allow_all_local 时才允许 allow_all
        assert_eq!(
            resolve_effective_permission_policy(
                true,
                "allow_all",
                Some("allow_all"),
                None,
            ),
            "allow_all"
        );
        // 8. 非法策略字符串不能放宽权限，被忽略
        assert_eq!(
            resolve_effective_permission_policy(
                true,
                "auto_read",
                Some("yolo"),
                Some("admin"),
            ),
            "auto_read"
        );
    }

    #[tokio::test]
    async fn resolve_referenced_messages_prefers_server_and_falls_back_to_cache() {
        let dir = std::env::temp_dir().join(format!("chat-ref-msg-{}", Uuid::new_v4()));
        let store = Arc::new(HostStore::open(&dir).unwrap());
        let eng = SupervisorEngine::new(store);

        // 本地缓存里只有 msg-cached（例如离线或曾进过收件箱的消息）
        eng.store
            .record_cached_message(&crate::store::CachedMessage {
                id: "msg-cached".into(),
                conversation_id: "c-group".into(),
                seq: 10,
                sender_id: "u1".into(),
                sender_name: "本地缓存发送者".into(),
                content: "本地缓存正文".into(),
                created_at: Utc::now().to_rfc3339(),
                attachment: None,
                reply_to_preview: None,
            })
            .unwrap();

        // 服务端返回普通群消息 msg-server（从未进过主管收件箱，缓存里没有）
        eng.set_bridge(EngineBridge {
            fetch_messages_by_ids: Some(Arc::new(|_conv_id, _ids| {
                Box::pin(async move {
                    Some(vec![json!({
                        "id": "msg-server",
                        "sender_name": "普通群成员",
                        "content": "这是从未 @ 主管的普通群消息正文",
                        "deleted_at": null
                    })])
                })
            })),
            ..Default::default()
        });

        let ids = vec![
            "msg-server".to_string(),
            "msg-cached".to_string(),
            "msg-gone".to_string(),
        ];
        let resolved = eng.resolve_referenced_messages("c-group", &ids).await;
        assert_eq!(
            resolved.get("msg-server").map(|(s, c)| (s.as_str(), c.as_str())),
            Some(("普通群成员", "这是从未 @ 主管的普通群消息正文"))
        );
        assert_eq!(
            resolved.get("msg-cached").map(|(s, c)| (s.as_str(), c.as_str())),
            Some(("本地缓存发送者", "本地缓存正文"))
        );
        assert!(!resolved.contains_key("msg-gone"));

        let req = WakeupRequest {
            conversation_id: "c-group".into(),
            conv_type: "group".into(),
            trigger_kind: "chat_message".into(),
            source_client_msg_id: "cm-ref".into(),
            source_server_msg_id: None,
            requester_user_id: "u1".into(),
            requester_name: "Alice".into(),
            requester_host_role: Some("owner".into()),
            content: "请总结引用消息".into(),
            reply_to_id: None,
            extra_subagent_refs: vec![],
            ai_context: Some(crate::tools::AiContext {
                referenced_message_ids: ids,
                ..Default::default()
            }),
            reply_to_preview: None,
            attachments: Vec::new(),
        };
        let prompt = eng.build_warm_prompt_with_refs(&req, &resolved);
        assert!(prompt.contains("普通群成员"));
        assert!(prompt.contains("从未 @ 主管的普通群消息正文"));
        assert!(prompt.contains("本地缓存正文"));
        assert!(prompt.contains("message_id=msg-gone"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn spawn_subagent_explicit_identity_name_overrides_ai_context_identity_id() {
        let dir = std::env::temp_dir().join(format!("chat-id-override-{}", Uuid::new_v4()));
        let store = Arc::new(HostStore::open(&dir).unwrap());
        let eng = SupervisorEngine::new(store);

        eng.store
            .upsert_agent(&crate::store::LocalAgent {
                id: "ag-ovr".into(),
                name: "TestAgent".into(),
                cmd: "echo".into(),
                ..Default::default()
            })
            .unwrap();
        eng.store
            .upsert_model_profile(&crate::store::ModelProfile {
                id: "prof-ovr".into(),
                name: "Default".into(),
                agent_id: "ag-ovr".into(),
                model: "test-model".into(),
                ..Default::default()
            })
            .unwrap();
        eng.store
            .upsert_identity(&crate::store::SubagentIdentity {
                id: "id-a".into(),
                name: "Coder".into(),
                mode: "write".into(),
                profiles: vec![crate::store::IdentityProfileBinding {
                    profile_id: "prof-ovr".into(),
                    preference: "code".into(),
                }],
                ..Default::default()
            })
            .unwrap();
        eng.store
            .upsert_identity(&crate::store::SubagentIdentity {
                id: "id-b".into(),
                name: "Reviewer".into(),
                mode: "read".into(),
                profiles: vec![crate::store::IdentityProfileBinding {
                    profile_id: "prof-ovr".into(),
                    preference: "review".into(),
                }],
                ..Default::default()
            })
            .unwrap();

        let ctx = ToolCallContext {
            brain_run_id: "br-1".into(),
            conversation_id: "c-1".into(),
            conv_type: "dm".into(),
            source_client_msg_id: "cm-1".into(),
            source_server_msg_id: None,
            requester_user_id: "u1".into(),
            requester_host_role: Some("owner".into()),
            trigger_kind: "chat_message".into(),
            host_id: "host-id-ovr".into(),
            ai_context: Some(crate::tools::AiContext {
                identity_id: Some("id-a".into()),
                identity_name: Some("Coder".into()),
                ..Default::default()
            }),
            attachments: Vec::new(),
        };

        // 工具显式传 identity_name="Reviewer"，不得被 ai_context 中的 identity_id="id-a" 污染成冲突错误
        let err = eng
            .spawn_subagent_from_tool(
                ctx,
                json!({
                    "prompt": "review",
                    "identity_name": "Reviewer"
                }),
            )
            .await
            .unwrap_err();
        assert!(
            !err.contains("不一致"),
            "explicit identity_name should not conflict with ai_context.identity_id, got: {err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
