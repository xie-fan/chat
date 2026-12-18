//! Slim Host-First Built-in Agent orchestration engine (`DirectApiDriver` only).
//!
//! Responsibilities:
//! 1. Per-conversation serialized wakeup execution using `DirectApiDriver`.
//! 2. `post_message` auto-fallback: when a chat-triggered turn completes without explicit `post_message`,
//!    splits and enqueues `final_text` into `pending_replies`; errors always emit visible feedback.
//! 3. Live step bar events (`brain_runs` + `brain_events` + remote `supervisor_activity` frames).
//! 4. Local 15s cron tick loop (`schedules`).

use crate::auth::HostCallbacks;
use crate::context_store::ContextStore;
use crate::cron::CronExpr;
use crate::direct_api_driver::DirectApiDriver;
use crate::store::{
    BrainRun, HostStore, PendingReply, QuotedMessagePreview, StagedAttachment,
    SupervisorLocalConfig,
};
use crate::tools::{split_message_chunks, LocalToolExecutor, StepEvent, ToolCallContext, ToolRuntimeHooks};
use chrono::{Duration as ChronoDuration, Utc};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use tokio::sync::{mpsc, watch, Mutex as TokioMutex};
use uuid::Uuid;

pub type RemoteActivityFn = Arc<dyn Fn(Value) + Send + Sync>;
pub type SyncReplyTriggerFn = Arc<dyn Fn(PendingReply) -> BoxFuture<'static, ()> + Send + Sync>;
pub type FetchRecentFn =
    Arc<dyn Fn(String, usize) -> BoxFuture<'static, Option<Vec<Value>>> + Send + Sync>;

#[derive(Clone, Default)]
pub struct EngineBridge {
    pub on_remote_activity: Option<RemoteActivityFn>,
    pub on_sync_reply: Option<SyncReplyTriggerFn>,
    pub fetch_recent: Option<FetchRecentFn>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct WakeupRequest {
    pub conversation_id: String,
    pub conv_type: String,
    pub trigger_kind: String, // "chat_message" | "cron"
    pub source_client_msg_id: String,
    pub source_server_msg_id: Option<String>,
    pub requester_user_id: String,
    pub requester_name: String,
    pub requester_host_role: Option<String>,
    pub content: String,
    pub reply_to_id: Option<String>,
    pub reply_to_preview: Option<QuotedMessagePreview>,
    pub attachments: Vec<StagedAttachment>,
}

#[derive(Debug, Clone)]
pub struct DriverTurnInput {
    pub brain_run_id: String,
    pub conversation_id: String,
    pub warm_prompt: String,
    pub attachments: Vec<StagedAttachment>,
    pub initial_context: Option<String>,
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

struct EngineHooks {
    engine: std::sync::Weak<SupervisorEngine>,
}

impl ToolRuntimeHooks for EngineHooks {
    fn on_step(&self, s: StepEvent) -> BoxFuture<'static, ()> {
        let weak = self.engine.clone();
        Box::pin(async move {
            if let Some(eng) = weak.upgrade() {
                eng.emit_step(
                    &s.conversation_id,
                    &s.brain_run_id,
                    &s.phase,
                    &s.label,
                    s.detail.as_deref(),
                    s.is_error,
                );
            }
        })
    }

    fn on_pending_reply(&self, reply: PendingReply) -> BoxFuture<'static, ()> {
        let weak = self.engine.clone();
        Box::pin(async move {
            if let Some(eng) = weak.upgrade() {
                eng.emit_pending_reply_local(&reply);
                let sync_fn = eng.bridge.lock().unwrap().on_sync_reply.clone();
                if let Some(f) = sync_fn {
                    if reply.status == "ready" {
                        tokio::spawn(f(reply));
                    }
                }
            }
        })
    }
}

pub struct SupervisorEngine {
    pub store: Arc<HostStore>,
    tools: Arc<LocalToolExecutor>,
    direct_driver: Mutex<Arc<DirectApiDriver>>,
    custom_driver: Mutex<Option<Arc<dyn SupervisorDriver>>>,
    callbacks: Mutex<Option<Arc<dyn HostCallbacks>>>,
    bridge: Mutex<EngineBridge>,
    host_id: Mutex<String>,
    supervisor_bot_id: Mutex<Option<String>>,
    remote_supervisor_meta: Mutex<Option<Value>>,
    conv_locks: Mutex<HashMap<String, Arc<TokioMutex<()>>>>,
    active_cancels: Mutex<HashMap<String, (String, watch::Sender<bool>)>>,
    shutting_down: AtomicBool,
}

impl SupervisorEngine {
    pub fn new(store: Arc<HostStore>) -> Arc<Self> {
        Arc::new_cyclic(|weak| {
            let hooks = Arc::new(EngineHooks {
                engine: weak.clone(),
            });
            let tools = Arc::new(LocalToolExecutor::new(store.clone(), hooks));
            let ctx_store = Arc::new(ContextStore::new(store.clone()));
            let direct_driver = Arc::new(DirectApiDriver::new(tools.clone(), ctx_store));
            Self {
                store,
                tools,
                direct_driver: Mutex::new(direct_driver),
                custom_driver: Mutex::new(None),
                callbacks: Mutex::new(None),
                bridge: Mutex::new(EngineBridge::default()),
                host_id: Mutex::new(String::new()),
                supervisor_bot_id: Mutex::new(None),
                remote_supervisor_meta: Mutex::new(None),
                conv_locks: Mutex::new(HashMap::new()),
                active_cancels: Mutex::new(HashMap::new()),
                shutting_down: AtomicBool::new(false),
            }
        })
    }

    pub fn tools(&self) -> Arc<LocalToolExecutor> {
        self.tools.clone()
    }

    pub fn set_custom_driver(&self, drv: Arc<dyn SupervisorDriver>) {
        *self.custom_driver.lock().unwrap() = Some(drv);
    }

    pub fn set_direct_driver(&self, drv: Arc<DirectApiDriver>) {
        *self.direct_driver.lock().unwrap() = drv;
    }

    pub fn set_host_id(&self, host_id: impl Into<String>) {
        *self.host_id.lock().unwrap() = host_id.into();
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

    pub fn set_remote_supervisor_meta(&self, meta: Option<Value>) {
        if let Some(ref m) = meta {
            if let Some(bot_id) = m.get("bot_user_id").and_then(Value::as_str) {
                self.set_supervisor_bot_id(Some(bot_id.to_string()));
            }
            let _ = self
                .store
                .put_kv("remote_supervisor_meta", &m.to_string());
        }
        *self.remote_supervisor_meta.lock().unwrap() = meta;
    }

    pub fn remote_supervisor_disabled(&self) -> bool {
        self.remote_supervisor_meta
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|v| v.get("disabled_at"))
            .is_some_and(|v| !v.is_null())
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
        detail: Option<&str>,
        is_error: bool,
    ) {
        let ts = Utc::now().timestamp_millis();
        let payload = json!({
            "phase": phase,
            "label": label,
            "detail": detail,
            "is_error": is_error,
            "ts": ts,
        });
        let _ = self
            .store
            .append_brain_event(brain_run_id, conversation_id, "step", &payload);

        let local_step = json!({
            "type": "supervisor_step",
            "conversation_id": conversation_id,
            "supervisor_bot_id": self.supervisor_bot_id(),
            "run_id": brain_run_id,
            "phase": phase,
            "label": label,
            "detail": detail,
            "is_error": is_error,
            "ts": ts,
        });
        self.emit_local(local_step);
        if let Some(f) = self.bridge.lock().unwrap().on_remote_activity.clone() {
            f(json!({
                "type": "supervisor_activity",
                "conversation_id": conversation_id,
                "supervisor_bot_id": self.supervisor_bot_id(),
                "run_id": brain_run_id,
                "phase": phase,
                "label": label,
                "detail": detail,
                "is_error": is_error,
                "ts": ts,
            }));
        }
    }

    fn emit_pending_reply_local(&self, reply: &PendingReply) {
        let mut ev = serde_json::to_value(reply).unwrap_or_else(|_| json!({}));
        if let Some(obj) = ev.as_object_mut() {
            obj.insert("type".into(), json!("supervisor_local_reply"));
        }
        self.emit_local(ev);
    }

    fn conv_lock(&self, conv_id: &str) -> Arc<TokioMutex<()>> {
        let mut map = self.conv_locks.lock().unwrap();
        map.entry(conv_id.to_string())
            .or_insert_with(|| Arc::new(TokioMutex::new(())))
            .clone()
    }

    pub async fn invalidate_conversation(&self, conv_id: &str) {
        let drv: Arc<dyn SupervisorDriver> = self.active_driver();
        drv.invalidate_session(conv_id).await;
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    pub async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        let cancels: Vec<watch::Sender<bool>> = self
            .active_cancels
            .lock()
            .unwrap()
            .drain()
            .map(|(_, (_, tx))| tx)
            .collect();
        for tx in cancels {
            let _ = tx.send(true);
        }
        let drv = self.active_driver();
        drv.shutdown().await;
    }

    fn active_driver(&self) -> Arc<dyn SupervisorDriver> {
        if let Some(custom) = self.custom_driver.lock().unwrap().clone() {
            return custom;
        }
        self.direct_driver.lock().unwrap().clone()
    }

    pub fn cancel_brain_run(
        &self,
        run_id: Option<&str>,
        conversation_id: Option<&str>,
        _reason: Option<&str>,
    ) -> Result<Value, String> {
        let mut map = self.active_cancels.lock().unwrap();
        let mut cancelled = Vec::new();
        for (rid, (cid, tx)) in map.iter() {
            let hit = run_id.is_some_and(|r| r == rid)
                || (run_id.is_none() && conversation_id.is_some_and(|c| c == cid));
            if hit {
                let _ = tx.send(true);
                cancelled.push(rid.clone());
            }
        }
        for rid in &cancelled {
            map.remove(rid);
        }
        Ok(json!({ "cancelled_runs": cancelled }))
    }

    pub fn trigger_wakeup(self: &Arc<Self>, req: WakeupRequest) -> String {
        let run_id = Uuid::new_v4().to_string();
        let eng = self.clone();
        let rid = run_id.clone();
        tokio::spawn(async move {
            let _ = eng.run_wakeup_with_id(rid, req).await;
        });
        run_id
    }

    pub async fn run_wakeup(self: &Arc<Self>, req: WakeupRequest) -> Result<BrainRun, String> {
        self.run_wakeup_with_id(Uuid::new_v4().to_string(), req)
            .await
    }

    pub async fn run_wakeup_with_id(
        self: &Arc<Self>,
        run_id: String,
        req: WakeupRequest,
    ) -> Result<BrainRun, String> {
        if self.is_shutting_down() {
            return Err("宿主正在关闭".into());
        }
        let lock = self.conv_lock(&req.conversation_id);
        let _guard = lock.lock().await;

        let cfg = self.store.config().unwrap_or_default();
        let resolved = cfg.resolve_builtin_api();
        let started_at = Utc::now().to_rfc3339();
        let mut brain_run = BrainRun {
            id: run_id.clone(),
            conversation_id: req.conversation_id.clone(),
            trigger_kind: req.trigger_kind.clone(),
            source_client_msg_id: req.source_client_msg_id.clone(),
            source_server_msg_id: req.source_server_msg_id.clone(),
            status: "running".into(),
            resumed: false,
            model: resolved.model.clone(),
            thinking_requested: cfg.thinking_level.clone(),
            thinking_actual: String::new(),
            final_text: None,
            error_text: None,
            started_at,
            finished_at: None,
        };
        let _ = self.store.insert_brain_run(&brain_run);
        self.emit_step(
            &req.conversation_id,
            &run_id,
            "start",
            "正在思考…",
            if resolved.model.is_empty() {
                None
            } else {
                Some(&resolved.model)
            },
            false,
        );

        let initial_context = self.build_initial_context(&req.conversation_id).await;
        let warm_prompt = format_warm_prompt(&req);
        let tool_ctx = ToolCallContext {
            brain_run_id: run_id.clone(),
            conversation_id: req.conversation_id.clone(),
            conv_type: req.conv_type.clone(),
            source_client_msg_id: req.source_client_msg_id.clone(),
            source_server_msg_id: req.source_server_msg_id.clone(),
            requester_user_id: req.requester_user_id.clone(),
            requester_host_role: req.requester_host_role.clone(),
            trigger_kind: req.trigger_kind.clone(),
            host_id: self.host_id(),
            attachments: req.attachments.clone(),
        };

        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.active_cancels
            .lock()
            .unwrap()
            .insert(run_id.clone(), (req.conversation_id.clone(), cancel_tx));

        let (ev_tx, mut ev_rx) = mpsc::channel::<Value>(128);
        let eng_for_ev = self.clone();
        let conv_for_ev = req.conversation_id.clone();
        let rid_for_ev = run_id.clone();
        let ev_task = tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                let kind = ev["kind"].as_str().unwrap_or("");
                match kind {
                    "tool_call" => {
                        if let Some(name) = ev["tool_name"].as_str() {
                            eng_for_ev.emit_step(
                                &conv_for_ev,
                                &rid_for_ev,
                                "tool",
                                &format!("准备调用 {name}"),
                                None,
                                false,
                            );
                        }
                    }
                    "tool_blocked" => {
                        if let Some(name) = ev["tool_name"].as_str() {
                            eng_for_ev.emit_step(
                                &conv_for_ev,
                                &rid_for_ev,
                                "blocked",
                                &format!("已拦截未授权工具 {name}"),
                                None,
                                true,
                            );
                        }
                    }
                    _ => {}
                }
            }
        });

        let drv = self.active_driver();
        let turn_res = drv
            .execute_turn(
                DriverTurnInput {
                    brain_run_id: run_id.clone(),
                    conversation_id: req.conversation_id.clone(),
                    warm_prompt,
                    attachments: req.attachments.clone(),
                    initial_context,
                    config: cfg,
                    tool_ctx: tool_ctx.clone(),
                    turn_timeout: Duration::from_secs(resolved.timeout_secs.clamp(10, 600)),
                },
                ev_tx,
                cancel_rx,
            )
            .await;

        let _ = ev_task.await;
        self.active_cancels.lock().unwrap().remove(&run_id);

        let posted_state = self.tools.wakeup_message_state(&run_id);
        self.tools.clear_wakeup_state(&run_id);

        match turn_res {
            Ok(out) => {
                brain_run.resumed = out.resumed;
                brain_run.model = out.model;
                brain_run.thinking_requested = out.thinking_requested;
                brain_run.thinking_actual = out.thinking_actual;
                brain_run.finished_at = Some(Utc::now().to_rfc3339());
                if out.cancelled {
                    brain_run.status = "cancelled".into();
                    let _ = self.store.update_brain_run(&brain_run);
                    self.emit_step(
                        &req.conversation_id,
                        &run_id,
                        "done",
                        "已取消",
                        None,
                        false,
                    );
                } else {
                    brain_run.status = "completed".into();
                    brain_run.final_text = Some(out.final_text.clone());
                    let _ = self.store.update_brain_run(&brain_run);
                    // Auto-fallback reply for chat_message turns that didn't explicitly call post_message
                    if req.trigger_kind == "chat_message"
                        && !posted_state.posted_to_source
                        && !out.final_text.trim().is_empty()
                    {
                        self.enqueue_fallback_reply(&req, &out.final_text).await;
                    }
                    self.emit_step(&req.conversation_id, &run_id, "done", "完成", None, false);
                }
                Ok(brain_run)
            }
            Err(err) => {
                brain_run.status = "failed".into();
                brain_run.error_text = Some(err.clone());
                brain_run.finished_at = Some(Utc::now().to_rfc3339());
                let _ = self.store.update_brain_run(&brain_run);
                self.emit_step(
                    &req.conversation_id,
                    &run_id,
                    "error",
                    "执行失败",
                    Some(&err),
                    true,
                );
                if req.trigger_kind == "chat_message" && !posted_state.posted_to_source {
                    self.enqueue_fallback_reply(&req, &format!("内置 Agent 执行失败：{err}"))
                        .await;
                }
                Err(err)
            }
        }
    }

    async fn enqueue_fallback_reply(&self, req: &WakeupRequest, text: &str) {
        let chunks = split_message_chunks(text);
        let ts = Utc::now().to_rfc3339();
        let status = if req.source_server_msg_id.is_some() || req.source_client_msg_id.is_empty() {
            "ready"
        } else {
            "waiting_echo"
        };
        let sync_fn = self.bridge.lock().unwrap().on_sync_reply.clone();
        for chunk in chunks {
            let reply = PendingReply {
                id: Uuid::new_v4().to_string(),
                conversation_id: req.conversation_id.clone(),
                source_client_msg_id: req.source_client_msg_id.clone(),
                reply_to_server_msg_id: req.source_server_msg_id.clone(),
                reply_client_msg_id: Uuid::new_v4().to_string(),
                content: chunk,
                attachment_path: None,
                attachment_name: None,
                attachment_mime: None,
                status: status.to_string(),
                error_text: None,
                attempts: 0,
                created_at: ts.clone(),
                updated_at: ts.clone(),
            };
            if self.store.insert_pending_reply(&reply).is_ok() {
                self.emit_pending_reply_local(&reply);
                if let Some(ref f) = sync_fn {
                    if reply.status == "ready" {
                        tokio::spawn(f(reply));
                    }
                }
            }
        }
    }

    async fn build_initial_context(&self, conv_id: &str) -> Option<String> {
        let mut lines = Vec::new();
        let fetch_fn = self.bridge.lock().unwrap().fetch_recent.clone();
        if let Some(f) = fetch_fn {
            if let Some(msgs) = f(conv_id.to_string(), 16).await {
                for m in msgs {
                    let sender = m["sender_name"].as_str().unwrap_or("用户");
                    let content = m["content"].as_str().unwrap_or("").trim();
                    if !content.is_empty() {
                        lines.push(format!("- {sender}: {content}"));
                    }
                }
            }
        }
        if lines.is_empty() {
            if let Ok(cached) = self.store.list_cached_messages(conv_id, 16) {
                for m in cached {
                    if !m.content.trim().is_empty() {
                        lines.push(format!("- {}: {}", m.sender_name, m.content.trim()));
                    }
                }
            }
        }
        if lines.is_empty() {
            None
        } else {
            Some(format!("【近期聊天上下文】\n{}", lines.join("\n")))
        }
    }

    pub fn spawn_background_loop(self: &Arc<Self>, mut stop_rx: watch::Receiver<bool>) {
        let eng = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(15));
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        if eng.is_shutting_down() {
                            break;
                        }
                        eng.tick_due_schedules();
                    }
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            break;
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
        let due = self.store.due_schedules(&now_iso).unwrap_or_default();
        let mut fired = 0;
        for mut s in due {
            if let Some(ref exp) = s.expires_at {
                if exp.as_str() <= now_iso.as_str() {
                    s.enabled = false;
                    let _ = self.store.upsert_schedule(s);
                    continue;
                }
            }
            s.run_count += 1;
            s.last_run_at = Some(now_iso.clone());
            let reached_max = s.max_runs.is_some_and(|m| s.run_count >= m);
            if reached_max || s.schedule_kind == "once" {
                s.enabled = false;
            } else if s.schedule_kind == "interval" {
                let secs = s.interval_secs.unwrap_or(3600).max(60);
                s.next_run_at = (now + ChronoDuration::seconds(secs)).to_rfc3339();
            } else if s.schedule_kind == "cron" {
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
            let prompt = s.prompt.clone();
            let conv_id = s.conversation_id.clone();
            let name = s.name.clone();
            let _ = self.store.upsert_schedule(s);
            self.trigger_wakeup(WakeupRequest {
                conversation_id: conv_id,
                conv_type: "dm".into(),
                trigger_kind: "cron".into(),
                source_client_msg_id: String::new(),
                source_server_msg_id: None,
                requester_user_id: "cron".into(),
                requester_name: format!("定时巡检({name})"),
                requester_host_role: Some("owner".into()),
                content: prompt,
                ..Default::default()
            });
            fired += 1;
        }
        fired
    }
}

fn format_warm_prompt(req: &WakeupRequest) -> String {
    let mut parts = Vec::new();
    if let Some(ref q) = req.reply_to_preview {
        if !q.deleted && !q.content.trim().is_empty() {
            parts.push(format!("[引用 {}: {}]", q.sender_name, q.content.trim()));
        }
    }
    if req.trigger_kind == "cron" {
        parts.push(format!("[定时巡检触发] {}", req.content.trim()));
    } else if !req.requester_name.trim().is_empty() {
        parts.push(format!("{}: {}", req.requester_name.trim(), req.content.trim()));
    } else {
        parts.push(req.content.trim().to_string());
    }
    parts.join("\n")
}
