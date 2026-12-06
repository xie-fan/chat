//! Host-First Machine Supervisor 编排引擎（ADR-003 方案 B 常驻热池 + `SupervisorDriver` 预留接口）。
//!
//! 职责：
//! 1. `SupervisorDriver` trait + `AcpWarmDriver`（按 `conversation_id` 隔离常驻 ACP 进程池，支持 TTL / 最大轮次轮换、崩溃自动清理并冷启动重试一次且复用 SQLite `tool_idempotency`）。
//! 2. 冷启动上下文构建器（L0 `profile_md` + 常用项目/子代理身份 + 最近 16 条消息 + 活跃子代理 + 明确工具约束）。
//! 3. `post_message` 自动兜底（聊天触发完成且未显式发回复时自动分块入 `pending_replies` 并附带 `subagent_refs`；cron/后台静默；错误/超时/策略中止必发可见错误行）。
//! 4. 真实 `SubagentRuntimeHooks` + 异步子代理执行器（`DirWriteLocks` + 写前 Git 基线快照差量 diff、可选 `git worktree`、`TurnReducer` 先落 SQLite 后 100ms 合并扇出、持久 `permission_rules` 匹配与非阻塞审批、完成后自动带引用唤醒主管）。
//! 5. 本地 15s 定时唤醒 `cron` 循环（skip-missed）。

use crate::acp_client::{
    self, AgentConfig, PendingPerms, PromptStartMsg, WarmAcpSession, WarmSessionConfig,
    WarmTurnOutcome,
};
use crate::auth::HostCallbacks;
use crate::cron::CronExpr;
use crate::loopback_proxy::{LocalToolHandler, LoopbackProxy};
use crate::permission::PermissionCache;
use crate::store::{
    ApprovalRequest, BrainRun, CustomMcpServer, HostStore, LocalAgent, PendingReply,
    PermissionRule, Schedule, SubagentIdentity, SubagentRun, SubagentTurn, SupervisorLocalConfig,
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
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch, Mutex as TokioMutex};
use uuid::Uuid;

pub type RemoteActivityFn = Arc<dyn Fn(Value) + Send + Sync>;
pub type RemoteStreamFn = Arc<dyn Fn(String, i64, Value) + Send + Sync>;
pub type SyncReplyTriggerFn = Arc<dyn Fn(PendingReply) -> BoxFuture<'static, ()> + Send + Sync>;
pub type SyncApprovalTriggerFn =
    Arc<dyn Fn(ApprovalRequest) -> BoxFuture<'static, ()> + Send + Sync>;
pub type FetchRecentFn = Arc<dyn Fn(String, usize) -> BoxFuture<'static, Option<Vec<Value>>> + Send + Sync>;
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
    pub delegate_supervisor: Option<DelegateFn>,
    pub on_delegation_done: Option<DelegationDoneFn>,
}

#[derive(Debug, Clone)]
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
    pub extra_subagent_refs: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DriverTurnInput {
    pub brain_run_id: String,
    pub conversation_id: String,
    pub cold_prompt: String,
    pub warm_prompt: String,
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

/// 宿主本地自治主管编排引擎（被 `daemon.rs` 与桌面 IPC 共同持有）。
pub struct SupervisorEngine {
    pub store: Arc<HostStore>,
    host_id: Arc<Mutex<String>>,
    supervisor_bot_id: Arc<Mutex<Option<String>>>,
    callbacks: Arc<Mutex<Option<Arc<dyn HostCallbacks>>>>,
    bridge: Arc<Mutex<EngineBridge>>,
    dir_write_locks: DirWriteLocks,
    tools: Arc<Mutex<Option<Arc<LocalToolExecutor>>>>,
    driver: Arc<Mutex<Option<Arc<dyn SupervisorDriver>>>>,
    warm_driver: Arc<Mutex<Option<Arc<AcpWarmDriver>>>>,
    conv_locks: Arc<TokioMutex<HashMap<String, Arc<TokioMutex<()>>>>>,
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

    fn cancel_subagent(
        &self,
        _ctx: ToolCallContext,
        run_id: String,
        reason: Option<String>,
    ) -> BoxFuture<'static, Result<Value, String>> {
        let eng = self.upgrade();
        Box::pin(async move {
            let e = eng.ok_or_else(|| "supervisor engine shut down".to_string())?;
            e.cancel_subagent(&run_id, reason.as_deref())?;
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
            let drv: Arc<dyn SupervisorDriver> = warm.clone();
            Self {
                store,
                host_id: Arc::new(Mutex::new("local".into())),
                supervisor_bot_id: Arc::new(Mutex::new(None)),
                callbacks: Arc::new(Mutex::new(None)),
                bridge: Arc::new(Mutex::new(EngineBridge::default())),
                dir_write_locks: DirWriteLocks::default(),
                tools: Arc::new(Mutex::new(Some(tools))),
                driver: Arc::new(Mutex::new(Some(drv))),
                warm_driver: Arc::new(Mutex::new(Some(warm))),
                conv_locks: Arc::new(TokioMutex::new(HashMap::new())),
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
            *self.warm_driver.lock().unwrap() = Some(warm.clone());
            *self.driver.lock().unwrap() = Some(warm);
        }
    }

    pub fn set_custom_driver(&self, drv: Arc<dyn SupervisorDriver>) {
        *self.driver.lock().unwrap() = Some(drv);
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

    fn check_agent_exec(&self, agent: &LocalAgent, cwd: Option<&Path>) -> Result<(), String> {
        let Some(gate) = self.exec_gate.lock().unwrap().clone() else {
            return Ok(());
        };
        crate::security::verify_agent_runtime_gate(
            &self.store,
            &agent.preset,
            &agent.cmd,
            &agent.env,
            cwd,
            &gate,
        )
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
        let drv = { self.driver.lock().unwrap().clone() };
        if let Some(drv) = drv {
            drv.invalidate_session(conv_id).await;
        }
    }

    pub async fn shutdown(&self) {
        // 先广播取消所有活跃子代理/直连/委派任务，再等待主管热池关闭，避免 3s 停机预算内漏杀子任务。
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
        let drv = { self.driver.lock().unwrap().clone() };
        if let Some(drv) = drv {
            drv.shutdown().await;
        }
    }

    /// 异步触发一次主管唤醒（立即返回 `brain_run_id`）。
    pub fn trigger_wakeup(self: &Arc<Self>, req: WakeupRequest) -> String {
        let brain_run_id = Uuid::new_v4().to_string();
        let eng = self.clone();
        let rid = brain_run_id.clone();
        tokio::spawn(async move {
            let _ = eng.run_wakeup_with_id(rid, req).await;
        });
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
        let conv_lock = {
            let mut map = self.conv_locks.lock().await;
            map.entry(req.conversation_id.clone())
                .or_insert_with(|| Arc::new(TokioMutex::new(())))
                .clone()
        };
        let _conv_guard = conv_lock.lock().await;

        let cfg = self.store.config().unwrap_or_default();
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

        let agent = match self.resolve_supervisor_agent(&cfg) {
            Ok(a) => a,
            Err(err) => {
                return self
                    .finish_brain_error(run, &req, err, is_chat_trigger)
                    .await;
            }
        };
        if let Err(err) = self.check_agent_exec(&agent, None) {
            return self
                .finish_brain_error(run, &req, err, is_chat_trigger)
                .await;
        }

        let recent_lines = self.fetch_recent_lines(&req.conversation_id, 16).await;
        let cold_prompt = self.build_cold_prompt(&cfg, &req, &recent_lines);
        let warm_prompt = self.build_warm_prompt(&req);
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
        };

        let (sink_tx, mut sink_rx) = mpsc::channel::<Value>(128);
        let (cancel_tx, cancel_rx) = watch::channel(false);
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
        let eng_ev = self.clone();
        let ev_conv = req.conversation_id.clone();
        let ev_run = brain_run_id.clone();
        let ev_task = tokio::spawn(async move {
            let mut last_thought_push = Instant::now() - Duration::from_secs(10);
            let mut thought_buf = String::new();
            let mut active_req_thinking: Option<String> = None;
            let mut active_act_thinking: Option<String> = None;
            while let Some(ev) = sink_rx.recv().await {
                let kind = ev["kind"].as_str().unwrap_or("");
                match kind {
                    "cold_start" => {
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
        });

        let drv = self
            .driver
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| "supervisor driver unavailable".to_string())?;
        let driver_res = drv
            .execute_turn(
                DriverTurnInput {
                    brain_run_id: brain_run_id.clone(),
                    conversation_id: req.conversation_id.clone(),
                    cold_prompt,
                    warm_prompt,
                    agent,
                    config: cfg,
                    tool_ctx,
                    turn_timeout: Duration::from_secs(180),
                },
                sink_tx,
                cancel_rx,
            )
            .await;
        let _ = ev_task.await;
        self.active_brain_cancels
            .lock()
            .unwrap()
            .remove(&brain_run_id);
        if let Some(ref did) = active_del_id {
            self.active_delegation_cancels.lock().unwrap().remove(did);
        }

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
                let _ = self.store.upsert_brain_run(&run);
                if !trimmed.is_empty() {
                    let _ = self.store.append_brain_event(
                        &brain_run_id,
                        &req.conversation_id,
                        "final_text",
                        &json!({ "text": trimmed }),
                    );
                }
                self.emit_local(json!({ "type": "brain_run_upserted", "run": run }));

                // ADR-003 自动兜底：聊天/子代理完成触发且未显式 post_message -> 自动分块落库并附带 subagent_refs
                let tools = self.tools();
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
                        self.enqueue_auto_reply(&req, &fallback_text, &ref_ids).await;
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
        let _ = self.store.upsert_brain_run(&run);
        self.emit_local(json!({ "type": "brain_run_upserted", "run": run }));
        self.emit_step(
            &req.conversation_id,
            &run.id,
            "error",
            "执行失败",
            Some(err.clone()),
            true,
        );
        if emit_visible_reply && !self.tools().posted_to_source_conv(&run.id) {
            let text = format!("⚠️ 主管执行失败：{err}");
            self.enqueue_auto_reply(req, &text, &req.extra_subagent_refs)
                .await;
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

    async fn enqueue_auto_reply(&self, req: &WakeupRequest, text: &str, ref_ids: &[String]) {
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
        for (idx, chunk) in chunks.into_iter().enumerate() {
            let mut reply = PendingReply {
                id: Uuid::new_v4().to_string(),
                conversation_id: req.conversation_id.clone(),
                source_client_msg_id: req.source_client_msg_id.clone(),
                reply_to_server_msg_id: if idx == 0 {
                    req.source_server_msg_id
                        .clone()
                        .or_else(|| req.reply_to_id.clone())
                } else {
                    None
                },
                server_msg_id: None,
                reply_client_msg_id: format!("sup-auto-{}-{}", Uuid::new_v4(), idx),
                content: chunk,
                subagent_refs: if idx == last_idx && !refs.is_empty() {
                    Value::Array(refs.clone())
                } else {
                    Value::Null
                },
                status: if waiting_echo {
                    "waiting_echo".into()
                } else {
                    "ready".into()
                },
                error_text: None,
                attempts: 0,
                created_at: now.clone(),
                updated_at: now.clone(),
            };
            if self
                .store
                .insert_pending_reply_with_echo_check(&mut reply)
                .is_ok()
            {
                self.notify_local_reply(reply).await;
            }
        }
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

    async fn fetch_recent_lines(&self, conv_id: &str, limit: usize) -> Vec<String> {
        let fetch_fn = { self.bridge.lock().unwrap().fetch_recent.clone() };
        if let Some(f) = fetch_fn {
            if let Some(items) = f(conv_id.to_string(), limit).await {
                return items
                    .into_iter()
                    .filter_map(|m| {
                        let sender = m["sender_name"]
                            .as_str()
                            .or_else(|| m["sender_username"].as_str())
                            .unwrap_or("用户");
                        let content = m["content"].as_str()?.trim();
                        if content.is_empty() {
                            return None;
                        }
                        Some(format!("- {sender}: {}", content.chars().take(400).collect::<String>()))
                    })
                    .collect();
            }
        }
        self.store
            .list_cached_messages(conv_id, limit)
            .unwrap_or_default()
            .into_iter()
            .map(|m| {
                format!(
                    "- {}: {}",
                    m.sender_name,
                    m.content.chars().take(400).collect::<String>()
                )
            })
            .collect()
    }

    fn build_cold_prompt(
        &self,
        cfg: &SupervisorLocalConfig,
        req: &WakeupRequest,
        recent_lines: &[String],
    ) -> String {
        let mut s = String::new();
        s.push_str("你是本机「机器主管 (Machine Supervisor)」，运行在用户的宿主机上，通过 `chat-supervisor` MCP 工具协调本地子代理完成任务并向用户简洁汇报。\n");
        s.push_str("【严格规则】\n");
        s.push_str("1. 你只能调用 `chat-supervisor` 提供的 MCP 工具（如 `list_capabilities`、`find_projects`、`dispatch_subagent`、`followup_subagent`、`get_subagent`、`read_subagent_output`、`read_subagent_diff`、`cancel_subagent`、`post_message`、`request_approval`、`schedule_wakeup`、`delegate_supervisor`）。\n");
        s.push_str("2. 禁止直接读写文件、执行 shell/终端命令，或调用未授权的第三方 MCP 工具；若某个外部工具被拒绝，请立刻改用 `chat-supervisor` 工具或直接回复用户，切勿反复重试。\n");
        s.push_str("3. 派发子代理时，请先用 `find_projects` 确认项目路径，编写完整、清晰、可执行的中文提示词，并优先匹配合适的子代理身份（`identity_name`）。子代理是异步运行的：派发后立即简短告知用户正在执行，等子代理完成自动唤醒你后再整理最终结果给用户，不要忙等轮询。\n");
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
            let idents = self.store.list_identities().unwrap_or_default();
            if !idents.is_empty() {
                s.push_str("## 可用子代理身份\n");
                for i in idents.iter().take(20) {
                    s.push_str(&format!(
                        "- {} (id={}, mode={}, model={}, thinking={}, worktree={}): {}\n",
                        i.name, i.id, i.mode, i.model, i.thinking_level, i.use_worktree, i.description
                    ));
                }
                s.push('\n');
            }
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
        s.push_str(&self.build_warm_prompt(req));
        s
    }

    fn build_warm_prompt(&self, req: &WakeupRequest) -> String {
        match req.trigger_kind.as_str() {
            "subagent_done" => format!("## 子代理完成事件\n{}\n请整理简洁准确的中文结论回复用户（带上相关 `subagent_run_ids`）。", req.content),
            "approval_resolved" => format!("## 审批结果事件\n{}", req.content),
            "cron" => format!("## 定时唤醒\n{}\n（若无需打扰用户可保持静默，不调用 post_message。）", req.content),
            "delegation" => format!("## 跨机委派任务\n{}", req.content),
            _ => format!(
                "## 新消息（{} / {}）\n{}",
                req.requester_name,
                req.conv_type,
                req.content
            ),
        }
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

        // 1. 解析身份（按 identity_id 或 identity_name）
        let identity: Option<SubagentIdentity> = if let Some(iid) = args["identity_id"].as_str() {
            self.store.get_identity(iid)?
        } else if let Some(iname) = args["identity_name"].as_str() {
            self.store.find_identity_by_name(iname)?
        } else {
            None
        };

        // 2. 解析 Agent
        let agent_id = args["agent_id"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| identity.as_ref().and_then(|i| i.agent_id.clone()));
        let agent = match agent_id {
            Some(aid) => self
                .store
                .get_agent(&aid)?
                .ok_or_else(|| format!("未找到本地 Agent: {aid}"))?,
            None => self
                .store
                .list_agents()?
                .into_iter()
                .next()
                .ok_or_else(|| "尚未配置任何本地 Agent".to_string())?,
        };

        // 3. 解析项目目录
        let (project_name, cwd_path) = self.resolve_project_cwd(&args)?;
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

        let model = args["model"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                identity
                    .as_ref()
                    .map(|i| i.model.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| agent.default_model.clone())
            .unwrap_or_default();
        let thinking = args["thinking_level"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                identity
                    .as_ref()
                    .map(|i| i.thinking_level.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_default();

        let local_policy = self.store.local_policy().unwrap_or_default();
        let identity_policy = identity
            .as_ref()
            .map(|i| i.permission_policy.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "auto_read".into());
        let requested_policy = args["permission_policy"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        // 权限策略只能收紧、绝不允许模型放宽超过身份配置（ask < auto_read < allow_all）。
        let mut perm_policy = clamp_permission_policy(requested_policy, &identity_policy);
        // 安全降级：仅当本地 allow_all_local 开启时允许 allow_all
        if perm_policy == "allow_all" && !local_policy.allow_all_local {
            perm_policy = "auto_read".into();
        }
        self.check_agent_exec(&agent, Some(&cwd_path))?;
        let identity_name = identity
            .as_ref()
            .map(|i| i.name.clone())
            .or_else(|| args["identity_name"].as_str().map(str::to_owned))
            .unwrap_or_else(|| agent.name.clone());
        let title = args["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| prompt.chars().take(48).collect());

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
            agent_id: Some(agent.id.clone()),
            agent_name: agent.name.clone(),
            preset: agent.preset.clone(),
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
            started_at: now.clone(),
            finished_at: None,
            updated_at: now,
        };
        self.store.upsert_subagent_run(&run)?;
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

        self.launch_subagent_task(run, agent, full_prompt, perm_policy, base_branch, custom_mcp, ctx);

        Ok(json!({
            "run_id": run_id,
            "status": "running",
            "identity_name": identity_name,
            "agent_name": agent_name_of(&self.store, &run_id),
            "project_name": project_name,
            "mode": mode,
            "use_worktree": use_worktree,
            "model": model,
            "thinking_requested": thinking,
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
        let mut run = self
            .store
            .get_subagent_run(run_id)?
            .ok_or_else(|| format!("未找到子代理：{run_id}"))?;
        if matches!(run.status.as_str(), "pending" | "running" | "waiting_approval") {
            return Err("该子代理仍在运行中，请等待完成或先取消后再追问".into());
        }
        let agent = run
            .agent_id
            .as_deref()
            .and_then(|aid| self.store.get_agent(aid).ok().flatten())
            .or_else(|| self.store.list_agents().ok().and_then(|v| v.into_iter().next()))
            .ok_or_else(|| "找不到该子代理对应的本地 Agent".to_string())?;
        let identity = run
            .identity_id
            .as_deref()
            .and_then(|iid| self.store.get_identity(iid).ok().flatten());
        if let Some(m) = model_override.filter(|s| !s.trim().is_empty()) {
            run.model = m;
        }
        if let Some(t) = thinking_override.filter(|s| !s.trim().is_empty()) {
            run.thinking_requested = t;
        }
        run.status = "running".into();
        run.error_text = None;
        run.finished_at = None;
        run.updated_at = Utc::now().to_rfc3339();
        self.store.upsert_subagent_run(&run)?;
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
        let mut perm_policy = identity
            .as_ref()
            .map(|i| i.permission_policy.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "auto_read".into());
        if perm_policy == "allow_all" && !local_policy.allow_all_local {
            perm_policy = "auto_read".into();
        }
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
        });
        self.launch_subagent_task(
            run,
            agent,
            prompt.to_string(),
            perm_policy,
            None,
            custom_mcp,
            ctx,
        );
        Ok(json!({ "run_id": run_id, "status": "running" }))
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
        if let Some(tx) = self.active_subagent_cancels.lock().unwrap().get(run_id) {
            let _ = tx.send(true);
        }
        if let Some(mut run) = self.store.get_subagent_run(run_id)? {
            if matches!(run.status.as_str(), "pending" | "running" | "waiting_approval") {
                run.status = "cancelled".into();
                run.error_text = Some(reason.unwrap_or("已取消").to_string());
                run.finished_at = Some(Utc::now().to_rfc3339());
                run.updated_at = Utc::now().to_rfc3339();
                let _ = self.store.upsert_subagent_run(&run);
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
        let updated = self
            .store
            .resolve_approval_if_pending(approval_id, decision, decided_by)?;
        let Some(appr) = updated else {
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
                extra_subagent_refs: Vec::new(),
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
    fn launch_subagent_task(
        self: &Arc<Self>,
        mut run: SubagentRun,
        agent: LocalAgent,
        prompt: String,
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
            // 写模式：默认同目录串行互斥锁（use_worktree 显式 opt-in），等待期间响应取消。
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
                    eng.finalize_subagent_run(run, "cancelled", None, None, started, &ctx)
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
                        eng.finalize_subagent_run(run, "failed", None, Some(e), started, &ctx)
                            .await;
                        return;
                    }
                }
            }

            // 写前 Git 基线快照（用于完成后只提取本轮新增/变更差异）
            let (base_commit, base_dirty) = snapshot_git_baseline(&exec_dir);
            run.baseline_commit = base_commit;
            run.baseline_dirty_files = base_dirty.clone();
            sync_bound_source_server_id(&eng.store, &mut run);
            let _ = eng.store.upsert_subagent_run(&run);

            // 启动 worker-only loopback proxy 供子代理调用 `report_progress`（Pi 模式不注入 MCP）
            let is_pi = agent.preset.eq_ignore_ascii_case("pi")
                || agent.cmd.to_ascii_lowercase().contains("--mode rpc");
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
                permission_policy: perm_policy,
                text: prompt,
                files: Vec::new(),
                attachments: Vec::new(),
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

            let perms_for_task = pending_perms.clone();
            let pcache = eng.perm_cache.clone();
            let runner_handle = tokio::spawn(acp_client::run_prompt_task(
                start_msg,
                sink_tx,
                perms_for_task,
                pcache,
                cancel_rx.clone(),
            ));

            let start_seq = eng.store.next_subagent_turn_seq(&run_id).unwrap_or(2);
            let mut reducer =
                TurnReducer::with_start_seq(&run_id, &run_id, TurnTarget::Subagent, start_seq);
            let mut last_remote_flush = Instant::now() - Duration::from_secs(1);
            let mut remote_seq = 0i64;
            let mut pending_remote: Vec<Value> = Vec::new();
            let mut last_text = String::new();
            let mut final_error: Option<String> = None;
            let mut flush_tick = tokio::time::interval(Duration::from_millis(100));
            flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                let maybe_ev = tokio::select! {
                    ev = sink_rx.recv() => ev,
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
                let Some(ev) = maybe_ev else { break; };
                let kind = ev["kind"].as_str().unwrap_or("");
                // 拦截真实生效 thinking_level
                if kind == "thinking_applied" {
                    if let Some(act) = ev["actual"].as_str().filter(|s| !s.is_empty()) {
                        run.thinking_actual = act.to_string();
                        sync_bound_source_server_id(&eng.store, &mut run);
                        let _ = eng.store.upsert_subagent_run(&run);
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
                    eng.approval_waiters.lock().unwrap().insert(appr_id.clone(), wtx);
                    let _ = eng.store.upsert_approval(&appr);
                    run.status = "waiting_approval".into();
                    let _ = eng.store.upsert_subagent_run(&run);
                    eng.emit_local(json!({ "type": "subagent_upserted", "run": run }));
                    eng.push_remote_run_status(&run);
                    eng.notify_approval_created(appr).await;

                    let perms_clone = pending_perms.clone();
                    let eng_wait = eng.clone();
                    let rid_wait = run_id.clone();
                    tokio::spawn(async move {
                        let decision = match tokio::time::timeout(
                            Duration::from_secs(timeout_secs),
                            wrx,
                        )
                        .await
                        {
                            Ok(Ok(d)) => d,
                            _ => {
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
                        if let Some(tx) = perms_clone.lock().unwrap().remove(&req_id) {
                            let _ = tx.send(mapped);
                        }
                        if let Ok(Some(mut r)) = eng_wait.store.get_subagent_run(&rid_wait) {
                            if r.status == "waiting_approval" {
                                r.status = "running".into();
                                let _ = eng_wait.store.upsert_subagent_run(&r);
                                eng_wait.emit_local(json!({ "type": "subagent_upserted", "run": r }));
                                eng_wait.push_remote_run_status(&r);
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
                    sync_bound_source_server_id(&eng.store, &mut run);
                    let _ = eng.store.upsert_subagent_run(&run);
                }
                for turn in delta.upserted_turns {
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
                    if let Some(e) = fin.error {
                        final_error = Some(e);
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
            let _ = runner_handle.await;

            // 刷出剩余远程流缓冲
            if !pending_remote.is_empty() && eng.remote_stream_subs.lock().unwrap().contains(&run_id)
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

            let status = if *cancel_rx.borrow() {
                "cancelled"
            } else if final_error.is_some() {
                "failed"
            } else {
                "completed"
            };
            // 若子代理在取消或异常退出前未发出 prompt_done/error，强制收口所有残留活跃轮次。
            let settled = reducer.finish(status, final_error.clone());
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
            let summary = if !last_text.trim().is_empty() {
                Some(last_text.trim().chars().take(600).collect())
            } else {
                None
            };
            eng.finalize_subagent_run(run, status, summary, final_error, started, &ctx)
                .await;
        });
    }

    async fn finalize_subagent_run(
        self: &Arc<Self>,
        mut run: SubagentRun,
        status: &str,
        summary: Option<String>,
        error: Option<String>,
        started: Instant,
        ctx: &ToolCallContext,
    ) {
        self.active_subagent_cancels.lock().unwrap().remove(&run.id);
        let now = Utc::now().to_rfc3339();
        run.status = status.to_string();
        run.summary = summary.clone();
        run.error_text = error.clone();
        run.elapsed_ms = Some(started.elapsed().as_millis() as i64);
        run.finished_at = Some(now.clone());
        run.updated_at = now;
        sync_bound_source_server_id(&self.store, &mut run);
        let _ = self.store.upsert_subagent_run(&run);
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
            let body = if status == "completed" {
                format!(
                    "子代理 `{}` (run_id={}, 项目={}, 模型={}{}) 已完成，耗时 {}ms。\n摘要：\n{}",
                    run.identity_name,
                    run.id,
                    run.project_name,
                    run.model,
                    thinking_note,
                    run.elapsed_ms.unwrap_or(0),
                    summary.unwrap_or_else(|| "（无文本输出，可调用 read_subagent_output 查看）".into()),
                )
            } else {
                format!(
                    "子代理 `{}` (run_id={}, 项目={}) 执行失败：{}\n请简洁告知用户原因及建议下一步。",
                    run.identity_name,
                    run.id,
                    run.project_name,
                    error.unwrap_or_else(|| "未知错误".into()),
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
                extra_subagent_refs: vec![run.id.clone()],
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
        let Ok(due) = self.store.list_due_schedules(&now_iso) else {
            return 0;
        };
        let mut fired = 0;
        for mut s in due {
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
                extra_subagent_refs: Vec::new(),
            });
            fired += 1;
        }
        fired
    }
}

fn advance_schedule_skip_missed(s: &mut Schedule, now: chrono::DateTime<Utc>) {
    if s.max_runs.is_some_and(|m| s.run_count >= m) {
        s.enabled = false;
        return;
    }
    match s.schedule_kind.as_str() {
        "once" => {
            s.enabled = false;
        }
        "interval" => {
            let secs = s.interval_secs.unwrap_or(60).max(30);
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
}

fn clamp_permission_policy(requested: Option<&str>, identity_policy: &str) -> String {
    fn rank(p: &str) -> u8 {
        match p {
            "ask" => 0,
            "auto_read" => 1,
            "allow_all" => 2,
            _ => 1,
        }
    }
    let id_norm = match identity_policy {
        "ask" | "auto_read" | "allow_all" => identity_policy,
        _ => "auto_read",
    };
    let Some(req) = requested else {
        return id_norm.to_string();
    };
    let req_norm = match req {
        "ask" | "auto_read" | "allow_all" => req,
        _ => return id_norm.to_string(),
    };
    if rank(req_norm) <= rank(id_norm) {
        req_norm.to_string()
    } else {
        id_norm.to_string()
    }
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
    async fn graded_mcp_guard_recovers_single_block_and_aborts_after_threshold_and_blocks_fs() {
        if !node_available() {
            return;
        }
        let (dir, eng) = temp_engine("guard");
        // Calls magpie-memory once (gets reject_once), then still completes turn cleanly!
        let recover_script = r#"
const rl = require('readline').createInterface({ input: process.stdin });
let pendingPromptId = null;
rl.on('line', (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {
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
      params: { sessionId: 's-rec', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'recovered:' + picked } } }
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
            })
            .await
            .unwrap();
        assert_eq!(ok_run.final_text.as_deref(), Some("recovered:deny"));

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
}
