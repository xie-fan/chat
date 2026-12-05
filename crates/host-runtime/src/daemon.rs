use crate::acp_client;
use crate::auth::{HostAuthStore, HostCallbacks};
use crate::loopback_proxy::LoopbackProxy;
use crate::run_survival::ActiveRuns;
use crate::{host_data_dir, http_client, AgentConfig, PendingPerms, PromptStartMsg};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct PairStatus {
    pub paired: bool,
    pub host_id: Option<String>,
    pub server_url: Option<String>,
    pub host_name: Option<String>,
    pub online: bool,
}

#[derive(Debug, Clone)]
pub struct HostRuntimeOptions {
    pub server_url: Option<String>,
    pub host_name: Option<String>,
    pub trust_agents: bool,
    pub allow_cwds: Vec<PathBuf>,
    pub grace: Duration,
}

impl Default for HostRuntimeOptions {
    fn default() -> Self {
        Self { server_url: None, host_name: None, trust_agents: false, allow_cwds: Vec::new(), grace: Duration::from_secs(90) }
    }
}

#[derive(Clone)]
pub struct HostRuntime {
    auth: Arc<Mutex<Option<HostAuthStore>>>,
    callbacks: Arc<Mutex<Option<Arc<dyn HostCallbacks>>>>,
    status: Arc<Mutex<PairStatus>>,
    stop: Arc<Mutex<Option<watch::Sender<bool>>>>,
    task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    options: HostRuntimeOptions,
}

impl Default for HostRuntime { fn default() -> Self { Self::new() } }
impl HostRuntime {
    pub fn new() -> Self { Self::with_options(HostRuntimeOptions::default()) }
    pub fn with_options(options: HostRuntimeOptions) -> Self {
        let auth = HostAuthStore::load();
        let status = auth.as_ref().map(|s| PairStatus { paired: s.paired(), host_id: s.host_id.clone(), server_url: Some(s.server_url.clone()), host_name: s.host_name.clone(), online: false }).unwrap_or_default();
        Self { auth: Arc::new(Mutex::new(auth)), callbacks: Arc::new(Mutex::new(None)), status: Arc::new(Mutex::new(status)), stop: Arc::new(Mutex::new(None)), task: Arc::new(Mutex::new(None)), options }
    }
    pub fn set_callbacks(&self, callbacks: Arc<dyn HostCallbacks>) { *self.callbacks.lock().unwrap() = Some(callbacks); }
    pub fn status(&self) -> PairStatus { self.status.lock().unwrap().clone() }
    pub fn pair_status(&self) -> PairStatus { self.status() }
    pub async fn pair(&self, server_url: &str, code: &str, host_name: Option<&str>) -> Result<PairStatus, String> {
        let store = HostAuthStore::pair_with_code(&http_client(), server_url, code, host_name).await?;
        self.set_store(store);
        Ok(self.status())
    }
    pub async fn pair_with_code(&self, server_url: &str, code: &str, host_name: Option<&str>) -> Result<PairStatus, String> { self.pair(server_url, code, host_name).await }
    pub fn pair_local(
        &self,
        server_url: &str,
        host_id: &str,
        host_token: &str,
        access_token: &str,
        host_name: &str,
    ) -> Result<PairStatus, String> {
        let store = HostAuthStore {
            server_url: server_url.trim_end_matches('/').to_owned(),
            host_id: Some(host_id.to_owned()),
            host_token: Some(host_token.to_owned()),
            access_token: access_token.to_owned(),
            refresh_token: None,
            host_name: Some(host_name.to_owned()),
        };
        store.save()?;
        self.stop(false);
        self.set_store(store);
        self.start_embedded()?;
        Ok(self.status())
    }
    pub fn unpair(&self) -> Result<(), String> {
        self.stop(false);
        HostAuthStore::clear()?;
        *self.auth.lock().unwrap() = None;
        *self.status.lock().unwrap() = PairStatus::default();
        Ok(())
    }
    pub fn start_embedded(&self) -> Result<(), String> { self.start(false) }
    pub fn start_legacy(&self) -> Result<(), String> { self.start(true) }
    pub fn stop(&self, _keep_paired: bool) {
        if let Some(tx) = self.stop.lock().unwrap().take() { let _ = tx.send(true); }
        if let Some(task) = self.task.lock().unwrap().take() { task.abort(); }
        self.status.lock().unwrap().online = false;
    }
    fn set_store(&self, store: HostAuthStore) {
        *self.status.lock().unwrap() = PairStatus { paired: store.paired(), host_id: store.host_id.clone(), server_url: Some(store.server_url.clone()), host_name: store.host_name.clone(), online: false };
        *self.auth.lock().unwrap() = Some(store);
    }
    fn start(&self, legacy: bool) -> Result<(), String> {
        if self.task.lock().unwrap().is_some() { return Ok(()); }
        let auth = self.auth.lock().unwrap().clone();
        if !legacy && auth.is_none() { return Err("宿主尚未配对".into()); }
        let (stop_tx, stop_rx) = watch::channel(false);
        *self.stop.lock().unwrap() = Some(stop_tx);
        let task = tokio::spawn(connection_loop(self.auth.clone(), self.callbacks.clone(), self.status.clone(), self.options.clone(), stop_rx, legacy));
        *self.task.lock().unwrap() = Some(task);
        Ok(())
    }
}

async fn connection_loop(auth_ref: Arc<Mutex<Option<HostAuthStore>>>, callbacks: Arc<Mutex<Option<Arc<dyn HostCallbacks>>>>, status: Arc<Mutex<PairStatus>>, options: HostRuntimeOptions, mut stop_rx: watch::Receiver<bool>, legacy: bool) {
    let active = Arc::new(Mutex::new(ActiveRuns::new(options.grace)));
    let mut backoff = Duration::from_secs(1);
    loop {
        if *stop_rx.borrow() { break; }
        let Some(mut store) = auth_ref.lock().unwrap().clone() else {
            if !legacy { break; }
            tokio::select! { _ = tokio::time::sleep(backoff) => {}, _ = stop_rx.changed() => {} }
            continue;
        };
        let callback = callbacks.lock().unwrap().clone();
        let ws_url = match ticket_and_ws(&mut store, callback.as_deref()).await {
            Ok(url) => url,
            Err(_) => { tokio::select! { _ = tokio::time::sleep(backoff) => {}, _ = stop_rx.changed() => {} }; backoff = (backoff * 2).min(Duration::from_secs(20)); continue; }
        };
        *auth_ref.lock().unwrap() = Some(store.clone());
        let ended = run_connection(&store, &ws_url, &callbacks, &status, &active, &options, &mut stop_rx).await;
        active.lock().unwrap().disconnect();
        status.lock().unwrap().online = false;
        if let Some(cb) = callbacks.lock().unwrap().as_ref() { cb.on_status(false, store.host_id.clone()); }
        if ended { break; }
        tokio::select! { _ = tokio::time::sleep(backoff) => {}, _ = stop_rx.changed() => {} }
        backoff = (backoff * 2).min(Duration::from_secs(20));
    }
}

async fn ticket_and_ws(store: &mut HostAuthStore, callbacks: Option<&dyn HostCallbacks>) -> Result<String, String> {
    let base = HostAuthStore::validate_server_url(&store.server_url)?;
    let client = http_client();
    let ticket = if let Some(token) = store.host_token.clone() {
        let token_resp = client.post(format!("{}/v1/acp/hosts/token", store.server_url.trim_end_matches('/'))).bearer_auth(&token).send().await.map_err(|e| e.to_string())?;
        if !token_resp.status().is_success() { return Err(format!("host token 返回 {}", token_resp.status())); }
        let token_body: Value = token_resp.json().await.map_err(|e| e.to_string())?;
        if let Some(access) = token_body["access_token"].as_str() { store.access_token = access.to_string(); }
        let ticket_resp = client.post(format!("{}/v1/acp/hosts/ws-ticket", store.server_url.trim_end_matches('/'))).bearer_auth(token).send().await.map_err(|e| e.to_string())?;
        if !ticket_resp.status().is_success() { return Err(format!("host ws-ticket 返回 {}", ticket_resp.status())); }
        let body: Value = ticket_resp.json().await.map_err(|e| e.to_string())?;
        if let Some(host_id) = body["host_id"].as_str() { store.host_id = Some(host_id.to_string()); }
        body["ticket"].as_str().ok_or("响应缺少 ticket")?.to_string()
    } else {
        store.acquire_ticket(&client, callbacks).await?.0
    };
    let mut ws = base;
    ws.set_scheme(if ws.scheme() == "https" { "wss" } else { "ws" }).map_err(|_| "无法转换 websocket 地址".to_string())?;
    ws.set_path("/v1/ws");
    ws.set_query(Some(&format!("ticket={ticket}&role=host")));
    Ok(ws.to_string())
}

async fn run_connection(store: &HostAuthStore, ws_url: &str, callbacks: &Arc<Mutex<Option<Arc<dyn HostCallbacks>>>>, status: &Arc<Mutex<PairStatus>>, active: &Arc<Mutex<ActiveRuns>>, options: &HostRuntimeOptions, stop_rx: &mut watch::Receiver<bool>) -> bool {
    let Ok((socket, _)) = tokio_tungstenite::connect_async(ws_url).await else { return false; };
    let (mut sink, mut stream) = socket.split();
    let hello = store.host_hello(options.allow_cwds.iter().map(|p| p.to_string_lossy().into_owned()).collect(), Some("Headless".into()));
    if sink.send(WsMessage::Text(hello.to_string().into())).await.is_err() { return false; }
    let (out_tx, mut out_rx) = mpsc::channel::<Value>(256);
    let pending: PendingPerms = Arc::new(Mutex::new(HashMap::new()));
    let cache = Arc::new(Mutex::new(crate::permission::PermissionCache::default()));
    let running: Arc<Mutex<HashMap<String, watch::Sender<bool>>>> = Arc::new(Mutex::new(HashMap::new()));
    loop {
        tokio::select! {
            _ = stop_rx.changed() => { if *stop_rx.borrow() { return true; } }
            Some(value) = out_rx.recv() => { if sink.send(WsMessage::Text(value.to_string().into())).await.is_err() { return false; } }
            frame = stream.next() => match frame {
                Some(Ok(WsMessage::Ping(data))) => { if sink.send(WsMessage::Pong(data)).await.is_err() { return false; } }
                Some(Ok(WsMessage::Text(text))) => { if handle_frame(&text, &out_tx, callbacks, status, active, &running, &pending, &cache, options).await { return true; } }
                Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => return false,
                _ => {}
            }
        }
    }
}

async fn handle_frame(raw: &str, out: &mpsc::Sender<Value>, callbacks: &Arc<Mutex<Option<Arc<dyn HostCallbacks>>>>, status: &Arc<Mutex<PairStatus>>, active: &Arc<Mutex<ActiveRuns>>, running: &Arc<Mutex<HashMap<String, watch::Sender<bool>>>>, pending: &PendingPerms, cache: &Arc<Mutex<crate::permission::PermissionCache>>, options: &HostRuntimeOptions) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(raw) else { return false; };
    match value["type"].as_str() {
        Some("host_ready") => {
            status.lock().unwrap().online = true;
            if let Some(cb) = callbacks.lock().unwrap().as_ref() { cb.on_status(true, value["host_id"].as_str().map(str::to_string)); }
            let snapshots = active.lock().unwrap().snapshots();
            let _ = out.send(json!({"type":"host_runs_sync","active_runs":snapshots.iter().map(|r|json!({"session_id":r.session_id,"run_id":r.run_id,"last_host_seq":r.last_host_seq})).collect::<Vec<_>>() })).await;
            let (_, replay) = active.lock().unwrap().sync();
            for frame in replay { let _ = out.send(frame).await; }
        }
        Some("force_logout") | Some("host_superseded") => return true,
        Some("permission_reply") => {
            if let (Some(id), Some(choice)) = (value["req_id"].as_str(), value["option_id"].as_str()) { if let Some(tx) = pending.lock().unwrap().remove(id) { let _ = tx.send(choice.to_string()); } }
        }
        Some("prompt_cancel") => {
            if let Some(sid) = value["session_id"].as_str() { if let Some(tx) = running.lock().unwrap().get(sid) { let _ = tx.send(true); } }
        }
        Some("prompt_start") => {
            if let Ok(mut msg) = serde_json::from_value::<PromptStartMsg>(value) {
                let sid = msg.session_id.clone();
                let run_id = msg.run_id.unwrap_or_else(Uuid::new_v4);
                msg.run_id = Some(run_id);
                if !mcp_policy_allowed(&msg) {
                    let _ = out.send(json!({"type":"session_update","session_id":sid,"run_id":run_id,"kind":"prompt_done","error":"MCP server policy violation","policy_violation":true})).await;
                    return false;
                }
                let (cancel, cancel_rx) = watch::channel(false);
                running.lock().unwrap().insert(sid.clone(), cancel);
                active.lock().unwrap().register(sid.clone(), run_id);
                let (event_tx, mut event_rx) = mpsc::channel::<Value>(128);
                let transport = out.clone();
                let active_for_events = active.clone();
                let event_sid = sid.clone();
                tokio::spawn(async move {
                    while let Some(mut event) = event_rx.recv().await {
                        if matches!(event["type"].as_str(), Some("session_update" | "agent_status" | "agent_models")) { event["session_id"] = json!(event_sid); event["run_id"] = json!(run_id); }
                        let prepared = active_for_events.lock().unwrap().push_event(&event_sid, event);
                        if let Some(frame) = prepared { let _ = transport.send(frame).await; }
                    }
                });
                let pending_clone = pending.clone();
                let cache_clone = cache.clone();
                let running_clone = running.clone();
                let options_clone = options.clone();
                tokio::spawn(async move {
                    let (prepared, proxy) = prepare_prompt(msg, &options_clone).await;
                    acp_client::run_prompt_task(prepared, event_tx, pending_clone, cache_clone, cancel_rx).await;
                    drop(proxy);
                    running_clone.lock().unwrap().remove(&sid);
                });
            }
        }
        Some("wakeup_start") => {
            let out_clone = out.clone(); let pending_clone = pending.clone(); let cache_clone = cache.clone();
            tokio::spawn(async move { let _ = start_wakeup(value, out_clone, pending_clone, cache_clone).await; });
        }
        _ => { if let Some(cb) = callbacks.lock().unwrap().as_ref() { cb.on_local_event(value); } }
    }
    false
}

fn mcp_policy_allowed(msg: &PromptStartMsg) -> bool {
    msg.allowed_mcp_prefix.as_deref().map(|prefix| msg.mcp_servers.iter().all(|server| server["name"].as_str().unwrap_or("").starts_with(prefix))).unwrap_or(true)
}

async fn prepare_prompt(mut msg: PromptStartMsg, options: &HostRuntimeOptions) -> (PromptStartMsg, Option<LoopbackProxy>) {
    let mut proxy = None;
    if let Some(token) = msg.worker_progress_token.clone() {
        if let Ok(next) = LoopbackProxy::start(msg.server_http_url.clone().unwrap_or_default(), token, true).await {
            inject_bridge(&mut msg, &next, "worker");
            proxy = Some(next);
        }
    }
    if msg.permission_policy.is_empty() { msg.permission_policy = if options.trust_agents { "allow_all" } else { "auto_read" }.into(); }
    (msg, proxy)
}

fn inject_bridge(msg: &mut PromptStartMsg, proxy: &LoopbackProxy, mode: &str) {
    // 仅向 --mcp-bridge MCP 子进程注入一次性回环 nonce，避免暴露给 agent 自身的通用环境变量；
    // env 按 ACP v1 McpServerStdio 规范传 [{ name, value }] 数组（codex-acp 严格校验，agy acp 亦支持）。
    msg.mcp_servers.push(json!({
        "name": "chat-supervisor",
        "command": std::env::current_exe()
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "chat-host".into()),
        "args": ["--mcp-bridge", "--proxy", proxy.url(), "--mode", mode],
        "env": [
            { "name": "CHAT_BRIDGE_NONCE", "value": proxy.nonce() },
            { "name": "CHAT_MCP_PROXY_URL", "value": proxy.url() },
            { "name": "CHAT_MCP_PROXY_NONCE", "value": proxy.nonce() },
            { "name": "CHAT_MCP_MODE", "value": mode }
        ]
    }));
}

const MAX_WAKEUP_FINAL_TEXT_BYTES: usize = 16_384;

struct WakeupCollector {
    status: String,
    error_msg: Option<String>,
    final_text: String,
    active_turn_key: Option<String>,
    active_turn_start: usize,
}

impl WakeupCollector {
    fn new() -> Self {
        Self {
            status: "ok".to_string(),
            error_msg: None,
            final_text: String::new(),
            active_turn_key: None,
            active_turn_start: 0,
        }
    }

    fn begin_turn(&mut self, turn_key: &str, incoming: &str) {
        if !self.final_text.is_empty()
            && !self.final_text.ends_with('\n')
            && !incoming.starts_with('\n')
        {
            push_utf8_capped(&mut self.final_text, "\n", MAX_WAKEUP_FINAL_TEXT_BYTES);
        }
        self.active_turn_key = Some(turn_key.to_string());
        self.active_turn_start = self.final_text.len();
    }

    /// 处理单条宿主事件；若触发 `policy_violation` 返回 `true` 以便立即取消本轮唤醒。
    fn observe(&mut self, event: &Value) -> bool {
        if event["policy_violation"].as_bool() == Some(true)
            || event["kind"].as_str() == Some("policy_violation")
        {
            self.status = "policy_violation".into();
            self.error_msg = event["error"].as_str().map(str::to_string).or(self.error_msg.take());
            return true;
        }
        match event["kind"].as_str() {
            Some("prompt_done") => {
                if let Some(err) = event["error"].as_str().filter(|s| !s.is_empty()) {
                    if self.status == "ok" {
                        self.status = "error".into();
                        self.error_msg = Some(err.to_string());
                    }
                }
            }
            Some("text_delta") => {
                let turn_key = event["turn_key"].as_str().filter(|s| !s.is_empty());
                if let Some(full) = event["text"].as_str() {
                    if let Some(tk) = turn_key {
                        if self.active_turn_key.as_deref() == Some(tk) {
                            self.final_text.truncate(self.active_turn_start);
                        } else {
                            self.begin_turn(tk, full);
                        }
                    }
                    push_utf8_capped(&mut self.final_text, full, MAX_WAKEUP_FINAL_TEXT_BYTES);
                } else if let Some(delta) = event["delta"].as_str().filter(|s| !s.is_empty()) {
                    if let Some(tk) = turn_key {
                        if self.active_turn_key.as_deref() != Some(tk) {
                            self.begin_turn(tk, delta);
                        }
                    }
                    push_utf8_capped(&mut self.final_text, delta, MAX_WAKEUP_FINAL_TEXT_BYTES);
                }
                if event["done"].as_bool() == Some(true)
                    && turn_key.is_some()
                    && self.active_turn_key.as_deref() == turn_key
                {
                    self.active_turn_key = None;
                }
            }
            Some("agent_text") => {
                if let Some(chunk) = event["text"].as_str().or_else(|| event["delta"].as_str()) {
                    push_utf8_capped(&mut self.final_text, chunk, MAX_WAKEUP_FINAL_TEXT_BYTES);
                }
            }
            _ => {}
        }
        false
    }

    fn finish(self) -> (String, Option<String>, String) {
        (self.status, self.error_msg, self.final_text)
    }
}

fn push_utf8_capped(buf: &mut String, s: &str, max_bytes: usize) {
    let remaining = max_bytes.saturating_sub(buf.len());
    if remaining == 0 || s.is_empty() {
        return;
    }
    if s.len() <= remaining {
        buf.push_str(s);
        return;
    }
    let mut end = remaining;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    buf.push_str(&s[..end]);
}

async fn start_wakeup(value: Value, out: mpsc::Sender<Value>, pending: PendingPerms, cache: Arc<Mutex<crate::permission::PermissionCache>>) -> Result<(), String> {
    let wakeup_id = value["wakeup_id"].as_str().unwrap_or("").to_string();
    let brain_session_id = value["brain_session_id"].as_str().unwrap_or("").to_string();
    let token = value["wakeup_token"].as_str().unwrap_or("").to_string();
    let base = value["tool_base_url"].as_str().or_else(|| value["server_url"].as_str()).unwrap_or("").to_string();
    let proxy = LoopbackProxy::start(base, token, false).await?;
    let agent = match &value["agent"] {
        Value::Object(map) => AgentConfig { id: map.get("id").and_then(Value::as_str).map(str::to_string), preset: map.get("preset").and_then(Value::as_str).unwrap_or("supervisor").into(), cmd: map.get("cmd").and_then(Value::as_str).unwrap_or("").into(), env: map.get("env").and_then(Value::as_object).map(|env| env.iter().filter_map(|(k,v)| Some((k.clone(), v.as_str()?.to_string()))).collect()).unwrap_or_default() },
        Value::String(cmd) => AgentConfig { id: None, preset: "supervisor".into(), cmd: cmd.clone(), env: HashMap::new() },
        _ => AgentConfig { id: None, preset: "supervisor".into(), cmd: String::new(), env: HashMap::new() },
    };
    let empty_cwd = host_data_dir().join("supervisor-empty").join(Uuid::new_v4().simple().to_string());
    let _ = std::fs::create_dir_all(&empty_cwd);
    let mut msg = PromptStartMsg {
        run_id: Some(Uuid::new_v4()),
        session_id: brain_session_id.clone(),
        acp_session_key: None,
        cwd: empty_cwd.to_string_lossy().into(),
        agent,
        model: value["model"].as_str().unwrap_or("").into(),
        thinking_level: String::new(),
        permission_policy: "ask".into(),
        text: value["prompt"].as_str().unwrap_or("").into(),
        files: Vec::new(),
        attachments: Vec::new(),
        supervisor_mode: true,
        wakeup_id: Some(wakeup_id.clone()),
        wakeup_token: value["wakeup_token"].as_str().map(str::to_string),
        server_http_url: value["tool_base_url"].as_str().map(str::to_string),
        worker_progress_token: None,
        use_worktree: false,
        task_id: None,
        base_branch: None,
        mcp_servers: Vec::new(),
        allowed_mcp_prefix: value["allowed_mcp_prefix"].as_str().map(str::to_string).or_else(|| Some("chat-supervisor".into())),
        system_prompt: None,
    };
    inject_bridge(&mut msg, &proxy, "supervisor");
    let (event_tx, mut event_rx) = mpsc::channel::<Value>(128);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let transport = out.clone();
    let collector = tokio::spawn(async move {
        let mut state = WakeupCollector::new();
        while let Some(event) = event_rx.recv().await {
            if state.observe(&event) {
                let _ = cancel_tx.send(true);
            }
            let _ = transport.send(event).await;
        }
        state.finish()
    });
    acp_client::run_prompt_task(msg, event_tx, pending, cache, cancel_rx).await;
    let (status, error_msg, final_text) = collector.await.unwrap_or_else(|_| ("error".into(), Some("collector failed".into()), String::new()));
    let _ = out.send(json!({
        "type": "wakeup_done",
        "wakeup_id": wakeup_id,
        "brain_session_id": brain_session_id,
        "status": status,
        "final_text": final_text,
        "error": error_msg,
    })).await;
    drop(proxy);
    let _ = std::fs::remove_dir_all(&empty_cwd);
    Ok(())
}

pub fn run_cli() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") { println!("chat-host --server <URL> [--pair <CODE>|--token <TOKEN>] [--name <NAME>] [--trust-agents] [--allow-cwd <PATH>] [--grace-secs <N>]"); return; }
    let value = |name: &str| args.windows(2).find(|pair| pair[0] == name).map(|pair| pair[1].clone());
    let server = value("--server"); let name = value("--name"); let pair = value("--pair"); let token = value("--token");
    let options = HostRuntimeOptions { server_url: server.clone(), host_name: name.clone(), trust_agents: args.iter().any(|arg| arg == "--trust-agents"), allow_cwds: args.windows(2).filter(|pair| pair[0] == "--allow-cwd").map(|pair| PathBuf::from(&pair[1])).collect(), grace: Duration::from_secs(value("--grace-secs").and_then(|s| s.parse().ok()).unwrap_or(90)) };
    let runtime = HostRuntime::with_options(options);
    let Ok(rt) = tokio::runtime::Builder::new_multi_thread().enable_all().build() else { eprintln!("无法创建 host runtime"); return; };
    rt.block_on(async move {
        if let (Some(server_url), Some(code)) = (server.as_deref(), pair.as_deref()) { if let Err(error) = runtime.pair(server_url, code, name.as_deref()).await { eprintln!("配对失败：{error}"); return; } }
        if let (Some(server_url), Some(host_token)) = (server.as_deref(), token.as_deref()) { let store = HostAuthStore { server_url: server_url.trim_end_matches('/').into(), host_id: None, host_token: Some(host_token.into()), access_token: String::new(), refresh_token: None, host_name: name.clone() }; if let Err(error) = store.save() { eprintln!("保存宿主凭据失败：{error}"); return; } }
        if let Err(error) = runtime.start_embedded() { eprintln!("启动宿主失败：{error}"); return; }
        std::future::pending::<()>().await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_prompt_msg() -> PromptStartMsg {
        PromptStartMsg {
            session_id: "s1".into(),
            run_id: None,
            acp_session_key: None,
            cwd: ".".into(),
            agent: AgentConfig { id: None, preset: "antigravity".into(), cmd: "agy acp".into(), env: HashMap::new() },
            model: String::new(),
            thinking_level: String::new(),
            permission_policy: "ask".into(),
            text: String::new(),
            files: Vec::new(),
            attachments: Vec::new(),
            supervisor_mode: true,
            wakeup_id: None,
            wakeup_token: None,
            server_http_url: None,
            worker_progress_token: None,
            use_worktree: false,
            task_id: None,
            base_branch: None,
            mcp_servers: Vec::new(),
            allowed_mcp_prefix: Some("chat-supervisor".into()),
            system_prompt: None,
        }
    }

    #[tokio::test]
    async fn inject_bridge_formats_env_as_acp_array() {
        let mut proxy = LoopbackProxy::start("http://127.0.0.1:1", "tok", false).await.unwrap();
        let mut msg = sample_prompt_msg();
        inject_bridge(&mut msg, &proxy, "supervisor");
        assert_eq!(msg.mcp_servers.len(), 1);
        let env = msg.mcp_servers[0]["env"].as_array().expect("ACP McpServerStdio.env must be array");
        let nonce_entry = env.iter().find(|e| e["name"] == "CHAT_BRIDGE_NONCE").expect("nonce entry");
        assert_eq!(nonce_entry["value"], proxy.nonce());
        assert!(env.iter().all(|e| e["name"].is_string() && e["value"].is_string()));
        proxy.shutdown();
    }

    #[test]
    fn wakeup_collector_handles_text_delta_authoritative_text_and_errors() {
        let mut c = WakeupCollector::new();
        assert!(!c.observe(&json!({"kind": "text_delta", "turn_key": "k1", "delta": "⚠ ", "done": false})));
        assert!(!c.observe(&json!({"kind": "text_delta", "turn_key": "k1", "delta": "INVALID", "done": false})));
        assert!(!c.observe(&json!({"kind": "text_delta", "turn_key": "k1", "text": "⚠ INVALID_ARGUMENT", "done": true})));
        assert!(!c.observe(&json!({"kind": "text_delta", "turn_key": "k2", "delta": "second block", "done": true})));
        assert!(!c.observe(&json!({"kind": "prompt_done", "error": null})));
        let (status, err, text) = c.finish();
        assert_eq!(status, "ok");
        assert_eq!(err, None);
        assert_eq!(text, "⚠ INVALID_ARGUMENT\nsecond block");

        let mut c2 = WakeupCollector::new();
        assert!(c2.observe(&json!({"kind": "policy_violation", "policy_violation": true, "error": "blocked"})));
        assert!(!c2.observe(&json!({"kind": "prompt_done", "error": "cancelled"})));
        let (status2, err2, _) = c2.finish();
        assert_eq!(status2, "policy_violation");
        assert_eq!(err2.as_deref(), Some("blocked"));
    }

    #[test]
    fn push_utf8_capped_never_splits_multibyte_chars() {
        let mut out = String::new();
        push_utf8_capped(&mut out, "咕咕嘎嘎", 7);
        assert_eq!(out, "咕咕");
    }
}
