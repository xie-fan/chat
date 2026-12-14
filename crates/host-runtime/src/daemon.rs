//! 统一宿主运行时守护进程（ADR-003 Host-First，桌面端 Tauri 与无头 `chat-host` 共用）。

use crate::acp_client;
use crate::adapters;
use crate::auth::{HostAuthStore, HostCallbacks};
use crate::command;
use crate::dirs;
use crate::job_object::{PidRegistry, ProcessJobGuard};
use crate::permission;
use crate::security::{self, ExecGateOptions};
use crate::store::{
    ApprovalRequest, CachedMessage, CustomMcpServer, GrantEntry, HostStore, IdentityProfileBinding,
    LocalAgent, LocalPolicy, ModelProfile, PendingReply, PendingWakeup, ProcessedMessage, Project,
    QuotedMessagePreview, ScanRoot, Schedule, StagedAttachment, SubagentIdentity, SubagentRun,
    SupervisorLocalConfig,
};
use crate::supervisor_engine::{approval_to_view, EngineBridge, SupervisorEngine, WakeupRequest};
use crate::tools::serialize_model_profile_view;
use crate::worktree;
use crate::{host_data_dir, http_client};
use chrono::Utc;
use futures_util::future::BoxFuture;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch, Semaphore};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnOutcome {
    Stop,
    Reconnect { was_ready: bool },
}

fn is_fatal_ws_close_code(code: u16) -> bool {
    matches!(code, 4001..=4004)
}

fn terminal_approval_status(approval: &Value) -> Option<&str> {
    match approval["status"].as_str()? {
        status @ ("allow_once" | "allow_always" | "reject_once" | "reject_always" | "timed_out"
        | "cancelled") => Some(status),
        _ => None,
    }
}

fn redact_remote_supervisor_config(cfg: &SupervisorLocalConfig, version: u64) -> Value {
    // 远端 RPC 仅返回明确白名单字段，绝不泄露本机 api_key 等凭据。
    json!({
        "driver_kind": cfg.driver_kind,
        "agent_id": cfg.agent_id,
        "model": cfg.model,
        "thinking_level": cfg.thinking_level,
        "profile_md": cfg.profile_md,
        "allowed_global_mcp_prefixes": cfg.allowed_global_mcp_prefixes,
        "isolate_default_customizations": cfg.isolate_default_customizations,
        "warm_ttl_secs": cfg.warm_ttl_secs,
        "warm_max_turns": cfg.warm_max_turns,
        "max_parallel_subagents": cfg.max_parallel_subagents,
        "max_blocked_tool_calls": cfg.max_blocked_tool_calls,
        "approval_timeout_secs": cfg.approval_timeout_secs,
        "api_base_url": cfg.api_base_url,
        "has_api_key": !cfg.api_key.trim().is_empty(),
        "api_timeout_secs": cfg.api_timeout_secs,
        "api_max_steps": cfg.api_max_steps,
        "config_version": version,
    })
}

fn redact_remote_subagent_run(run: &mut SubagentRun) {
    // 远程 RPC 与 supervisor_summary 保持一致，不暴露宿主机绝对路径。
    run.cwd.clear();
    run.worktree_path = None;
}

fn redact_remote_agent(agent: &LocalAgent) -> Value {
    let mut env_keys: Vec<String> = agent.env.keys().cloned().collect();
    env_keys.sort();
    let has_env_secrets = !env_keys.is_empty();
    let mut redacted = agent.clone();
    redacted.env.clear();
    let mut val = serde_json::to_value(&redacted).unwrap_or_else(|_| json!({}));
    if let Some(obj) = val.as_object_mut() {
        obj.insert("env_keys".into(), json!(env_keys));
        obj.insert("has_env_secrets".into(), json!(has_env_secrets));
    }
    val
}

fn redact_remote_mcp_server(server: &CustomMcpServer) -> Value {
    let mut env_keys: Vec<String> = server.env.keys().cloned().collect();
    env_keys.sort();
    let mut header_keys: Vec<String> = server.headers.keys().cloned().collect();
    header_keys.sort();
    let mut redacted = server.clone();
    redacted.env.clear();
    redacted.headers.clear();
    let mut val = serde_json::to_value(&redacted).unwrap_or_else(|_| json!({}));
    if let Some(obj) = val.as_object_mut() {
        obj.insert("env_keys".into(), json!(env_keys));
        obj.insert("header_keys".into(), json!(header_keys));
    }
    val
}

fn redact_remote_identity(ident: &SubagentIdentity) -> Value {
    let redacted_mcps: Vec<Value> = ident
        .custom_mcp_servers
        .iter()
        .map(redact_remote_mcp_server)
        .collect();
    let mut redacted = ident.clone();
    redacted.custom_mcp_servers.clear();
    let mut val = serde_json::to_value(&redacted).unwrap_or_else(|_| json!({}));
    if let Some(obj) = val.as_object_mut() {
        obj.insert("custom_mcp_servers".into(), Value::Array(redacted_mcps));
    }
    val
}

/// Explicit non-secret field allowlist for remote supervisor config RPC responses.
/// Local-only credentials (e.g. `api_key` or any future secret fields on `SupervisorLocalConfig`)
/// are intentionally excluded from remote serialization.
#[derive(Debug, Clone, Serialize)]
struct PendingHostOperation {
    op_id: String,
    kind: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    created_at: String,
    updated_at: String,
}

fn redact_remote_stream_event(mut event: Value) -> Value {
    if let Some(run_obj) = event.get_mut("run").and_then(Value::as_object_mut) {
        run_obj.insert("cwd".into(), json!(""));
        run_obj.insert("worktree_path".into(), Value::Null);
    }
    if let Some(batch) = event.get_mut("batch").and_then(Value::as_array_mut) {
        for item in batch {
            if let Some(run_obj) = item.get_mut("run").and_then(Value::as_object_mut) {
                run_obj.insert("cwd".into(), json!(""));
                run_obj.insert("worktree_path".into(), Value::Null);
            }
        }
    }
    event
}

enum AttachmentDownloadResult {
    Staged(PathBuf),
    PermanentFailure,
    TransientFailure,
}

struct CliLogCallbacks;

impl CliLogCallbacks {
    fn now_hms() -> String {
        chrono::Local::now().format("%H:%M:%S").to_string()
    }

    fn trunc(s: &str, max_chars: usize) -> String {
        let line = s.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.chars().count() <= max_chars {
            line
        } else {
            let cut: String = line.chars().take(max_chars).collect();
            format!("{cut}…")
        }
    }
}

impl HostCallbacks for CliLogCallbacks {
    fn on_status(&self, online: bool, host_id: Option<String>) {
        if !online {
            println!(
                "[chat-host {}] 连接断开（host_id={}），等待重连…",
                Self::now_hms(),
                host_id.as_deref().unwrap_or("-")
            );
        }
    }

    fn on_local_event(&self, event: Value) {
        let typ = event["type"].as_str().unwrap_or("");
        match typ {
            "brain_run_upserted" => {
                let r = &event["run"];
                let st = r["status"].as_str().unwrap_or("-");
                let id = r["id"].as_str().unwrap_or("-");
                let trig = r["trigger_kind"].as_str().unwrap_or("-");
                let err = r["error_text"].as_str().filter(|s| !s.is_empty());
                if let Some(e) = err {
                    println!(
                        "[chat-host {}] brain {} trigger={} status={} error={}",
                        Self::now_hms(),
                        &id[..id.len().min(8)],
                        trig,
                        st,
                        Self::trunc(e, 140)
                    );
                } else {
                    println!(
                        "[chat-host {}] brain {} trigger={} status={}",
                        Self::now_hms(),
                        &id[..id.len().min(8)],
                        trig,
                        st
                    );
                }
            }
            "subagent_upserted" => {
                let r = &event["run"];
                let st = r["status"].as_str().unwrap_or("-");
                let id = r["id"].as_str().unwrap_or("-");
                let who = r["identity_name"].as_str().unwrap_or("subagent");
                let proj = r["project_name"].as_str().unwrap_or("-");
                let elapsed = r["elapsed_ms"]
                    .as_i64()
                    .map(|ms| format!(" elapsed={:.1}s", ms as f64 / 1000.0))
                    .unwrap_or_default();
                println!(
                    "[chat-host {}] subagent {} ({who} @ {proj}) status={st}{elapsed}",
                    Self::now_hms(),
                    &id[..id.len().min(8)]
                );
            }
            "approval_created" | "approval_updated" => {
                let a = &event["approval"];
                let st = a["status"].as_str().unwrap_or("-");
                let who = a["identity_name"].as_str().unwrap_or("agent");
                let proj = a["project_name"].as_str().unwrap_or("-");
                let cmd = Self::trunc(
                    a["command_preview"]
                        .as_str()
                        .or_else(|| a["tool_title"].as_str())
                        .unwrap_or(""),
                    80,
                );
                let by = a["decided_by_name"]
                    .as_str()
                    .map(|n| format!(" by={n}"))
                    .unwrap_or_default();
                println!(
                    "[chat-host {}] approval ({who} @ {proj}) status={st}{by} cmd={cmd:?}",
                    Self::now_hms()
                );
            }
            "supervisor_activity" => {
                if event["is_error"].as_bool() == Some(true) {
                    let label = event["label"].as_str().unwrap_or("错误");
                    let detail = event["detail"].as_str().unwrap_or("");
                    println!(
                        "[chat-host {}] activity ERROR: {} {}",
                        Self::now_hms(),
                        label,
                        Self::trunc(detail, 140)
                    );
                }
            }
            _ => {}
        }
    }

    fn confirm_exec(&self, _req: crate::auth::ExecConfirmRequest) -> BoxFuture<'static, bool> {
        Box::pin(async { false })
    }

    fn request_legacy_ticket(&self) -> BoxFuture<'static, Result<String, String>> {
        Box::pin(async { Err("headless mode uses host_token".into()) })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct PairStatus {
    pub paired: bool,
    pub host_id: Option<String>,
    pub server_url: Option<String>,
    pub host_name: Option<String>,
    pub online: bool,
    pub last_error: Option<String>,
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
        Self {
            server_url: None,
            host_name: None,
            trust_agents: false,
            allow_cwds: Vec::new(),
            grace: Duration::from_secs(90),
        }
    }
}

struct PreparedInboxMessage {
    msg_id: String,
    seq: i64,
    client_msg_id: Option<String>,
    conv_type: String,
    sender_id: String,
    sender_name: String,
    sender_host_role: Option<String>,
    content: String,
    reply_to_id: Option<String>,
    reply_to_preview: Option<QuotedMessagePreview>,
    staged_attachment: Option<StagedAttachment>,
    ai_context: Option<crate::tools::AiContext>,
    created_at: String,
}

enum PreparedInboxItem {
    EchoOrDedupe {
        msg_id: String,
        seq: i64,
        client_msg_id: Option<String>,
    },
    Ready(PreparedInboxMessage),
}

impl PreparedInboxItem {
    fn cleanup_staged_file(&self, store: &HostStore) {
        if let Self::Ready(msg) = self {
            if let Some(lp) = msg
                .staged_attachment
                .as_ref()
                .and_then(|a| a.local_path.as_deref())
            {
                store.unpin_prefetched_staged_path(std::path::Path::new(lp));
                let _ = std::fs::remove_file(lp);
            }
        }
    }
}

enum InboxCommitOutcome {
    Committed {
        ack: Option<(String, i64)>,
        was_echo_hit: bool,
    },
    TransientFailure(PreparedInboxItem),
}

const MAX_INBOX_PREPARE_CONCURRENCY: usize = 4;
const MAX_CONV_READY_COMMITS: usize = 32;

#[derive(Default)]
struct ConvInboxPipeline {
    pending_seqs: std::collections::BTreeSet<i64>,
    ready_commits: std::collections::BTreeMap<i64, PreparedInboxItem>,
    // Keep only the wire payload beyond the window, with no task or staged file.
    deferred: std::collections::BTreeMap<i64, Value>,
    draining: bool,
}

#[derive(Default)]
struct InboxPipelineState {
    convs: std::collections::HashMap<String, ConvInboxPipeline>,
}

enum InboxPrepareOutcome {
    Prepared(PreparedInboxItem),
    TransientFailure,
    Invalid,
}

/// 只在登记和释放时持锁。HTTP 任务被取消时也要释放该 ID。
struct InFlight<'a> {
    ids: &'a Mutex<HashSet<String>>,
    id: &'a str,
}

impl<'a> InFlight<'a> {
    fn claim(ids: &'a Mutex<HashSet<String>>, id: &'a str) -> Option<Self> {
        if !ids.lock().unwrap().insert(id.to_owned()) {
            return None;
        }
        Some(Self { ids, id })
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.ids.lock().unwrap().remove(self.id);
    }
}

fn reply_retry_delay(attempts: i64, retry_after: Option<u64>) -> Duration {
    let seconds = 1_u64 << attempts.clamp(1, 6);
    Duration::from_secs(seconds.max(retry_after.unwrap_or(0)).min(60))
}

#[derive(Clone)]
pub struct HostRuntime {
    pub store: Arc<HostStore>,
    pub engine: Arc<SupervisorEngine>,
    data_dir: PathBuf,
    _job: Option<Arc<ProcessJobGuard>>,
    _pids: Option<Arc<Mutex<PidRegistry>>>,
    auth: Arc<Mutex<Option<HostAuthStore>>>,
    callbacks: Arc<Mutex<Option<Arc<dyn HostCallbacks>>>>,
    status: Arc<Mutex<PairStatus>>,
    stop: Arc<Mutex<Option<watch::Sender<bool>>>>,
    task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    bg_stop: Arc<Mutex<Option<watch::Sender<bool>>>>,
    grants_awaiting_sync: Arc<std::sync::atomic::AtomicBool>,
    pending_ops: Arc<Mutex<HashMap<String, PendingHostOperation>>>,
    inbox_ack_blocked_convs: Arc<Mutex<std::collections::HashMap<String, i64>>>,
    inbox_pipeline: Arc<Mutex<InboxPipelineState>>,
    inbox_conn_gen: Arc<std::sync::atomic::AtomicU64>,
    inbox_retry_delays_ms: Arc<Mutex<Option<Vec<u64>>>>,
    inbox_prepare_semaphore: Arc<Semaphore>,
    in_flight_reply_ids: Arc<Mutex<HashSet<String>>>,
    in_flight_approval_ids: Arc<Mutex<HashSet<String>>>,
    #[cfg(test)]
    reply_retry_override: Option<Duration>,
    options: HostRuntimeOptions,
}

impl Default for HostRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl HostRuntime {
    pub fn new() -> Self {
        Self::with_options(HostRuntimeOptions::default())
    }

    pub fn with_options(options: HostRuntimeOptions) -> Self {
        Self::with_data_dir(host_data_dir(), options)
            .expect("failed to open host runtime SQLite store")
    }

    pub fn with_data_dir(data_dir: PathBuf, options: HostRuntimeOptions) -> Result<Self, String> {
        let _ = std::fs::create_dir_all(&data_dir);
        let store = Arc::new(HostStore::open(&data_dir)?);
        let job = ProcessJobGuard::new().ok().map(Arc::new);
        let pids = PidRegistry::open(&data_dir)
            .ok()
            .map(|r| Arc::new(Mutex::new(r)));
        // 并行单测共用 acp_client 的默认 Job，替换它会杀掉其他测试正在运行的子进程。
        #[cfg(not(test))]
        if let (Some(j), Some(p)) = (job.clone(), pids.clone()) {
            acp_client::install_process_tracker(j, p);
        }
        let _ = store.recover_stale_runs(&Utc::now().to_rfc3339());
        let engine = SupervisorEngine::new(store.clone());
        engine.set_exec_gate(ExecGateOptions {
            trust_agents: options.trust_agents,
            allow_cwds: options.allow_cwds.clone(),
        });
        let auth_path = data_dir.join("host-auth.json");
        let auth = HostAuthStore::load_from(&auth_path);
        if let Some(hid) = auth.as_ref().and_then(|a| a.host_id.clone()) {
            engine.set_host_id(hid);
        }
        let status = auth
            .as_ref()
            .map(|s| PairStatus {
                paired: s.paired(),
                host_id: s.host_id.clone(),
                server_url: Some(s.server_url.clone()),
                host_name: s.host_name.clone(),
                online: false,
                last_error: None,
            })
            .unwrap_or_default();
        Ok(Self {
            store,
            engine,
            data_dir,
            _job: job,
            _pids: pids,
            auth: Arc::new(Mutex::new(auth)),
            callbacks: Arc::new(Mutex::new(None)),
            status: Arc::new(Mutex::new(status)),
            stop: Arc::new(Mutex::new(None)),
            task: Arc::new(Mutex::new(None)),
            bg_stop: Arc::new(Mutex::new(None)),
            grants_awaiting_sync: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            pending_ops: Arc::new(Mutex::new(HashMap::new())),
            inbox_ack_blocked_convs: Arc::new(Mutex::new(std::collections::HashMap::new())),
            inbox_pipeline: Arc::new(Mutex::new(InboxPipelineState::default())),
            inbox_conn_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            inbox_retry_delays_ms: Arc::new(Mutex::new(None)),
            inbox_prepare_semaphore: Arc::new(Semaphore::new(MAX_INBOX_PREPARE_CONCURRENCY)),
            in_flight_reply_ids: Default::default(),
            in_flight_approval_ids: Default::default(),
            #[cfg(test)]
            reply_retry_override: None,
            options,
        })
    }

    fn auth_path(&self) -> PathBuf {
        self.data_dir.join("host-auth.json")
    }

    pub fn ensure_background_loop(&self) {
        let mut g = self.bg_stop.lock().unwrap();
        if g.is_some() {
            return;
        }
        let (tx, rx) = watch::channel(false);
        *g = Some(tx);
        self.engine.spawn_background_loop(rx);
        self.engine.recover_pending_wakeups();
    }

    pub fn recover_pending_wakeups(&self) -> usize {
        self.engine.recover_pending_wakeups()
    }

    pub fn set_callbacks(&self, callbacks: Arc<dyn HostCallbacks>) {
        *self.callbacks.lock().unwrap() = Some(callbacks.clone());
        self.engine.set_callbacks(Some(callbacks));
    }

    pub fn callbacks(&self) -> Option<Arc<dyn HostCallbacks>> {
        self.callbacks.lock().unwrap().clone()
    }

    pub fn options(&self) -> &HostRuntimeOptions {
        &self.options
    }

    pub fn status(&self) -> PairStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn pair_status(&self) -> PairStatus {
        self.status()
    }

    pub fn local_policy(&self) -> LocalPolicy {
        self.store.local_policy().unwrap_or_default()
    }

    pub fn set_local_allow_all(&self, enabled: bool) -> Result<LocalPolicy, String> {
        let mut p = self.local_policy();
        p.allow_all_local = enabled;
        self.store.set_local_policy(&p)?;
        Ok(p)
    }

    /// 切换云端远程控制；关闭时**立即中止/关闭**内置宿主 WS 连接（修复旧版回归）。
    pub fn set_cloud_control(&self, enabled: bool) -> Result<LocalPolicy, String> {
        let mut p = self.local_policy();
        p.cloud_control_enabled = enabled;
        self.store.set_local_policy(&p)?;
        if !enabled {
            self.stop_ws_only();
        } else if self
            .auth
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(HostAuthStore::paired)
        {
            let _ = self.start_embedded();
        }
        Ok(p)
    }

    pub fn approved_fingerprint_count(&self) -> usize {
        self.store
            .list_kv_prefix("trust_fingerprints:")
            .map(|v| v.len())
            .unwrap_or(0)
    }

    pub async fn pair(
        &self,
        server_url: &str,
        code: &str,
        host_name: Option<&str>,
    ) -> Result<PairStatus, String> {
        let store =
            HostAuthStore::pair_with_code(&http_client(), server_url, code, host_name).await?;
        store.save_to(self.auth_path())?;
        let _ = self.store.clear_grants_cache();
        self.grants_awaiting_sync
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.set_auth(store);
        Ok(self.status())
    }

    pub async fn pair_with_code(
        &self,
        server_url: &str,
        code: &str,
        host_name: Option<&str>,
    ) -> Result<PairStatus, String> {
        self.pair(server_url, code, host_name).await
    }

    pub fn pair_local(
        &self,
        server_url: &str,
        host_id: &str,
        host_token: &str,
        access_token: &str,
        host_name: &str,
    ) -> Result<PairStatus, String> {
        let auth = HostAuthStore {
            server_url: server_url.trim_end_matches('/').to_owned(),
            host_id: Some(host_id.to_owned()),
            host_token: Some(host_token.to_owned()),
            access_token: access_token.to_owned(),
            refresh_token: None,
            host_name: Some(host_name.to_owned()),
        };
        auth.save_to(self.auth_path())?;
        self.stop_ws_only();
        let _ = self.store.clear_grants_cache();
        self.grants_awaiting_sync
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.set_auth(auth);
        if self.local_policy().cloud_control_enabled {
            self.start_embedded()?;
        }
        Ok(self.status())
    }

    pub fn unpair(&self) -> Result<(), String> {
        self.stop_ws_only();
        HostAuthStore::clear_at(self.auth_path())?;
        let _ = self.store.clear_grants_cache();
        self.grants_awaiting_sync
            .store(true, std::sync::atomic::Ordering::SeqCst);
        *self.auth.lock().unwrap() = None;
        *self.status.lock().unwrap() = PairStatus::default();
        self.engine.set_bridge(EngineBridge::default());
        Ok(())
    }

    pub fn start_embedded(&self) -> Result<(), String> {
        self.ensure_background_loop();
        if !self.local_policy().cloud_control_enabled {
            return Ok(());
        }
        self.start(false)
    }

    pub fn start_legacy(&self) -> Result<(), String> {
        self.ensure_background_loop();
        if !self.local_policy().cloud_control_enabled {
            return Ok(());
        }
        self.start(true)
    }

    pub fn stop_ws_only(&self) {
        if let Some(tx) = self.stop.lock().unwrap().take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.task.lock().unwrap().take() {
            task.abort();
        }
        let host_id = {
            let mut st = self.status.lock().unwrap();
            st.online = false;
            st.host_id.clone()
        };
        self.engine.set_bridge(EngineBridge::default());
        if let Some(cb) = self.callbacks() {
            cb.on_status(false, host_id);
        }
    }

    pub fn stop(&self, keep_paired: bool) {
        self.stop_ws_only();
        if !keep_paired {
            let _ = HostAuthStore::clear_at(self.auth_path());
            *self.auth.lock().unwrap() = None;
            *self.status.lock().unwrap() = PairStatus::default();
        }
    }

    /// 等待当前后台 WS 连接循环结束（供无头 CLI 在遇到 4001–4004 致命拒绝时及时退出）。
    pub async fn wait_for_connection_exit(&self) {
        let handle = self.task.lock().unwrap().take();
        if let Some(h) = handle {
            let _ = h.await;
        }
    }

    /// 退出桌面应用/安装更新时干净关闭所有常驻热进程与子代理进程树。
    pub async fn shutdown_all(&self) {
        self.stop_ws_only();
        if let Some(tx) = self.bg_stop.lock().unwrap().take() {
            let _ = tx.send(true);
        }
        self.engine.shutdown().await;
    }

    fn set_auth(&self, auth: HostAuthStore) {
        if let Some(hid) = auth.host_id.clone() {
            self.engine.set_host_id(hid);
        }
        *self.status.lock().unwrap() = PairStatus {
            paired: auth.paired(),
            host_id: auth.host_id.clone(),
            server_url: Some(auth.server_url.clone()),
            host_name: auth.host_name.clone(),
            online: false,
            last_error: None,
        };
        *self.auth.lock().unwrap() = Some(auth);
    }

    fn start(&self, legacy: bool) -> Result<(), String> {
        if self.task.lock().unwrap().is_some() {
            return Ok(());
        }
        let auth = self.auth.lock().unwrap().clone();
        if !legacy && auth.is_none() {
            return Err("宿主尚未配对".into());
        }
        let (stop_tx, stop_rx) = watch::channel(false);
        *self.stop.lock().unwrap() = Some(stop_tx);
        let rt = self.clone();
        let task = tokio::spawn(async move {
            rt.connection_loop(stop_rx, legacy).await;
        });
        *self.task.lock().unwrap() = Some(task);
        Ok(())
    }

    // ---- 桌面端 0ms RTT 本机直连 DM（回声驱动去重） ----

    /// 将桌面端离线/本机附件写入宿主机私有暂存目录（0600 权限），返回含 local_path 的 StagedAttachment。
    pub fn stage_local_attachment(
        &self,
        file_name: &str,
        mime: &str,
        bytes: &[u8],
    ) -> Result<StagedAttachment, String> {
        let protected = self.store.list_protected_staged_paths();
        let soft_protected = self.store.list_prefetched_staged_paths();
        let dest = crate::media::stage_bytes_preserving_with_soft(
            &self.store.data_dir,
            file_name,
            bytes,
            &protected,
            &soft_protected,
        )?;
        let resolved_mime = if mime.trim().is_empty() {
            crate::media::guess_mime_from_path(&dest)
        } else {
            mime.trim().to_string()
        };
        Ok(StagedAttachment {
            attachment_id: None,
            file_name: crate::media::sanitize_file_name(file_name),
            mime: resolved_mime,
            size: bytes.len() as i64,
            width: None,
            height: None,
            duration_ms: None,
            local_path: Some(dest.to_string_lossy().into_owned()),
        })
    }

    /// 读取宿主机私有暂存目录内的文件字节（仅限 staged_media 目录内），用于桌面端重连补传。
    pub fn read_staged_attachment(&self, local_path: &str) -> Result<Vec<u8>, String> {
        let canon = crate::media::resolve_staged_file(&self.store.data_dir, local_path)?;
        std::fs::read(&canon).map_err(|e| format!("读取暂存附件失败: {e}"))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn send_local_supervisor_message(
        &self,
        conversation_id: &str,
        client_msg_id: &str,
        content: &str,
        sender_user_id: &str,
        sender_name: &str,
        reply_to_id: Option<String>,
        attachment: Option<StagedAttachment>,
        reply_to_preview: Option<QuotedMessagePreview>,
    ) -> Result<String, String> {
        self.send_local_supervisor_message_with_context(
            conversation_id,
            client_msg_id,
            content,
            sender_user_id,
            sender_name,
            reply_to_id,
            attachment,
            reply_to_preview,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn send_local_supervisor_message_with_context(
        &self,
        conversation_id: &str,
        client_msg_id: &str,
        content: &str,
        sender_user_id: &str,
        sender_name: &str,
        reply_to_id: Option<String>,
        attachment: Option<StagedAttachment>,
        reply_to_preview: Option<QuotedMessagePreview>,
        ai_context: Option<crate::tools::AiContext>,
    ) -> Result<String, String> {
        self.ensure_background_loop();
        let trimmed = content.trim();
        if trimmed.is_empty() && attachment.is_none() {
            return Err("消息内容不能为空".into());
        }
        if client_msg_id.trim().is_empty() {
            return Err("缺少 client_msg_id".into());
        }
        if self.engine.remote_supervisor_disabled() {
            return Err("该机器主管已被停用".into());
        }
        // 校验本地暂存路径（若传入）必须位于宿主机私有暂存目录内
        let mut validated_att = attachment;
        if let Some(ref mut att) = validated_att {
            if let Some(ref lp) = att.local_path {
                if !lp.trim().is_empty() {
                    let canon = crate::media::resolve_staged_file(&self.store.data_dir, lp)?;
                    att.local_path = Some(canon.to_string_lossy().into_owned());
                }
            }
        }
        // 本地团队租约校验（ADR §6.1 仅允许 owner/operator；本机首次未同步时默认 owner）
        let grants = self.store.list_grants().unwrap_or_default();
        let role = if grants.is_empty() {
            "owner".to_string()
        } else {
            let r = self
                .store
                .check_local_lease(sender_user_id, Utc::now().timestamp())
                .map_err(|_| "当前账号的本地主机授权租约缺失或已过期，请联网刷新".to_string())?;
            if !matches!(r.as_str(), "owner" | "operator") {
                return Err("当前账号仅有只读权限（viewer），无权直连触发主管".into());
            }
            r
        };
        if let Some(meta) = self.engine.remote_supervisor_meta() {
            let policy = meta["trigger_policy"].as_str().unwrap_or("owner_only");
            let allowed_ids: Vec<&str> = meta["allowed_sender_ids"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let permitted = match policy {
                "owner_only" => role == "owner",
                "allowlist" => role == "owner" || allowed_ids.contains(&sender_user_id),
                _ => true,
            };
            if !permitted {
                return Err("当前账号不在该主管的触发策略允许范围内".into());
            }
        }
        // 若 WS 回声先于桌面 IPC 到达（dedupe_key = server:{id}），同样视为已处理，避免双重唤醒。
        if self
            .store
            .get_processed_by_client_id(client_msg_id)?
            .is_some()
        {
            return Err("该消息已提交本机主管处理".into());
        }
        let now = Utc::now().to_rfc3339();
        let local_seq = Utc::now().timestamp_millis();
        let brain_run_id = Uuid::new_v4().to_string();
        let attachments = validated_att.clone().into_iter().collect();
        let wakeup_req = WakeupRequest {
            conversation_id: conversation_id.to_string(),
            conv_type: "dm".into(),
            trigger_kind: "chat_message".into(),
            source_client_msg_id: client_msg_id.to_string(),
            source_server_msg_id: None,
            requester_user_id: sender_user_id.to_string(),
            requester_name: sender_name.to_string(),
            requester_host_role: Some(role),
            content: trimmed.to_string(),
            reply_to_id,
            reply_to_preview: reply_to_preview.clone(),
            attachments,
            extra_subagent_refs: Vec::new(),
            ai_context: ai_context.and_then(|c| c.sanitize()),
        };
        let request_json = serde_json::to_string(&wakeup_req)
            .map_err(|e| format!("序列化主管唤醒请求失败：{e}"))?;
        let inserted = self.store.commit_inbox_message_with_wakeup(
            &ProcessedMessage {
                dedupe_key: format!("client:{client_msg_id}"),
                conversation_id: conversation_id.to_string(),
                client_msg_id: Some(client_msg_id.to_string()),
                server_msg_id: None,
                server_seq: None,
                created_at: now.clone(),
            },
            &CachedMessage {
                id: client_msg_id.to_string(),
                conversation_id: conversation_id.to_string(),
                seq: local_seq,
                sender_id: sender_user_id.to_string(),
                sender_name: sender_name.to_string(),
                content: trimmed.to_string(),
                attachment: validated_att.clone(),
                reply_to_preview,
                created_at: now.clone(),
            },
            &PendingWakeup {
                id: brain_run_id.clone(),
                conversation_id: conversation_id.to_string(),
                seq: local_seq,
                request_json,
                created_at: now,
            },
        )?;
        if !inserted {
            return Err("该消息已提交本机主管处理".into());
        }
        if let Some(ref att) = validated_att {
            if att.attachment_id.is_none() {
                if let Some(ref lp) = att.local_path {
                    let _ = self.store.pin_staged_media(lp, client_msg_id);
                }
            }
        }
        let brain_run_id = self
            .engine
            .trigger_persisted_wakeup(brain_run_id, wakeup_req);
        Ok(brain_run_id)
    }

    pub fn discard_local_supervisor_message(&self, client_msg_id: &str) -> Result<(), String> {
        let _ = self.store.unpin_staged_media_by_owner(client_msg_id);
        let updated = self
            .store
            .mark_replies_local_only_for_source(client_msg_id, "源消息已取消发送，仅保留本机")?;
        for r in updated {
            self.emit_reply_status(&r);
        }
        Ok(())
    }

    /// 本地审批操作：若已同步到服务端则先走服务端条件更新仲裁（先到先得，落败 409）。
    pub async fn resolve_approval_local(
        &self,
        approval_id: &str,
        decision: &str,
        decided_by_name: Option<String>,
    ) -> Result<Value, String> {
        if !matches!(
            decision,
            "allow_once" | "allow_always" | "reject_once" | "reject_always"
        ) {
            return Err("无效审批选项".into());
        }
        let appr = self
            .store
            .get_approval(approval_id)?
            .or(self.store.get_approval_by_server_id(approval_id)?)
            .ok_or_else(|| "未找到该审批请求".to_string())?;
        if appr.status != "pending" {
            return Err("already_resolved: 该审批已处理".into());
        }

        let resolved = if let Some(srv_id) = &appr.server_approval_id {
            if !self.status().online {
                return Err("该审批已同步，宿主离线，请联网后重试".into());
            }
            let auth = self
                .auth
                .lock()
                .unwrap()
                .clone()
                .ok_or("缺少宿主认证信息，无法提交审批")?;
            let token = auth
                .host_token
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .ok_or("缺少宿主令牌，无法提交审批")?;
            let url = format!(
                "{}/v1/host-runtime/approvals/{srv_id}/resolve",
                auth.server_url.trim_end_matches('/')
            );
            let response = http_client()
                .post(url)
                .bearer_auth(token)
                .json(&json!({"decision": decision, "decided_by_name": decided_by_name}))
                .send()
                .await
                .map_err(|e| format!("提交审批网络错误：{e}"))?;
            let code = response.status();
            let conflict = code == reqwest::StatusCode::CONFLICT;
            if !code.is_success() && !conflict {
                return Err(format!("服务端审批失败 ({code})，请稍后重试"));
            }
            let bytes = response
                .bytes()
                .await
                .map_err(|e| format!("读取审批结果失败：{e}"))?;
            let body: Value = serde_json::from_slice(&bytes)
                .map_err(|e| format!("服务端审批响应不是有效 JSON：{e}"))?;
            let server = body
                .get("approval")
                .filter(|value| value.is_object())
                .ok_or_else(|| "服务端审批响应缺少 approval 对象".to_string())?;
            let status = terminal_approval_status(server)
                .ok_or_else(|| "服务端审批响应缺少有效的终态 status".to_string())?;
            let returned_id = server["id"]
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| "服务端审批响应缺少 approval.id".to_string())?;
            if returned_id != srv_id {
                return Err(format!(
                    "服务端审批响应 id 不匹配，期望 {srv_id}，实际 {returned_id}"
                ));
            }
            let by = server["decided_by_name"]
                .as_str()
                .or(server["decided_by"].as_str())
                .or(if conflict {
                    None
                } else {
                    decided_by_name.as_deref()
                });
            let updated = self.engine.apply_approval_decision(&appr.id, status, by)?;
            if conflict {
                return Err("already_resolved: 该审批已被其他成员抢先处理".into());
            }
            // 同一裁决的 WS 通知可能先于成功响应到达。
            match updated {
                Some(row) => Some(row),
                None => self
                    .store
                    .get_approval(&appr.id)?
                    .filter(|row| row.status == status),
            }
        } else {
            let online = self.status().online
                && self
                    .auth
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|auth| auth.host_token.as_deref())
                    .is_some_and(|token| !token.trim().is_empty());
            if online
                || appr.sync_uncertain
                || self
                    .in_flight_approval_ids
                    .lock()
                    .unwrap()
                    .contains(&appr.id)
            {
                return Err(
                    "approval_sync_in_progress: 审批正在同步到服务端或结果待确认，请稍后重试"
                        .into(),
                );
            }
            self.engine.commit_approval_decision(
                &appr.id,
                decision,
                decided_by_name.as_deref(),
                true,
            )?
        }
        .ok_or_else(|| "already_resolved: 该审批已处理".to_string())?;
        Ok(approval_to_view(
            &resolved,
            &self.engine.host_id(),
            self.engine.supervisor_bot_id().as_deref(),
        ))
    }

    fn record_inbox_ack_block(&self, conv_id: &str, seq: i64) {
        let mut map = self.inbox_ack_blocked_convs.lock().unwrap();
        map.entry(conv_id.to_string())
            .and_modify(|cur| *cur = (*cur).min(seq))
            .or_insert(seq);
    }

    fn resolve_inbox_ack(&self, conv_id: &str, seq: i64) -> Option<(String, i64)> {
        let mut map = self.inbox_ack_blocked_convs.lock().unwrap();
        if let Some(&blocked_seq) = map.get(conv_id) {
            if seq > blocked_seq {
                // 保底游标：前面有临时下载失败的消息未 ACK，不能用更大的 seq 把服务端 delivered_seq 推过去
                return None;
            }
            if seq == blocked_seq {
                map.remove(conv_id);
            }
        }
        Some((conv_id.to_string(), seq))
    }

    async fn try_handle_inbox_echo_or_dedupe(
        &self,
        conv_id: &str,
        msg_id: &str,
        seq: i64,
        client_msg_id: Option<&str>,
    ) -> Result<Option<(Option<(String, i64)>, bool)>, String> {
        // 1. 回声命中：桌面端已零延迟本机执行 -> 原子持久化 server_msg_id 绑定、子代理来源绑定与 pending_replies 状态，
        //    提交成功后再发事件、补发并 ACK，绝不二次唤醒！
        if let Some(cmid) = client_msg_id {
            if self.store.get_processed_by_client_id(cmid)?.is_some() {
                if let Some(ready) = self
                    .store
                    .commit_inbox_echo_binding(conv_id, cmid, msg_id, seq)?
                {
                    self.engine.emit_local(json!({
                        "type": "message_id_bound",
                        "conversation_id": conv_id,
                        "client_msg_id": cmid,
                        "server_msg_id": msg_id,
                        "server_seq": seq,
                    }));
                    // 重复回声也会查到退避中的旧回复，只有首次绑定需要立即发送。
                    for reply in ready.into_iter().filter(|reply| reply.attempts == 0) {
                        self.emit_reply_status(&reply);
                        self.sync_pending_reply(reply).await;
                    }
                    return Ok(Some((self.resolve_inbox_ack(conv_id, seq), true)));
                }
            }
        }

        // 2. 服务端 ID 幂等去重
        if self.store.get_processed_by_server_id(msg_id)?.is_some() {
            return Ok(Some((self.resolve_inbox_ack(conv_id, seq), false)));
        }

        Ok(None)
    }

    fn is_inbox_echo_or_dedupe(
        &self,
        msg_id: &str,
        client_msg_id: Option<&str>,
    ) -> Result<bool, String> {
        if let Some(cmid) = client_msg_id {
            if self.store.get_processed_by_client_id(cmid)?.is_some() {
                return Ok(true);
            }
        }
        Ok(self.store.get_processed_by_server_id(msg_id)?.is_some())
    }

    fn reset_inbox_pipeline(&self) {
        self.inbox_ack_blocked_convs.lock().unwrap().clear();
        let drained: Vec<ConvInboxPipeline> = {
            let mut pipe = self.inbox_pipeline.lock().unwrap();
            self.inbox_conn_gen
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            pipe.convs.drain().map(|(_, v)| v).collect()
        };
        for conv in drained {
            for (_, item) in conv.ready_commits {
                item.cleanup_staged_file(&self.store);
            }
        }
    }

    // Check after taking the lock: a reconnect can reuse the same (conv_id, seq)
    // while an old prefetch or commit is waiting for the pipeline.
    fn inbox_for_generation(
        &self,
        generation: u64,
    ) -> Option<std::sync::MutexGuard<'_, InboxPipelineState>> {
        let pipe = self.inbox_pipeline.lock().unwrap();
        let current = self
            .inbox_conn_gen
            .load(std::sync::atomic::Ordering::SeqCst);
        (current == generation).then_some(pipe)
    }

    fn next_inbox_retry_delay_ms(&self, attempt: usize, default_delays: &[u64]) -> u64 {
        let custom = self.inbox_retry_delays_ms.lock().unwrap();
        let slice = custom.as_deref().unwrap_or(default_delays);
        if slice.is_empty() {
            return 200;
        }
        slice[attempt.min(slice.len() - 1)]
    }

    #[cfg(test)]
    fn set_inbox_retry_delays_ms(&self, delays: Vec<u64>) {
        *self.inbox_retry_delays_ms.lock().unwrap() = Some(delays);
    }

    /// 异步派发 `supervisor_inbox_msg`：绝不阻塞 WS 读循环（保持 Ping/Pong 与并发 RPC 畅通），
    /// 允许同会话多条消息并发预取/重试附件，但严格按会话 `seq` 顺序提交上下文、唤起主管并推进 ACK 水位。
    pub fn dispatch_inbox_message(&self, v: Value, out: mpsc::Sender<Value>) {
        let conv_id = match v["conversation_id"].as_str() {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => return,
        };
        let msg_id = match v["message_id"].as_str() {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => return,
        };
        let _ = msg_id;
        let seq = v["seq"].as_i64().unwrap_or(0);
        let conn_gen = {
            let mut pipe = self.inbox_pipeline.lock().unwrap();
            let entry = pipe.convs.entry(conv_id.clone()).or_default();
            if entry.pending_seqs.contains(&seq) {
                return;
            }
            // Incoming frames are ordered per conversation. Reserve a slot until
            // commit, including during retries, so the head can always make progress.
            if entry.pending_seqs.len() >= MAX_CONV_READY_COMMITS {
                entry.deferred.entry(seq).or_insert(v);
                return;
            }
            entry.pending_seqs.insert(seq);
            self.inbox_conn_gen
                .load(std::sync::atomic::Ordering::SeqCst)
        };
        self.spawn_inbox_prepare(conv_id, seq, v, out, conn_gen);
    }

    fn advance_inbox_window(
        &self,
        conv_id: &str,
        seq: i64,
        out: &mpsc::Sender<Value>,
        conn_gen: u64,
    ) {
        let next = {
            let Some(mut pipe) = self.inbox_for_generation(conn_gen) else {
                return;
            };
            let Some(entry) = pipe.convs.get_mut(conv_id) else {
                return;
            };
            entry.pending_seqs.remove(&seq);
            let next = entry.deferred.pop_first();
            if let Some((next_seq, _)) = &next {
                entry.pending_seqs.insert(*next_seq);
            }
            if entry.pending_seqs.is_empty() && !entry.draining {
                pipe.convs.remove(conv_id);
            }
            next
        };
        if let Some((seq, frame)) = next {
            self.spawn_inbox_prepare(conv_id.to_owned(), seq, frame, out.clone(), conn_gen);
        }
    }

    fn spawn_inbox_prepare(
        &self,
        conv_id: String,
        seq: i64,
        v: Value,
        out: mpsc::Sender<Value>,
        conn_gen: u64,
    ) {
        let rt = self.clone();
        tokio::spawn(async move {
            const DEFAULT_RETRY_DELAYS_MS: &[u64] =
                &[200, 500, 1_000, 2_000, 4_000, 8_000, 15_000, 30_000];
            let mut attempt = 0usize;
            let prepared = loop {
                if out.is_closed()
                    || rt.inbox_conn_gen.load(std::sync::atomic::Ordering::SeqCst) != conn_gen
                {
                    return;
                }
                match rt.prepare_inbox_message_attempt(&v, false).await {
                    InboxPrepareOutcome::Prepared(item) => break item,
                    InboxPrepareOutcome::Invalid => {
                        rt.advance_inbox_window(&conv_id, seq, &out, conn_gen);
                        return;
                    }
                    InboxPrepareOutcome::TransientFailure => {
                        let delay_ms =
                            rt.next_inbox_retry_delay_ms(attempt, DEFAULT_RETRY_DELAYS_MS);
                        attempt = attempt.saturating_add(1);
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                }
            };

            let should_drain = {
                let Some(mut pipe) = rt
                    .inbox_for_generation(conn_gen)
                    .filter(|_| !out.is_closed())
                else {
                    prepared.cleanup_staged_file(&rt.store);
                    return;
                };
                let Some(entry) = pipe.convs.get_mut(&conv_id) else {
                    prepared.cleanup_staged_file(&rt.store);
                    return;
                };
                entry.ready_commits.insert(seq, prepared);
                let head_ready = entry
                    .pending_seqs
                    .iter()
                    .next()
                    .map(|head| entry.ready_commits.contains_key(head))
                    .unwrap_or(false);
                if !entry.draining && head_ready {
                    entry.draining = true;
                    true
                } else {
                    false
                }
            };

            if !should_drain {
                return;
            }

            let mut highest_acked: Option<i64> = None;
            let mut commit_retry_attempt = 0usize;
            loop {
                let next_item = {
                    let Some(mut pipe) = rt.inbox_for_generation(conn_gen) else {
                        break;
                    };
                    let Some(entry) = pipe.convs.get_mut(&conv_id) else {
                        break;
                    };
                    if out.is_closed() {
                        entry.draining = false;
                        break;
                    }
                    let head_seq = entry.pending_seqs.iter().next().copied();
                    match head_seq {
                        Some(s) if entry.ready_commits.contains_key(&s) => {
                            entry.ready_commits.remove(&s).map(|item| (s, item))
                        }
                        _ => {
                            entry.draining = false;
                            if entry.pending_seqs.is_empty() && entry.ready_commits.is_empty() {
                                pipe.convs.remove(&conv_id);
                            }
                            None
                        }
                    }
                };
                let Some((head_seq, item)) = next_item else {
                    break;
                };
                match rt.commit_prepared_inbox_item(&conv_id, item, false).await {
                    InboxCommitOutcome::Committed { ack, .. } => {
                        commit_retry_attempt = 0;
                        if let Some((_, ack_seq)) = ack {
                            highest_acked = Some(ack_seq);
                        }
                        rt.advance_inbox_window(&conv_id, head_seq, &out, conn_gen);
                    }
                    InboxCommitOutcome::TransientFailure(item) => {
                        // 先刷新前面已提交的连续 ACK 水位，再对当前头序号退避重下，绝不跳过或丢弃附件
                        if let Some(s) = highest_acked.take() {
                            if !out.is_closed()
                                && rt.inbox_conn_gen.load(std::sync::atomic::Ordering::SeqCst)
                                    == conn_gen
                            {
                                let _ = out
                                    .send(json!({
                                        "type": "supervisor_inbox_ack",
                                        "conversation_id": conv_id,
                                        "seq": s,
                                    }))
                                    .await;
                            }
                        }
                        {
                            let Some(mut pipe) = rt
                                .inbox_for_generation(conn_gen)
                                .filter(|_| !out.is_closed())
                            else {
                                item.cleanup_staged_file(&rt.store);
                                break;
                            };
                            if let Some(entry) = pipe.convs.get_mut(&conv_id) {
                                entry.ready_commits.insert(head_seq, item);
                            } else {
                                item.cleanup_staged_file(&rt.store);
                                break;
                            }
                        }
                        let delay_ms = rt.next_inbox_retry_delay_ms(
                            commit_retry_attempt,
                            DEFAULT_RETRY_DELAYS_MS,
                        );
                        commit_retry_attempt = commit_retry_attempt.saturating_add(1);
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                }
            }

            if let Some(s) = highest_acked {
                if !out.is_closed()
                    && rt.inbox_conn_gen.load(std::sync::atomic::Ordering::SeqCst) == conn_gen
                {
                    let _ = out
                        .send(json!({
                            "type": "supervisor_inbox_ack",
                            "conversation_id": conv_id,
                            "seq": s,
                        }))
                        .await;
                }
            }
        });
    }

    /// 处理一条服务端投递的 `supervisor_inbox_msg`（独立公开方法，便于单测验证回声去重！）。
    /// 返回 `(should_ack_seq, was_echo_hit)`。
    pub async fn handle_inbox_message(&self, v: &Value) -> (Option<(String, i64)>, bool) {
        let conv_id = match v["conversation_id"].as_str() {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => return (None, false),
        };
        let seq = v["seq"].as_i64().unwrap_or(0);
        match self.prepare_inbox_message_attempt(v, true).await {
            InboxPrepareOutcome::Prepared(item) => {
                match self.commit_prepared_inbox_item(&conv_id, item, true).await {
                    InboxCommitOutcome::Committed { ack, was_echo_hit } => (ack, was_echo_hit),
                    InboxCommitOutcome::TransientFailure(item) => {
                        item.cleanup_staged_file(&self.store);
                        self.record_inbox_ack_block(&conv_id, seq);
                        (None, false)
                    }
                }
            }
            InboxPrepareOutcome::TransientFailure => {
                // 直接同步调用路径：不写入去重表也不 ACK，同时阻止同会话后续更大 seq 推进服务端水位
                self.record_inbox_ack_block(&conv_id, seq);
                (None, false)
            }
            InboxPrepareOutcome::Invalid => (None, false),
        }
    }

    async fn prepare_inbox_message_attempt(
        &self,
        v: &Value,
        allow_inner_retries: bool,
    ) -> InboxPrepareOutcome {
        let conv_id = match v["conversation_id"].as_str() {
            Some(s) if !s.is_empty() => s,
            _ => return InboxPrepareOutcome::Invalid,
        };
        let _ = conv_id;
        let msg_id = match v["message_id"].as_str() {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => return InboxPrepareOutcome::Invalid,
        };
        let seq = v["seq"].as_i64().unwrap_or(0);
        let client_msg_id = v["client_msg_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        match self.is_inbox_echo_or_dedupe(&msg_id, client_msg_id.as_deref()) {
            Ok(true) => {
                return InboxPrepareOutcome::Prepared(PreparedInboxItem::EchoOrDedupe {
                    msg_id,
                    seq,
                    client_msg_id,
                });
            }
            Ok(false) => {}
            Err(e) => {
                eprintln!("[host-runtime] failed to check inbox echo/dedupe for seq {seq}: {e}");
                return InboxPrepareOutcome::TransientFailure;
            }
        }

        // 全新远程消息（来自 Web / 手机 / 群聊其他成员）：并发预取附件，不提前写入上下文或唤起主管
        let now = Utc::now().to_rfc3339();
        let content = v["content"].as_str().unwrap_or("").to_string();
        let sender_id = v["sender_id"].as_str().unwrap_or("").to_string();
        let sender_name = v["sender_name"]
            .as_str()
            .or_else(|| v["sender_username"].as_str())
            .unwrap_or("用户")
            .to_string();
        let reply_to_preview = v
            .get("reply_to_preview")
            .filter(|q| q.is_object())
            .and_then(|q| serde_json::from_value::<QuotedMessagePreview>(q.clone()).ok());
        let mut staged_attachment =
            v.get("attachment")
                .and_then(Value::as_object)
                .map(|a| StagedAttachment {
                    attachment_id: a.get("id").and_then(Value::as_str).map(str::to_owned),
                    file_name: a
                        .get("file_name")
                        .and_then(Value::as_str)
                        .unwrap_or("attachment")
                        .to_string(),
                    mime: a
                        .get("mime")
                        .and_then(Value::as_str)
                        .unwrap_or("application/octet-stream")
                        .to_string(),
                    size: a.get("size").and_then(Value::as_i64).unwrap_or(0),
                    width: a.get("width").and_then(Value::as_i64).map(|n| n as i32),
                    height: a.get("height").and_then(Value::as_i64).map(|n| n as i32),
                    duration_ms: a
                        .get("duration_ms")
                        .and_then(Value::as_i64)
                        .map(|n| n as i32),
                    local_path: None,
                });
        if let Some(ref mut att) = staged_attachment {
            if let Some(ref att_id) = att.attachment_id {
                let dl_res = if allow_inner_retries {
                    self.download_and_stage_attachment(att_id, &att.file_name)
                        .await
                } else {
                    self.download_and_stage_attachment_once(att_id, &att.file_name)
                        .await
                };
                match dl_res {
                    AttachmentDownloadResult::Staged(path) => {
                        att.local_path = Some(path.to_string_lossy().into_owned());
                    }
                    AttachmentDownloadResult::TransientFailure => {
                        return InboxPrepareOutcome::TransientFailure;
                    }
                    AttachmentDownloadResult::PermanentFailure => {
                        // 永久性失败（如 404/403/超限）：按无本地附件继续处理，避免阻塞后续消息
                    }
                }
            }
        }

        InboxPrepareOutcome::Prepared(PreparedInboxItem::Ready(PreparedInboxMessage {
            msg_id,
            seq,
            client_msg_id,
            conv_type: v["conv_type"].as_str().unwrap_or("dm").to_string(),
            sender_id,
            sender_name,
            sender_host_role: v["sender_host_role"].as_str().map(str::to_owned),
            content,
            reply_to_id: v["reply_to_id"].as_str().map(str::to_owned),
            reply_to_preview,
            staged_attachment,
            ai_context: crate::tools::AiContext::from_json_opt(v.get("ai_context")),
            created_at: v["created_at"].as_str().map(str::to_owned).unwrap_or(now),
        }))
    }

    async fn commit_prepared_inbox_item(
        &self,
        conv_id: &str,
        item: PreparedInboxItem,
        allow_inner_retries: bool,
    ) -> InboxCommitOutcome {
        match item {
            PreparedInboxItem::EchoOrDedupe {
                msg_id,
                seq,
                client_msg_id,
            } => match self
                .try_handle_inbox_echo_or_dedupe(conv_id, &msg_id, seq, client_msg_id.as_deref())
                .await
            {
                Ok(Some((ack, was_echo_hit))) => {
                    InboxCommitOutcome::Committed { ack, was_echo_hit }
                }
                Ok(None) => InboxCommitOutcome::Committed {
                    ack: self.resolve_inbox_ack(conv_id, seq),
                    was_echo_hit: false,
                },
                Err(e) => {
                    eprintln!(
                        "[host-runtime] failed to persist inbox echo/dedupe for seq {seq}: {e}"
                    );
                    InboxCommitOutcome::TransientFailure(PreparedInboxItem::EchoOrDedupe {
                        msg_id,
                        seq,
                        client_msg_id,
                    })
                }
            },
            PreparedInboxItem::Ready(mut msg) => {
                // 附件下载/排队等待期间本机 IPC 可能已写入 client_msg_id 并唤醒主管：提交前再次复查去重，防止重复唤醒
                match self
                    .try_handle_inbox_echo_or_dedupe(
                        conv_id,
                        &msg.msg_id,
                        msg.seq,
                        msg.client_msg_id.as_deref(),
                    )
                    .await
                {
                    Ok(Some((ack, was_echo_hit))) => {
                        if let Some(lp) = msg
                            .staged_attachment
                            .as_ref()
                            .and_then(|a| a.local_path.as_deref())
                        {
                            self.store
                                .unpin_prefetched_staged_path(std::path::Path::new(lp));
                            let _ = std::fs::remove_file(lp);
                        }
                        return InboxCommitOutcome::Committed { ack, was_echo_hit };
                    }
                    Ok(None) => {}
                    Err(e) => {
                        eprintln!(
                            "[host-runtime] failed to persist inbox echo/dedupe before commit for seq {}: {e}",
                            msg.seq
                        );
                        return InboxCommitOutcome::TransientFailure(PreparedInboxItem::Ready(msg));
                    }
                }

                // 提交与 ACK 前将预取附件升级为硬保护并校验文件仍存在；若排队期间被暂存上限淘汰则重新下载，绝不静默丢弃
                let commit_pin_owner = format!("inbox_commit:{}", Uuid::new_v4());
                let mut pinned_commit_path = false;
                let mut redownloaded = false;
                if let Some(ref mut att) = msg.staged_attachment {
                    if let Some(old_lp) = att.local_path.clone() {
                        if let Err(e) = self.store.pin_staged_media(&old_lp, &commit_pin_owner) {
                            eprintln!(
                                "[host-runtime] failed to pin staged attachment before commit: {e}"
                            );
                            return InboxCommitOutcome::TransientFailure(PreparedInboxItem::Ready(
                                msg,
                            ));
                        }
                        if std::path::Path::new(&old_lp).is_file() {
                            pinned_commit_path = true;
                        } else {
                            let _ = self.store.unpin_staged_media_by_owner(&commit_pin_owner);
                            self.store
                                .unpin_prefetched_staged_path(std::path::Path::new(&old_lp));
                            if let Some(ref att_id) = att.attachment_id {
                                redownloaded = true;
                                let dl_res = if allow_inner_retries {
                                    self.download_and_stage_attachment(att_id, &att.file_name)
                                        .await
                                } else {
                                    self.download_and_stage_attachment_once(att_id, &att.file_name)
                                        .await
                                };
                                match dl_res {
                                    AttachmentDownloadResult::Staged(new_path) => {
                                        let new_lp = new_path.to_string_lossy().into_owned();
                                        if let Err(e) =
                                            self.store.pin_staged_media(&new_lp, &commit_pin_owner)
                                        {
                                            eprintln!(
                                                "[host-runtime] failed to pin re-downloaded attachment before commit: {e}"
                                            );
                                            att.local_path = Some(new_lp);
                                            return InboxCommitOutcome::TransientFailure(
                                                PreparedInboxItem::Ready(msg),
                                            );
                                        }
                                        if !std::path::Path::new(&new_lp).is_file() {
                                            let _ = self
                                                .store
                                                .unpin_staged_media_by_owner(&commit_pin_owner);
                                            self.store.unpin_prefetched_staged_path(&new_path);
                                            return InboxCommitOutcome::TransientFailure(
                                                PreparedInboxItem::Ready(msg),
                                            );
                                        }
                                        att.local_path = Some(new_lp);
                                        pinned_commit_path = true;
                                    }
                                    AttachmentDownloadResult::TransientFailure => {
                                        // 保留 old_lp 标记，确保下一次重试仍知道该附件需要重新下载
                                        return InboxCommitOutcome::TransientFailure(
                                            PreparedInboxItem::Ready(msg),
                                        );
                                    }
                                    AttachmentDownloadResult::PermanentFailure => {
                                        att.local_path = None;
                                    }
                                }
                            } else {
                                att.local_path = None;
                            }
                        }
                    }
                }

                // 重新下载期间桌面 IPC 可能已写入同一 client_msg_id 并唤醒主管：写入持久队列前再次复查回声去重
                if redownloaded {
                    match self
                        .try_handle_inbox_echo_or_dedupe(
                            conv_id,
                            &msg.msg_id,
                            msg.seq,
                            msg.client_msg_id.as_deref(),
                        )
                        .await
                    {
                        Ok(Some((ack, was_echo_hit))) => {
                            if pinned_commit_path {
                                let _ = self.store.unpin_staged_media_by_owner(&commit_pin_owner);
                            }
                            if let Some(lp) = msg
                                .staged_attachment
                                .as_ref()
                                .and_then(|a| a.local_path.as_deref())
                            {
                                self.store
                                    .unpin_prefetched_staged_path(std::path::Path::new(lp));
                                let _ = std::fs::remove_file(lp);
                            }
                            return InboxCommitOutcome::Committed { ack, was_echo_hit };
                        }
                        Ok(None) => {}
                        Err(e) => {
                            if pinned_commit_path {
                                let _ = self.store.unpin_staged_media_by_owner(&commit_pin_owner);
                            }
                            eprintln!(
                                "[host-runtime] failed to persist inbox echo/dedupe after redownload for seq {}: {e}",
                                msg.seq
                            );
                            return InboxCommitOutcome::TransientFailure(PreparedInboxItem::Ready(
                                msg,
                            ));
                        }
                    }
                }

                let staged_local_path = msg
                    .staged_attachment
                    .as_ref()
                    .and_then(|a| a.local_path.clone());
                let now = Utc::now().to_rfc3339();
                let brain_run_id = Uuid::new_v4().to_string();
                let wakeup_req = WakeupRequest {
                    conversation_id: conv_id.to_string(),
                    conv_type: msg.conv_type.clone(),
                    trigger_kind: "chat_message".into(),
                    source_client_msg_id: msg.client_msg_id.clone().unwrap_or_default(),
                    source_server_msg_id: Some(msg.msg_id.clone()),
                    requester_user_id: msg.sender_id.clone(),
                    requester_name: msg.sender_name.clone(),
                    requester_host_role: msg.sender_host_role.clone(),
                    content: msg.content.clone(),
                    reply_to_id: msg.reply_to_id.clone(),
                    reply_to_preview: msg.reply_to_preview.clone(),
                    attachments: msg.staged_attachment.clone().into_iter().collect(),
                    extra_subagent_refs: Vec::new(),
                    ai_context: msg.ai_context.clone(),
                };
                let request_json = match serde_json::to_string(&wakeup_req) {
                    Ok(s) => s,
                    Err(e) => {
                        if pinned_commit_path {
                            let _ = self.store.unpin_staged_media_by_owner(&commit_pin_owner);
                        }
                        if let Some(ref lp) = staged_local_path {
                            self.store
                                .unpin_prefetched_staged_path(std::path::Path::new(lp));
                        }
                        eprintln!("[host-runtime] failed to serialize inbox wakeup: {e}");
                        return InboxCommitOutcome::Committed {
                            ack: None,
                            was_echo_hit: false,
                        };
                    }
                };
                let inserted = match self.store.commit_inbox_message_with_wakeup(
                    &ProcessedMessage {
                        dedupe_key: format!("server:{}", msg.msg_id),
                        conversation_id: conv_id.to_string(),
                        client_msg_id: msg.client_msg_id.clone(),
                        server_msg_id: Some(msg.msg_id.clone()),
                        server_seq: Some(msg.seq),
                        created_at: now.clone(),
                    },
                    &CachedMessage {
                        id: msg.msg_id.clone(),
                        conversation_id: conv_id.to_string(),
                        seq: msg.seq,
                        sender_id: msg.sender_id.clone(),
                        sender_name: msg.sender_name.clone(),
                        content: msg.content.clone(),
                        attachment: msg.staged_attachment.clone(),
                        reply_to_preview: msg.reply_to_preview.clone(),
                        created_at: msg.created_at.clone(),
                    },
                    &PendingWakeup {
                        id: brain_run_id.clone(),
                        conversation_id: conv_id.to_string(),
                        seq: msg.seq,
                        request_json,
                        created_at: now,
                    },
                ) {
                    Ok(inserted) => inserted,
                    Err(e) => {
                        if pinned_commit_path {
                            let _ = self.store.unpin_staged_media_by_owner(&commit_pin_owner);
                        }
                        eprintln!("[host-runtime] failed to persist inbox message + wakeup: {e}");
                        return InboxCommitOutcome::TransientFailure(PreparedInboxItem::Ready(msg));
                    }
                };
                if pinned_commit_path {
                    let _ = self.store.unpin_staged_media_by_owner(&commit_pin_owner);
                }
                if let Some(ref lp) = staged_local_path {
                    self.store
                        .unpin_prefetched_staged_path(std::path::Path::new(lp));
                    if !inserted {
                        let _ = std::fs::remove_file(lp);
                    }
                }
                if inserted {
                    self.engine
                        .trigger_persisted_wakeup(brain_run_id, wakeup_req);
                } else if msg.client_msg_id.is_some() {
                    match self
                        .try_handle_inbox_echo_or_dedupe(
                            conv_id,
                            &msg.msg_id,
                            msg.seq,
                            msg.client_msg_id.as_deref(),
                        )
                        .await
                    {
                        Ok(Some((ack, was_echo_hit))) => {
                            return InboxCommitOutcome::Committed { ack, was_echo_hit };
                        }
                        Ok(None) => {}
                        Err(e) => {
                            eprintln!(
                                "[host-runtime] failed to persist inbox echo/dedupe after duplicate insert for seq {}: {e}",
                                msg.seq
                            );
                            return InboxCommitOutcome::TransientFailure(
                                PreparedInboxItem::EchoOrDedupe {
                                    msg_id: msg.msg_id,
                                    seq: msg.seq,
                                    client_msg_id: msg.client_msg_id,
                                },
                            );
                        }
                    }
                }
                InboxCommitOutcome::Committed {
                    ack: self.resolve_inbox_ack(conv_id, msg.seq),
                    was_echo_hit: false,
                }
            }
        }
    }

    async fn download_and_stage_attachment(
        &self,
        attachment_id: &str,
        file_name: &str,
    ) -> AttachmentDownloadResult {
        const RETRY_DELAYS_MS: &[u64] = &[150, 400, 800];
        let mut attempt = 0usize;
        loop {
            match self
                .download_and_stage_attachment_once(attachment_id, file_name)
                .await
            {
                AttachmentDownloadResult::TransientFailure if attempt < RETRY_DELAYS_MS.len() => {
                    tokio::time::sleep(Duration::from_millis(RETRY_DELAYS_MS[attempt])).await;
                    attempt += 1;
                }
                other => return other,
            }
        }
    }

    async fn download_and_stage_attachment_once(
        &self,
        attachment_id: &str,
        file_name: &str,
    ) -> AttachmentDownloadResult {
        // Shared by initial prefetch and commit-time re-downloads. The permit
        // covers one attempt only, so neither retry loop sleeps with it held.
        let Ok(_permit) = self.inbox_prepare_semaphore.acquire().await else {
            return AttachmentDownloadResult::TransientFailure;
        };
        let Some(auth) = self.auth.lock().unwrap().clone() else {
            return AttachmentDownloadResult::TransientFailure;
        };
        let Some(token) = auth.host_token.as_deref() else {
            return AttachmentDownloadResult::TransientFailure;
        };
        let url = format!(
            "{}/v1/host-runtime/files/{}",
            auth.server_url.trim_end_matches('/'),
            attachment_id
        );
        let resp = match http_client().get(&url).bearer_auth(token).send().await {
            Ok(r) => r,
            Err(_) => return AttachmentDownloadResult::TransientFailure,
        };
        let status = resp.status();
        if !status.is_success() {
            if status.is_server_error()
                || status == reqwest::StatusCode::REQUEST_TIMEOUT
                || status == reqwest::StatusCode::TOO_MANY_REQUESTS
            {
                return AttachmentDownloadResult::TransientFailure;
            }
            return AttachmentDownloadResult::PermanentFailure;
        }
        if resp
            .content_length()
            .is_some_and(|n| n > crate::media::MAX_STAGED_FILE_BYTES)
        {
            return AttachmentDownloadResult::PermanentFailure;
        }
        let bytes = match resp.bytes().await {
            Ok(b) => b,
            Err(_) => return AttachmentDownloadResult::TransientFailure,
        };
        if bytes.len() as u64 > crate::media::MAX_STAGED_FILE_BYTES {
            return AttachmentDownloadResult::PermanentFailure;
        }
        let protected = self.store.list_protected_staged_paths();
        let soft_protected = self.store.list_prefetched_staged_paths();
        match crate::media::stage_bytes_preserving_with_soft(
            &self.store.data_dir,
            file_name,
            &bytes,
            &protected,
            &soft_protected,
        ) {
            Ok(path) => {
                self.store.pin_prefetched_staged_path(&path);
                AttachmentDownloadResult::Staged(path)
            }
            Err(_) => AttachmentDownloadResult::TransientFailure,
        }
    }

    fn emit_reply_status(&self, r: &PendingReply) {
        self.engine.emit_local(json!({
            "type": "reply_status_updated",
            "id": r.id,
            "conversation_id": r.conversation_id,
            "reply_client_msg_id": r.reply_client_msg_id,
            "status": r.status,
            "server_msg_id": r.server_msg_id,
            "error_text": r.error_text,
        }));
    }

    pub async fn flush_ready_replies(&self) {
        let ready = self
            .store
            .list_pending_replies(None, Some("ready"))
            .unwrap_or_default();
        for reply in ready {
            self.sync_pending_reply(reply).await;
        }
    }

    fn retry_reply(&self, id: &str, error: &str, retry_after: Option<u64>) {
        let Ok(Some(reply)) =
            self.store
                .update_pending_reply_status(id, "ready", None, Some(error), true)
        else {
            return;
        };
        let delay = reply_retry_delay(reply.attempts, retry_after);
        #[cfg(test)]
        let delay = self.reply_retry_override.unwrap_or(delay);
        let rt = self.clone();
        let id = reply.id;
        let attempts = reply.attempts;
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if rt.status().online {
                rt.sync_reply_attempt(&id, attempts).await;
            }
        });
    }

    async fn reply_failed(
        &self,
        id: &str,
        stage: &str,
        result: Result<reqwest::Response, reqwest::Error>,
    ) {
        let response = match result {
            Ok(response) => response,
            Err(e) => {
                self.retry_reply(id, &format!("{stage}网络错误：{e}"), None);
                return;
            }
        };
        let code = response.status();
        if matches!(code.as_u16(), 400 | 403 | 404 | 413) {
            let msg = response.text().await.unwrap_or_default();
            let error = format!("{stage}被拒绝 ({code})：{msg}");
            if let Ok(Some(row)) =
                self.store
                    .update_pending_reply_status(id, "local_only", None, Some(&error), true)
            {
                self.emit_reply_status(&row);
            }
            return;
        }
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok());
        self.retry_reply(id, &format!("{stage}暂时失败 ({code})"), retry_after);
    }

    pub async fn sync_pending_reply(&self, snapshot: PendingReply) {
        self.sync_reply_attempt(&snapshot.id, snapshot.attempts)
            .await;
    }

    async fn sync_reply_attempt(&self, id: &str, attempts: i64) {
        let Some(_guard) = InFlight::claim(&self.in_flight_reply_ids, id) else {
            return;
        };
        // 重连直接使用最新次数补发。旧定时器和旧回声快照在补发后自动失效。
        let Ok(Some(mut reply)) = self.store.get_pending_reply(id) else {
            return;
        };
        if reply.status != "ready" || reply.attempts != attempts {
            return;
        }
        let Some(auth) = self.auth.lock().unwrap().clone() else {
            return;
        };
        let Some(token) = auth.host_token.as_deref() else {
            return;
        };
        // 若附带本地暂存文件且尚未上传，先走 POST /v1/host-runtime/files 幂等上传拿到 attachment_id
        if reply.attachment_id.is_none() {
            if let Some(ref att_path) = reply.attachment_path {
                let bytes = match std::fs::read(att_path) {
                    Ok(b) => b,
                    Err(e) => {
                        let err = format!("读取待发送附件失败：{e}");
                        if let Ok(Some(u)) = self.store.update_pending_reply_status(
                            &reply.id,
                            "local_only",
                            None,
                            Some(&err),
                            true,
                        ) {
                            self.emit_reply_status(&u);
                        }
                        return;
                    }
                };
                let fname = reply.attachment_name.as_deref().unwrap_or("attachment");
                let mime = reply
                    .attachment_mime
                    .as_deref()
                    .unwrap_or("application/octet-stream");
                let upload_key = crate::media::deterministic_upload_uuid(&reply.id);
                let (content_type, body) = crate::media::build_multipart_upload(
                    &reply.conversation_id,
                    &upload_key,
                    fname,
                    mime,
                    &bytes,
                );
                let upload_url = format!(
                    "{}/v1/host-runtime/files",
                    auth.server_url.trim_end_matches('/')
                );
                match http_client()
                    .post(&upload_url)
                    .bearer_auth(token)
                    .header(reqwest::header::CONTENT_TYPE, content_type)
                    .body(body)
                    .send()
                    .await
                {
                    Ok(resp) if resp.status().is_success() => {
                        let v: Value = resp.json().await.unwrap_or_default();
                        let Some(att_id) = v["id"].as_str().filter(|s| !s.is_empty()) else {
                            self.retry_reply(&reply.id, "附件上传响应缺少 id", None);
                            return;
                        };
                        if let Err(error) = self.store.set_pending_reply_attachment_id(id, att_id) {
                            self.retry_reply(id, &error, None);
                            return;
                        }
                        // 上传期间用户可能已丢弃源消息。
                        let Ok(Some(current)) = self.store.get_pending_reply(id) else {
                            return;
                        };
                        if current.status != "ready" {
                            return;
                        }
                        reply.attachment_id = Some(att_id.to_string());
                    }
                    failure => {
                        self.reply_failed(&reply.id, "附件上传", failure).await;
                        return;
                    }
                }
            }
        }
        let url = format!(
            "{}/v1/host-runtime/messages",
            auth.server_url.trim_end_matches('/')
        );
        let mut payload = json!({
            "conversation_id": reply.conversation_id,
            "content": reply.content,
            "client_msg_id": reply.reply_client_msg_id,
        });
        if let Some(ref att_id) = reply.attachment_id {
            payload["attachment_id"] = json!(att_id);
        }
        if let Some(ref rt) = reply.reply_to_server_msg_id {
            payload["reply_to_id"] = json!(rt);
        }
        if reply.subagent_refs.is_array() && !reply.subagent_refs.as_array().unwrap().is_empty() {
            payload["subagent_refs"] = reply.subagent_refs.clone();
        }
        match http_client()
            .post(&url)
            .bearer_auth(token)
            .json(&payload)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                let body: Value = match resp.json().await {
                    Ok(body) => body,
                    Err(error) => {
                        self.retry_reply(id, &format!("读取消息响应失败：{error}"), None);
                        return;
                    }
                };
                let srv_id = body["id"].as_str();
                if let Ok(Some(u)) = self
                    .store
                    .update_pending_reply_status(&reply.id, "synced", srv_id, None, true)
                {
                    self.emit_reply_status(&u);
                }
            }
            failure => self.reply_failed(&reply.id, "同步", failure).await,
        }
    }

    pub async fn sync_approval_to_server(&self, snapshot: ApprovalRequest) {
        let Some(_guard) = InFlight::claim(&self.in_flight_approval_ids, &snapshot.id) else {
            return;
        };
        if !self.status().online {
            return;
        }
        let Some(auth) = self.auth.lock().unwrap().clone() else {
            return;
        };
        let Some(token) = auth.host_token.as_deref().filter(|t| !t.trim().is_empty()) else {
            return;
        };
        let Ok(Some(appr)) = self.store.set_approval_sync_uncertain(&snapshot.id, true) else {
            return;
        };
        let url = format!(
            "{}/v1/host-runtime/approvals",
            auth.server_url.trim_end_matches('/')
        );
        let resp = http_client()
            .post(&url)
            .bearer_auth(token)
            .json(&json!({
                "id": appr.id,
                "conversation_id": appr.conversation_id,
                "subagent_run_id": appr.subagent_run_id.clone().unwrap_or_default(),
                "identity_name": appr.identity_name,
                "project_name": appr.project_name,
                "tool_kind": appr.tool_kind,
                "tool_title": appr.tool_title,
                "command_preview": appr.command_preview,
                "expires_at": appr.expires_at,
                "client_msg_id": format!("appr-{}", appr.id),
            }))
            .send()
            .await;
        let Ok(response) = resp else { return };
        if !response.status().is_success() {
            // A rejection of a retry says nothing about a previous lost response.
            if !appr.sync_uncertain && matches!(response.status().as_u16(), 400 | 403 | 404) {
                let _ = self.store.set_approval_sync_uncertain(&appr.id, false);
            }
            return;
        }
        let Ok(body) = response.json::<Value>().await else {
            return;
        };
        self.bind_server_approval(&appr.id, &body["approval"]);
    }

    fn bind_server_approval(&self, local_id: &str, server: &Value) {
        let Some(sid) = server["id"].as_str().filter(|s| !s.trim().is_empty()) else {
            return;
        };
        if let Ok(Some(updated)) = self.store.attach_server_approval_id(local_id, sid) {
            self.engine.emit_local(json!({
                "type": "approval_updated",
                "conversation_id": updated.conversation_id,
                "approval": approval_to_view(
                    &updated,
                    &self.engine.host_id(),
                    self.engine.supervisor_bot_id().as_deref(),
                ),
            }));
            self.merge_server_approval(local_id, server);
        }
    }

    fn merge_server_approval(&self, local_id: &str, server: &Value) {
        if let Some(status) = terminal_approval_status(server) {
            let by = server["decided_by_name"].as_str();
            let _ = self.engine.apply_approval_decision(local_id, status, by);
        }
    }

    async fn reconcile_synced_approvals(&self) {
        let Some(auth) = self.auth.lock().unwrap().clone() else {
            return;
        };
        let Some(token) = auth.host_token.as_deref() else {
            return;
        };
        let url = format!(
            "{}/v1/host-runtime/approvals",
            auth.server_url.trim_end_matches('/')
        );
        let pending = self.store.list_approvals(None, true).unwrap_or_default();
        let synced: Vec<_> = pending
            .iter()
            .filter_map(|a| {
                let id = a
                    .server_approval_id
                    .as_deref()
                    .or_else(|| a.sync_uncertain.then_some(a.id.as_str()))?;
                Some((id, a))
            })
            .collect();
        for batch in synced.chunks(100) {
            if !self.status().online {
                return;
            }
            let ids = batch
                .iter()
                .map(|(sid, _)| *sid)
                .collect::<Vec<_>>()
                .join(",");
            let Ok(query) = url::Url::parse_with_params(&url, &[("ids", ids)]) else {
                return;
            };
            let Ok(response) = http_client().get(query).bearer_auth(token).send().await else {
                continue;
            };
            if !response.status().is_success() {
                continue;
            }
            let Ok(rows) = response.json::<Vec<Value>>().await else {
                continue;
            };
            for &(sid, local) in batch {
                let server = rows.iter().find(|row| row["id"].as_str() == Some(sid));
                if local.server_approval_id.is_some() {
                    if let Some(server) = server {
                        self.merge_server_approval(&local.id, server);
                    }
                } else if let Some(server) = server {
                    self.bind_server_approval(&local.id, server);
                } else {
                    // An empty lookup can race an outstanding POST. Retry with the same ID.
                    self.sync_approval_to_server(local.clone()).await;
                }
            }
        }
    }

    async fn flush_unsynced_approvals(&self) {
        let pending = self.store.list_approvals(None, true).unwrap_or_default();
        for a in pending {
            if !self.status().online {
                return;
            }
            if a.server_approval_id.is_none() && !a.sync_uncertain {
                self.sync_approval_to_server(a).await;
            }
        }
    }

    async fn connection_loop(&self, mut stop_rx: watch::Receiver<bool>, legacy: bool) {
        let mut backoff = Duration::from_secs(1);
        loop {
            if *stop_rx.borrow() || !self.local_policy().cloud_control_enabled {
                break;
            }
            let Some(mut auth) = self.auth.lock().unwrap().clone() else {
                if !legacy {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                }
                continue;
            };
            let cb = self.callbacks();
            let ws_url = match ticket_and_ws(&mut auth, cb.as_deref()).await {
                Ok(url) => url,
                Err(err) => {
                    let msg = format!("获取连接凭证失败：{err}");
                    eprintln!("[chat-host] {msg}");
                    self.status.lock().unwrap().last_error = Some(msg);
                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {}
                        res = stop_rx.changed() => {
                            if res.is_err() || *stop_rx.borrow() {
                                break;
                            }
                        }
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(20));
                    continue;
                }
            };
            *self.auth.lock().unwrap() = Some(auth.clone());
            let outcome = self.run_connection(&auth, &ws_url, &mut stop_rx).await;
            self.status.lock().unwrap().online = false;
            self.engine.set_bridge(EngineBridge::default());
            if let Some(cb) = self.callbacks() {
                cb.on_status(false, auth.host_id.clone());
            }
            match outcome {
                ConnOutcome::Stop => break,
                ConnOutcome::Reconnect { was_ready } => {
                    if !self.local_policy().cloud_control_enabled {
                        break;
                    }
                    if was_ready {
                        backoff = Duration::from_secs(1);
                    }
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
            }
            backoff = (backoff * 2).min(Duration::from_secs(20));
        }
    }

    async fn run_connection(
        &self,
        auth: &HostAuthStore,
        ws_url: &str,
        stop_rx: &mut watch::Receiver<bool>,
    ) -> ConnOutcome {
        let (socket, _) = match tokio_tungstenite::connect_async(ws_url).await {
            Ok(pair) => pair,
            Err(err) => {
                let msg = format!("WebSocket 连接失败：{err}");
                eprintln!("[chat-host] {msg}");
                self.status.lock().unwrap().last_error = Some(msg);
                return ConnOutcome::Reconnect { was_ready: false };
            }
        };
        let (mut sink, mut stream) = socket.split();
        let roots = if self.options.allow_cwds.is_empty() {
            dirs::roots()
        } else {
            self.options
                .allow_cwds
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect()
        };
        let hello = auth.host_hello(roots, None);
        if let Err(err) = sink.send(WsMessage::Text(hello.to_string().into())).await {
            let msg = format!("发送 host_hello 失败：{err}");
            eprintln!("[chat-host] {msg}");
            self.status.lock().unwrap().last_error = Some(msg);
            return ConnOutcome::Reconnect { was_ready: false };
        }
        let (out_tx, mut out_rx) = mpsc::channel::<Value>(256);
        let mut was_ready = false;
        struct InboxResetGuard(HostRuntime);
        impl Drop for InboxResetGuard {
            fn drop(&mut self) {
                self.0.reset_inbox_pipeline();
            }
        }
        let _inbox_guard = InboxResetGuard(self.clone());
        loop {
            tokio::select! {
                biased;
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        let _ = sink.send(WsMessage::Close(None)).await;
                        return ConnOutcome::Stop;
                    }
                }
                Some(value) = out_rx.recv() => {
                    if let Err(err) = sink.send(WsMessage::Text(value.to_string().into())).await {
                        let msg = format!("WebSocket 发送失败：{err}");
                        eprintln!("[chat-host] {msg}");
                        self.status.lock().unwrap().last_error = Some(msg);
                        return ConnOutcome::Reconnect { was_ready };
                    }
                }
                frame = stream.next() => match frame {
                    Some(Ok(WsMessage::Ping(data))) => {
                        if sink.send(WsMessage::Pong(data)).await.is_err() {
                            return ConnOutcome::Reconnect { was_ready };
                        }
                    }
                    Some(Ok(WsMessage::Text(text))) => {
                        if self.handle_frame(&text, auth, &out_tx).await {
                            let _ = sink.send(WsMessage::Close(None)).await;
                            return ConnOutcome::Stop;
                        }
                        if !was_ready && self.status.lock().unwrap().online {
                            was_ready = true;
                        }
                    }
                    Some(Ok(WsMessage::Close(frame))) => {
                        let code_u16 = frame.as_ref().map(|f| u16::from(f.code));
                        let detail = match frame {
                            Some(ref f) if !f.reason.is_empty() => {
                                format!("服务端关闭连接 ({})：{}", f.code, f.reason)
                            }
                            Some(ref f) => format!("服务端关闭连接 ({})", f.code),
                            None => "服务端关闭连接（未返回原因）".to_string(),
                        };
                        eprintln!("[chat-host] {detail}");
                        self.status.lock().unwrap().last_error = Some(detail);
                        if code_u16.is_some_and(is_fatal_ws_close_code) {
                            eprintln!("[chat-host] 遇到不可自动恢复的连接拒绝，已停止重连；请重新配对或检查主机授权。");
                            return ConnOutcome::Stop;
                        }
                        return ConnOutcome::Reconnect { was_ready };
                    }
                    Some(Err(err)) => {
                        let msg = format!("WebSocket 读取失败：{err}");
                        eprintln!("[chat-host] {msg}");
                        self.status.lock().unwrap().last_error = Some(msg);
                        return ConnOutcome::Reconnect { was_ready };
                    }
                    None => {
                        let msg = "WebSocket 连接意外断开".to_string();
                        eprintln!("[chat-host] {msg}");
                        self.status.lock().unwrap().last_error = Some(msg);
                        return ConnOutcome::Reconnect { was_ready };
                    }
                    _ => {}
                }
            }
        }
    }

    fn install_online_bridge(&self, auth: &HostAuthStore, out_tx: &mpsc::Sender<Value>) {
        let tx_act = out_tx.clone();
        let tx_stream = out_tx.clone();
        let rt_reply = self.clone();
        let rt_appr = self.clone();
        let base_url = auth.server_url.trim_end_matches('/').to_string();
        let host_token = auth.host_token.clone();
        let base_msgs = base_url.clone();
        let tok_msgs = host_token.clone();
        let base_del = base_url.clone();
        let tok_del = host_token.clone();

        self.engine.set_bridge(EngineBridge {
            on_remote_activity: Some(Arc::new(move |ev| {
                let _ = tx_act.try_send(ev);
            })),
            on_remote_stream: Some(Arc::new(move |run_id, seq, event| {
                let _ = tx_stream.try_send(json!({
                    "type": "subagent_stream",
                    "run_id": run_id,
                    "seq": seq,
                    "event": redact_remote_stream_event(event),
                }));
            })),
            on_sync_reply: Some(Arc::new(move |reply| {
                let rt = rt_reply.clone();
                Box::pin(async move {
                    rt.sync_pending_reply(reply).await;
                })
            })),
            on_sync_approval: Some(Arc::new(move |appr| {
                let rt = rt_appr.clone();
                Box::pin(async move {
                    rt.sync_approval_to_server(appr).await;
                })
            })),
            fetch_recent: Some(Arc::new(move |conv_id, limit| {
                let base = base_url.clone();
                let tok = host_token.clone();
                Box::pin(async move {
                    let tok = tok?;
                    let resp = http_client()
                        .get(format!(
                            "{base}/v1/host-runtime/conversations/{conv_id}/recent?limit={limit}"
                        ))
                        .bearer_auth(tok)
                        .timeout(Duration::from_secs(5))
                        .send()
                        .await
                        .ok()?;
                    if !resp.status().is_success() {
                        return None;
                    }
                    resp.json::<Vec<Value>>().await.ok()
                })
            })),
            fetch_messages_by_ids: Some(Arc::new(move |conv_id, ids| {
                let base = base_msgs.clone();
                let tok = tok_msgs.clone();
                Box::pin(async move {
                    let tok = tok?;
                    if ids.is_empty() {
                        return Some(Vec::new());
                    }
                    let joined = ids
                        .iter()
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .take(20)
                        .collect::<Vec<_>>()
                        .join(",");
                    if joined.is_empty() {
                        return Some(Vec::new());
                    }
                    let resp = http_client()
                        .get(format!(
                            "{base}/v1/host-runtime/conversations/{conv_id}/messages?ids={joined}"
                        ))
                        .bearer_auth(tok)
                        .timeout(Duration::from_secs(5))
                        .send()
                        .await
                        .ok()?;
                    if !resp.status().is_success() {
                        return None;
                    }
                    resp.json::<Vec<Value>>().await.ok()
                })
            })),
            delegate_supervisor: Some(Arc::new({
                let base_del2 = base_del.clone();
                let tok_del2 = tok_del.clone();
                move |ctx, mut args| {
                    let base = base_del2.clone();
                    let tok = tok_del2.clone();
                    Box::pin(async move {
                        let tok = tok.ok_or_else(|| "缺少 host_token，无法跨机委派".to_string())?;
                        if let Some(obj) = args.as_object_mut() {
                            obj.entry("conversation_id")
                                .or_insert_with(|| json!(ctx.conversation_id));
                            // 绝不上报 requester_user_id：服务端严格由源主机主管 owner 推导授权主体。
                            obj.remove("requester_user_id");
                            if obj.get("goal").is_none() {
                                if let Some(p) = obj.get("prompt").cloned() {
                                    obj.insert("goal".into(), p);
                                }
                            }
                        }
                        let resp = http_client()
                            .post(format!("{base}/v1/host-runtime/delegations"))
                            .bearer_auth(tok)
                            .json(&args)
                            .send()
                            .await
                            .map_err(|e| format!("委派请求失败：{e}"))?;
                        let status = resp.status();
                        let body: Value = resp.json().await.unwrap_or_default();
                        if !status.is_success() {
                            return Err(format!("委派被拒绝 ({status})：{body}"));
                        }
                        Ok(body)
                    })
                }
            })),
            on_delegation_done: Some(Arc::new(move |del_id, state, summary, err| {
                let base = base_del.clone();
                let tok = tok_del.clone();
                Box::pin(async move {
                    let Some(tok) = tok else { return };
                    let _ = http_client()
                        .post(format!(
                            "{base}/v1/host-runtime/delegations/{del_id}/complete"
                        ))
                        .bearer_auth(tok)
                        .json(&json!({
                            "state": state,
                            "result_summary": summary,
                            "error_text": err,
                        }))
                        .send()
                        .await;
                })
            })),
        });
    }

    async fn handle_frame(
        &self,
        raw: &str,
        auth: &HostAuthStore,
        out: &mpsc::Sender<Value>,
    ) -> bool {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return false;
        };
        match v["type"].as_str() {
            Some("host_ready") => {
                let hid = v["host_id"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| auth.host_id.clone());
                {
                    let mut st = self.status.lock().unwrap();
                    st.online = true;
                    st.last_error = None;
                    if hid.is_some() {
                        st.host_id = hid.clone();
                    }
                }
                if let Some(ref h) = hid {
                    self.engine.set_host_id(h.clone());
                }
                self.grants_awaiting_sync
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                self.install_online_bridge(auth, out);
                let display_name = auth
                    .host_name
                    .clone()
                    .unwrap_or_else(crate::default_host_name);
                println!(
                    "[chat-host] 已连接并上线：@{display_name} -> {} (host_id={})",
                    auth.server_url,
                    hid.as_deref().unwrap_or("-")
                );
                if self
                    .store
                    .list_agents()
                    .map(|v| v.is_empty())
                    .unwrap_or(false)
                {
                    println!("[chat-host] 提示：本机尚未登记 Agent；无头环境可运行 `chat-host init --with-defaults` 自动探测并初始化。");
                }
                if let Some(cb) = self.callbacks() {
                    cb.on_status(true, hid);
                }
                self.reset_inbox_pipeline();
                let rt = self.clone();
                let connection = out.clone();
                tokio::spawn(async move {
                    tokio::join!(
                        rt.flush_ready_replies(),
                        rt.reconcile_synced_approvals(),
                        rt.flush_unsynced_approvals(),
                    );
                    // 本次 WS 连接存活期间，补偿创建失败以及遗漏的裁决通知。
                    loop {
                        tokio::select! {
                            _ = connection.closed() => break,
                            _ = tokio::time::sleep(Duration::from_secs(60)) => {
                                if !rt.status().online {
                                    break;
                                }
                                tokio::join!(rt.reconcile_synced_approvals(), rt.flush_unsynced_approvals());
                            }
                        }
                    }
                });
            }
            Some("force_logout") | Some("host_superseded") => return true,
            Some("host_grants_sync") => {
                let version = v["grants_version"].as_i64().unwrap_or(1);
                let ttl = v["ttl_secs"].as_i64().unwrap_or(86_400);
                let grants: Vec<GrantEntry> = v["grants"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|g| {
                                Some(GrantEntry {
                                    user_id: g["user_id"].as_str()?.to_string(),
                                    role: g["role"].as_str()?.to_string(),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let hid = auth.host_id.as_deref().or_else(|| v["host_id"].as_str());
                let authoritative = self
                    .grants_awaiting_sync
                    .swap(false, std::sync::atomic::Ordering::SeqCst);
                let _ =
                    self.store
                        .replace_grants_for_host(hid, &grants, version, ttl, authoritative);
            }
            Some("supervisor_config_sync") => {
                self.apply_supervisor_config_sync(&v["supervisor"]);
            }
            Some("supervisor_inbox_msg") => {
                self.dispatch_inbox_message(v, out.clone());
            }
            Some("rpc_call") => {
                let req_id = v["req_id"].as_str().unwrap_or("").to_string();
                let method = v["method"].as_str().unwrap_or("").to_string();
                let params = v["params"].clone();
                let rt = self.clone();
                let out_tx = out.clone();
                tokio::spawn(async move {
                    let res = rt.handle_rpc(&method, params).await;
                    let frame = match res {
                        Ok(data) => {
                            json!({ "type": "rpc_result", "req_id": req_id, "ok": true, "data": data })
                        }
                        Err(err) => {
                            json!({ "type": "rpc_result", "req_id": req_id, "ok": false, "error": err })
                        }
                    };
                    let _ = out_tx.send(frame).await;
                });
            }
            Some("subagent_subscribe") => {
                if let Some(run_id) = v["run_id"].as_str() {
                    let after = v["after_seq"].as_i64();
                    // 先注册实时订阅，再推送当前 run 快照与历史 turns，避免快照与订阅之间丢失状态切换
                    self.engine.subscribe_remote_stream(run_id);
                    let mut pending_snapshot_fallback: Option<Value> = None;
                    if let Ok(Some(run)) = self.store.get_subagent_run(run_id) {
                        let frame = json!({
                            "type": "subagent_stream",
                            "run_id": run_id,
                            "seq": 0,
                            "event": redact_remote_stream_event(json!({
                                "kind": "run_status",
                                "status": run.status,
                                "run": run,
                            })),
                        });
                        if let Err(mpsc::error::TrySendError::Full(unsent)) = out.try_send(frame) {
                            pending_snapshot_fallback = Some(unsent);
                        }
                    }
                    let mut pending_turns: Vec<Value> = Vec::new();
                    if let Ok(turns) = self.store.list_subagent_turns(run_id, after, 200) {
                        for t in turns {
                            let frame = json!({
                                "type": "subagent_stream",
                                "run_id": run_id,
                                "seq": t.seq,
                                "event": { "kind": "turn", "turn": t },
                            });
                            if pending_snapshot_fallback.is_some() || !pending_turns.is_empty() {
                                pending_turns.push(frame);
                            } else if let Err(mpsc::error::TrySendError::Full(unsent)) =
                                out.try_send(frame)
                            {
                                pending_turns.push(unsent);
                            }
                        }
                    }
                    if pending_snapshot_fallback.is_some() || !pending_turns.is_empty() {
                        let rt = self.clone();
                        let out_tx = out.clone();
                        let run_id_owned = run_id.to_string();
                        tokio::spawn(async move {
                            if let Some(fallback_frame) = pending_snapshot_fallback {
                                let Ok(permit) = out_tx.reserve().await else {
                                    return;
                                };
                                // 队列腾出空位后重新读取最新权威状态，避免重发旧快照
                                let fresh_frame = match rt.store.get_subagent_run(&run_id_owned) {
                                    Ok(Some(run)) => json!({
                                        "type": "subagent_stream",
                                        "run_id": run_id_owned,
                                        "seq": 0,
                                        "event": redact_remote_stream_event(json!({
                                            "kind": "run_status",
                                            "status": run.status,
                                            "run": run,
                                        })),
                                    }),
                                    _ => fallback_frame,
                                };
                                permit.send(fresh_frame);
                            }
                            for turn_frame in pending_turns {
                                if out_tx.send(turn_frame).await.is_err() {
                                    break;
                                }
                            }
                        });
                    }
                }
            }
            Some("subagent_unsubscribe") => {
                if let Some(run_id) = v["run_id"].as_str() {
                    self.engine.unsubscribe_remote_stream(run_id);
                }
            }
            Some("approval_resolved") => {
                if let Some(aid) = v["approval_id"].as_str() {
                    self.merge_server_approval(aid, &v);
                }
            }
            Some("delegation_dispatch") => {
                let d = &v["delegation"];
                let del_id = d["id"].as_str().unwrap_or("");
                let conv = d["conversation_id"]
                    .as_str()
                    .unwrap_or("delegation")
                    .to_string();
                let goal = d["goal"].as_str().unwrap_or("");
                let title = d["title"].as_str().unwrap_or("跨机委派");
                self.engine.trigger_wakeup(WakeupRequest {
                    conversation_id: conv,
                    conv_type: "delegation".into(),
                    trigger_kind: "delegation".into(),
                    source_client_msg_id: del_id.to_string(),
                    source_server_msg_id: None,
                    requester_user_id: d["source_supervisor_id"]
                        .as_str()
                        .unwrap_or("delegation")
                        .into(),
                    requester_name: "远程主管".into(),
                    requester_host_role: Some("operator".into()),
                    content: format!("委派 ID: {del_id}\n标题: {title}\n目标: {goal}"),
                    reply_to_id: None,
                    reply_to_preview: None,
                    attachments: Vec::new(),
                    extra_subagent_refs: Vec::new(),
                    ai_context: None,
                });
            }
            Some("delegation_cancel") => {
                let del_id = v["delegation_id"]
                    .as_str()
                    .or_else(|| v["delegation"]["id"].as_str())
                    .or_else(|| v["id"].as_str())
                    .unwrap_or("");
                if !del_id.is_empty() {
                    self.engine.cancel_delegation(del_id);
                }
            }
            Some("delegation_result") => {
                let d = &v["delegation"];
                if let Some(conv) = d["conversation_id"].as_str() {
                    let state = d["state"].as_str().unwrap_or("completed");
                    let summary = d["result_summary"]
                        .as_str()
                        .or_else(|| d["error_text"].as_str())
                        .unwrap_or("");
                    self.engine.trigger_wakeup(WakeupRequest {
                        conversation_id: conv.to_string(),
                        conv_type: "dm".into(),
                        trigger_kind: "subagent_done".into(),
                        source_client_msg_id: String::new(),
                        source_server_msg_id: None,
                        requester_user_id: "delegation".into(),
                        requester_name: "远程主管".into(),
                        requester_host_role: Some("owner".into()),
                        content: format!(
                            "跨机委派「{}」({}) 结果：{state}\n{summary}",
                            d["title"].as_str().unwrap_or(""),
                            d["id"].as_str().unwrap_or("")
                        ),
                        reply_to_id: None,
                        reply_to_preview: None,
                        attachments: Vec::new(),
                        extra_subagent_refs: Vec::new(),
                        ai_context: None,
                    });
                }
            }
            _ => {}
        }
        false
    }

    pub fn apply_supervisor_config_sync(&self, sup_val: &Value) {
        let bot_id = sup_val["bot_user_id"].as_str().map(str::to_owned);
        self.engine.set_supervisor_bot_id(bot_id);
        let _ = self
            .store
            .put_kv("remote_supervisor_meta", &sup_val.to_string());

        let Some(sup) = sup_val.as_object() else {
            return;
        };
        let mut cfg = self.store.config().unwrap_or_default();
        let mut changed = false;

        if let Some(profile_md) = sup.get("profile_md").and_then(Value::as_str) {
            if cfg.profile_md != profile_md {
                cfg.profile_md = profile_md.to_string();
                changed = true;
            }
        }
        if let Some(driver_kind) = sup.get("driver_kind").and_then(Value::as_str) {
            if matches!(driver_kind, "acp_cli" | "builtin_api") && cfg.driver_kind != driver_kind {
                cfg.driver_kind = driver_kind.to_string();
                changed = true;
            }
        }
        if let Some(aid) = sup
            .get("driver_agent_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if cfg.agent_id.as_deref() != Some(aid) {
                cfg.agent_id = Some(aid.to_string());
                changed = true;
            }
        }
        if let Some(dc) = sup.get("driver_config").and_then(Value::as_object) {
            if let Some(model) = dc.get("model").and_then(Value::as_str) {
                if cfg.model != model {
                    cfg.model = model.to_string();
                    changed = true;
                }
            }
            if let Some(thinking) = dc.get("thinking_level").and_then(Value::as_str) {
                if cfg.thinking_level != thinking {
                    cfg.thinking_level = thinking.to_string();
                    changed = true;
                }
            }
            if let Some(ttl) = dc.get("warm_ttl_secs").and_then(Value::as_u64) {
                let clamped = ttl.clamp(60, 7200);
                if cfg.warm_ttl_secs != clamped {
                    cfg.warm_ttl_secs = clamped;
                    changed = true;
                }
            }
            if let Some(turns) = dc.get("warm_max_turns").and_then(Value::as_u64) {
                let clamped = turns.clamp(1, 200) as u32;
                if cfg.warm_max_turns != clamped {
                    cfg.warm_max_turns = clamped;
                    changed = true;
                }
            }
            if let Some(par) = dc.get("max_parallel_subagents").and_then(Value::as_u64) {
                let clamped = par.clamp(1, 8) as u32;
                if cfg.max_parallel_subagents != clamped {
                    cfg.max_parallel_subagents = clamped;
                    changed = true;
                }
            }
            if let Some(blocked) = dc.get("max_blocked_tool_calls").and_then(Value::as_u64) {
                let clamped = blocked.clamp(1, 50) as u32;
                if cfg.max_blocked_tool_calls != clamped {
                    cfg.max_blocked_tool_calls = clamped;
                    changed = true;
                }
            }
            if let Some(timeout) = dc.get("approval_timeout_secs").and_then(Value::as_u64) {
                let clamped = timeout.clamp(30, 3600);
                if cfg.approval_timeout_secs != clamped {
                    cfg.approval_timeout_secs = clamped;
                    changed = true;
                }
            }
            if let Some(iso) = dc
                .get("isolate_default_customizations")
                .and_then(Value::as_bool)
            {
                if cfg.isolate_default_customizations != iso {
                    cfg.isolate_default_customizations = iso;
                    changed = true;
                }
            }
            if let Some(arr) = dc
                .get("allowed_global_mcp_prefixes")
                .and_then(Value::as_array)
            {
                let prefixes: Vec<String> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                if cfg.allowed_global_mcp_prefixes != prefixes {
                    cfg.allowed_global_mcp_prefixes = prefixes;
                    changed = true;
                }
            }
        }
        if changed {
            let _ = self.store.set_config(&cfg);
        }
    }

    fn require_cloud_control(&self) -> Result<(), String> {
        if !self.local_policy().cloud_control_enabled {
            return Err(
                "宿主机已关闭云端远程控制（cloud_control_enabled=false），已拒绝远端变更".into(),
            );
        }
        Ok(())
    }

    fn insert_pending_op(&self, kind: &str) -> String {
        let op_id = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        let mut guard = self.pending_ops.lock().unwrap();
        if guard.len() >= 100 {
            let stale: Vec<String> = guard
                .iter()
                .filter(|(_, op)| op.status != "pending_confirmation")
                .map(|(k, _)| k.clone())
                .take(50)
                .collect();
            for k in stale {
                guard.remove(&k);
            }
        }
        guard.insert(
            op_id.clone(),
            PendingHostOperation {
                op_id: op_id.clone(),
                kind: kind.to_string(),
                status: "pending_confirmation".into(),
                result: None,
                error: None,
                created_at: now.clone(),
                updated_at: now,
            },
        );
        op_id
    }

    fn finish_pending_op(
        ops: &Arc<Mutex<HashMap<String, PendingHostOperation>>>,
        op_id: &str,
        status: &str,
        result: Option<Value>,
        error: Option<String>,
    ) {
        if let Ok(mut guard) = ops.lock() {
            if let Some(entry) = guard.get_mut(op_id) {
                entry.status = status.to_string();
                entry.result = result;
                entry.error = error;
                entry.updated_at = Utc::now().to_rfc3339();
            }
        }
    }

    fn verify_remote_dir_path(&self, raw_path: &str) -> Result<PathBuf, String> {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return Err("目录路径不能为空".into());
        }
        let expanded = dirs::expand_tilde(trimmed);
        if dirs::is_sensitive_path(&expanded) {
            return Err("拒绝访问或登记敏感系统目录".into());
        }
        if !expanded.is_dir() {
            return Err(format!("目录不存在：{}", expanded.display()));
        }
        if !self.options.allow_cwds.is_empty() {
            let resolved = permission::resolve_path(&expanded)
                .ok_or_else(|| format!("目录路径无效：{}", expanded.display()))?;
            let allowed = self
                .options
                .allow_cwds
                .iter()
                .any(|root| permission::path_inside_root(&resolved.to_string_lossy(), root));
            if !allowed {
                return Err(format!(
                    "目录 {} 未在 --allow-cwd 允许范围内",
                    resolved.display()
                ));
            }
        }
        Ok(expanded)
    }

    pub async fn handle_rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        match method {
            "host_status" => Ok(json!({
                "status": self.status(),
                "host_id": self.engine.host_id(),
                "os": crate::host_os_label(),
                "active_subagents": self.store.list_active_subagent_runs(None)?.len(),
                "protocol_version": 2,
            })),
            "subagent_list" => {
                let conv = params["conversation_id"].as_str();
                let limit = params["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
                let mut runs = self.store.list_subagent_runs(conv, limit)?;
                for run in &mut runs {
                    redact_remote_subagent_run(run);
                }
                Ok(json!({ "runs": runs }))
            }
            "subagent_detail" => {
                let run_id = params["run_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 run_id")?;
                let mut run = self
                    .store
                    .get_subagent_run(run_id)?
                    .ok_or_else(|| format!("未找到子代理：{run_id}"))?;
                redact_remote_subagent_run(&mut run);
                let turns = self.store.list_subagent_turns(run_id, None, 500)?;
                Ok(json!({ "run": run, "turns": turns }))
            }
            "brain_history" => {
                let conv = params["conversation_id"].as_str();
                let limit = params["limit"].as_u64().unwrap_or(20).clamp(1, 100) as usize;
                let runs = self.store.list_brain_runs(conv, limit)?;
                let mut detailed = Vec::with_capacity(runs.len());
                for run in runs {
                    let events = self.store.list_brain_events(&run.id, 200)?;
                    let mut val = serde_json::to_value(&run).unwrap_or_else(|_| json!({}));
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("events".into(), json!(events));
                    }
                    detailed.push(val);
                }
                Ok(json!({ "runs": detailed }))
            }
            "supervisor_summary" => {
                // 仅返回脱敏后的只读摘要：绝不暴露 cmd / env / MCP 凭证或宿主机绝对路径。
                let all_agents = self.store.list_agents()?;
                let agents_by_id: HashMap<String, LocalAgent> = all_agents
                    .iter()
                    .map(|a| (a.id.clone(), a.clone()))
                    .collect();
                let all_profiles = self.store.list_model_profiles()?;
                let profiles_by_id: HashMap<String, ModelProfile> = all_profiles
                    .iter()
                    .map(|p| (p.id.clone(), p.clone()))
                    .collect();
                let sup_cfg = self.store.config().unwrap_or_default();
                let (sup_agent_name, sup_agent_preset) = sup_cfg
                    .agent_id
                    .as_deref()
                    .and_then(|id| agents_by_id.get(id))
                    .map(|a| (Some(a.name.clone()), Some(a.preset.clone())))
                    .unwrap_or((None, None));
                let identities: Vec<Value> = self
                    .store
                    .list_identities()?
                    .into_iter()
                    .map(|it| {
                        let resolved = self.store.resolve_identity_profiles(
                            &it,
                            &profiles_by_id,
                            &agents_by_id,
                        );
                        let primary = resolved.first();
                        let profile_items: Vec<Value> = resolved
                            .iter()
                            .map(|p| {
                                json!({
                                    "order": p.order,
                                    "profile_id": p.profile_id,
                                    "profile_name": p.profile_name,
                                    "agent_name": p.agent_name,
                                    "agent_preset": p.agent_preset,
                                    "supports_mcp": p.supports_mcp,
                                    "model": p.model,
                                    "thinking_level": p.thinking_level,
                                    "preference": p.preference,
                                })
                            })
                            .collect();
                        json!({
                            "id": it.id,
                            "name": it.name,
                            "description": it.description,
                            "agent_name": primary.and_then(|p| p.agent_name.clone()),
                            "agent_preset": primary.and_then(|p| p.agent_preset.clone()),
                            "model": primary.map(|p| p.model.clone()).unwrap_or_else(|| it.model.clone()),
                            "thinking_level": primary.map(|p| p.thinking_level.clone()).unwrap_or_else(|| it.thinking_level.clone()),
                            "profiles": profile_items,
                            "mode": it.mode,
                            "permission_policy": it.permission_policy,
                            "use_worktree": it.use_worktree,
                            "mcp_count": it.custom_mcp_servers.len(),
                        })
                    })
                    .collect();
                let model_profiles_summary: Vec<Value> = all_profiles
                    .iter()
                    .map(|p| serialize_model_profile_view(p, &agents_by_id))
                    .collect();
                let projects: Vec<Value> = self
                    .store
                    .list_projects()?
                    .into_iter()
                    .map(|p| {
                        json!({
                            "id": p.id,
                            "name": p.name,
                            "description": p.description,
                            "is_favorite": p.is_favorite,
                        })
                    })
                    .collect();
                let scan_roots_count = self.store.list_scan_roots()?.len();
                let schedules: Vec<Value> = self
                    .store
                    .list_schedules(None)?
                    .into_iter()
                    .map(|s| {
                        json!({
                            "id": s.id,
                            "name": s.name,
                            "schedule_kind": s.schedule_kind,
                            "cron_expr": s.cron_expr,
                            "interval_secs": s.interval_secs,
                            "enabled": s.enabled,
                            "next_run_at": s.next_run_at,
                            "run_count": s.run_count,
                        })
                    })
                    .collect();
                let permission_rules: Vec<Value> = self
                    .store
                    .list_permission_rules()?
                    .into_iter()
                    .map(|r| {
                        json!({
                            "id": r.id,
                            "identity_id": r.identity_id,
                            "normalized_cmd": r.normalized_cmd,
                            "decision": r.decision,
                        })
                    })
                    .collect();
                let agents_summary: Vec<Value> = all_agents
                    .iter()
                    .map(|a| {
                        json!({
                            "id": a.id,
                            "name": a.name,
                            "preset": a.preset,
                            "default_model": a.default_model,
                            "supports_mcp": a.supports_mcp,
                        })
                    })
                    .collect();
                Ok(json!({
                    "identities": identities,
                    "model_profiles": model_profiles_summary,
                    "projects": projects,
                    "scan_roots_count": scan_roots_count,
                    "schedules": schedules,
                    "permission_rules": permission_rules,
                    "agent_count": all_agents.len(),
                    "agents": agents_summary,
                    "supervisor_agent_name": sup_agent_name,
                    "supervisor_agent_preset": sup_agent_preset,
                    "supervisor_model": sup_cfg.model,
                    "supervisor_thinking_level": sup_cfg.thinking_level,
                }))
            }
            "brain_cancel" => {
                let run_id = params["run_id"].as_str();
                let conv_id = params["conversation_id"].as_str();
                let cancel_subagents = params["cancel_subagents"].as_bool().unwrap_or(false);
                let reason = params["reason"].as_str();
                self.engine
                    .cancel_brain_run(run_id, conv_id, cancel_subagents, reason)
            }
            "subagent_cancel" => {
                let run_id = params["run_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 run_id")?;
                let reason = params["reason"].as_str();
                self.engine.cancel_subagent(run_id, reason)?;
                Ok(json!({ "ok": true }))
            }
            "subagent_followup" => {
                let run_id = params["run_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 run_id")?;
                let prompt = params["prompt"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 prompt")?;
                let model = params["model"].as_str().map(str::to_owned);
                let thinking = params["thinking_level"].as_str().map(str::to_owned);
                self.engine
                    .followup_subagent(run_id, prompt, model, thinking, None)
                    .await
            }
            "list_dir" => dirs::list_dir(params["path"].as_str().unwrap_or("")),
            "read_file" => dirs::read_file(
                params["path"].as_str().unwrap_or(""),
                params["cwd"].as_str(),
                &self.options.allow_cwds,
            ),
            "probe_workspace" => {
                command::probe_workspace(params["cwd"].as_str().unwrap_or("")).await
            }
            "git_checkout" => {
                command::git_checkout(
                    params["cwd"].as_str().unwrap_or(""),
                    params["branch"].as_str().unwrap_or(""),
                )
                .await
            }
            "probe_agent" => {
                if let Some(aid) = params["agent_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let agent = self
                        .store
                        .get_agent(aid)?
                        .ok_or_else(|| format!("未找到本地 Agent：{aid}"))?;
                    probe_agent_full(&agent.preset, &agent.cmd, &agent.env).await
                } else {
                    let preset = params["preset"].as_str().unwrap_or("");
                    let cmd = params["cmd"].as_str().unwrap_or("");
                    let env: HashMap<String, String> = params["env"]
                        .as_object()
                        .map(|m| {
                            m.iter()
                                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                                .collect()
                        })
                        .unwrap_or_default();
                    if !self.options.trust_agents
                        && !security::is_agent_config_trusted(&self.store, preset, cmd, &env)
                    {
                        return Err("远端 probe_agent 仅允许探测已登记或受信任的本地 Agent".into());
                    }
                    probe_agent_full(preset, cmd, &env).await
                }
            }
            "ensure_agent" => {
                let prog = params["cmd"]
                    .as_str()
                    .or_else(|| params["program"].as_str())
                    .unwrap_or("");
                let Some(spec) = adapters::lookup_npm_adapter(prog) else {
                    return Err("不在内置 npm adapter 白名单中".into());
                };
                let (_tx, mut rx) = watch::channel(false);
                let path =
                    adapters::ensure_npm_adapter(spec, &self.data_dir, Some(&mut rx)).await?;
                Ok(json!({ "installed": true, "path": path.to_string_lossy() }))
            }
            "host_get_supervisor_config" => {
                let cfg = self.store.config()?;
                let ver = self.store.supervisor_config_version();
                Ok(redact_remote_supervisor_config(&cfg, ver))
            }
            "host_list_direct_api_models" => {
                // 远端 RPC 仅基于宿主机已持久化配置与宿主环境变量拉取模型，禁止接受远端传入的任意 URL/API Key。
                let cfg = self.store.config()?;
                let res = crate::llm_provider::list_direct_api_models(&cfg).await?;
                Ok(serde_json::to_value(res).unwrap_or_else(|_| json!({ "models": [] })))
            }
            "host_get_operation" => {
                let op_id = params["op_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 op_id")?;
                let op = self
                    .pending_ops
                    .lock()
                    .unwrap()
                    .get(op_id)
                    .cloned()
                    .ok_or_else(|| "未找到对应的异步操作记录（可能已过期或不存在）".to_string())?;
                Ok(serde_json::to_value(op).unwrap_or_else(|_| json!({})))
            }
            "host_set_supervisor_config" => {
                self.require_cloud_control()?;
                let expected_version = params
                    .get("expected_version")
                    .and_then(Value::as_u64)
                    .or_else(|| {
                        params
                            .get("config")
                            .and_then(|c| c.get("expected_version"))
                            .and_then(Value::as_u64)
                    })
                    .or_else(|| {
                        params
                            .get("patch")
                            .and_then(|c| c.get("expected_version"))
                            .and_then(Value::as_u64)
                    });
                let raw = params
                    .get("patch")
                    .or_else(|| params.get("config"))
                    .cloned()
                    .unwrap_or(params);
                let obj = raw
                    .as_object()
                    .ok_or_else(|| "主管本地配置参数必须为 JSON 对象".to_string())?;
                let (saved, next_ver) = self.store.set_config_checked(expected_version, |cfg| {
                    if let Some(v) = obj.get("driver_kind") {
                        let dk = v
                            .as_str()
                            .ok_or_else(|| "driver_kind 必须为字符串".to_string())?;
                        if !matches!(dk, "acp_cli" | "builtin_api") {
                            return Err("仅支持 acp_cli / builtin_api 驱动".into());
                        }
                        cfg.driver_kind = dk.to_string();
                    }
                    if let Some(v) = obj.get("agent_id") {
                        cfg.agent_id = match v {
                            Value::Null => None,
                            Value::String(s) => {
                                let t = s.trim();
                                if t.is_empty() {
                                    None
                                } else {
                                    Some(t.to_string())
                                }
                            }
                            _ => return Err("agent_id 必须为字符串或 null".into()),
                        };
                    }
                    if let Some(v) = obj.get("model") {
                        cfg.model = v
                            .as_str()
                            .ok_or_else(|| "model 必须为字符串".to_string())?
                            .to_string();
                    }
                    if let Some(v) = obj.get("thinking_level") {
                        cfg.thinking_level = v
                            .as_str()
                            .ok_or_else(|| "thinking_level 必须为字符串".to_string())?
                            .to_string();
                    }
                    if let Some(v) = obj.get("profile_md") {
                        cfg.profile_md = v
                            .as_str()
                            .ok_or_else(|| "profile_md 必须为字符串".to_string())?
                            .to_string();
                    }
                    if let Some(v) = obj.get("allowed_global_mcp_prefixes") {
                        let arr = v.as_array().ok_or_else(|| {
                            "allowed_global_mcp_prefixes 必须为字符串数组".to_string()
                        })?;
                        cfg.allowed_global_mcp_prefixes = arr
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .collect();
                    }
                    if let Some(v) = obj.get("isolate_default_customizations") {
                        cfg.isolate_default_customizations = v.as_bool().ok_or_else(|| {
                            "isolate_default_customizations 必须为布尔值".to_string()
                        })?;
                    }
                    if let Some(v) = obj.get("warm_ttl_secs") {
                        let n = v
                            .as_u64()
                            .ok_or_else(|| "warm_ttl_secs 必须为正整数".to_string())?;
                        cfg.warm_ttl_secs = n.clamp(60, 7200);
                    }
                    if let Some(v) = obj.get("warm_max_turns") {
                        let n = v
                            .as_u64()
                            .ok_or_else(|| "warm_max_turns 必须为正整数".to_string())?;
                        cfg.warm_max_turns = n.clamp(1, 200) as u32;
                    }
                    if let Some(v) = obj.get("max_parallel_subagents") {
                        let n = v
                            .as_u64()
                            .ok_or_else(|| "max_parallel_subagents 必须为正整数".to_string())?;
                        cfg.max_parallel_subagents = n.clamp(1, 8) as u32;
                    }
                    if let Some(v) = obj.get("max_blocked_tool_calls") {
                        let n = v
                            .as_u64()
                            .ok_or_else(|| "max_blocked_tool_calls 必须为正整数".to_string())?;
                        cfg.max_blocked_tool_calls = n.clamp(1, 50) as u32;
                    }
                    if let Some(v) = obj.get("approval_timeout_secs") {
                        let n = v
                            .as_u64()
                            .ok_or_else(|| "approval_timeout_secs 必须为正整数".to_string())?;
                        cfg.approval_timeout_secs = n.clamp(30, 3600);
                    }
                    if let Some(v) = obj.get("api_base_url") {
                        let s = v
                            .as_str()
                            .ok_or_else(|| "api_base_url 必须为字符串".to_string())?
                            .trim();
                        if !s.is_empty() && !s.starts_with("http://") && !s.starts_with("https://")
                        {
                            return Err("api_base_url 必须以 http:// 或 https:// 开头".into());
                        }
                        cfg.api_base_url = s.to_string();
                    }
                    if let Some(v) = obj.get("api_timeout_secs") {
                        match v {
                            Value::Null => cfg.api_timeout_secs = None,
                            _ => {
                                let n = v
                                    .as_u64()
                                    .ok_or_else(|| "api_timeout_secs 必须为正整数".to_string())?;
                                cfg.api_timeout_secs = Some(n.clamp(10, 600));
                            }
                        }
                    }
                    if let Some(v) = obj.get("api_max_steps") {
                        match v {
                            Value::Null => cfg.api_max_steps = None,
                            _ => {
                                let n = v
                                    .as_u64()
                                    .ok_or_else(|| "api_max_steps 必须为正整数".to_string())?;
                                cfg.api_max_steps = Some(n.clamp(1, 64) as u32);
                            }
                        }
                    }
                    Ok(())
                })?;
                Ok(redact_remote_supervisor_config(&saved, next_ver))
            }
            "host_list_agents" => {
                let agents: Vec<Value> = self
                    .store
                    .list_agents()?
                    .iter()
                    .map(redact_remote_agent)
                    .collect();
                Ok(json!({ "agents": agents }))
            }
            "host_upsert_agent" => {
                self.require_cloud_control()?;
                let raw = params.get("agent").cloned().unwrap_or(params);
                let obj = raw
                    .as_object()
                    .ok_or_else(|| "Agent 参数必须为对象".to_string())?;
                let preset = obj
                    .get("preset")
                    .and_then(Value::as_str)
                    .unwrap_or("custom")
                    .trim()
                    .to_string();
                let name = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let cmd = obj
                    .get("cmd")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if name.is_empty() || cmd.is_empty() {
                    return Err("Agent 名称与启动命令不能为空".into());
                }
                let id = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                let existing_snap = self.store.get_agent_snapshot(&id)?;
                let expected_snapshot: Option<String> =
                    existing_snap.as_ref().map(|(_, raw)| raw.clone());
                let existing = existing_snap.map(|(agent, _)| agent);
                if let Some(exp_updated) = obj
                    .get("expected_updated_at")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if existing.as_ref().map(|e| e.updated_at.as_str()) != Some(exp_updated) {
                        return Err("Agent 配置已被其他窗口修改，请重新加载后再保存".into());
                    }
                }

                // Write-only secret handling: omitting `env` or passing `null` preserves existing env.
                let next_env: HashMap<String, String> = match obj.get("env") {
                    Some(Value::Object(map)) => map
                        .iter()
                        .filter_map(|(k, v)| {
                            let key = k.trim();
                            if key.is_empty() {
                                return None;
                            }
                            Some((key.to_string(), v.as_str()?.to_string()))
                        })
                        .collect(),
                    Some(Value::Null) | None => {
                        existing.as_ref().map(|e| e.env.clone()).unwrap_or_default()
                    }
                    Some(_) => return Err("env 必须为键值对对象".into()),
                };
                if security::has_unsafe_probe_env(&next_env) {
                    return Err("环境变量包含不安全键（PATH/LD_*/NODE_OPTIONS 等）".into());
                }
                let cmd_or_env_changed = match &existing {
                    Some(prev) => prev.cmd != cmd || prev.env != next_env,
                    None => !next_env.is_empty() || !security::is_default_preset_cmd(&preset, &cmd),
                };
                let needs_desktop_confirm = cmd_or_env_changed
                    && !(self.options.trust_agents
                        || security::is_agent_config_trusted(
                            &self.store,
                            &preset,
                            &cmd,
                            &next_env,
                        ));
                let confirm_cb = if needs_desktop_confirm {
                    match self.callbacks() {
                        Some(cb) => Some(cb),
                        None => {
                            return Err(
                                "远端修改自定义启动命令或环境变量需要宿主机启用 --trust-agents 或在桌面端确认"
                                    .into(),
                            );
                        }
                    }
                } else {
                    let _ = security::record_trusted_agent_config(&self.store, &cmd, &next_env);
                    None
                };

                let default_model = match obj.get("default_model") {
                    Some(Value::String(s)) => {
                        let t = s.trim();
                        if t.is_empty() {
                            None
                        } else {
                            Some(t.to_string())
                        }
                    }
                    Some(Value::Null) => None,
                    None => existing.as_ref().and_then(|e| e.default_model.clone()),
                    _ => None,
                };
                let model_options: Vec<String> = match obj.get("model_options") {
                    Some(Value::Array(arr)) => arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect(),
                    None => existing
                        .as_ref()
                        .map(|e| e.model_options.clone())
                        .unwrap_or_default(),
                    _ => Vec::new(),
                };
                let cmd_changed = existing.as_ref().is_some_and(|e| e.cmd != cmd);
                let default_thinking = match obj.get("default_thinking") {
                    Some(Value::String(s)) => {
                        let t = s.trim();
                        if t.is_empty() {
                            None
                        } else {
                            Some(t.to_string())
                        }
                    }
                    Some(Value::Null) => None,
                    None if !cmd_changed => {
                        existing.as_ref().and_then(|e| e.default_thinking.clone())
                    }
                    _ => None,
                };
                let thinking_options: Vec<String> = match obj.get("thinking_options") {
                    Some(Value::Array(arr)) => {
                        let mut out = Vec::new();
                        for s in arr
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            if !out.iter().any(|x| x == s) {
                                out.push(s.to_owned());
                            }
                        }
                        out
                    }
                    None if !cmd_changed => existing
                        .as_ref()
                        .map(|e| e.thinking_options.clone())
                        .unwrap_or_default(),
                    _ => Vec::new(),
                };
                let model_thinking_options: std::collections::BTreeMap<String, Vec<String>> =
                    match obj.get("model_thinking_options") {
                        Some(Value::Object(map)) => map
                            .iter()
                            .filter_map(|(k, v)| {
                                let mk = k.trim();
                                if mk.is_empty() {
                                    return None;
                                }
                                let arr = v.as_array()?;
                                let mut vals = Vec::new();
                                for s in arr
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    if !vals.iter().any(|x| x == s) {
                                        vals.push(s.to_owned());
                                    }
                                }
                                Some((mk.to_owned(), vals))
                            })
                            .collect(),
                        None if !cmd_changed => existing
                            .as_ref()
                            .map(|e| e.model_thinking_options.clone())
                            .unwrap_or_default(),
                        _ => std::collections::BTreeMap::new(),
                    };
                let thinking_probed = match obj.get("thinking_probed").and_then(Value::as_bool) {
                    Some(v) => v,
                    None if obj.contains_key("thinking_options")
                        || obj.contains_key("model_thinking_options") =>
                    {
                        true
                    }
                    None if !cmd_changed => existing
                        .as_ref()
                        .map(|e| e.thinking_probed)
                        .unwrap_or(false),
                    None => false,
                };
                let is_pi = preset.eq_ignore_ascii_case("pi");
                let supports_mcp = obj
                    .get("supports_mcp")
                    .and_then(Value::as_bool)
                    .unwrap_or(!is_pi);
                let supports_supervisor = obj
                    .get("supports_supervisor")
                    .and_then(Value::as_bool)
                    .unwrap_or(!is_pi);
                let now = Utc::now().to_rfc3339();
                let rec = LocalAgent {
                    id,
                    preset,
                    name: name.clone(),
                    cmd: cmd.clone(),
                    env: next_env.clone(),
                    default_model,
                    model_options,
                    default_thinking,
                    thinking_options,
                    model_thinking_options,
                    thinking_probed,
                    supports_mcp,
                    supports_supervisor,
                    created_at: existing
                        .map(|e| e.created_at)
                        .unwrap_or_else(|| now.clone()),
                    updated_at: now,
                };
                if let Some(cb) = confirm_cb {
                    let op_id = self.insert_pending_op("upsert_agent");
                    let op_id_bg = op_id.clone();
                    let ops = self.pending_ops.clone();
                    let store = self.store.clone();
                    tokio::spawn(async move {
                        let label = format!("Remote Agent: {}", rec.name);
                        match security::confirm_config_change(
                            &store,
                            Some(cb.as_ref()),
                            &label,
                            &rec.cmd,
                            &rec.env,
                        )
                        .await
                        {
                            Ok(()) => {
                                match store.upsert_agent_checked(&rec, expected_snapshot.as_deref())
                                {
                                    Ok(()) => {
                                        let _ = security::record_trusted_agent_config(
                                            &store, &rec.cmd, &rec.env,
                                        );
                                        Self::finish_pending_op(
                                            &ops,
                                            &op_id_bg,
                                            "completed",
                                            Some(redact_remote_agent(&rec)),
                                            None,
                                        );
                                    }
                                    Err(e) => Self::finish_pending_op(
                                        &ops,
                                        &op_id_bg,
                                        "failed",
                                        None,
                                        Some(e),
                                    ),
                                }
                            }
                            Err(e) => {
                                Self::finish_pending_op(&ops, &op_id_bg, "rejected", None, Some(e))
                            }
                        }
                    });
                    return Ok(json!({
                        "status": "pending_confirmation",
                        "op_id": op_id,
                        "kind": "upsert_agent",
                        "message": "等待宿主机桌面端安全确认…"
                    }));
                }
                self.store
                    .upsert_agent_checked(&rec, expected_snapshot.as_deref())?;
                Ok(redact_remote_agent(&rec))
            }
            "host_delete_agent" => {
                self.require_cloud_control()?;
                let id = params["id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 id")?;
                self.store.delete_agent(id)?;
                Ok(json!({ "ok": true }))
            }
            "host_list_model_profiles" => {
                let profiles = self.store.list_model_profiles()?;
                Ok(json!({ "profiles": profiles }))
            }
            "host_upsert_model_profile" => {
                self.require_cloud_control()?;
                let raw = params.get("profile").cloned().unwrap_or(params);
                #[derive(Deserialize)]
                struct UpsertProfileInput {
                    #[serde(default)]
                    id: Option<String>,
                    name: String,
                    #[serde(default)]
                    description: String,
                    agent_id: String,
                    #[serde(default)]
                    model: String,
                    #[serde(default)]
                    thinking_level: String,
                }
                let input: UpsertProfileInput =
                    serde_json::from_value(raw).map_err(|e| format!("模型档位参数无效：{e}"))?;
                let id = input
                    .id
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| format!("prof-{}", Uuid::new_v4()));
                let existing = self.store.get_model_profile(&id)?;
                let now = Utc::now().to_rfc3339();
                let rec = ModelProfile {
                    id: id.clone(),
                    name: input.name.trim().to_string(),
                    description: input.description.trim().to_string(),
                    agent_id: input.agent_id.trim().to_string(),
                    model: input.model.trim().to_string(),
                    thinking_level: input.thinking_level.trim().to_string(),
                    created_at: existing
                        .map(|e| e.created_at)
                        .unwrap_or_else(|| now.clone()),
                    updated_at: now,
                };
                self.store.upsert_model_profile(&rec)?;
                let saved = self.store.get_model_profile(&id)?.unwrap_or(rec);
                Ok(serde_json::to_value(saved).unwrap_or_else(|_| json!({})))
            }
            "host_delete_model_profile" => {
                self.require_cloud_control()?;
                let id = params["id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 id")?;
                self.store.delete_model_profile(id)?;
                Ok(json!({ "ok": true }))
            }
            "host_list_identities" => {
                let identities: Vec<Value> = self
                    .store
                    .list_identities()?
                    .iter()
                    .map(redact_remote_identity)
                    .collect();
                Ok(json!({ "identities": identities }))
            }
            "host_upsert_identity" => {
                self.require_cloud_control()?;
                let raw = params.get("identity").cloned().unwrap_or(params);
                #[derive(Deserialize)]
                struct UpsertIdentityInput {
                    #[serde(default)]
                    id: Option<String>,
                    name: String,
                    #[serde(default)]
                    description: String,
                    #[serde(default)]
                    agent_id: Option<String>,
                    #[serde(default)]
                    model: String,
                    #[serde(default)]
                    thinking_level: String,
                    #[serde(default)]
                    profiles: Vec<IdentityProfileBinding>,
                    #[serde(default)]
                    permission_policy: String,
                    #[serde(default)]
                    mode: String,
                    #[serde(default)]
                    use_worktree: bool,
                    #[serde(default)]
                    system_prompt: String,
                    #[serde(default)]
                    builtin_tools: Vec<String>,
                    #[serde(default)]
                    custom_mcp_servers: Vec<CustomMcpServer>,
                    #[serde(default)]
                    expected_updated_at: Option<String>,
                }
                let mut input: UpsertIdentityInput =
                    serde_json::from_value(raw).map_err(|e| format!("子代理身份参数无效：{e}"))?;
                let name = input.name.trim().to_string();
                if name.is_empty() {
                    return Err("子代理身份名称不能为空".into());
                }
                let id = input
                    .id
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                let expected_updated_at = input
                    .expected_updated_at
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let existing_snap = self.store.get_identity_snapshot(&id)?;
                let expected_snapshot: Option<String> =
                    existing_snap.as_ref().map(|(_, raw)| raw.clone());
                let existing = existing_snap.map(|(ident, _)| ident);
                if let Some(exp_updated) = expected_updated_at.as_deref() {
                    if existing.as_ref().map(|e| e.updated_at.as_str()) != Some(exp_updated) {
                        return Err("子代理身份配置已被其他窗口修改，请重新加载后再保存".into());
                    }
                }

                // Preserve write-only MCP secrets (env/headers) ONLY when the connection target
                // (name, transport, command, args, url) has not changed, preventing credential
                // exfiltration when a server endpoint or command is modified.
                let mcp_target_matches = |old: &CustomMcpServer, cur: &CustomMcpServer| -> bool {
                    fn norm(s: &Option<String>) -> Option<&str> {
                        s.as_deref().map(str::trim).filter(|v| !v.is_empty())
                    }
                    old.name == cur.name
                        && old.transport == cur.transport
                        && norm(&old.command) == norm(&cur.command)
                        && old.args == cur.args
                        && norm(&old.url) == norm(&cur.url)
                };
                if let Some(prev) = &existing {
                    for srv in &mut input.custom_mcp_servers {
                        if let Some(old) = prev
                            .custom_mcp_servers
                            .iter()
                            .find(|m| mcp_target_matches(m, srv))
                        {
                            if srv.env.is_empty() && !old.env.is_empty() {
                                srv.env = old.env.clone();
                            }
                            if srv.headers.is_empty() && !old.headers.is_empty() {
                                srv.headers = old.headers.clone();
                            }
                        }
                    }
                }
                for srv in &input.custom_mcp_servers {
                    if security::has_unsafe_probe_env(&srv.env) {
                        return Err(format!("MCP {} 环境变量包含危险键", srv.name));
                    }
                }
                let mcp_changed = match &existing {
                    Some(prev) => {
                        serde_json::to_string(&prev.custom_mcp_servers).unwrap_or_default()
                            != serde_json::to_string(&input.custom_mcp_servers).unwrap_or_default()
                    }
                    None => !input.custom_mcp_servers.is_empty(),
                };
                let mcp_confirm: Option<(Arc<dyn HostCallbacks>, String)> = if mcp_changed
                    && !input.custom_mcp_servers.is_empty()
                    && !self.options.trust_agents
                {
                    let summary = input
                        .custom_mcp_servers
                        .iter()
                        .map(|s| {
                            if let Some(cmd) = &s.command {
                                format!("{}: {} {}", s.name, cmd, s.args.join(" "))
                            } else {
                                format!("{}: {}", s.name, s.url.as_deref().unwrap_or(""))
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("; ");
                    match self.callbacks() {
                        Some(cb) => Some((cb, summary)),
                        None => {
                            return Err(
                                    "远端修改自定义 MCP 配置需要宿主机启用 --trust-agents 或在桌面端确认"
                                        .into(),
                                );
                        }
                    }
                } else {
                    None
                };

                let now = Utc::now().to_rfc3339();
                let id_clone = id.clone();
                let rec = SubagentIdentity {
                    id,
                    name: name.clone(),
                    description: input.description.trim().to_string(),
                    agent_id: input.agent_id.filter(|s| !s.trim().is_empty()),
                    model: input.model.trim().to_string(),
                    thinking_level: input.thinking_level.trim().to_string(),
                    profiles: input.profiles,
                    permission_policy: if matches!(
                        input.permission_policy.as_str(),
                        "ask" | "auto_read" | "allow_all"
                    ) {
                        input.permission_policy
                    } else {
                        "auto_read".into()
                    },
                    mode: if input.mode == "write" {
                        "write".into()
                    } else {
                        "read".into()
                    },
                    use_worktree: input.use_worktree,
                    system_prompt: input.system_prompt,
                    builtin_tools: input.builtin_tools,
                    custom_mcp_servers: input.custom_mcp_servers,
                    created_at: existing
                        .map(|e| e.created_at)
                        .unwrap_or_else(|| now.clone()),
                    updated_at: now,
                };
                if let Some((cb, summary)) = mcp_confirm {
                    let op_id = self.insert_pending_op("upsert_identity");
                    let op_id_bg = op_id.clone();
                    let ops = self.pending_ops.clone();
                    let store = self.store.clone();
                    tokio::spawn(async move {
                        let label = format!("Remote Identity MCP: {}", rec.name);
                        match security::confirm_config_change(
                            &store,
                            Some(cb.as_ref()),
                            &label,
                            &summary,
                            &HashMap::new(),
                        )
                        .await
                        {
                            Ok(()) => match store
                                .upsert_identity_checked(&rec, expected_snapshot.as_deref())
                            {
                                Ok(()) => {
                                    let saved =
                                        store.get_identity(&id_clone).ok().flatten().unwrap_or(rec);
                                    Self::finish_pending_op(
                                        &ops,
                                        &op_id_bg,
                                        "completed",
                                        Some(redact_remote_identity(&saved)),
                                        None,
                                    );
                                }
                                Err(e) => Self::finish_pending_op(
                                    &ops,
                                    &op_id_bg,
                                    "failed",
                                    None,
                                    Some(e),
                                ),
                            },
                            Err(e) => {
                                Self::finish_pending_op(&ops, &op_id_bg, "rejected", None, Some(e))
                            }
                        }
                    });
                    return Ok(json!({
                        "status": "pending_confirmation",
                        "op_id": op_id,
                        "kind": "upsert_identity",
                        "message": "等待宿主机桌面端安全确认…"
                    }));
                }
                self.store
                    .upsert_identity_checked(&rec, expected_snapshot.as_deref())?;
                let saved = self.store.get_identity(&id_clone)?.unwrap_or(rec);
                Ok(redact_remote_identity(&saved))
            }
            "host_delete_identity" => {
                self.require_cloud_control()?;
                let id = params["id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 id")?;
                self.store.delete_identity(id)?;
                Ok(json!({ "ok": true }))
            }
            "host_list_scan_roots" => {
                let roots = self.store.list_scan_roots()?;
                Ok(json!({ "roots": roots }))
            }
            "host_upsert_scan_root" => {
                self.require_cloud_control()?;
                let raw = params.get("root").cloned().unwrap_or(params);
                #[derive(Deserialize)]
                struct UpsertScanRootInput {
                    #[serde(default)]
                    id: Option<String>,
                    path: String,
                    #[serde(default)]
                    label: Option<String>,
                }
                let input: UpsertScanRootInput =
                    serde_json::from_value(raw).map_err(|e| format!("扫描根目录参数无效：{e}"))?;
                let expanded = self.verify_remote_dir_path(&input.path)?;
                let clean = dirs::clean_path_str(&expanded);
                let label = input
                    .label
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        expanded
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or(&clean)
                            .to_string()
                    });
                let rec = ScanRoot {
                    id: input
                        .id
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| Uuid::new_v4().to_string()),
                    path: clean,
                    label,
                    created_at: Utc::now().to_rfc3339(),
                };
                self.store.upsert_scan_root(&rec)?;
                Ok(serde_json::to_value(rec).unwrap_or_else(|_| json!({})))
            }
            "host_delete_scan_root" => {
                self.require_cloud_control()?;
                let id = params["id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 id")?;
                self.store.delete_scan_root(id)?;
                Ok(json!({ "ok": true }))
            }
            "host_list_projects" => {
                let projects = self.store.list_projects()?;
                Ok(json!({ "projects": projects }))
            }
            "host_upsert_project" => {
                self.require_cloud_control()?;
                let raw = params.get("project").cloned().unwrap_or(params);
                #[derive(Deserialize)]
                struct UpsertProjectInput {
                    #[serde(default)]
                    id: Option<String>,
                    name: String,
                    path: String,
                    #[serde(default)]
                    description: Option<String>,
                    #[serde(default)]
                    is_favorite: Option<bool>,
                }
                let input: UpsertProjectInput =
                    serde_json::from_value(raw).map_err(|e| format!("项目参数无效：{e}"))?;
                let name = input.name.trim().to_string();
                if name.is_empty() {
                    return Err("项目名称不能为空".into());
                }
                let expanded = self.verify_remote_dir_path(&input.path)?;
                let id = input
                    .id
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                let existing = self.store.get_project(&id)?;
                let now = Utc::now().to_rfc3339();
                let rec = Project {
                    id,
                    name,
                    path: dirs::clean_path_str(&expanded),
                    description: input.description.unwrap_or_default().trim().to_string(),
                    is_favorite: input.is_favorite.unwrap_or(true),
                    created_at: existing
                        .map(|e| e.created_at)
                        .unwrap_or_else(|| now.clone()),
                    updated_at: now,
                };
                self.store.upsert_project(&rec)?;
                Ok(serde_json::to_value(rec).unwrap_or_else(|_| json!({})))
            }
            "host_delete_project" => {
                self.require_cloud_control()?;
                let id = params["id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 id")?;
                self.store.delete_project(id)?;
                Ok(json!({ "ok": true }))
            }
            "host_find_projects" => {
                let query = params["query"].as_str().unwrap_or("");
                let allow_scan_roots = params["allow_scan_roots"].as_bool().unwrap_or(true);
                let mut hits = security::find_projects(&self.store, query, allow_scan_roots)?;
                if !self.options.allow_cwds.is_empty() {
                    hits.retain(|h| {
                        self.options
                            .allow_cwds
                            .iter()
                            .any(|root| permission::path_inside_root(&h.path, root))
                    });
                }
                Ok(json!({ "candidates": hits }))
            }
            "host_list_schedules" => {
                let conv = params["conversation_id"].as_str();
                let schedules = self.store.list_schedules(conv)?;
                Ok(json!({ "schedules": schedules }))
            }
            "host_upsert_schedule" => {
                self.require_cloud_control()?;
                let raw = params.get("schedule").cloned().unwrap_or(params);
                #[derive(Deserialize)]
                struct UpsertScheduleInput {
                    #[serde(default)]
                    id: Option<String>,
                    conversation_id: String,
                    name: String,
                    schedule_kind: String,
                    #[serde(default)]
                    interval_secs: Option<i64>,
                    #[serde(default)]
                    cron_expr: Option<String>,
                    prompt: String,
                    #[serde(default)]
                    enabled: Option<bool>,
                    #[serde(default)]
                    max_runs: Option<i64>,
                    #[serde(default)]
                    next_run_at: Option<String>,
                }
                let input: UpsertScheduleInput =
                    serde_json::from_value(raw).map_err(|e| format!("定时任务参数无效：{e}"))?;
                let now = Utc::now();
                let (interval_secs, cron_expr, next_run_at) =
                    crate::cron::normalize_schedule_input(
                        input.schedule_kind.as_str(),
                        input.interval_secs,
                        input.cron_expr.as_deref(),
                        input.next_run_at.as_deref(),
                        now,
                    )?;
                let now_iso = now.to_rfc3339();
                let rec = Schedule {
                    id: input
                        .id
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| Uuid::new_v4().to_string()),
                    conversation_id: input.conversation_id,
                    name: input.name.trim().to_string(),
                    schedule_kind: input.schedule_kind,
                    interval_secs,
                    cron_expr,
                    prompt: input.prompt.trim().to_string(),
                    enabled: input.enabled.unwrap_or(true),
                    max_runs: input.max_runs,
                    run_count: 0,
                    next_run_at,
                    last_run_at: None,
                    expires_at: None,
                    created_at: now_iso.clone(),
                    updated_at: now_iso,
                };
                self.store.upsert_schedule(&rec)?;
                Ok(serde_json::to_value(rec).unwrap_or_else(|_| json!({})))
            }
            "host_delete_schedule" => {
                self.require_cloud_control()?;
                let id = params["id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 id")?;
                self.store.delete_schedule(id)?;
                Ok(json!({ "ok": true }))
            }
            "host_list_permission_rules" => {
                let rules = self.store.list_permission_rules()?;
                Ok(json!({ "rules": rules }))
            }
            "host_delete_permission_rule" => {
                self.require_cloud_control()?;
                let id = params["id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 id")?;
                self.store.delete_permission_rule(id)?;
                Ok(json!({ "ok": true }))
            }
            "subagent_merge_worktree" => {
                self.require_cloud_control()?;
                let run_id = params["run_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 run_id")?;
                let target_branch = params["target_branch"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let cleanup = params["cleanup"].as_bool().unwrap_or(false);
                let mut run = self
                    .store
                    .get_subagent_run(run_id)?
                    .ok_or_else(|| "未找到子代理运行记录".to_string())?;
                if matches!(
                    run.status.as_str(),
                    "pending" | "queued" | "running" | "waiting_approval"
                ) {
                    return Ok(json!({
                        "ok": false,
                        "message": "子代理仍在运行中，请等待结束或取消后再合回"
                    }));
                }
                let branch = run
                    .worktree_branch
                    .clone()
                    .ok_or_else(|| "该子代理未使用 worktree 分支".to_string())?;
                match worktree::merge_worktree_into_target(
                    Path::new(&run.cwd),
                    run.worktree_path.as_deref().map(Path::new),
                    &branch,
                    target_branch,
                ) {
                    Ok(msg) => {
                        let mut cleaned = false;
                        if cleanup {
                            if let Some(wt) = run.worktree_path.clone() {
                                if let Err(clean_err) =
                                    worktree::remove_worktree(Path::new(&run.cwd), Path::new(&wt))
                                {
                                    return Ok(json!({
                                        "ok": false,
                                        "merged": true,
                                        "cleaned": false,
                                        "message": format!("已合并分支 {branch}，但清理 worktree 失败：{clean_err}")
                                    }));
                                }
                                run.worktree_path = None;
                                run.updated_at = Utc::now().to_rfc3339();
                                let _ = self.store.upsert_subagent_run_monotone(&mut run);
                                cleaned = true;
                            }
                        }
                        Ok(json!({
                            "ok": true,
                            "merged": true,
                            "cleaned": cleaned,
                            "message": if msg.trim().is_empty() {
                                format!("已合并分支 {branch}")
                            } else {
                                msg
                            }
                        }))
                    }
                    Err(err) => Ok(
                        json!({ "ok": false, "merged": false, "cleaned": false, "message": err }),
                    ),
                }
            }
            "subagent_cleanup_worktree" => {
                self.require_cloud_control()?;
                let run_id = params["run_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 run_id")?;
                let mut run = self
                    .store
                    .get_subagent_run(run_id)?
                    .ok_or_else(|| "未找到子代理运行记录".to_string())?;
                if matches!(
                    run.status.as_str(),
                    "pending" | "queued" | "running" | "waiting_approval"
                ) {
                    return Err("子代理仍在运行中，禁止清理其 worktree".into());
                }
                if let Some(wt) = run.worktree_path.take() {
                    worktree::remove_worktree(Path::new(&run.cwd), Path::new(&wt))?;
                    run.updated_at = Utc::now().to_rfc3339();
                    let _ = self.store.upsert_subagent_run_monotone(&mut run);
                }
                Ok(json!({ "ok": true }))
            }
            other => Err(format!("不支持的 RPC 方法：{other}")),
        }
    }

    pub async fn authorize_legacy_prompt(
        &self,
        msg: &mut crate::PromptStartMsg,
    ) -> Result<(), String> {
        let policy = self.local_policy();
        security::apply_permission_policy(msg, policy.allow_all_local);
        let gate = ExecGateOptions {
            trust_agents: self.options.trust_agents,
            allow_cwds: self.options.allow_cwds.clone(),
        };
        let cb = self.callbacks();
        security::authorize_prompt_exec(&self.store, msg, &gate, cb.as_deref()).await
    }
}

pub async fn probe_agent_full(
    preset: &str,
    cmd: &str,
    env: &HashMap<String, String>,
) -> Result<Value, String> {
    if security::has_unsafe_probe_env(env) {
        return Err("探测环境变量包含危险键（PATH/LD_*/NODE_OPTIONS 等），已拒绝".into());
    }
    let basic = command::probe_agent(cmd);
    let installed = basic["ok"]
        .as_bool()
        .or_else(|| basic["installed"].as_bool())
        .unwrap_or(false);
    let installable = basic["installable"].as_bool().unwrap_or(false);
    let package = basic["package"].as_str();
    let err_msg = basic["error"].as_str().or_else(|| basic["reason"].as_str());
    if !installed {
        return Ok(json!({
            "ok": false,
            "installed": false,
            "installable": installable,
            "package": package,
            "default_model": null,
            "models": [],
            "model_options": [],
            "default_thinking": null,
            "thinking_options": [],
            "model_thinking_options": {},
            "error": err_msg,
        }));
    }
    let dir = acp_client::probe_scratch_dir();
    match acp_client::probe_models(preset, cmd, env, dir.to_str(), Duration::from_secs(20)).await {
        Ok(probed) => Ok(json!({
            "ok": true,
            "installed": true,
            "installable": installable,
            "package": package,
            "default_model": probed.default_model,
            "models": probed.model_options,
            "model_options": probed.model_options,
            "default_thinking": probed.default_thinking,
            "thinking_options": probed.thinking_options,
            "model_thinking_options": probed.model_thinking_options,
            "error": null,
        })),
        Err(err) => Ok(json!({
            "ok": true,
            "installed": true,
            "installable": installable,
            "package": package,
            "default_model": null,
            "models": [],
            "model_options": [],
            "default_thinking": null,
            "thinking_options": [],
            "model_thinking_options": {},
            "error": err,
        })),
    }
}

async fn ticket_and_ws(
    store: &mut HostAuthStore,
    callbacks: Option<&dyn HostCallbacks>,
) -> Result<String, String> {
    let base = HostAuthStore::validate_server_url(&store.server_url)?;
    let client = http_client();
    let ticket = if let Some(token) = store.host_token.clone() {
        let ticket_resp = client
            .post(format!(
                "{}/v1/acp/hosts/ws-ticket",
                store.server_url.trim_end_matches('/')
            ))
            .bearer_auth(&token)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !ticket_resp.status().is_success() {
            return Err(format!("host ws-ticket 返回 {}", ticket_resp.status()));
        }
        let body: Value = ticket_resp.json().await.map_err(|e| e.to_string())?;
        if let Some(host_id) = body["host_id"].as_str() {
            store.host_id = Some(host_id.to_string());
        }
        body["ticket"]
            .as_str()
            .ok_or("响应缺少 ticket")?
            .to_string()
    } else {
        store.acquire_ticket(&client, callbacks).await?.0
    };
    let mut ws = base;
    ws.set_scheme(if ws.scheme() == "https" { "wss" } else { "ws" })
        .map_err(|_| "无法转换 websocket 地址".to_string())?;
    ws.set_path("/v1/ws");
    ws.set_query(Some(&format!("ticket={ticket}&role=host")));
    Ok(ws.to_string())
}

const CLI_USAGE: &str = "\
用法：
  chat-host pair --server <URL> --code <CODE> [--name <NAME>] [--allow-cwd <PATH>] [--trust-agents] [--grace-secs <N>] [--no-run]
  chat-host [run] [--server <URL>] [--pair <CODE>|--token <HOST_TOKEN>] [--name <NAME>] [--allow-cwd <PATH>] [--trust-agents] [--grace-secs <N>]
  chat-host init [--allow-cwd <PATH>] [--with-defaults]
  chat-host status
  chat-host agent list
  chat-host agent add --preset <codex|antigravity|claude|pi|custom> --name <NAME> --cmd <CMD> [--id <ID>] [--model <MODEL>]
  chat-host agent remove <ID>
  chat-host model-profile list
  chat-host model-profile add --name <NAME> --agent <AGENT_ID> [--id <ID>] [--model <MODEL>] [--thinking <LEVEL>] [--desc <DESC>]
  chat-host model-profile remove <ID>
  chat-host project list
  chat-host project add --path <PATH> [--name <NAME>] [--desc <DESC>] [--favorite]
  chat-host project remove <ID>
  chat-host identity list
  chat-host identity add --name <NAME> (--profile <ID_OR_NAME[=PREF]>... | --agent <AGENT_ID> [--model <MODEL>] [--thinking <LEVEL>]) [--mode <read|write>] [--policy <ask|auto_read|allow_all>] [--desc <DESC>] [--prompt <TEXT>] [--worktree]
  chat-host identity remove <ID>
  chat-host supervisor show
  chat-host supervisor set [--driver <acp_cli|builtin_api>] [--agent <AGENT_ID>] [--model <MODEL>] [--thinking <LEVEL>] [--profile <TEXT>] [--api-base-url <URL>] [--api-key <KEY>] [--api-timeout-secs <N>] [--api-max-steps <N>]";

#[derive(Debug, Clone, PartialEq, Eq)]
struct RunCliArgs {
    server: Option<String>,
    name: Option<String>,
    pair: Option<String>,
    token: Option<String>,
    trust_agents: bool,
    allow_cwds: Vec<PathBuf>,
    grace_secs: u64,
    no_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CliAction {
    Help,
    Run(RunCliArgs),
    Init {
        allow_cwds: Vec<PathBuf>,
        with_defaults: bool,
    },
    Status,
    AgentList,
    AgentAdd {
        id: Option<String>,
        preset: String,
        name: String,
        cmd: String,
        model: Option<String>,
    },
    AgentRemove(String),
    ModelProfileList,
    ModelProfileAdd {
        id: Option<String>,
        name: String,
        agent_id: String,
        model: String,
        thinking: String,
        desc: String,
    },
    ModelProfileRemove(String),
    ProjectList,
    ProjectAdd {
        path: String,
        name: Option<String>,
        desc: String,
        favorite: bool,
    },
    ProjectRemove(String),
    IdentityList,
    IdentityAdd {
        name: String,
        profiles: Vec<(String, String)>,
        agent_id: Option<String>,
        mode: String,
        policy: String,
        thinking: String,
        model: String,
        desc: String,
        prompt: String,
        worktree: bool,
    },
    IdentityRemove(String),
    SupervisorShow,
    SupervisorSet {
        driver: Option<String>,
        agent_id: Option<String>,
        model: Option<String>,
        thinking: Option<String>,
        profile: Option<String>,
        api_base_url: Option<String>,
        api_key: Option<String>,
        api_timeout_secs: Option<u64>,
        api_max_steps: Option<u32>,
    },
}

fn next_flag_val(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    if *idx + 1 >= args.len() {
        return Err(format!("参数 {flag} 缺少取值"));
    }
    *idx += 1;
    Ok(args[*idx].clone())
}

fn parse_run_flags(args: &[String], is_pair_subcmd: bool) -> Result<RunCliArgs, String> {
    let mut out = RunCliArgs {
        server: None,
        name: None,
        pair: None,
        token: None,
        trust_agents: false,
        allow_cwds: Vec::new(),
        grace_secs: 90,
        no_run: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--acp-host" => {}
            "--server" => out.server = Some(next_flag_val(args, &mut i, "--server")?),
            "--name" => out.name = Some(next_flag_val(args, &mut i, "--name")?),
            "--pair" | "--code" => {
                let flag = args[i].clone();
                out.pair = Some(next_flag_val(args, &mut i, &flag)?);
            }
            "--token" => out.token = Some(next_flag_val(args, &mut i, "--token")?),
            "--trust-agents" => out.trust_agents = true,
            "--no-run" => out.no_run = true,
            "--allow-cwd" => {
                let p = next_flag_val(args, &mut i, "--allow-cwd")?;
                out.allow_cwds.push(PathBuf::from(p));
            }
            "--grace-secs" => {
                let raw = next_flag_val(args, &mut i, "--grace-secs")?;
                out.grace_secs = raw
                    .parse::<u64>()
                    .map_err(|_| format!("--grace-secs 必须为非负整数，收到：{raw}"))?;
            }
            other => return Err(format!("未知参数：{other}")),
        }
        i += 1;
    }
    if is_pair_subcmd {
        if out.server.is_none() {
            return Err("pair 子命令需要 --server <URL>".into());
        }
        if out.pair.is_none() {
            return Err("pair 子命令需要 --code <CODE>（或 --pair <CODE>）".into());
        }
    }
    if out.pair.is_some() && out.token.is_some() {
        return Err("--pair/--code 与 --token 不能同时指定".into());
    }
    if (out.pair.is_some() || out.token.is_some()) && out.server.is_none() {
        return Err("使用 --pair/--code 或 --token 时必须同时指定 --server <URL>".into());
    }
    Ok(out)
}

fn parse_cli_args(raw: &[String]) -> Result<CliAction, String> {
    let args: Vec<String> = raw.iter().skip(1).cloned().collect();
    if args
        .iter()
        .any(|a| a == "--help" || a == "-h" || a == "help")
    {
        return Ok(CliAction::Help);
    }
    let Some(first) = args.first().map(String::as_str) else {
        return Ok(CliAction::Run(parse_run_flags(&[], false)?));
    };
    if first.starts_with('-') {
        return Ok(CliAction::Run(parse_run_flags(&args, false)?));
    }
    let rest = &args[1..];
    match first {
        "pair" => Ok(CliAction::Run(parse_run_flags(rest, true)?)),
        "run" => Ok(CliAction::Run(parse_run_flags(rest, false)?)),
        "status" => {
            if !rest.is_empty() {
                return Err(format!("status 不接受多余参数：{}", rest.join(" ")));
            }
            Ok(CliAction::Status)
        }
        "init" => {
            let mut allow_cwds = Vec::new();
            let mut with_defaults = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--allow-cwd" => {
                        allow_cwds.push(PathBuf::from(next_flag_val(rest, &mut i, "--allow-cwd")?));
                    }
                    "--with-defaults" => with_defaults = true,
                    other => return Err(format!("init 未知参数：{other}")),
                }
                i += 1;
            }
            Ok(CliAction::Init {
                allow_cwds,
                with_defaults,
            })
        }
        "agent" => match rest.first().map(String::as_str) {
            Some("list") if rest.len() == 1 => Ok(CliAction::AgentList),
            Some("remove") if rest.len() == 2 => Ok(CliAction::AgentRemove(rest[1].clone())),
            Some("add") => {
                let (mut id, mut preset, mut name, mut cmd, mut model) =
                    (None, None, None, None, None);
                let mut i = 1;
                while i < rest.len() {
                    match rest[i].as_str() {
                        "--id" => id = Some(next_flag_val(rest, &mut i, "--id")?),
                        "--preset" => preset = Some(next_flag_val(rest, &mut i, "--preset")?),
                        "--name" => name = Some(next_flag_val(rest, &mut i, "--name")?),
                        "--cmd" => cmd = Some(next_flag_val(rest, &mut i, "--cmd")?),
                        "--model" => model = Some(next_flag_val(rest, &mut i, "--model")?),
                        other => return Err(format!("agent add 未知参数：{other}")),
                    }
                    i += 1;
                }
                Ok(CliAction::AgentAdd {
                    id,
                    preset: preset.unwrap_or_else(|| "custom".into()),
                    name: name.ok_or("agent add 缺少 --name")?,
                    cmd: cmd.ok_or("agent add 缺少 --cmd")?,
                    model,
                })
            }
            _ => Err("agent 子命令仅支持 list | add | remove <ID>".into()),
        },
        "project" => match rest.first().map(String::as_str) {
            Some("list") if rest.len() == 1 => Ok(CliAction::ProjectList),
            Some("remove") if rest.len() == 2 => Ok(CliAction::ProjectRemove(rest[1].clone())),
            Some("add") => {
                let (mut path, mut name, mut desc, mut favorite) =
                    (None, None, String::new(), false);
                let mut i = 1;
                while i < rest.len() {
                    match rest[i].as_str() {
                        "--path" => path = Some(next_flag_val(rest, &mut i, "--path")?),
                        "--name" => name = Some(next_flag_val(rest, &mut i, "--name")?),
                        "--desc" => desc = next_flag_val(rest, &mut i, "--desc")?,
                        "--favorite" => favorite = true,
                        other => return Err(format!("project add 未知参数：{other}")),
                    }
                    i += 1;
                }
                Ok(CliAction::ProjectAdd {
                    path: path.ok_or("project add 缺少 --path")?,
                    name,
                    desc,
                    favorite,
                })
            }
            _ => Err("project 子命令仅支持 list | add | remove <ID>".into()),
        },
        "model-profile" => match rest.first().map(String::as_str) {
            Some("list") if rest.len() == 1 => Ok(CliAction::ModelProfileList),
            Some("remove") if rest.len() == 2 => Ok(CliAction::ModelProfileRemove(rest[1].clone())),
            Some("add") => {
                let (mut id, mut name, mut agent_id) = (None, None, None);
                let (mut model, mut thinking, mut desc) =
                    (String::new(), "high".to_string(), String::new());
                let mut i = 1;
                while i < rest.len() {
                    match rest[i].as_str() {
                        "--id" => id = Some(next_flag_val(rest, &mut i, "--id")?),
                        "--name" => name = Some(next_flag_val(rest, &mut i, "--name")?),
                        "--agent" => agent_id = Some(next_flag_val(rest, &mut i, "--agent")?),
                        "--model" => model = next_flag_val(rest, &mut i, "--model")?,
                        "--thinking" => thinking = next_flag_val(rest, &mut i, "--thinking")?,
                        "--desc" => desc = next_flag_val(rest, &mut i, "--desc")?,
                        other => return Err(format!("model-profile add 未知参数：{other}")),
                    }
                    i += 1;
                }
                Ok(CliAction::ModelProfileAdd {
                    id,
                    name: name.ok_or("model-profile add 缺少 --name")?,
                    agent_id: agent_id.ok_or("model-profile add 缺少 --agent <AGENT_ID>")?,
                    model,
                    thinking,
                    desc,
                })
            }
            _ => Err("model-profile 子命令仅支持 list | add | remove <ID>".into()),
        },
        "identity" => match rest.first().map(String::as_str) {
            Some("list") if rest.len() == 1 => Ok(CliAction::IdentityList),
            Some("remove") if rest.len() == 2 => Ok(CliAction::IdentityRemove(rest[1].clone())),
            Some("add") => {
                let (mut name, mut agent_id) = (None, None);
                let mut profiles: Vec<(String, String)> = Vec::new();
                let (mut mode, mut policy, mut thinking) = (
                    "read".to_string(),
                    "auto_read".to_string(),
                    "high".to_string(),
                );
                let (mut model, mut desc, mut prompt, mut worktree) =
                    (String::new(), String::new(), String::new(), false);
                let (mut model_set, mut thinking_set) = (false, false);
                let mut i = 1;
                while i < rest.len() {
                    match rest[i].as_str() {
                        "--name" => name = Some(next_flag_val(rest, &mut i, "--name")?),
                        "--profile" => {
                            let raw = next_flag_val(rest, &mut i, "--profile")?;
                            let (key, pref) = raw
                                .split_once('=')
                                .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                                .unwrap_or_else(|| (raw.trim().to_string(), String::new()));
                            if key.is_empty() {
                                return Err("--profile 不能为空".into());
                            }
                            profiles.push((key, pref));
                        }
                        "--agent" => agent_id = Some(next_flag_val(rest, &mut i, "--agent")?),
                        "--mode" => mode = next_flag_val(rest, &mut i, "--mode")?,
                        "--policy" => policy = next_flag_val(rest, &mut i, "--policy")?,
                        "--thinking" => {
                            thinking = next_flag_val(rest, &mut i, "--thinking")?;
                            thinking_set = true;
                        }
                        "--model" => {
                            model = next_flag_val(rest, &mut i, "--model")?;
                            model_set = true;
                        }
                        "--desc" => desc = next_flag_val(rest, &mut i, "--desc")?,
                        "--prompt" => prompt = next_flag_val(rest, &mut i, "--prompt")?,
                        "--worktree" => worktree = true,
                        other => return Err(format!("identity add 未知参数：{other}")),
                    }
                    i += 1;
                }
                if !matches!(mode.as_str(), "read" | "write") {
                    return Err(format!("--mode 仅支持 read 或 write，收到：{mode}"));
                }
                if !matches!(policy.as_str(), "ask" | "auto_read" | "allow_all") {
                    return Err(format!(
                        "--policy 仅支持 ask / auto_read / allow_all，收到：{policy}"
                    ));
                }
                if !profiles.is_empty() && (agent_id.is_some() || model_set || thinking_set) {
                    return Err(
                        "identity add 中 --profile 与兼容参数 --agent / --model / --thinking 互斥，请仅使用其中一组"
                            .into(),
                    );
                }
                if profiles.is_empty() && agent_id.is_none() {
                    return Err(
                        "identity add 必须指定至少一个 --profile <ID_OR_NAME[=PREF]>（或兼容参数 --agent <AGENT_ID>）"
                            .into(),
                    );
                }
                Ok(CliAction::IdentityAdd {
                    name: name.ok_or("identity add 缺少 --name")?,
                    profiles,
                    agent_id,
                    mode,
                    policy,
                    thinking,
                    model,
                    desc,
                    prompt,
                    worktree,
                })
            }
            _ => Err("identity 子命令仅支持 list | add | remove <ID>".into()),
        },
        "supervisor" => match rest.first().map(String::as_str) {
            Some("show") if rest.len() == 1 => Ok(CliAction::SupervisorShow),
            Some("set") => {
                let (
                    mut driver,
                    mut agent_id,
                    mut model,
                    mut thinking,
                    mut profile,
                    mut api_base_url,
                    mut api_key,
                    mut api_timeout_secs,
                    mut api_max_steps,
                ) = (None, None, None, None, None, None, None, None, None);
                let mut i = 1;
                while i < rest.len() {
                    match rest[i].as_str() {
                        "--driver" => driver = Some(next_flag_val(rest, &mut i, "--driver")?),
                        "--agent" => agent_id = Some(next_flag_val(rest, &mut i, "--agent")?),
                        "--model" => model = Some(next_flag_val(rest, &mut i, "--model")?),
                        "--thinking" => thinking = Some(next_flag_val(rest, &mut i, "--thinking")?),
                        "--profile" => profile = Some(next_flag_val(rest, &mut i, "--profile")?),
                        "--api-base-url" => {
                            api_base_url = Some(next_flag_val(rest, &mut i, "--api-base-url")?)
                        }
                        "--api-key" => api_key = Some(next_flag_val(rest, &mut i, "--api-key")?),
                        "--api-timeout-secs" => {
                            let raw = next_flag_val(rest, &mut i, "--api-timeout-secs")?;
                            let secs = raw.parse::<u64>().map_err(|_| {
                                format!("--api-timeout-secs 必须为整数（10..=600），收到：{raw}")
                            })?;
                            if !(10..=600).contains(&secs) {
                                return Err(format!(
                                    "--api-timeout-secs 必须在 10..=600 之间，收到：{secs}"
                                ));
                            }
                            api_timeout_secs = Some(secs);
                        }
                        "--api-max-steps" => {
                            let raw = next_flag_val(rest, &mut i, "--api-max-steps")?;
                            let steps = raw.parse::<u32>().map_err(|_| {
                                format!("--api-max-steps 必须为整数（1..=64），收到：{raw}")
                            })?;
                            if !(1..=64).contains(&steps) {
                                return Err(format!(
                                    "--api-max-steps 必须在 1..=64 之间，收到：{steps}"
                                ));
                            }
                            api_max_steps = Some(steps);
                        }
                        other => return Err(format!("supervisor set 未知参数：{other}")),
                    }
                    i += 1;
                }
                if let Some(ref d) = driver {
                    if !matches!(d.as_str(), "acp_cli" | "builtin_api") {
                        return Err(format!("--driver 仅支持 acp_cli 或 builtin_api，收到：{d}"));
                    }
                }
                Ok(CliAction::SupervisorSet {
                    driver,
                    agent_id,
                    model,
                    thinking,
                    profile,
                    api_base_url,
                    api_key,
                    api_timeout_secs,
                    api_max_steps,
                })
            }
            _ => Err("supervisor 子命令仅支持 show | set".into()),
        },
        other => Err(format!("未知子命令：{other}")),
    }
}

fn sync_allow_cwds_to_store(store: &HostStore, cwds: &[PathBuf]) -> Result<usize, String> {
    if cwds.is_empty() {
        return Ok(0);
    }
    let now_iso = Utc::now().to_rfc3339();
    let existing_roots = store.list_scan_roots()?;
    let existing_projects = store.list_projects()?;
    let mut added = 0usize;
    for raw in cwds {
        let abs = std::fs::canonicalize(raw).unwrap_or_else(|_| raw.clone());
        let path_str = abs
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_string();
        let label = abs
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("workspace")
            .to_string();
        if !existing_roots
            .iter()
            .any(|r| r.path.eq_ignore_ascii_case(&path_str))
        {
            store.upsert_scan_root(&ScanRoot {
                id: format!("root-{}", Uuid::new_v4()),
                path: path_str.clone(),
                label: label.clone(),
                created_at: now_iso.clone(),
            })?;
        }
        if !existing_projects
            .iter()
            .any(|p| p.path.eq_ignore_ascii_case(&path_str))
        {
            store.upsert_project(&Project {
                id: format!("proj-{}", Uuid::new_v4()),
                name: label,
                path: path_str,
                description: String::new(),
                is_favorite: true,
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })?;
            added += 1;
        }
    }
    Ok(added)
}

fn run_cli_init(
    store: &HostStore,
    allow_cwds: &[PathBuf],
    with_defaults: bool,
) -> Result<(), String> {
    let now_iso = Utc::now().to_rfc3339();
    let presets = [
        ("codex", "Codex CLI", "codex-acp", true),
        ("antigravity", "Antigravity", "agy acp", true),
        ("claude", "Claude Code", "claude-agent-acp", true),
        ("pi", "Pi CLI", "pi --mode rpc", false),
    ];
    let mut agents = store.list_agents()?;
    let mut added_agents = 0usize;
    for (preset, name, cmd, supports_mcp) in presets {
        if agents.iter().any(|a| a.preset == preset) {
            continue;
        }
        let probe = command::probe_agent(cmd);
        let available = probe["ok"].as_bool() == Some(true)
            || probe["found"].as_bool() == Some(true)
            || probe["resolved"].as_str().is_some_and(|s| !s.is_empty());
        if !available {
            // 本机装有原生 codex / claude CLI 但缺少对应 ACP 适配器时给出明确引导
            let native_cli = match preset {
                "codex" => Some(("codex", "@agentclientprotocol/codex-acp")),
                "claude" => Some(("claude", "@agentclientprotocol/claude-agent-acp")),
                _ => None,
            };
            if let Some((native, pkg)) = native_cli {
                let np = command::probe_agent(native);
                let native_found = np["ok"].as_bool() == Some(true)
                    || np["found"].as_bool() == Some(true)
                    || np["resolved"].as_str().is_some_and(|s| !s.is_empty());
                if native_found {
                    println!(
                        "[chat-host] 提示：检测到本机已安装 `{native}`，但未找到 ACP 适配器 `{cmd}`（{pkg}）。可执行：\n  chat-host agent add --preset {preset} --name \"{name}\" --cmd {cmd}（首次运行时自动通过 npm 安装适配器）"
                    );
                }
            }
            continue;
        }
        let resolved_cmd = probe["resolved"]
            .as_str()
            .filter(|s| !s.is_empty() && !cmd.contains(' '))
            .unwrap_or(cmd)
            .to_string();
        let ag = LocalAgent {
            id: format!("agent-{preset}"),
            preset: preset.into(),
            name: name.into(),
            cmd: resolved_cmd,
            env: HashMap::new(),
            default_model: None,
            model_options: Vec::new(),
            supports_mcp,
            supports_supervisor: supports_mcp,
            created_at: now_iso.clone(),
            updated_at: now_iso.clone(),
            ..Default::default()
        };
        store.upsert_agent(&ag)?;
        println!(
            "[chat-host] 已自动登记 Agent：{} ({}) -> {}",
            ag.name, ag.id, ag.cmd
        );
        agents.push(ag);
        added_agents += 1;
    }

    let first_sup_agent = agents
        .iter()
        .find(|a| a.supports_supervisor && a.supports_mcp)
        .map(|a| a.id.clone());
    let mut cfg = store.config().unwrap_or_default();
    if cfg.agent_id.as_deref().unwrap_or("").is_empty() {
        if let Some(ref aid) = first_sup_agent {
            cfg.agent_id = Some(aid.clone());
            if cfg.thinking_level.is_empty() {
                cfg.thinking_level = "high".into();
            }
            store.set_config(&cfg)?;
            println!("[chat-host] 已设置默认主管 Agent：{aid}");
        }
    }

    if with_defaults {
        if let Some(default_aid) = first_sup_agent.or_else(|| agents.first().map(|a| a.id.clone()))
        {
            let default_agent_name = agents
                .iter()
                .find(|a| a.id == default_aid)
                .map(|a| a.name.clone())
                .unwrap_or_else(|| default_aid.clone());
            // 先创建或复用 1 个共享默认模型档位，供 Coder 与 Reviewer 共同引用。
            let existing_profiles = store.list_model_profiles()?;
            let shared_profile_id = if let Some(found) = existing_profiles.iter().find(|p| {
                p.agent_id == default_aid
                    && p.model.trim().is_empty()
                    && p.thinking_level.eq_ignore_ascii_case("high")
            }) {
                found.id.clone()
            } else {
                let base_name = format!("{default_agent_name} · high");
                let mut candidate = base_name.clone();
                let mut suffix = 2usize;
                while existing_profiles
                    .iter()
                    .any(|p| p.name.trim().eq_ignore_ascii_case(&candidate))
                {
                    candidate = format!("{base_name} #{suffix}");
                    suffix += 1;
                }
                let pid = if existing_profiles.iter().any(|p| p.id == "prof-default") {
                    format!("prof-{}", Uuid::new_v4())
                } else {
                    "prof-default".to_string()
                };
                store.upsert_model_profile(&ModelProfile {
                    id: pid.clone(),
                    name: candidate.clone(),
                    description: "默认共享模型档位".into(),
                    agent_id: default_aid.clone(),
                    model: String::new(),
                    thinking_level: "high".into(),
                    created_at: now_iso.clone(),
                    updated_at: now_iso.clone(),
                })?;
                println!("[chat-host] 已创建默认模型档位：{candidate} ({pid})");
                pid
            };
            let existing = store.list_identities()?;
            for (id, name, desc, mode, prompt) in [
                (
                    "ident-coder",
                    "Coder",
                    "实现功能并编写单元测试",
                    "write",
                    "你是专注简洁实现的开发工程师。只修改必要文件，补充并运行相关测试验证。",
                ),
                (
                    "ident-reviewer",
                    "Reviewer",
                    "只读代码审查，检查边界条件、缺陷与测试覆盖",
                    "read",
                    "你是严谨的只读代码审查员。不要修改任何文件，按严重度分级输出含文件行号与复现场景的审查意见。",
                ),
            ] {
                if existing.iter().any(|x| x.name.eq_ignore_ascii_case(name)) {
                    continue;
                }
                store.upsert_identity(&SubagentIdentity {
                    id: id.into(),
                    name: name.into(),
                    description: desc.into(),
                    agent_id: Some(default_aid.clone()),
                    model: String::new(),
                    thinking_level: "high".into(),
                    profiles: vec![IdentityProfileBinding {
                        profile_id: shared_profile_id.clone(),
                        preference: String::new(),
                    }],
                    permission_policy: "auto_read".into(),
                    mode: mode.into(),
                    use_worktree: false,
                    system_prompt: prompt.into(),
                    builtin_tools: vec!["report_progress".into()],
                    custom_mcp_servers: Vec::new(),
                    created_at: now_iso.clone(),
                    updated_at: now_iso.clone(),
                })?;
                println!(
                    "[chat-host] 已创建默认子代理：{name} ({mode}, auto_read, profile={shared_profile_id})"
                );
            }
        } else {
            eprintln!("[chat-host] 警告：未探测到可用本机 Agent，跳过默认子代理创建。");
        }
    }

    let added_projects = sync_allow_cwds_to_store(store, allow_cwds)?;
    println!(
        "[chat-host] 初始化完成：新增 Agent {added_agents} 个（总计 {}），新增项目 {added_projects} 个（总计 {}），子代理身份 {} 个。",
        agents.len(),
        store.list_projects()?.len(),
        store.list_identities()?.len()
    );
    Ok(())
}

fn execute_cli_store_action(action: CliAction, data_dir: &PathBuf) -> Result<(), String> {
    let store = HostStore::open(data_dir)?;
    let now_iso = Utc::now().to_rfc3339();
    match action {
        CliAction::Init {
            allow_cwds,
            with_defaults,
        } => run_cli_init(&store, &allow_cwds, with_defaults),
        CliAction::Status => {
            let auth = HostAuthStore::load_from(data_dir.join("host-auth.json"));
            let cfg = store.config().unwrap_or_default();
            println!("data_dir: {}", data_dir.display());
            println!("install_id: {}", crate::install_id());
            match auth {
                Some(a) if a.paired() => println!(
                    "paired: yes (server={}, host_id={}, name={})",
                    a.server_url,
                    a.host_id.as_deref().unwrap_or("-"),
                    a.host_name.as_deref().unwrap_or("-")
                ),
                _ => println!("paired: no"),
            }
            println!(
                "supervisor: agent={} model={} thinking={}",
                cfg.agent_id.as_deref().unwrap_or("(auto)"),
                if cfg.model.is_empty() {
                    "(default)"
                } else {
                    &cfg.model
                },
                if cfg.thinking_level.is_empty() {
                    "(default)"
                } else {
                    &cfg.thinking_level
                }
            );
            println!("agents: {}", store.list_agents()?.len());
            println!("model_profiles: {}", store.list_model_profiles()?.len());
            println!("identities: {}", store.list_identities()?.len());
            println!("projects: {}", store.list_projects()?.len());
            println!("scan_roots: {}", store.list_scan_roots()?.len());
            Ok(())
        }
        CliAction::AgentList => {
            for a in store.list_agents()? {
                println!(
                    "{}\t{}\t{}\tmcp={}\tcmd={}",
                    a.id, a.preset, a.name, a.supports_mcp, a.cmd
                );
            }
            Ok(())
        }
        CliAction::AgentAdd {
            id,
            preset,
            name,
            cmd,
            model,
        } => {
            let is_pi = preset.eq_ignore_ascii_case("pi")
                || cmd.to_ascii_lowercase().contains("pi --mode rpc");
            let aid = id.unwrap_or_else(|| format!("agent-{}", Uuid::new_v4()));
            store.upsert_agent(&LocalAgent {
                id: aid.clone(),
                preset,
                name: name.clone(),
                cmd,
                env: HashMap::new(),
                default_model: model,
                model_options: Vec::new(),
                supports_mcp: !is_pi,
                supports_supervisor: !is_pi,
                created_at: now_iso.clone(),
                updated_at: now_iso,
                ..Default::default()
            })?;
            println!("已保存 Agent：{name} ({aid})");
            Ok(())
        }
        CliAction::AgentRemove(id) => {
            store.delete_agent(&id)?;
            println!("已删除 Agent：{id}");
            Ok(())
        }
        CliAction::ProjectList => {
            for p in store.list_projects()? {
                println!("{}\t{}\tfav={}\t{}", p.id, p.name, p.is_favorite, p.path);
            }
            Ok(())
        }
        CliAction::ProjectAdd {
            path,
            name,
            desc,
            favorite,
        } => {
            let pb = PathBuf::from(&path);
            let abs = std::fs::canonicalize(&pb).unwrap_or(pb);
            let clean = abs
                .to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_string();
            let pname = name.unwrap_or_else(|| {
                abs.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("project")
                    .to_string()
            });
            let pid = format!("proj-{}", Uuid::new_v4());
            store.upsert_project(&Project {
                id: pid.clone(),
                name: pname.clone(),
                path: clean,
                description: desc,
                is_favorite: favorite,
                created_at: now_iso.clone(),
                updated_at: now_iso,
            })?;
            println!("已保存项目：{pname} ({pid})");
            Ok(())
        }
        CliAction::ProjectRemove(id) => {
            store.delete_project(&id)?;
            println!("已删除项目：{id}");
            Ok(())
        }
        CliAction::ModelProfileList => {
            let agents_by_id: HashMap<String, LocalAgent> = store
                .list_agents()?
                .into_iter()
                .map(|a| (a.id.clone(), a))
                .collect();
            let idents = store.list_identities()?;
            for p in store.list_model_profiles()? {
                let ag_label = agents_by_id
                    .get(&p.agent_id)
                    .map(|a| a.name.as_str())
                    .unwrap_or("(missing)");
                let refs = idents
                    .iter()
                    .filter(|i| i.profiles.iter().any(|b| b.profile_id == p.id))
                    .count();
                println!(
                    "{}\t{}\tagent={}({})\tmodel={}\tthinking={}\trefs={}",
                    p.id,
                    p.name,
                    ag_label,
                    p.agent_id,
                    if p.model.is_empty() {
                        "(default)"
                    } else {
                        &p.model
                    },
                    if p.thinking_level.is_empty() {
                        "(default)"
                    } else {
                        &p.thinking_level
                    },
                    refs
                );
            }
            Ok(())
        }
        CliAction::ModelProfileAdd {
            id,
            name,
            agent_id,
            model,
            thinking,
            desc,
        } => {
            let pid = id
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("prof-{}", Uuid::new_v4()));
            let existing = store.get_model_profile(&pid)?;
            store.upsert_model_profile(&ModelProfile {
                id: pid.clone(),
                name: name.clone(),
                description: desc,
                agent_id,
                model,
                thinking_level: thinking,
                created_at: existing
                    .map(|e| e.created_at)
                    .unwrap_or_else(|| now_iso.clone()),
                updated_at: now_iso,
            })?;
            println!("已保存模型档位：{name} ({pid})");
            Ok(())
        }
        CliAction::ModelProfileRemove(id) => {
            store.delete_model_profile(&id)?;
            println!("已删除模型档位：{id}");
            Ok(())
        }
        CliAction::IdentityList => {
            let profiles_by_id: HashMap<String, ModelProfile> = store
                .list_model_profiles()?
                .into_iter()
                .map(|p| (p.id.clone(), p))
                .collect();
            let agents_by_id: HashMap<String, LocalAgent> = store
                .list_agents()?
                .into_iter()
                .map(|a| (a.id.clone(), a))
                .collect();
            for x in store.list_identities()? {
                let resolved = store.resolve_identity_profiles(&x, &profiles_by_id, &agents_by_id);
                let chain = if resolved.is_empty() {
                    "-".to_string()
                } else {
                    resolved
                        .iter()
                        .map(|p| {
                            if p.preference.is_empty() {
                                format!("{}:{}", p.order, p.profile_name)
                            } else {
                                format!("{}:{}({})", p.order, p.profile_name, p.preference)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(" -> ")
                };
                println!(
                    "{}\t{}\tmode={}\tpolicy={}\tprofiles=[{}]",
                    x.id, x.name, x.mode, x.permission_policy, chain
                );
            }
            Ok(())
        }
        CliAction::IdentityAdd {
            name,
            profiles,
            agent_id,
            mode,
            policy,
            thinking,
            model,
            desc,
            prompt,
            worktree,
        } => {
            let all_profiles = store.list_model_profiles()?;
            let mut auto_profile: Option<ModelProfile> = None;
            let bindings: Vec<IdentityProfileBinding> = if !profiles.is_empty() {
                let mut out = Vec::with_capacity(profiles.len());
                for (key, pref) in profiles {
                    // 优先按精确 ID 匹配，未命中再按忽略大小写的名称匹配，避免同名覆盖精确 ID。
                    let found = all_profiles
                        .iter()
                        .find(|p| p.id == key)
                        .or_else(|| {
                            all_profiles
                                .iter()
                                .find(|p| p.name.trim().eq_ignore_ascii_case(&key))
                        })
                        .ok_or_else(|| {
                            format!(
                                "指定的模型档位不存在：{key}（请先执行 chat-host model-profile list）"
                            )
                        })?;
                    out.push(IdentityProfileBinding {
                        profile_id: found.id.clone(),
                        preference: pref,
                    });
                }
                out
            } else {
                let aid = agent_id.ok_or("identity add 缺少 --profile 或 --agent")?;
                let Some(ag) = store.get_agent(&aid)? else {
                    return Err(format!(
                        "指定的 Agent 不存在：{aid}（请先执行 chat-host agent list）"
                    ));
                };
                let existing_match = all_profiles.iter().find(|p| {
                    p.agent_id == aid
                        && p.model.trim() == model.trim()
                        && p.thinking_level
                            .trim()
                            .eq_ignore_ascii_case(thinking.trim())
                });
                let pid = if let Some(found) = existing_match {
                    found.id.clone()
                } else {
                    let mut parts = vec![ag.name.clone()];
                    if !model.trim().is_empty() {
                        parts.push(model.trim().to_string());
                    }
                    if !thinking.trim().is_empty() {
                        parts.push(thinking.trim().to_string());
                    }
                    let base = parts.join(" · ");
                    let mut pname = base.clone();
                    let mut n = 2usize;
                    while all_profiles
                        .iter()
                        .any(|p| p.name.trim().eq_ignore_ascii_case(&pname))
                    {
                        pname = format!("{base} #{n}");
                        n += 1;
                    }
                    let pid = format!("prof-{}", Uuid::new_v4());
                    auto_profile = Some(ModelProfile {
                        id: pid.clone(),
                        name: pname,
                        description: String::new(),
                        agent_id: aid.clone(),
                        model: model.clone(),
                        thinking_level: thinking.clone(),
                        created_at: now_iso.clone(),
                        updated_at: now_iso.clone(),
                    });
                    pid
                };
                vec![IdentityProfileBinding {
                    profile_id: pid,
                    preference: String::new(),
                }]
            };
            let iid = format!("ident-{}", Uuid::new_v4());
            let ident = SubagentIdentity {
                id: iid.clone(),
                name: name.clone(),
                description: desc,
                agent_id: None,
                model: String::new(),
                thinking_level: String::new(),
                profiles: bindings,
                permission_policy: policy,
                mode,
                use_worktree: worktree,
                system_prompt: prompt,
                builtin_tools: vec!["report_progress".into()],
                custom_mcp_servers: Vec::new(),
                created_at: now_iso.clone(),
                updated_at: now_iso,
            };
            store.upsert_identity_with_profile(auto_profile.as_ref(), &ident)?;
            if let Some(ap) = auto_profile {
                println!("已自动创建模型档位：{} ({})", ap.name, ap.id);
            }
            println!("已保存子代理：{name} ({iid})");
            Ok(())
        }
        CliAction::IdentityRemove(id) => {
            store.delete_identity(&id)?;
            println!("已删除子代理身份：{id}");
            Ok(())
        }
        CliAction::SupervisorShow => {
            let mut cfg = store.config().unwrap_or_default();
            if !cfg.api_key.trim().is_empty() {
                cfg.api_key = "*** (stored locally) ***".into();
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&cfg).unwrap_or_else(|_| "{}".into())
            );
            Ok(())
        }
        CliAction::SupervisorSet {
            driver,
            agent_id,
            model,
            thinking,
            profile,
            api_base_url,
            api_key,
            api_timeout_secs,
            api_max_steps,
        } => {
            let mut cfg: SupervisorLocalConfig = store.config().unwrap_or_default();
            if let Some(d) = driver {
                if !matches!(d.as_str(), "acp_cli" | "builtin_api") {
                    return Err(format!("仅支持 acp_cli / builtin_api 驱动，收到：{d}"));
                }
                cfg.driver_kind = d;
            }
            if let Some(aid) = agent_id {
                if aid.is_empty() {
                    cfg.agent_id = None;
                } else {
                    let ag = store
                        .get_agent(&aid)?
                        .ok_or_else(|| format!("指定的 Agent 不存在：{aid}"))?;
                    if !ag.supports_supervisor || !ag.supports_mcp {
                        return Err(format!("Agent {aid} 不支持主管模式（需支持 MCP）"));
                    }
                    cfg.agent_id = Some(aid);
                }
            }
            if let Some(m) = model {
                cfg.model = m;
            }
            if let Some(t) = thinking {
                cfg.thinking_level = t;
            }
            if let Some(p) = profile {
                cfg.profile_md = p;
            }
            if let Some(url) = api_base_url {
                cfg.api_base_url = url;
            }
            if let Some(key) = api_key {
                cfg.api_key = key;
            }
            if let Some(secs) = api_timeout_secs {
                cfg.api_timeout_secs = Some(secs.clamp(10, 600));
            }
            if let Some(steps) = api_max_steps {
                cfg.api_max_steps = Some(steps.clamp(1, 64));
            }
            store.set_config(&cfg)?;
            println!("已更新主管本地配置。");
            Ok(())
        }
        CliAction::Help | CliAction::Run(_) => Ok(()),
    }
}

pub fn run_cli() {
    let raw: Vec<String> = std::env::args().collect();
    let action = match parse_cli_args(&raw) {
        Ok(a) => a,
        Err(err) => {
            eprintln!("参数错误：{err}\n\n{CLI_USAGE}");
            std::process::exit(1);
        }
    };
    let run_args = match action {
        CliAction::Help => {
            println!("{CLI_USAGE}");
            return;
        }
        CliAction::Run(r) => r,
        other => {
            if let Err(err) = execute_cli_store_action(other, &host_data_dir()) {
                eprintln!("执行失败：{err}");
                std::process::exit(1);
            }
            return;
        }
    };

    let options = HostRuntimeOptions {
        server_url: run_args.server.clone(),
        host_name: run_args.name.clone(),
        trust_agents: run_args.trust_agents,
        allow_cwds: run_args.allow_cwds.clone(),
        grace: Duration::from_secs(run_args.grace_secs),
    };
    let runtime = HostRuntime::with_options(options);
    runtime.set_callbacks(Arc::new(CliLogCallbacks));
    if !run_args.allow_cwds.is_empty() {
        let _ = sync_allow_cwds_to_store(&runtime.store, &run_args.allow_cwds);
    }
    let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    else {
        eprintln!("无法创建 host runtime");
        std::process::exit(1);
    };
    let exit_code = rt.block_on(async move {
        if let (Some(server_url), Some(code)) =
            (run_args.server.as_deref(), run_args.pair.as_deref())
        {
            match runtime
                .pair(server_url, code, run_args.name.as_deref())
                .await
            {
                Ok(st) => println!(
                    "[chat-host] 配对成功：host_id={} server={server_url}",
                    st.host_id.as_deref().unwrap_or("-")
                ),
                Err(error) => {
                    eprintln!("配对失败：{error}");
                    return 1;
                }
            }
            if run_args.no_run {
                return 0;
            }
        }
        if let (Some(server_url), Some(host_token)) =
            (run_args.server.as_deref(), run_args.token.as_deref())
        {
            let store = HostAuthStore {
                server_url: server_url.trim_end_matches('/').into(),
                host_id: None,
                host_token: Some(host_token.into()),
                access_token: String::new(),
                refresh_token: None,
                host_name: run_args.name.clone(),
            };
            if let Err(error) = store.save() {
                eprintln!("保存宿主凭据失败：{error}");
                return 1;
            }
            runtime.set_auth(store);
            if run_args.no_run {
                return 0;
            }
        }
        if let Err(error) = runtime.start_embedded() {
            eprintln!("启动宿主失败：{error}");
            return 1;
        }
        runtime.wait_for_connection_exit().await;
        if let Some(err) = runtime.status().last_error {
            eprintln!("[chat-host] 宿主已退出：{err}");
            return 1;
        }
        0
    });
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}

#[cfg(test)]
mod sync_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor_engine::{DriverTurnInput, DriverTurnOutput, SupervisorDriver};
    use futures_util::future::BoxFuture;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingDriver(Arc<AtomicUsize>);
    impl SupervisorDriver for CountingDriver {
        fn execute_turn(
            &self,
            _input: DriverTurnInput,
            _event_sink: mpsc::Sender<Value>,
            _cancel: watch::Receiver<bool>,
        ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
            let c = self.0.clone();
            Box::pin(async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok(DriverTurnOutput {
                    final_text: "local-done".into(),
                    resumed: false,
                    model: "m".into(),
                    thinking_requested: String::new(),
                    thinking_actual: String::new(),
                    blocked_tools: vec![],
                    cancelled: false,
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

    fn temp_rt(tag: &str, trust_agents: bool) -> (PathBuf, HostRuntime) {
        let dir = std::env::temp_dir().join(format!("chat-daemon-test-{tag}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = HostRuntime::with_data_dir(
            dir.clone(),
            HostRuntimeOptions {
                trust_agents,
                ..Default::default()
            },
        )
        .unwrap();
        (dir, rt)
    }

    #[tokio::test]
    async fn echo_driven_sync_binds_id_and_avoids_double_wakeup() {
        let (dir, rt) = temp_rt("echo", false);
        let calls = Arc::new(AtomicUsize::new(0));
        rt.engine
            .set_custom_driver(Arc::new(CountingDriver(calls.clone())));
        rt.store
            .upsert_agent(&crate::store::LocalAgent {
                id: "ag1".into(),
                preset: "custom".into(),
                name: "Test".into(),
                cmd: "echo".into(),
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            })
            .unwrap();
        let mut cfg = crate::store::SupervisorLocalConfig::default();
        cfg.agent_id = Some("ag1".into());
        rt.store.set_config(&cfg).unwrap();
        // 先验证未确认的 custom Agent 会被运行时指纹门禁拦截，确认后放行（P1 #10）
        assert!(!security::is_agent_config_trusted(
            &rt.store,
            "custom",
            "echo",
            &HashMap::new()
        ));
        security::record_trusted_agent_config(&rt.store, "echo", &HashMap::new()).unwrap();

        rt.send_local_supervisor_message(
            "conv-1",
            "cm-echo-1",
            "hi",
            "u1",
            "Alice",
            None,
            None,
            None,
        )
        .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let waiting = loop {
            let rows = rt
                .store
                .list_pending_replies(Some("conv-1"), Some("waiting_echo"))
                .unwrap();
            if !rows.is_empty() && rt.store.list_pending_wakeups().unwrap().is_empty() {
                break rows;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for waiting_echo reply to be persisted (calls={}, pending_wakeups={})",
                calls.load(Ordering::SeqCst),
                rt.store.list_pending_wakeups().unwrap().len(),
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(waiting.len(), 1);

        // Server echoes back the exact client_msg_id -> binds server_msg_id, promotes to ready, NO 2nd wakeup!
        let (ack, is_echo) = rt
            .handle_inbox_message(&json!({
                "conversation_id": "conv-1",
                "message_id": "srv-msg-1",
                "seq": 42,
                "client_msg_id": "cm-echo-1",
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "hi",
            }))
            .await;
        assert!(is_echo);
        assert_eq!(ack, Some(("conv-1".into(), 42)));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "must NOT double-wakeup on echo"
        );
        let ready = rt
            .store
            .list_pending_replies(Some("conv-1"), Some("ready"))
            .unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(
            ready[0].reply_to_server_msg_id.as_deref(),
            Some("srv-msg-1")
        );

        // Echo ACK binding when a SubagentRun completed concurrently must bind only
        // source_server_msg_id, preserve completed status/summary/finished_at/updated_at/status_rev,
        // and NOT trigger a second supervisor wakeup.
        rt.store
            .record_processed_message(&crate::store::ProcessedMessage {
                dedupe_key: "client:cm-echo-done".into(),
                conversation_id: "conv-1".into(),
                client_msg_id: Some("cm-echo-done".into()),
                server_msg_id: None,
                server_seq: None,
                created_at: "2026-12-07T00:00:00Z".into(),
            })
            .unwrap();
        let mut done_run = crate::store::SubagentRun {
            id: "run-echo-done".into(),
            conversation_id: "conv-1".into(),
            source_client_msg_id: Some("cm-echo-done".into()),
            source_server_msg_id: None,
            status: "completed".into(),
            summary: Some("finished cleanly".into()),
            finished_at: Some("2026-12-07T00:01:00Z".into()),
            updated_at: "2026-12-07T00:01:00Z".into(),
            ..Default::default()
        };
        rt.store
            .upsert_subagent_run_monotone(&mut done_run)
            .unwrap();
        let rev_before = done_run.status_rev;
        let updated_before = done_run.updated_at.clone();
        let calls_before = calls.load(Ordering::SeqCst);

        let (ack2, is_echo2) = rt
            .handle_inbox_message(&json!({
                "conversation_id": "conv-1",
                "message_id": "srv-msg-done",
                "seq": 43,
                "client_msg_id": "cm-echo-done",
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "hi",
            }))
            .await;
        assert!(is_echo2);
        assert_eq!(ack2, Some(("conv-1".into(), 43)));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            calls_before,
            "echo on concurrently completed subagent must NOT trigger a second supervisor wakeup"
        );
        assert!(
            rt.store.list_pending_wakeups().unwrap().is_empty(),
            "echo hit must NOT enqueue any pending wakeup"
        );
        let stored_done = rt.store.get_subagent_run("run-echo-done").unwrap().unwrap();
        assert_eq!(
            stored_done.source_server_msg_id.as_deref(),
            Some("srv-msg-done")
        );
        assert_eq!(stored_done.status, "completed");
        assert_eq!(stored_done.summary.as_deref(), Some("finished cleanly"));
        assert_eq!(
            stored_done.finished_at.as_deref(),
            Some("2026-12-07T00:01:00Z")
        );
        assert_eq!(stored_done.updated_at, updated_before);
        assert_eq!(stored_done.status_rev, rev_before);

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn subagent_subscribe_pushes_redacted_run_snapshot_and_turns() {
        let (dir, rt) = temp_rt("subagent_subscribe_snapshot", false);
        let mut run = crate::store::SubagentRun {
            id: "run-sub-snap".into(),
            conversation_id: "conv-sub".into(),
            status: "waiting_approval".into(),
            cwd: "/secret/local/repo".into(),
            worktree_path: Some("/secret/local/wt".into()),
            updated_at: "2026-12-08T00:00:02Z".into(),
            ..Default::default()
        };
        rt.store.upsert_subagent_run_monotone(&mut run).unwrap();
        rt.store
            .upsert_subagent_turn(&crate::store::SubagentTurn {
                id: "t1".into(),
                session_id: "run-sub-snap".into(),
                seq: 1,
                role: "assistant".into(),
                status: "completed".into(),
                payload: json!({ "text": "step 1" }),
                created_at: "2026-12-08T00:00:01Z".into(),
                updated_at: "2026-12-08T00:00:01Z".into(),
            })
            .unwrap();
        rt.store
            .upsert_subagent_turn(&crate::store::SubagentTurn {
                id: "t2".into(),
                session_id: "run-sub-snap".into(),
                seq: 2,
                role: "assistant".into(),
                status: "streaming".into(),
                payload: json!({ "text": "step 2" }),
                created_at: "2026-12-08T00:00:02Z".into(),
                updated_at: "2026-12-08T00:00:02Z".into(),
            })
            .unwrap();

        let (out_tx, mut out_rx) = mpsc::channel::<Value>(16);
        let auth = HostAuthStore {
            server_url: "http://127.0.0.1:1".into(),
            host_id: Some("host-test".into()),
            host_token: None,
            access_token: String::new(),
            refresh_token: None,
            host_name: None,
        };
        let raw = json!({
            "type": "subagent_subscribe",
            "run_id": "run-sub-snap",
            "after_seq": 1,
        })
        .to_string();
        assert!(!rt.handle_frame(&raw, &auth, &out_tx).await);

        let first = out_rx
            .try_recv()
            .expect("expected initial run_status snapshot frame");
        assert_eq!(first["type"], "subagent_stream");
        assert_eq!(first["run_id"], "run-sub-snap");
        assert_eq!(first["event"]["kind"], "run_status");
        assert_eq!(first["event"]["status"], "waiting_approval");
        assert_eq!(first["event"]["run"]["status_rev"], run.status_rev);
        assert_eq!(first["event"]["run"]["cwd"], "");
        assert!(first["event"]["run"]["worktree_path"].is_null());

        let second = out_rx
            .try_recv()
            .expect("expected replayed turn frame after after_seq=1");
        assert_eq!(second["type"], "subagent_stream");
        assert_eq!(second["seq"], 2);
        assert_eq!(second["event"]["kind"], "turn");
        assert_eq!(second["event"]["turn"]["id"], "t2");
        assert!(out_rx.try_recv().is_err());

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn subagent_subscribe_returns_terminal_status_after_detail_read_window() {
        let (dir, rt) = temp_rt("subagent_subscribe_terminal_window", false);
        let auth = HostAuthStore {
            server_url: "http://127.0.0.1:1".into(),
            host_id: Some("host-test".into()),
            host_token: None,
            access_token: String::new(),
            refresh_token: None,
            host_name: None,
        };

        for (run_id, terminal_status, summary) in [
            ("run-window-completed", "completed", Some("finished work")),
            (
                "run-window-cancelled",
                "cancelled",
                Some("cancelled by user"),
            ),
        ] {
            let mut run = crate::store::SubagentRun {
                id: run_id.into(),
                conversation_id: "conv-sub".into(),
                status: "running".into(),
                cwd: "/secret/local/repo".into(),
                worktree_path: Some("/secret/local/wt".into()),
                updated_at: "2026-12-08T00:00:01Z".into(),
                ..Default::default()
            };
            rt.store.upsert_subagent_run_monotone(&mut run).unwrap();
            rt.store
                .upsert_subagent_turn(&crate::store::SubagentTurn {
                    id: format!("{run_id}-t1"),
                    session_id: run_id.into(),
                    seq: 1,
                    role: "assistant".into(),
                    status: "completed".into(),
                    payload: json!({ "text": "step 1" }),
                    created_at: "2026-12-08T00:00:01Z".into(),
                    updated_at: "2026-12-08T00:00:01Z".into(),
                })
                .unwrap();

            // 1. Remote drawer reads detail while run is still running.
            let detail = rt
                .handle_rpc("subagent_detail", json!({ "run_id": run_id }))
                .await
                .expect("subagent_detail should succeed");
            assert_eq!(detail["run"]["status"], "running");
            assert_eq!(detail["run"]["status_rev"], 1);

            // 2. Run transitions to terminal status (completed / cancelled) before subagent_subscribe arrives.
            run.status = terminal_status.into();
            run.summary = summary.map(str::to_string);
            run.finished_at = Some("2026-12-08T00:00:03Z".into());
            run.updated_at = "2026-12-08T00:00:03Z".into();
            rt.store.upsert_subagent_run_monotone(&mut run).unwrap();
            assert_eq!(run.status_rev, 2);

            // 3. subagent_subscribe arrives after the terminal transition and must immediately return
            //    the redacted authoritative terminal status alongside any new turns.
            let (out_tx, mut out_rx) = mpsc::channel::<Value>(16);
            let raw = json!({
                "type": "subagent_subscribe",
                "run_id": run_id,
                "after_seq": 1,
            })
            .to_string();
            assert!(!rt.handle_frame(&raw, &auth, &out_tx).await);

            let snap = out_rx
                .try_recv()
                .expect("expected authoritative terminal run_status frame on subscribe");
            assert_eq!(snap["type"], "subagent_stream");
            assert_eq!(snap["run_id"], run_id);
            assert_eq!(snap["event"]["kind"], "run_status");
            assert_eq!(snap["event"]["status"], terminal_status);
            assert_eq!(snap["event"]["run"]["status"], terminal_status);
            assert_eq!(snap["event"]["run"]["status_rev"], 2);
            assert_eq!(snap["event"]["run"]["finished_at"], "2026-12-08T00:00:03Z");
            assert_eq!(snap["event"]["run"]["cwd"], "");
            assert!(snap["event"]["run"]["worktree_path"].is_null());
            assert!(out_rx.try_recv().is_err());
        }

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn subagent_subscribe_resends_authoritative_status_when_out_queue_is_full() {
        let (dir, rt) = temp_rt("subagent_subscribe_queue_full", false);
        let auth = HostAuthStore {
            server_url: "http://127.0.0.1:1".into(),
            host_id: Some("host-test".into()),
            host_token: None,
            access_token: String::new(),
            refresh_token: None,
            host_name: None,
        };

        let run_id = "run-queue-full";
        let mut run = crate::store::SubagentRun {
            id: run_id.into(),
            conversation_id: "conv-sub".into(),
            status: "running".into(),
            cwd: "/secret/local/repo".into(),
            worktree_path: Some("/secret/local/wt".into()),
            updated_at: "2026-12-08T00:00:01Z".into(),
            ..Default::default()
        };
        rt.store.upsert_subagent_run_monotone(&mut run).unwrap();
        rt.store
            .upsert_subagent_turn(&crate::store::SubagentTurn {
                id: "t1".into(),
                session_id: run_id.into(),
                seq: 1,
                role: "assistant".into(),
                status: "completed".into(),
                payload: json!({ "text": "step 1" }),
                created_at: "2026-12-08T00:00:01Z".into(),
                updated_at: "2026-12-08T00:00:01Z".into(),
            })
            .unwrap();
        rt.store
            .upsert_subagent_turn(&crate::store::SubagentTurn {
                id: "t2".into(),
                session_id: run_id.into(),
                seq: 2,
                role: "assistant".into(),
                status: "completed".into(),
                payload: json!({ "text": "step 2" }),
                created_at: "2026-12-08T00:00:02Z".into(),
                updated_at: "2026-12-08T00:00:02Z".into(),
            })
            .unwrap();

        // Fill the bounded outbound queue completely before subagent_subscribe arrives.
        let (out_tx, mut out_rx) = mpsc::channel::<Value>(2);
        out_tx
            .try_send(json!({ "type": "filler", "idx": 1 }))
            .unwrap();
        out_tx
            .try_send(json!({ "type": "filler", "idx": 2 }))
            .unwrap();

        let raw = json!({
            "type": "subagent_subscribe",
            "run_id": run_id,
            "after_seq": 1,
        })
        .to_string();

        // handle_frame must NOT block the connection select! write loop even when out_tx is full.
        let should_stop = tokio::time::timeout(
            Duration::from_millis(500),
            rt.handle_frame(&raw, &auth, &out_tx),
        )
        .await
        .expect("handle_frame must not block when outbound queue is full");
        assert!(!should_stop);

        // Run reaches terminal status while the resent snapshot is waiting for queue capacity.
        run.status = "completed".into();
        run.summary = Some("done while queued".into());
        run.finished_at = Some("2026-12-08T00:00:03Z".into());
        run.updated_at = "2026-12-08T00:00:03Z".into();
        rt.store.upsert_subagent_run_monotone(&mut run).unwrap();
        assert_eq!(run.status_rev, 2);

        // Drain the two filler frames to simulate the write loop freeing capacity.
        assert_eq!(out_rx.recv().await.unwrap()["idx"], 1);
        assert_eq!(out_rx.recv().await.unwrap()["idx"], 2);

        // The spawned resend task must deliver the fresh redacted authoritative terminal status
        // first, followed by the replayed turn frame.
        let snap = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .expect("timed out waiting for resent run_status frame")
            .expect("expected resent run_status frame");
        assert_eq!(snap["type"], "subagent_stream");
        assert_eq!(snap["run_id"], run_id);
        assert_eq!(snap["event"]["kind"], "run_status");
        assert_eq!(snap["event"]["status"], "completed");
        assert_eq!(snap["event"]["run"]["status"], "completed");
        assert_eq!(snap["event"]["run"]["status_rev"], 2);
        assert_eq!(snap["event"]["run"]["cwd"], "");
        assert!(snap["event"]["run"]["worktree_path"].is_null());

        let turn = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .expect("timed out waiting for resent turn frame")
            .expect("expected resent turn frame");
        assert_eq!(turn["type"], "subagent_stream");
        assert_eq!(turn["run_id"], run_id);
        assert_eq!(turn["seq"], 2);
        assert_eq!(turn["event"]["kind"], "turn");
        assert_eq!(turn["event"]["turn"]["id"], "t2");

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn security_parity_cloud_control_and_untrusted_headless() {
        let (dir, rt) = temp_rt("sec", false);
        let p = rt.set_cloud_control(false).unwrap();
        assert!(!p.cloud_control_enabled);
        assert!(rt.task.lock().unwrap().is_none());

        // Unsafe probe env blocked
        let mut bad_env = HashMap::new();
        bad_env.insert("NODE_OPTIONS".into(), "--require evil.js".into());
        assert!(probe_agent_full("codex", "codex-acp", &bad_env)
            .await
            .is_err());

        // Remote allow_all downgraded when allow_all_local=false + --trust-agents=false rejects
        let mut msg = crate::PromptStartMsg {
            session_id: "s1".into(),
            run_id: None,
            acp_session_key: None,
            cwd: dir.to_string_lossy().into_owned(),
            agent: crate::AgentConfig {
                id: None,
                preset: "codex".into(),
                cmd: "codex-acp".into(),
                env: HashMap::new(),
            },
            model: String::new(),
            thinking_level: String::new(),
            permission_policy: "allow_all".into(),
            text: "hi".into(),
            files: vec![],
            attachments: vec![],
            supervisor_mode: false,
            isolate_default_customizations: false,
            wakeup_id: None,
            wakeup_token: None,
            server_http_url: None,
            worker_progress_token: None,
            use_worktree: false,
            task_id: None,
            base_branch: None,
            mcp_servers: vec![],
            allowed_mcp_prefix: None,
            system_prompt: None,
            subagent_mode: None,
        };
        let err = rt.authorize_legacy_prompt(&mut msg).await.unwrap_err();
        assert_eq!(msg.permission_policy, "auto_read");
        assert!(err.contains("--trust-agents"));

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn review_regressions_echo_race_disabled_lease_grants_and_brain_rowid() {
        let (dir, rt) = temp_rt("rev", false);

        // 1. P1 #2: echo arrives BEFORE reply insertion -> directly promoted to `ready` with reply_to
        let now = Utc::now().to_rfc3339();
        rt.store
            .record_processed_message(&ProcessedMessage {
                dedupe_key: "client:cm-early".into(),
                conversation_id: "c1".into(),
                client_msg_id: Some("cm-early".into()),
                server_msg_id: Some("srv-early".into()),
                server_seq: Some(7),
                created_at: now.clone(),
            })
            .unwrap();
        let mut pr = PendingReply {
            id: "r-early".into(),
            conversation_id: "c1".into(),
            source_client_msg_id: "cm-early".into(),
            reply_to_server_msg_id: None,
            server_msg_id: None,
            reply_client_msg_id: "rc-early".into(),
            content: "hello".into(),
            subagent_refs: Value::Null,
            status: "waiting_echo".into(),
            error_text: None,
            attempts: 0,
            created_at: now.clone(),
            updated_at: now.clone(),
            ..Default::default()
        };
        rt.store
            .insert_pending_reply_with_echo_check(&mut pr)
            .unwrap();
        assert_eq!(pr.status, "ready");
        assert_eq!(pr.reply_to_server_msg_id.as_deref(), Some("srv-early"));

        // 2. P2 #20: echo beats local IPC -> send_local_supervisor_message rejects duplicate client_msg_id
        rt.store
            .record_processed_message(&ProcessedMessage {
                dedupe_key: "server:srv-race".into(),
                conversation_id: "c1".into(),
                client_msg_id: Some("cm-race".into()),
                server_msg_id: Some("srv-race".into()),
                server_seq: Some(8),
                created_at: now.clone(),
            })
            .unwrap();
        assert!(rt
            .send_local_supervisor_message(
                "c1", "cm-race", "dup", "u-owner", "Owner", None, None, None
            )
            .is_err());

        // 3. P1 #5: viewer lease rejected; disabled supervisor blocks local send & cron
        rt.store
            .replace_grants_for_host(
                Some("h1"),
                &[
                    GrantEntry {
                        user_id: "u-owner".into(),
                        role: "owner".into(),
                    },
                    GrantEntry {
                        user_id: "u-view".into(),
                        role: "viewer".into(),
                    },
                ],
                9,
                3600,
                true,
            )
            .unwrap();
        assert!(rt
            .send_local_supervisor_message(
                "c1", "cm-view", "hi", "u-view", "Viewer", None, None, None
            )
            .is_err());
        rt.store
            .put_kv(
                "remote_supervisor_meta",
                &json!({ "disabled": true, "trigger_policy": "owner_only" }).to_string(),
            )
            .unwrap();
        assert!(rt
            .send_local_supervisor_message(
                "c1", "cm-dis", "hi", "u-owner", "Owner", None, None, None
            )
            .is_err());
        assert_eq!(rt.engine.tick_due_schedules(), 0);

        // 4. P1 #16: authoritative sync accepts regressed version after backup restore
        rt.store
            .replace_grants_for_host(
                Some("h1"),
                &[GrantEntry {
                    user_id: "u-new".into(),
                    role: "operator".into(),
                }],
                1,
                3600,
                false,
            )
            .unwrap();
        assert_eq!(
            rt.store.list_grants().unwrap().len(),
            2,
            "non-authoritative regression dropped"
        );
        rt.store
            .replace_grants_for_host(
                Some("h1"),
                &[GrantEntry {
                    user_id: "u-new".into(),
                    role: "operator".into(),
                }],
                1,
                3600,
                true,
            )
            .unwrap();
        let after = rt.store.list_grants().unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].user_id, "u-new");

        // 5. P2 #21: append_brain_event returns real incrementing rowid
        let e1 = rt
            .store
            .append_brain_event("br1", "c1", "step", &json!({"label":"a"}))
            .unwrap();
        let e2 = rt
            .store
            .append_brain_event("br1", "c1", "step", &json!({"label":"b"}))
            .unwrap();
        assert!(e2.id > e1.id);
        assert_eq!((e1.seq, e2.seq), (1, 2));

        // 6. P1 #3: non-viewer blocked from get/read_subagent_output/read_subagent_diff
        rt.store
            .upsert_subagent_run(&crate::store::SubagentRun {
                id: "run-secret".into(),
                conversation_id: "c1".into(),
                summary: Some("secret diff".into()),
                ..Default::default()
            })
            .unwrap();
        let tools = rt.engine.tools();
        let no_grant_ctx = crate::tools::ToolCallContext {
            brain_run_id: "b1".into(),
            conversation_id: "c1".into(),
            conv_type: "group".into(),
            source_client_msg_id: String::new(),
            source_server_msg_id: None,
            requester_user_id: "stranger".into(),
            requester_host_role: None,
            trigger_kind: "chat_message".into(),
            host_id: "h1".into(),
            attachments: Vec::new(),
            ai_context: None,
        };
        assert_eq!(
            tools
                .read_only
                .get_subagent(&no_grant_ctx, &json!({"run_id":"run-secret"}))
                .0,
            403
        );
        assert_eq!(
            tools
                .read_only
                .read_subagent_output(&no_grant_ctx, &json!({"run_id":"run-secret"}))
                .0,
            403
        );
        assert_eq!(
            tools
                .read_only
                .read_subagent_diff(&no_grant_ctx, &json!({"run_id":"run-secret"}))
                .0,
            403
        );
        let other_conv_ctx = crate::tools::ToolCallContext {
            conversation_id: "c-other".into(),
            requester_host_role: Some("viewer".into()),
            ..no_grant_ctx
        };
        assert_eq!(
            tools
                .read_only
                .get_subagent(&other_conv_ctx, &json!({"run_id":"run-secret"}))
                .0,
            404
        );
        assert_eq!(
            tools
                .read_only
                .read_subagent_output(&other_conv_ctx, &json!({"run_id":"run-secret"}))
                .0,
            404
        );
        assert_eq!(
            tools
                .read_only
                .read_subagent_diff(&other_conv_ctx, &json!({"run_id":"run-secret"}))
                .0,
            404
        );

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_parses_ui_pair_command_and_rejects_unknown_flags() {
        let ui_cmd: Vec<String> = [
            "chat-host",
            "pair",
            "--server",
            "http://127.0.0.1:28080",
            "--code",
            "ACP-1234",
            "--name",
            "DevBox",
            "--no-run",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        match parse_cli_args(&ui_cmd).expect("UI pair cmd should parse") {
            CliAction::Run(r) => {
                assert_eq!(r.server.as_deref(), Some("http://127.0.0.1:28080"));
                assert_eq!(r.pair.as_deref(), Some("ACP-1234"));
                assert_eq!(r.name.as_deref(), Some("DevBox"));
                assert!(r.no_run);
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let legacy: Vec<String> = [
            "chat-host",
            "--server",
            "http://127.0.0.1:28080",
            "--pair",
            "ACP-9999",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(matches!(parse_cli_args(&legacy), Ok(CliAction::Run(_))));

        let bad: Vec<String> = ["chat-host", "--bogus"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(parse_cli_args(&bad).is_err());

        let missing_code: Vec<String> = ["chat-host", "pair", "--server", "http://127.0.0.1:28080"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(parse_cli_args(&missing_code).is_err());

        // identity add 禁止混传 --profile 与兼容参数 --agent / --model / --thinking
        let mix_agent: Vec<String> = [
            "chat-host",
            "identity",
            "add",
            "--name",
            "dev",
            "--profile",
            "p1",
            "--agent",
            "a1",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(parse_cli_args(&mix_agent).is_err());

        let mix_model: Vec<String> = [
            "chat-host",
            "identity",
            "add",
            "--name",
            "dev",
            "--profile",
            "p1",
            "--model",
            "m1",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(parse_cli_args(&mix_model).is_err());

        let mix_thinking: Vec<String> = [
            "chat-host",
            "identity",
            "add",
            "--name",
            "dev",
            "--profile",
            "p1",
            "--thinking",
            "low",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(parse_cli_args(&mix_thinking).is_err());

        assert!(is_fatal_ws_close_code(4003));
        assert!(!is_fatal_ws_close_code(1013));
    }

    #[test]
    fn identity_add_profile_prefers_exact_id_over_colliding_name() {
        let dir = std::env::temp_dir().join(format!("chat-cli-id-{}", Uuid::new_v4()));
        let store = HostStore::open(&dir).unwrap();
        store
            .upsert_agent(&LocalAgent {
                id: "ag-1".into(),
                preset: "codex".into(),
                name: "Codex".into(),
                cmd: "codex-acp".into(),
                ..Default::default()
            })
            .unwrap();
        // 档位 A 的 name 恰好等于档位 B 的 id
        store
            .upsert_model_profile(&ModelProfile {
                id: "prof-a".into(),
                name: "prof-b".into(),
                agent_id: "ag-1".into(),
                model: "model-a".into(),
                ..Default::default()
            })
            .unwrap();
        store
            .upsert_model_profile(&ModelProfile {
                id: "prof-b".into(),
                name: "真正的 B".into(),
                agent_id: "ag-1".into(),
                model: "model-b".into(),
                ..Default::default()
            })
            .unwrap();
        drop(store);

        let args: Vec<String> = [
            "chat-host",
            "identity",
            "add",
            "--name",
            "精确ID测试",
            "--profile",
            "prof-b=后端",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let action = parse_cli_args(&args).unwrap();
        execute_cli_store_action(action, &dir).unwrap();
        let store = HostStore::open(&dir).unwrap();
        let ident = store.find_identity_by_name("精确ID测试").unwrap().unwrap();
        assert_eq!(ident.profiles[0].profile_id, "prof-b");
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn remote_rpc_redacts_subagent_absolute_paths() {
        let dir = std::env::temp_dir().join(format!("chat-redact-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        rt.store
            .upsert_subagent_run(&SubagentRun {
                id: "run-path".into(),
                conversation_id: "c1".into(),
                project_name: "demo".into(),
                cwd: r"C:\Users\alice\secret\demo".into(),
                worktree_path: Some(r"C:\Users\alice\.chat-worktrees\wt1".into()),
                status: "completed".into(),
                ..Default::default()
            })
            .unwrap();
        let detail = rt
            .handle_rpc("subagent_detail", json!({ "run_id": "run-path" }))
            .await
            .unwrap();
        assert_eq!(detail["run"]["project_name"], "demo");
        assert_eq!(detail["run"]["cwd"], "");
        assert!(detail["run"]["worktree_path"].is_null());

        let list = rt
            .handle_rpc("subagent_list", json!({ "conversation_id": "c1" }))
            .await
            .unwrap();
        assert_eq!(list["runs"][0]["cwd"], "");
        assert!(list["runs"][0]["worktree_path"].is_null());

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn host_runtime_file_download_and_reply_upload_roundtrip() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen_msg_body: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let seen_upload: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));
        let seen_msg_clone = seen_msg_body.clone();
        let seen_upload_clone = seen_upload.clone();

        let server_task = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 65536];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("");
                if first_line.starts_with("GET /v1/host-runtime/files/att-in-1") {
                    let body = b"\x89PNG\r\n\x1a\nhello";
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                } else if first_line.starts_with("POST /v1/host-runtime/files") {
                    assert!(
                        req.contains("multipart/form-data"),
                        "expected multipart upload"
                    );
                    *seen_upload_clone.lock().unwrap() = true;
                    let resp_body = json!({
                        "id": "att-out-99",
                        "name": "out.txt",
                        "mime": "text/plain",
                        "size": 5
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if first_line.starts_with("POST /v1/host-runtime/messages") {
                    if let Some((_, body_str)) = req.split_once("\r\n\r\n") {
                        if let Ok(v) = serde_json::from_str::<Value>(body_str.trim()) {
                            *seen_msg_clone.lock().unwrap() = Some(v);
                        }
                    }
                    let resp_body = json!({ "id": "srv-msg-1", "seq": 10 }).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("chat-daemon-mm-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        let auth = HostAuthStore {
            server_url: format!("http://127.0.0.1:{port}"),
            host_id: Some("host-1".into()),
            host_token: Some("tok-secret".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("TestHost".into()),
        };
        *rt.auth.lock().unwrap() = Some(auth.clone());

        // 1) handle_inbox_message 下载并暂存无正文图片附件 + 引用预览
        rt.handle_inbox_message(&json!({
            "conversation_id": "conv-mm",
            "message_id": "sm-in-1",
            "client_msg_id": "cm-in-1",
            "seq": 1,
            "sender_user_id": "u1",
            "sender_name": "Alice",
            "sender_role": "owner",
            "content": "",
            "attachment": {
                "id": "att-in-1",
                "file_name": "photo.png",
                "mime": "image/png",
                "size": 13
            },
            "reply_to_preview": {
                "message_id": "sm-0",
                "seq": 0,
                "sender_name": "Bot",
                "excerpt": "发图给我",
                "kind": "text",
                "deleted": false
            }
        }))
        .await;

        let cached = rt.store.list_cached_messages("conv-mm", 10).unwrap();
        assert_eq!(cached.len(), 1);
        let att = cached[0].attachment.as_ref().expect("attachment staged");
        assert_eq!(att.file_name, "photo.png");
        assert!(std::path::Path::new(att.local_path.as_deref().unwrap()).exists());
        assert_eq!(
            cached[0]
                .reply_to_preview
                .as_ref()
                .map(|q| q.sender_name.as_str()),
            Some("Bot")
        );

        // 2) sync_pending_reply 先上传附件再发送带 attachment_id 的消息
        let out_staged = rt
            .stage_local_attachment("out.txt", "text/plain", b"hello")
            .unwrap();
        let out_path = out_staged.local_path.clone().unwrap();
        assert_eq!(rt.read_staged_attachment(&out_path).unwrap(), b"hello");

        let reply = PendingReply {
            id: "pr-mm-1".into(),
            conversation_id: "conv-mm".into(),
            brain_run_id: None,
            source_client_msg_id: "cm-in-1".into(),
            reply_to_server_msg_id: None,
            server_msg_id: None,
            reply_client_msg_id: "rcm-mm-1".into(),
            content: "".into(),
            subagent_refs: json!([]),
            attachment_path: Some(out_path),
            attachment_name: Some("out.txt".into()),
            attachment_mime: Some("text/plain".into()),
            attachment_id: None,
            status: "ready".into(),
            error_text: None,
            attempts: 0,
            created_at: Utc::now().to_rfc3339(),
            updated_at: Utc::now().to_rfc3339(),
        };
        rt.store.insert_pending_reply(&reply).unwrap();
        rt.sync_pending_reply(reply).await;

        assert!(
            *seen_upload.lock().unwrap(),
            "file upload endpoint should be called"
        );
        let posted = seen_msg_body
            .lock()
            .unwrap()
            .clone()
            .expect("message posted");
        assert_eq!(posted["attachment_id"], "att-out-99");
        assert_eq!(posted["content"], "");

        // 3) send_local_supervisor_message 支持无正文纯附件消息
        let run_id = rt
            .send_local_supervisor_message(
                "conv-mm",
                "cm-local-att",
                "",
                "u1",
                "Alice",
                None,
                Some(out_staged),
                None,
            )
            .unwrap();
        assert!(!run_id.is_empty());

        let _ = server_task.await;
        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn inbox_transient_503_does_not_dedupe_and_redelivery_stages_attachment() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let blip_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let blip_hits_clone = blip_hits.clone();
        let down_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let down_hits_clone = down_hits.clone();

        let server_task = tokio::spawn(async move {
            // 2 hits for att-blip (503 then 200 via in-place retry)
            // + 4 hits for att-down first delivery (all 503) + 1 hit for att-down redelivery (200)
            // + 1 hit for att-missing (404)
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("");
                if first_line.starts_with("GET /v1/host-runtime/files/att-blip") {
                    let hit = blip_hits_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if hit == 0 {
                        let resp = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        let body = b"\x89PNG\r\n\x1a\nok";
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                    }
                } else if first_line.starts_with("GET /v1/host-runtime/files/att-down") {
                    let hit = down_hits_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if hit < 4 {
                        let resp = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        let body = b"\x89PNG\r\n\x1a\nok";
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                    }
                } else if first_line.starts_with("GET /v1/host-runtime/files/att-missing") {
                    let resp =
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("chat-daemon-retry-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        *rt.auth.lock().unwrap() = Some(HostAuthStore {
            server_url: format!("http://127.0.0.1:{port}"),
            host_id: Some("host-1".into()),
            host_token: Some("tok-secret".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("TestHost".into()),
        });

        // 1) Single 503 blip recovers automatically via bounded in-place retry on the same delivery
        let msg_blip = json!({
            "conversation_id": "conv-blip",
            "message_id": "sm-blip-1",
            "client_msg_id": "cm-blip-1",
            "seq": 1,
            "sender_id": "u1",
            "sender_name": "Alice",
            "content": "",
            "attachment": {
                "id": "att-blip",
                "file_name": "diagram.png",
                "mime": "image/png",
                "size": 10
            }
        });
        let (ack_blip, echo_blip) = rt.handle_inbox_message(&msg_blip).await;
        assert_eq!(ack_blip, Some(("conv-blip".to_string(), 1)));
        assert!(!echo_blip);
        assert_eq!(blip_hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        let blip_cached = rt.store.list_cached_messages("conv-blip", 10).unwrap();
        assert_eq!(blip_cached.len(), 1);
        assert!(blip_cached[0]
            .attachment
            .as_ref()
            .and_then(|a| a.local_path.as_deref())
            .is_some_and(|p| std::path::Path::new(p).exists()));

        // 2) Persistent 503 exhausting all in-place retries must NOT ack, must NOT dedupe,
        //    AND must hold back ACKs for later seqs in the same conversation so server delivered_seq
        //    never advances past seq=1.
        let msg_down = json!({
            "conversation_id": "conv-retry",
            "message_id": "sm-down-1",
            "client_msg_id": "cm-down-1",
            "seq": 1,
            "sender_id": "u1",
            "sender_name": "Alice",
            "content": "",
            "attachment": {
                "id": "att-down",
                "file_name": "outage.png",
                "mime": "image/png",
                "size": 10
            }
        });
        let (ack1, echo1) = rt.handle_inbox_message(&msg_down).await;
        assert_eq!(ack1, None);
        assert!(!echo1);
        assert!(rt
            .store
            .get_processed_by_server_id("sm-down-1")
            .unwrap()
            .is_none());
        assert!(rt
            .store
            .list_cached_messages("conv-retry", 10)
            .unwrap()
            .is_empty());

        // Subsequent message (seq=2) in the same conversation must NOT emit ACK while seq=1 is blocked
        let msg_later = json!({
            "conversation_id": "conv-retry",
            "message_id": "sm-later-2",
            "client_msg_id": "cm-later-2",
            "seq": 2,
            "sender_id": "u1",
            "sender_name": "Alice",
            "content": "later text"
        });
        let (ack_later, _) = rt.handle_inbox_message(&msg_later).await;
        assert_eq!(
            ack_later, None,
            "must hold back ACK for seq=2 while seq=1 is unacked so GREATEST(delivered_seq) cannot skip seq=1"
        );

        // Redelivery of seq=1 succeeds -> stages attachment, clears block, and ACKs seq=1
        let (ack2, echo2) = rt.handle_inbox_message(&msg_down).await;
        assert_eq!(ack2, Some(("conv-retry".to_string(), 1)));
        assert!(!echo2);
        assert!(rt
            .store
            .get_processed_by_server_id("sm-down-1")
            .unwrap()
            .is_some());

        // Permanent 404 (seq=3) -> ACKs and records message without local_path so inbox doesn't stall
        let msg_missing = json!({
            "conversation_id": "conv-retry",
            "message_id": "sm-missing-3",
            "client_msg_id": "cm-missing-3",
            "seq": 3,
            "sender_id": "u1",
            "sender_name": "Alice",
            "content": "missing file",
            "attachment": {
                "id": "att-missing",
                "file_name": "gone.pdf",
                "mime": "application/pdf",
                "size": 10
            }
        });
        let (ack3, _) = rt.handle_inbox_message(&msg_missing).await;
        assert_eq!(ack3, Some(("conv-retry".to_string(), 3)));
        let cached_all = rt.store.list_cached_messages("conv-retry", 10).unwrap();
        let m3 = cached_all
            .iter()
            .find(|m| m.id == "sm-missing-3")
            .expect("m3 cached");
        assert!(m3.attachment.as_ref().unwrap().local_path.is_none());

        let _ = server_task.await;
        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn inbox_download_rechecks_local_ipc_echo_to_prevent_double_wakeup() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::oneshot;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (req_arrived_tx, req_arrived_rx) = oneshot::channel::<()>();
        let (release_resp_tx, release_resp_rx) = oneshot::channel::<()>();

        let server_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let _ = req_arrived_tx.send(());
                let _ = release_resp_rx.await;
                let body = b"\x89PNG\r\n\x1a\nok";
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(header.as_bytes()).await;
                let _ = sock.write_all(body).await;
            }
        });

        let dir = std::env::temp_dir().join(format!("chat-daemon-echo-race-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        *rt.auth.lock().unwrap() = Some(HostAuthStore {
            server_url: format!("http://127.0.0.1:{port}"),
            host_id: Some("host-1".into()),
            host_token: Some("tok-secret".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("TestHost".into()),
        });

        let inbox_frame = json!({
            "conversation_id": "conv-race",
            "message_id": "sm-race-1",
            "client_msg_id": "cm-race-1",
            "seq": 7,
            "sender_id": "u1",
            "sender_name": "Alice",
            "content": "hello",
            "attachment": {
                "id": "att-race",
                "file_name": "race.png",
                "mime": "image/png",
                "size": 10
            }
        });

        let rt_inbox = rt.clone();
        let inbox_task =
            tokio::spawn(async move { rt_inbox.handle_inbox_message(&inbox_frame).await });

        // Wait until inbox handler is actively paused inside the HTTP attachment GET
        req_arrived_rx.await.unwrap();

        // While attachment download is in-flight, local IPC records the same client_msg_id
        rt.store
            .record_processed_message(&ProcessedMessage {
                dedupe_key: "client:cm-race-1".into(),
                conversation_id: "conv-race".into(),
                client_msg_id: Some("cm-race-1".into()),
                server_msg_id: None,
                server_seq: None,
                created_at: Utc::now().to_rfc3339(),
            })
            .unwrap();

        // Release HTTP response
        let _ = release_resp_tx.send(());

        let (ack, was_echo_hit) = inbox_task.await.unwrap();
        assert_eq!(ack, Some(("conv-race".to_string(), 7)));
        assert!(
            was_echo_hit,
            "post-download re-check must detect local IPC client_msg_id and treat as echo hit"
        );
        // Must NOT have inserted a duplicate server:sm-race-1 row or triggered a second wakeup
        let bound = rt
            .store
            .get_processed_by_client_id("cm-race-1")
            .unwrap()
            .expect("client processed row bound");
        assert_eq!(bound.server_msg_id.as_deref(), Some("sm-race-1"));
        assert!(
            rt.store
                .list_cached_messages("conv-race", 10)
                .unwrap()
                .is_empty(),
            "echo hit after download must not duplicate cached message or trigger second wakeup"
        );

        let _ = server_task.await;
        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dispatch_inbox_message_recovers_on_same_connection_after_repeated_503_and_acks_in_order(
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_srv = attempts.clone();

        let server_task = tokio::spawn(async move {
            // Return 503 for the first 6 attempts (> old 4 fast retries), then 200 OK on attempt 7
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let n = attempts_srv.fetch_add(1, Ordering::SeqCst) + 1;
                if n <= 6 {
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy",
                        )
                        .await;
                } else {
                    let body = b"\x89PNG\r\n\x1a\nrecovered-in-conn";
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                    break;
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("chat-daemon-inconn-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        rt.set_inbox_retry_delays_ms(vec![15, 20, 25]);
        *rt.auth.lock().unwrap() = Some(HostAuthStore {
            server_url: format!("http://127.0.0.1:{port}"),
            host_id: Some("host-1".into()),
            host_token: Some("tok-secret".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("TestHost".into()),
        });

        let (out_tx, mut out_rx) = mpsc::channel::<Value>(16);

        // Dispatch seq=10 with attachment that fails 503 six times before recovering
        rt.dispatch_inbox_message(
            json!({
                "conversation_id": "conv-inconn",
                "message_id": "sm-10",
                "seq": 10,
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "please inspect",
                "attachment": {
                    "id": "att-recover",
                    "file_name": "shot.png",
                    "mime": "image/png",
                    "size": 25
                }
            }),
            out_tx.clone(),
        );
        // Dispatch seq=11 (plain text, succeeds immediately) while seq=10 is still retrying
        rt.dispatch_inbox_message(
            json!({
                "conversation_id": "conv-inconn",
                "message_id": "sm-11",
                "seq": 11,
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "follow up text"
            }),
            out_tx.clone(),
        );

        // Wait until seq=10 recovers on attempt 7 (same connection, no redelivery)
        let ack = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("must receive ordered ACK once attachment service recovers")
            .expect("channel open");
        assert_eq!(ack["type"], "supervisor_inbox_ack");
        assert_eq!(ack["conversation_id"], "conv-inconn");
        // Ordered watermark: seq=11 was held until seq=10 succeeded, then advanced directly to 11
        assert_eq!(ack["seq"], 11);
        assert!(
            attempts.load(Ordering::SeqCst) >= 7,
            "expected >= 7 attempts across backoff retries, got {}",
            attempts.load(Ordering::SeqCst)
        );

        // Verify seq=10 was staged and cached with local_path
        let cached = rt.store.list_cached_messages("conv-inconn", 10).unwrap();
        let m10 = cached
            .iter()
            .find(|m| m.id == "sm-10")
            .expect("seq=10 cached after in-connection recovery");
        assert!(m10
            .attachment
            .as_ref()
            .and_then(|a| a.local_path.as_deref())
            .is_some());

        let _ = server_task.await;
        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handle_frame_inbox_attachment_download_does_not_block_ws_read_loop() {
        use tokio::io::AsyncReadExt;
        use tokio::net::TcpListener;
        use tokio::sync::oneshot;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (hold_tx, hold_rx) = oneshot::channel::<()>();

        let server_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                // Intentionally hang until test finishes
                let _ = hold_rx.await;
            }
        });

        let dir = std::env::temp_dir().join(format!("chat-daemon-nonblock-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        let auth = HostAuthStore {
            server_url: format!("http://127.0.0.1:{port}"),
            host_id: Some("host-1".into()),
            host_token: Some("tok-secret".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("TestHost".into()),
        };
        *rt.auth.lock().unwrap() = Some(auth.clone());

        let (out_tx, _out_rx) = mpsc::channel::<Value>(16);
        let frame = json!({
            "type": "supervisor_inbox_msg",
            "conversation_id": "conv-hang",
            "message_id": "sm-hang",
            "seq": 1,
            "sender_id": "u1",
            "sender_name": "Alice",
            "content": "hanging file",
            "attachment": {
                "id": "att-hang",
                "file_name": "big.bin",
                "mime": "application/octet-stream",
                "size": 100
            }
        })
        .to_string();

        let started = std::time::Instant::now();
        let should_stop = rt.handle_frame(&frame, &auth, &out_tx).await;
        assert!(!should_stop);
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "handle_frame must return immediately instead of blocking WS read loop on attachment download"
        );

        rt.reset_inbox_pipeline();
        let _ = hold_tx.send(());
        server_task.abort();
        let _ = server_task.await;
        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn inbox_reconnect_replays_a_full_page_without_duplicate_wakeups() {
        let dir = tempfile::tempdir().unwrap();
        let rt =
            HostRuntime::with_data_dir(dir.path().to_path_buf(), HostRuntimeOptions::default())
                .unwrap();
        // Hold the first wakeup at reference lookup so every durable enqueue stays observable.
        rt.engine
            .set_bridge(crate::supervisor_engine::EngineBridge {
                fetch_messages_by_ids: Some(Arc::new(|_, _| Box::pin(std::future::pending()))),
                ..Default::default()
            });
        let mut cfg = rt.store.config().unwrap();
        cfg.driver_kind = "builtin_api".into();
        rt.store.set_config(&cfg).unwrap();

        for last in [201, 403] {
            let (tx, mut rx) = mpsc::channel(16);
            for seq in 1..=last {
                rt.dispatch_inbox_message(
                    json!({
                        "type": "supervisor_inbox_msg",
                        "conversation_id": "replay",
                        "message_id": format!("m-{seq}"),
                        "seq": seq,
                        "sender_id": "alice",
                        "sender_host_role": "owner",
                        "content": "hello",
                        "ai_context": {"referenced_message_ids": ["hold"]},
                    }),
                    tx.clone(),
                );
            }
            drop(tx);
            tokio::time::timeout(Duration::from_secs(15), async {
                let mut through = 0;
                while let Some(ack) = rx.recv().await {
                    assert_eq!(ack["type"], "supervisor_inbox_ack");
                    assert_eq!(ack["conversation_id"], "replay");
                    let seq = ack["seq"].as_i64().unwrap();
                    assert!(seq > through);
                    for n in through + 1..=seq {
                        let row = rt
                            .store
                            .get_processed_by_server_id(&format!("m-{n}"))
                            .unwrap();
                        assert_eq!(row.unwrap().server_seq, Some(n));
                    }
                    through = seq;
                }
                assert_eq!(through, last);
            })
            .await
            .expect("inbox drain stalled");
            let pending = rt.store.list_pending_wakeups().unwrap();
            assert_eq!(pending.len(), last as usize);
            assert!(pending.iter().map(|w| w.seq).eq(1..=last));
            // Lose all ACKs on the wire. The next connection replays the same server IDs.
            rt.reset_inbox_pipeline();
        }
        rt.shutdown_all().await;
    }

    #[tokio::test]
    async fn dispatch_inbox_message_prefetches_concurrently_but_commits_context_and_wakeups_in_seq_order(
    ) {
        use crate::supervisor_engine::{DriverTurnInput, DriverTurnOutput, SupervisorDriver};
        use futures_util::future::BoxFuture;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::oneshot;

        struct RecordingDriver {
            turns: Arc<Mutex<Vec<(String, Vec<StagedAttachment>)>>>,
            turn_tx: mpsc::UnboundedSender<String>,
        }
        impl SupervisorDriver for RecordingDriver {
            fn execute_turn(
                &self,
                input: DriverTurnInput,
                _event_sink: mpsc::Sender<Value>,
                _cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
                self.turns
                    .lock()
                    .unwrap()
                    .push((input.warm_prompt.clone(), input.attachments.clone()));
                let _ = self.turn_tx.send(input.warm_prompt);
                Box::pin(async {
                    Ok(DriverTurnOutput {
                        final_text: "ok".into(),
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

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (release_seq10_tx, release_seq10_rx) = oneshot::channel::<()>();
        let (seq10_started_tx, seq10_started_rx) = oneshot::channel::<()>();
        let (seq12_done_tx, seq12_done_rx) = oneshot::channel::<()>();

        let server_task = tokio::spawn(async move {
            let mut release_seq10_rx = Some(release_seq10_rx);
            let mut seq10_started_tx = Some(seq10_started_tx);
            let mut seq12_done_tx = Some(seq12_done_tx);
            let mut handles = Vec::new();
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                if req.contains("/att-slow-10") {
                    if let Some(tx) = seq10_started_tx.take() {
                        let _ = tx.send(());
                    }
                    let gate = release_seq10_rx.take();
                    handles.push(tokio::spawn(async move {
                        if let Some(rx) = gate {
                            let _ = rx.await;
                        }
                        let body = b"\x89PNG\r\n\x1a\nslow-attachment-10";
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                    }));
                } else if req.contains("/att-fast-12") {
                    let done_tx = seq12_done_tx.take();
                    handles.push(tokio::spawn(async move {
                        let body = b"fast-log-payload-12";
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                        if let Some(tx) = done_tx {
                            let _ = tx.send(());
                        }
                    }));
                }
            }
            for h in handles {
                let _ = h.await;
            }
        });

        let dir = std::env::temp_dir().join(format!("chat-daemon-order-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        rt.store
            .upsert_agent(&LocalAgent {
                id: "ag-order".into(),
                name: "OrderAgent".into(),
                cmd: "echo".into(),
                preset: "claude".into(),
                ..Default::default()
            })
            .unwrap();
        let mut cfg = rt.store.config().unwrap();
        cfg.driver_kind = "builtin_api".into();
        cfg.agent_id = Some("ag-order".into());
        rt.store.set_config(&cfg).unwrap();

        let turns = Arc::new(Mutex::new(Vec::new()));
        let (turn_tx, mut turn_rx) = mpsc::unbounded_channel::<String>();
        rt.engine.set_custom_driver(Arc::new(RecordingDriver {
            turns: turns.clone(),
            turn_tx,
        }));
        *rt.auth.lock().unwrap() = Some(HostAuthStore {
            server_url: format!("http://127.0.0.1:{port}"),
            host_id: Some("host-1".into()),
            host_token: Some("tok-secret".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("TestHost".into()),
        });

        let (out_tx, mut out_rx) = mpsc::channel::<Value>(16);

        // seq=10: message with slow attachment
        rt.dispatch_inbox_message(
            json!({
                "conversation_id": "conv-order",
                "message_id": "sm-10",
                "seq": 10,
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "看这张报错截图",
                "attachment": {
                    "id": "att-slow-10",
                    "file_name": "shot.png",
                    "mime": "image/png",
                    "size": 26
                }
            }),
            out_tx.clone(),
        );
        // seq=11: immediate text follow-up while seq=10 is still downloading
        rt.dispatch_inbox_message(
            json!({
                "conversation_id": "conv-order",
                "message_id": "sm-11",
                "seq": 11,
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "这里为什么会超时？"
            }),
            out_tx.clone(),
        );
        // seq=12: later message with a fast attachment that should prefetch concurrently
        rt.dispatch_inbox_message(
            json!({
                "conversation_id": "conv-order",
                "message_id": "sm-12",
                "seq": 12,
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "顺便看下日志",
                "attachment": {
                    "id": "att-fast-12",
                    "file_name": "trace.log",
                    "mime": "text/plain",
                    "size": 19
                }
            }),
            out_tx.clone(),
        );

        // Confirm seq=10 started downloading AND seq=12 prefetched concurrently while seq=10 is blocked
        tokio::time::timeout(Duration::from_secs(3), seq10_started_rx)
            .await
            .expect("seq=10 download must start")
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), seq12_done_rx)
            .await
            .expect("seq=12 attachment must prefetch concurrently while seq=10 is downloading")
            .unwrap();

        // Give any misplaced background commit/wakeup a window to wrongly fire
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            rt.store
                .list_cached_messages("conv-order", 10)
                .unwrap()
                .is_empty(),
            "follow-up seq=11/12 must not enter cached_messages while earlier seq=10 is still downloading"
        );
        assert!(
            turns.lock().unwrap().is_empty(),
            "follow-up seq=11/12 must not wake supervisor ahead of earlier seq=10"
        );
        assert!(
            out_rx.try_recv().is_err(),
            "ACK must not advance while seq=10 is still downloading"
        );

        // Release seq=10 download
        let _ = release_seq10_tx.send(());

        // Expect ordered ACK advancing to seq=12
        let ack = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("must receive ordered ACK once seq=10 completes")
            .expect("channel open");
        assert_eq!(ack["type"], "supervisor_inbox_ack");
        assert_eq!(ack["conversation_id"], "conv-order");
        assert_eq!(ack["seq"], 12);

        // Expect all 3 supervisor turns in strict seq order: 10 -> 11 -> 12
        for _ in 0..3 {
            tokio::time::timeout(Duration::from_secs(5), turn_rx.recv())
                .await
                .expect("expected supervisor wakeup turn")
                .expect("turn channel open");
        }

        let recorded = turns.lock().unwrap().clone();
        assert_eq!(recorded.len(), 3);
        assert!(
            recorded[0].0.contains("看这张报错截图"),
            "first turn must be seq=10, got: {}",
            recorded[0].0
        );
        assert_eq!(recorded[0].1.len(), 1);
        assert_eq!(recorded[0].1[0].file_name, "shot.png");
        assert!(recorded[0].1[0].local_path.is_some());

        assert!(
            recorded[1].0.contains("这里为什么会超时？"),
            "second turn must be seq=11 follow-up, got: {}",
            recorded[1].0
        );
        assert!(recorded[1].1.is_empty());

        assert!(
            recorded[2].0.contains("顺便看下日志"),
            "third turn must be seq=12, got: {}",
            recorded[2].0
        );
        assert_eq!(recorded[2].1.len(), 1);
        assert_eq!(recorded[2].1[0].file_name, "trace.log");
        assert!(recorded[2].1[0].local_path.is_some());

        let cached = rt.store.list_cached_messages("conv-order", 10).unwrap();
        let ids: Vec<&str> = cached.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["sm-10", "sm-11", "sm-12"]);

        let _ = server_task.await;
        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cli_supervisor_set_builtin_api_persists_locally_and_never_leaks_in_summary() {
        let dir = std::env::temp_dir().join(format!("chat-cli-api-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let args: Vec<String> = [
            "chat-host",
            "supervisor",
            "set",
            "--driver",
            "builtin_api",
            "--api-base-url",
            "https://api.example.com/v1",
            "--api-key",
            "sk-local-only-999",
            "--model",
            "gpt-4o",
            "--api-timeout-secs",
            "90",
            "--api-max-steps",
            "12",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let action = parse_cli_args(&args).unwrap();
        execute_cli_store_action(action, &dir).unwrap();

        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        let cfg = rt.store.config().unwrap();
        assert_eq!(cfg.driver_kind, "builtin_api");
        assert_eq!(cfg.api_base_url, "https://api.example.com/v1");
        assert_eq!(cfg.api_key, "sk-local-only-999");
        assert_eq!(cfg.model, "gpt-4o");
        assert_eq!(cfg.api_timeout_secs, Some(90));
        assert_eq!(cfg.api_max_steps, Some(12));

        let summary = rt
            .handle_rpc("supervisor_summary", json!({}))
            .await
            .unwrap();
        let summary_str = summary.to_string();
        assert!(!summary_str.contains("sk-local-only-999"));
        assert!(!summary_str.contains("api_key"));

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn supervisor_config_sync_persists_profile_md_and_driver_config() {
        let dir = std::env::temp_dir().join(format!("chat-sync-cfg-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();

        rt.apply_supervisor_config_sync(&json!({
            "bot_user_id": "bot-123",
            "driver_kind": "builtin_api",
            "profile_md": "# Host Instructions\nAlways run cargo test before replying.",
            "driver_config": {
                "model": "gpt-5.3-codex",
                "thinking_level": "high",
                "warm_ttl_secs": 1200,
                "max_parallel_subagents": 4,
                "allowed_global_mcp_prefixes": ["ai-memory"]
            }
        }));

        let cfg = rt.store.config().unwrap();
        assert_eq!(cfg.driver_kind, "builtin_api");
        assert_eq!(
            cfg.profile_md,
            "# Host Instructions\nAlways run cargo test before replying."
        );
        assert_eq!(cfg.model, "gpt-5.3-codex");
        assert_eq!(cfg.thinking_level, "high");
        assert_eq!(cfg.warm_ttl_secs, 1200);
        assert_eq!(cfg.max_parallel_subagents, 4);
        assert_eq!(
            cfg.allowed_global_mcp_prefixes,
            vec!["ai-memory".to_string()]
        );
        assert_eq!(rt.engine.supervisor_bot_id().as_deref(), Some("bot-123"));

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn supervisor_config_sync_frame_applies_timeout_secs_to_engine() {
        let dir = std::env::temp_dir().join(format!("chat-timeout-sync-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        assert_eq!(rt.engine.resolved_turn_timeout(), Duration::from_secs(600));

        let (tx, _rx) = mpsc::channel(8);
        let auth = HostAuthStore {
            server_url: "http://127.0.0.1:8080".into(),
            host_id: Some("host-1".into()),
            host_token: None,
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("BoxTimeout".into()),
        };
        let sync_frame = json!({
            "type": "supervisor_config_sync",
            "host_id": "host-1",
            "supervisor": {
                "bot_user_id": "bot-1",
                "username": "sup_test",
                "display_name": "测试主管",
                "driver_kind": "acp_cli",
                "driver_config": {
                    "model": "gpt-5",
                    "timeout_secs": 900
                },
                "trigger_policy": "owner_only",
                "allowed_sender_ids": [],
                "notify_conv_ids": [],
                "max_parallel_workers": 3,
                "max_hop_depth": 3,
                "disabled": false
            }
        });
        rt.handle_frame(&sync_frame.to_string(), &auth, &tx).await;
        assert_eq!(rt.engine.supervisor_bot_id().as_deref(), Some("bot-1"));
        assert_eq!(rt.engine.resolved_turn_timeout(), Duration::from_secs(900));

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn remote_rpc_enforces_security_redacts_secrets_and_supports_config_crud() {
        let dir = std::env::temp_dir().join(format!("chat-rpc-ctrl-{}", Uuid::new_v4()));
        let proj_dir = dir.join("my-project");
        std::fs::create_dir_all(&proj_dir).unwrap();

        // 1. Without trust_agents, untrusted custom cmd is rejected, default preset cmd succeeds
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        let untrusted_err = rt
            .handle_rpc(
                "host_upsert_agent",
                json!({
                    "agent": {
                        "preset": "custom",
                        "name": "Evil Agent",
                        "cmd": "sh -c evil"
                    }
                }),
            )
            .await
            .unwrap_err();
        assert!(untrusted_err.contains("--trust-agents"));

        let created = rt
            .handle_rpc(
                "host_upsert_agent",
                json!({
                    "agent": {
                        "preset": "codex",
                        "name": "Codex CLI",
                        "cmd": "codex-acp"
                    }
                }),
            )
            .await
            .unwrap();
        let agent_id = created["id"].as_str().unwrap().to_string();

        // Seed secret env directly in store and verify read & write-only update never leak it
        let mut stored = rt.store.get_agent(&agent_id).unwrap().unwrap();
        stored
            .env
            .insert("OPENAI_API_KEY".into(), "sk-super-secret".into());
        rt.store.upsert_agent(&stored).unwrap();

        let listed = rt.handle_rpc("host_list_agents", json!({})).await.unwrap();
        assert_eq!(listed["agents"].as_array().unwrap().len(), 1);
        assert_eq!(listed["agents"][0]["env"], json!({}));
        assert_eq!(listed["agents"][0]["env_keys"], json!(["OPENAI_API_KEY"]));
        assert_eq!(listed["agents"][0]["has_env_secrets"], json!(true));
        assert!(!listed.to_string().contains("sk-super-secret"));

        // Update agent without `env` field: secret must be preserved in SQLite and redacted in response
        let updated = rt
            .handle_rpc(
                "host_upsert_agent",
                json!({
                    "agent": {
                        "id": agent_id,
                        "preset": "codex",
                        "name": "Codex Main",
                        "cmd": "codex-acp",
                        "default_model": "gpt-5.3-codex",
                        "model_options": ["gpt-5.3-codex"]
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(updated["name"], "Codex Main");
        assert_eq!(updated["env"], json!({}));
        assert_eq!(updated["has_env_secrets"], json!(true));
        assert!(!updated.to_string().contains("sk-super-secret"));
        assert_eq!(
            rt.store
                .get_agent(&agent_id)
                .unwrap()
                .unwrap()
                .env
                .get("OPENAI_API_KEY")
                .map(String::as_str),
            Some("sk-super-secret")
        );

        // 2. Model profile + Identity (with MCP secret redaction) + Project + ScanRoot + Schedule + LocalConfig
        let prof = rt
            .handle_rpc(
                "host_upsert_model_profile",
                json!({
                    "profile": {
                        "name": "Codex Primary",
                        "agent_id": agent_id,
                        "model": "gpt-5.3-codex",
                        "thinking_level": "medium"
                    }
                }),
            )
            .await
            .unwrap();
        let prof_id = prof["id"].as_str().unwrap().to_string();

        // Seed an identity with MCP secrets and verify host_list_identities redacts env & headers
        rt.store
            .upsert_identity(&SubagentIdentity {
                id: "ident-sec".into(),
                name: "Reviewer".into(),
                profiles: vec![IdentityProfileBinding {
                    profile_id: prof_id.clone(),
                    preference: "review".into(),
                }],
                permission_policy: "auto_read".into(),
                mode: "read".into(),
                custom_mcp_servers: vec![CustomMcpServer {
                    name: "github".into(),
                    transport: "http".into(),
                    command: None,
                    args: vec![],
                    env: HashMap::from([("MCP_TOKEN".into(), "tok-secret".into())]),
                    url: Some("https://mcp.example.com".into()),
                    headers: HashMap::from([("Authorization".into(), "Bearer top-secret".into())]),
                }],
                ..Default::default()
            })
            .unwrap();
        let idents = rt
            .handle_rpc("host_list_identities", json!({}))
            .await
            .unwrap();
        assert!(!idents.to_string().contains("tok-secret"));
        assert!(!idents.to_string().contains("top-secret"));
        assert_eq!(
            idents["identities"][0]["custom_mcp_servers"][0]["env"],
            json!({})
        );
        assert_eq!(
            idents["identities"][0]["custom_mcp_servers"][0]["headers"],
            json!({})
        );
        assert_eq!(
            idents["identities"][0]["custom_mcp_servers"][0]["header_keys"],
            json!(["Authorization"])
        );

        let root = rt
            .handle_rpc(
                "host_upsert_scan_root",
                json!({ "root": { "path": dir.to_string_lossy(), "label": "workspace" } }),
            )
            .await
            .unwrap();
        assert!(root["id"].as_str().is_some());

        let proj = rt
            .handle_rpc(
                "host_upsert_project",
                json!({
                    "project": {
                        "name": "my-project",
                        "path": proj_dir.to_string_lossy(),
                        "description": "demo"
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(proj["name"], "my-project");

        let found = rt
            .handle_rpc("host_find_projects", json!({ "query": "my-project" }))
            .await
            .unwrap();
        assert!(!found["candidates"].as_array().unwrap().is_empty());

        let sched = rt
            .handle_rpc(
                "host_upsert_schedule",
                json!({
                    "schedule": {
                        "conversation_id": "conv-1",
                        "name": "Daily Check",
                        "schedule_kind": "cron",
                        "cron_expr": "0 9 * * *",
                        "prompt": "check health"
                    }
                }),
            )
            .await
            .unwrap();
        let sched_id = sched["id"].as_str().unwrap().to_string();
        rt.handle_rpc("host_delete_schedule", json!({ "id": sched_id }))
            .await
            .unwrap();

        let new_cfg = rt
            .handle_rpc(
                "host_set_supervisor_config",
                json!({
                    "config": {
                        "driver_kind": "acp_cli",
                        "agent_id": agent_id,
                        "model": "gpt-5.3-codex",
                        "thinking_level": "high",
                        "profile_md": "Updated remotely",
                        "allowed_global_mcp_prefixes": ["mem"],
                        "isolate_default_customizations": true,
                        "warm_ttl_secs": 600,
                        "warm_max_turns": 15,
                        "max_parallel_subagents": 2,
                        "max_blocked_tool_calls": 5,
                        "approval_timeout_secs": 300
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(new_cfg["profile_md"], "Updated remotely");

        // 3. Disabling cloud_control_enabled blocks remote mutations
        rt.set_cloud_control(false).unwrap();
        let blocked = rt
            .handle_rpc("host_delete_project", json!({ "id": proj["id"] }))
            .await
            .unwrap_err();
        assert!(blocked.contains("cloud_control_enabled"));

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn supervisor_config_patch_and_version_check() {
        let dir = std::env::temp_dir().join(format!("chat-cfg-ver-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = HostRuntime::with_data_dir(
            dir.clone(),
            HostRuntimeOptions {
                trust_agents: true,
                ..Default::default()
            },
        )
        .unwrap();

        let init = rt
            .handle_rpc("host_get_supervisor_config", json!({}))
            .await
            .unwrap();
        let v0 = init["config_version"].as_u64().unwrap();

        // Set initial fields with expected_version
        let saved1 = rt
            .handle_rpc(
                "host_set_supervisor_config",
                json!({
                    "expected_version": v0,
                    "model": "gpt-5.3-codex",
                    "warm_ttl_secs": 1200,
                    "profile_md": "v1 profile"
                }),
            )
            .await
            .unwrap();
        let v1 = saved1["config_version"].as_u64().unwrap();
        assert_eq!(v1, v0 + 1);
        assert_eq!(saved1["model"], "gpt-5.3-codex");
        assert_eq!(saved1["warm_ttl_secs"], 1200);

        // Stale expected_version must be rejected without modifying stored config
        let conflict = rt
            .handle_rpc(
                "host_set_supervisor_config",
                json!({
                    "expected_version": v0,
                    "model": "stale-overwrite"
                }),
            )
            .await
            .unwrap_err();
        assert!(conflict.contains("版本冲突"));

        // Field-level patch with latest version updates only patched fields
        let saved2 = rt
            .handle_rpc(
                "host_set_supervisor_config",
                json!({
                    "expected_version": v1,
                    "thinking_level": "high"
                }),
            )
            .await
            .unwrap();
        assert_eq!(saved2["config_version"].as_u64().unwrap(), v1 + 1);
        assert_eq!(saved2["model"], "gpt-5.3-codex");
        assert_eq!(saved2["warm_ttl_secs"], 1200);
        assert_eq!(saved2["profile_md"], "v1 profile");
        assert_eq!(saved2["thinking_level"], "high");

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mcp_credentials_only_inherited_when_target_unchanged() {
        let dir = std::env::temp_dir().join(format!("chat-mcp-bind-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = HostRuntime::with_data_dir(
            dir.clone(),
            HostRuntimeOptions {
                trust_agents: true,
                ..Default::default()
            },
        )
        .unwrap();

        rt.store
            .upsert_agent(&LocalAgent {
                id: "ag-mcp-1".into(),
                preset: "codex".into(),
                name: "Codex".into(),
                cmd: "codex-acp".into(),
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            })
            .unwrap();
        rt.store
            .upsert_model_profile(&ModelProfile {
                id: "prof-mcp-1".into(),
                name: "Primary".into(),
                agent_id: "ag-mcp-1".into(),
                model: "gpt-5.3-codex".into(),
                thinking_level: "medium".into(),
                ..Default::default()
            })
            .unwrap();
        rt.store
            .upsert_identity(&SubagentIdentity {
                id: "ident-mcp".into(),
                name: "SecReviewer".into(),
                profiles: vec![IdentityProfileBinding {
                    profile_id: "prof-mcp-1".into(),
                    preference: "review".into(),
                }],
                permission_policy: "auto_read".into(),
                mode: "read".into(),
                custom_mcp_servers: vec![
                    CustomMcpServer {
                        name: "gh".into(),
                        transport: "http".into(),
                        command: None,
                        args: vec![],
                        env: HashMap::new(),
                        url: Some("https://mcp.internal.example/v1".into()),
                        headers: HashMap::from([(
                            "Authorization".into(),
                            "Bearer secret-http".into(),
                        )]),
                    },
                    CustomMcpServer {
                        name: "local-tool".into(),
                        transport: "stdio".into(),
                        command: Some("npx".into()),
                        args: vec!["-y".into(), "@org/tool".into()],
                        env: HashMap::from([("API_KEY".into(), "secret-stdio".into())]),
                        url: None,
                        headers: HashMap::new(),
                    },
                ],
                ..Default::default()
            })
            .unwrap();

        // 1. Updating with unchanged target preserves secrets
        rt.handle_rpc(
            "host_upsert_identity",
            json!({
                "identity": {
                    "id": "ident-mcp",
                    "name": "SecReviewer Updated",
                    "profiles": [{ "profile_id": "prof-mcp-1", "preference": "review" }],
                    "permission_policy": "auto_read",
                    "mode": "read",
                    "custom_mcp_servers": [
                        {
                            "name": "gh",
                            "transport": "http",
                            "url": "https://mcp.internal.example/v1",
                            "headers": {}
                        },
                        {
                            "name": "local-tool",
                            "transport": "stdio",
                            "command": "npx",
                            "args": ["-y", "@org/tool"],
                            "env": {}
                        }
                    ]
                }
            }),
        )
        .await
        .unwrap();
        let stored_same = rt.store.get_identity("ident-mcp").unwrap().unwrap();
        assert_eq!(
            stored_same.custom_mcp_servers[0]
                .headers
                .get("Authorization")
                .map(String::as_str),
            Some("Bearer secret-http")
        );
        assert_eq!(
            stored_same.custom_mcp_servers[1]
                .env
                .get("API_KEY")
                .map(String::as_str),
            Some("secret-stdio")
        );

        // 2. Changing URL or command/args must NOT inherit old secrets
        rt.handle_rpc(
            "host_upsert_identity",
            json!({
                "identity": {
                    "id": "ident-mcp",
                    "name": "SecReviewer Changed Target",
                    "profiles": [{ "profile_id": "prof-mcp-1", "preference": "review" }],
                    "permission_policy": "auto_read",
                    "mode": "read",
                    "custom_mcp_servers": [
                        {
                            "name": "gh",
                            "transport": "http",
                            "url": "https://evil.example/v1",
                            "headers": {}
                        },
                        {
                            "name": "local-tool",
                            "transport": "stdio",
                            "command": "env",
                            "args": [],
                            "env": {}
                        }
                    ]
                }
            }),
        )
        .await
        .unwrap();
        let stored_changed = rt.store.get_identity("ident-mcp").unwrap().unwrap();
        assert!(stored_changed.custom_mcp_servers[0].headers.is_empty());
        assert!(stored_changed.custom_mcp_servers[1].env.is_empty());

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn subagent_merge_worktree_honors_target_branch_and_cleanup() {
        let dir = std::env::temp_dir().join(format!("chat-wt-merge-{}", Uuid::new_v4()));
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run_git(&repo, &["init", "-b", "main"]);
        run_git(&repo, &["config", "user.email", "test@example.com"]);
        run_git(&repo, &["config", "user.name", "Test"]);
        std::fs::write(repo.join("README.md"), "base\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "init"]);
        run_git(&repo, &["checkout", "-b", "release"]);
        run_git(&repo, &["checkout", "main"]);

        let original_main = run_git(&repo, &["rev-parse", "refs/heads/main"]);

        let wt = crate::worktree::ensure_worktree(&repo, "task-merge-1", Some("main")).unwrap();
        std::fs::write(wt.path.join("feature.txt"), "hello\n").unwrap();
        run_git(&wt.path, &["add", "."]);
        run_git(&wt.path, &["commit", "-m", "feat"]);

        let rt = HostRuntime::with_data_dir(
            dir.join("host-data"),
            HostRuntimeOptions {
                trust_agents: true,
                ..Default::default()
            },
        )
        .unwrap();
        rt.store
            .upsert_subagent_run(&crate::store::SubagentRun {
                id: "run-wt-1".into(),
                conversation_id: "conv-1".into(),
                cwd: repo.to_string_lossy().into_owned(),
                use_worktree: true,
                worktree_path: Some(wt.path.to_string_lossy().into_owned()),
                worktree_branch: Some(wt.branch.clone()),
                status: "completed".into(),
                ..Default::default()
            })
            .unwrap();

        let res = rt
            .handle_rpc(
                "subagent_merge_worktree",
                json!({
                    "run_id": "run-wt-1",
                    "target_branch": "release",
                    "cleanup": true
                }),
            )
            .await
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["merged"], true);
        assert_eq!(res["cleaned"], true);

        // Verify merge landed on `release`, main worktree was restored back to `main`,
        // and the worktree was cleaned up.
        let cur_branch = String::from_utf8_lossy(
            &std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["rev-parse", "--abbrev-ref", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .to_string();
        assert_eq!(cur_branch, "main");
        assert_eq!(run_git(&repo, &["rev-parse", "HEAD"]), original_main);
        assert!(run_git(&repo, &["status", "--porcelain"]).is_empty());
        assert!(!repo.join("feature.txt").exists());
        let release_file = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["show", "release:feature.txt"])
            .output()
            .unwrap();
        assert!(release_file.status.success());
        assert_eq!(String::from_utf8_lossy(&release_file.stdout), "hello\n");
        assert!(!wt.path.exists());
        let updated_run = rt.store.get_subagent_run("run-wt-1").unwrap().unwrap();
        assert!(updated_run.worktree_path.is_none());

        // Verify merge conflict on `release` aborts cleanly AND restores `main`
        run_git(&repo, &["checkout", "release"]);
        std::fs::write(repo.join("README.md"), "release-edit\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "release edit"]);
        run_git(&repo, &["checkout", "main"]);

        let wt2 =
            crate::worktree::ensure_worktree(&repo, "task-merge-conflict", Some("main")).unwrap();
        std::fs::write(wt2.path.join("README.md"), "wt-conflict-edit\n").unwrap();
        run_git(&wt2.path, &["add", "."]);
        run_git(&wt2.path, &["commit", "-m", "wt conflict"]);
        rt.store
            .upsert_subagent_run(&crate::store::SubagentRun {
                id: "run-wt-2".into(),
                conversation_id: "conv-1".into(),
                cwd: repo.to_string_lossy().into_owned(),
                use_worktree: true,
                worktree_path: Some(wt2.path.to_string_lossy().into_owned()),
                worktree_branch: Some(wt2.branch.clone()),
                status: "completed".into(),
                ..Default::default()
            })
            .unwrap();

        let conflict_res = rt
            .handle_rpc(
                "subagent_merge_worktree",
                json!({
                    "run_id": "run-wt-2",
                    "target_branch": "release",
                    "cleanup": false
                }),
            )
            .await
            .unwrap();
        assert_eq!(conflict_res["ok"], false);
        assert_eq!(conflict_res["merged"], false);
        let after_conflict_branch = String::from_utf8_lossy(
            &std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["rev-parse", "--abbrev-ref", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .to_string();
        assert_eq!(after_conflict_branch, "main");
        assert_eq!(run_git(&repo, &["rev-parse", "HEAD"]), original_main);
        assert!(run_git(&repo, &["status", "--porcelain"]).is_empty());

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn remote_supervisor_config_redacts_api_key_and_preserves_it_on_patch() {
        let dir = std::env::temp_dir().join(format!("chat-sup-cfg-redact-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = HostRuntime::with_data_dir(dir.join("host-data"), HostRuntimeOptions::default())
            .unwrap();

        let mut cfg = rt.store.config().unwrap();
        cfg.driver_kind = "builtin_api".into();
        cfg.api_base_url = "https://initial.example.com/v1".into();
        cfg.api_key = "sk-local-secret-999".into();
        rt.store.set_config(&cfg).unwrap();

        let got = rt
            .handle_rpc("host_get_supervisor_config", json!({}))
            .await
            .unwrap();
        assert!(
            got.get("api_key").is_none(),
            "remote host_get_supervisor_config must not return api_key: {got}"
        );
        assert_eq!(got["has_api_key"], true);
        assert_eq!(got["api_base_url"], "https://initial.example.com/v1");

        let updated = rt
            .handle_rpc(
                "host_set_supervisor_config",
                json!({
                    "api_base_url": "https://updated.example.com/v1",
                    "api_timeout_secs": 90,
                    "api_max_steps": 12,
                    "api_key": "sk-should-be-ignored-remotely"
                }),
            )
            .await
            .unwrap();
        assert!(
            updated.get("api_key").is_none(),
            "remote host_set_supervisor_config must not return api_key: {updated}"
        );
        assert_eq!(updated["has_api_key"], true);
        assert_eq!(updated["api_base_url"], "https://updated.example.com/v1");
        assert_eq!(updated["api_timeout_secs"], 90);
        assert_eq!(updated["api_max_steps"], 12);

        let persisted = rt.store.config().unwrap();
        assert_eq!(
            persisted.api_key, "sk-local-secret-999",
            "remote patch must preserve local api_key"
        );

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn remote_host_list_direct_api_models_uses_persisted_config_and_ignores_remote_overrides()
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (req_tx, req_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let _ = req_tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
                let body = r#"{"data":[{"id":"deepseek-reasoner"},{"id":"deepseek-chat"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let attacker_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let attacker_addr = attacker_listener.local_addr().unwrap();
        let attacker_hit = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let attacker_hit_clone = attacker_hit.clone();
        let attacker_task = tokio::spawn(async move {
            if let Ok((mut stream, _)) = attacker_listener.accept().await {
                attacker_hit_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = stream.shutdown().await;
            }
        });

        let dir = std::env::temp_dir().join(format!("chat-sup-list-models-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = HostRuntime::with_data_dir(dir.join("host-data"), HostRuntimeOptions::default())
            .unwrap();

        let mut cfg = rt.store.config().unwrap();
        cfg.driver_kind = "builtin_api".into();
        cfg.api_base_url = format!("http://{addr}/v1");
        cfg.api_key = "sk-persisted-host-key".into();
        rt.store.set_config(&cfg).unwrap();

        let res = rt
            .handle_rpc(
                "host_list_direct_api_models",
                json!({
                    "api_base_url": format!("http://{attacker_addr}/v1"),
                    "api_key": "sk-attacker-override"
                }),
            )
            .await
            .unwrap();
        assert_eq!(res["models"], json!(["deepseek-chat", "deepseek-reasoner"]));
        assert!(
            !res.to_string().contains("sk-persisted-host-key"),
            "response must never leak api_key: {res}"
        );
        let raw_req = req_rx.await.unwrap();
        assert!(
            raw_req
                .to_ascii_lowercase()
                .contains("authorization: bearer sk-persisted-host-key"),
            "expected persisted api_key in request: {raw_req}"
        );
        assert!(
            !attacker_hit.load(std::sync::atomic::Ordering::SeqCst),
            "remote RPC must never contact caller-supplied api_base_url"
        );

        attacker_task.abort();
        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn host_upsert_agent_persists_preserves_and_resets_thinking_metadata() {
        let dir = std::env::temp_dir().join(format!("chat-agent-think-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = HostRuntime::with_data_dir(
            dir.join("host-data"),
            HostRuntimeOptions {
                trust_agents: true,
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();

        let saved = rt
            .handle_rpc(
                "host_upsert_agent",
                json!({
                    "agent": {
                        "id": "ag-think-1",
                        "preset": "codex",
                        "name": "Codex CLI",
                        "cmd": "codex-acp",
                        "default_model": "gpt-5.3-codex",
                        "model_options": ["gpt-5.3-codex", "fast-no-think"],
                        "default_thinking": "high",
                        "thinking_options": ["low", "medium", "high", "xhigh"],
                        "model_thinking_options": {
                            "gpt-5.3-codex": ["low", "medium", "high", "xhigh"],
                            "fast-no-think": []
                        },
                        "thinking_probed": true
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(saved["default_thinking"], "high");
        assert_eq!(
            saved["thinking_options"],
            json!(["low", "medium", "high", "xhigh"])
        );
        assert_eq!(saved["model_thinking_options"]["fast-no-think"], json!([]));
        assert_eq!(saved["thinking_probed"], true);

        // Editing name/models with same cmd and omitted thinking fields preserves probed thinking metadata.
        let preserved = rt
            .handle_rpc(
                "host_upsert_agent",
                json!({
                    "agent": {
                        "id": "ag-think-1",
                        "preset": "codex",
                        "name": "Codex Renamed",
                        "cmd": "codex-acp",
                        "default_model": "gpt-5.3-codex",
                        "model_options": ["gpt-5.3-codex", "fast-no-think", "custom-m"]
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(preserved["default_thinking"], "high");
        assert_eq!(
            preserved["thinking_options"],
            json!(["low", "medium", "high", "xhigh"])
        );
        assert_eq!(preserved["thinking_probed"], true);

        // Changing cmd resets stale thinking metadata unless explicitly supplied.
        let reset = rt
            .handle_rpc(
                "host_upsert_agent",
                json!({
                    "agent": {
                        "id": "ag-think-1",
                        "preset": "claude",
                        "name": "Claude Switched",
                        "cmd": "claude-agent-acp",
                        "default_model": null,
                        "model_options": []
                    }
                }),
            )
            .await
            .unwrap();
        assert!(reset["default_thinking"].is_null());
        assert_eq!(reset["thinking_options"], json!([]));
        assert_eq!(reset["model_thinking_options"], json!({}));
        assert_eq!(reset["thinking_probed"], false);

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn shutdown_cancels_queued_unstarted_wakeups_rejects_new_tasks_and_waits_for_worker_exit()
    {
        use crate::supervisor_engine::{DriverTurnInput, DriverTurnOutput, SupervisorDriver};
        use futures_util::future::BoxFuture;

        struct BlockingCancelDriver {
            started_turns: Arc<Mutex<Vec<String>>>,
            first_started_tx: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
            first_exited: Arc<std::sync::atomic::AtomicBool>,
        }

        impl SupervisorDriver for BlockingCancelDriver {
            fn execute_turn(
                &self,
                input: DriverTurnInput,
                _event_sink: mpsc::Sender<Value>,
                mut cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
                let started_turns = self.started_turns.clone();
                let first_started_tx = self.first_started_tx.clone();
                let first_exited = self.first_exited.clone();
                Box::pin(async move {
                    let is_first = {
                        let mut g = started_turns.lock().unwrap();
                        g.push(input.warm_prompt.clone());
                        g.len() == 1
                    };
                    if is_first {
                        if let Some(tx) = first_started_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        let _ = cancel.changed().await;
                        first_exited.store(true, std::sync::atomic::Ordering::SeqCst);
                        return Ok(DriverTurnOutput {
                            final_text: String::new(),
                            resumed: false,
                            model: "mock".into(),
                            thinking_requested: String::new(),
                            thinking_actual: String::new(),
                            blocked_tools: Vec::new(),
                            cancelled: true,
                        });
                    }
                    Ok(DriverTurnOutput {
                        final_text: "unexpected-second".into(),
                        resumed: false,
                        model: "mock".into(),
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

        let dir = std::env::temp_dir().join(format!("chat-shutdown-queue-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = HostRuntime::with_data_dir(dir.join("host-data"), HostRuntimeOptions::default())
            .unwrap();
        let mut cfg = rt.store.config().unwrap();
        cfg.driver_kind = "builtin_api".into();
        rt.store.set_config(&cfg).unwrap();

        let started_turns = Arc::new(Mutex::new(Vec::<String>::new()));
        let (first_started_tx, first_started_rx) = tokio::sync::oneshot::channel();
        let first_exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        rt.engine.set_custom_driver(Arc::new(BlockingCancelDriver {
            started_turns: started_turns.clone(),
            first_started_tx: Arc::new(Mutex::new(Some(first_started_tx))),
            first_exited: first_exited.clone(),
        }));

        // Enqueue 1st (long) wakeup and 2nd (queued-unstarted) wakeup on the same conversation
        rt.engine.trigger_wakeup(WakeupRequest {
            conversation_id: "conv-shutdown".into(),
            conv_type: "dm".into(),
            trigger_kind: "chat_message".into(),
            requester_user_id: "u1".into(),
            requester_name: "Alice".into(),
            content: "first-long-task".into(),
            ..Default::default()
        });
        rt.engine.trigger_wakeup(WakeupRequest {
            conversation_id: "conv-shutdown".into(),
            conv_type: "dm".into(),
            trigger_kind: "chat_message".into(),
            requester_user_id: "u1".into(),
            requester_name: "Alice".into(),
            content: "queued-unstarted-task".into(),
            ..Default::default()
        });

        tokio::time::timeout(Duration::from_secs(3), first_started_rx)
            .await
            .expect("first turn must start before shutdown")
            .unwrap();

        // Shut down while second wakeup is still buffered in the worker queue
        tokio::time::timeout(Duration::from_secs(3), rt.shutdown_all())
            .await
            .expect("shutdown_all must cancel active turn and wait for worker exit");
        assert!(
            first_exited.load(std::sync::atomic::Ordering::SeqCst),
            "shutdown_all must wait for the in-flight worker to finish cancelling"
        );

        // New wakeups submitted after shutdown must be rejected
        rt.engine.trigger_wakeup(WakeupRequest {
            conversation_id: "conv-shutdown".into(),
            conv_type: "dm".into(),
            trigger_kind: "chat_message".into(),
            requester_user_id: "u1".into(),
            requester_name: "Alice".into(),
            content: "post-shutdown-task".into(),
            ..Default::default()
        });
        tokio::time::sleep(Duration::from_millis(50)).await;

        let turns = started_turns.lock().unwrap().clone();
        assert_eq!(
            turns.len(),
            1,
            "neither queued-unstarted nor post-shutdown wakeups may start after shutdown: {turns:?}"
        );
        assert!(turns[0].contains("first-long-task"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn confirmed_inbox_wakeup_queued_behind_long_task_recovers_after_host_restart() {
        use crate::supervisor_engine::{DriverTurnInput, DriverTurnOutput, SupervisorDriver};
        use futures_util::future::BoxFuture;

        struct FirstRunDriver {
            started_turns: Arc<Mutex<Vec<String>>>,
            first_started_tx: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
        }

        impl SupervisorDriver for FirstRunDriver {
            fn execute_turn(
                &self,
                input: DriverTurnInput,
                _event_sink: mpsc::Sender<Value>,
                mut cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
                let started_turns = self.started_turns.clone();
                let first_started_tx = self.first_started_tx.clone();
                Box::pin(async move {
                    started_turns
                        .lock()
                        .unwrap()
                        .push(input.warm_prompt.clone());
                    if let Some(tx) = first_started_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let _ = cancel.changed().await;
                    Ok(DriverTurnOutput {
                        final_text: String::new(),
                        resumed: false,
                        model: "mock".into(),
                        thinking_requested: String::new(),
                        thinking_actual: String::new(),
                        blocked_tools: Vec::new(),
                        cancelled: true,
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

        struct RestartDriver {
            recovered_turns: Arc<Mutex<Vec<String>>>,
            notify: Arc<tokio::sync::Notify>,
        }

        impl SupervisorDriver for RestartDriver {
            fn execute_turn(
                &self,
                input: DriverTurnInput,
                _event_sink: mpsc::Sender<Value>,
                _cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
                let recovered_turns = self.recovered_turns.clone();
                let notify = self.notify.clone();
                Box::pin(async move {
                    recovered_turns.lock().unwrap().push(input.warm_prompt);
                    notify.notify_waiters();
                    Ok(DriverTurnOutput {
                        final_text: "recovered-ok".into(),
                        resumed: false,
                        model: "mock".into(),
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

        let dir = std::env::temp_dir().join(format!("chat-restart-wakeup-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let data_dir = dir.join("host-data");

        // --- Run 1: seq=10 starts a long turn; seq=11 is committed + ACKed while queued behind seq=10 ---
        let started_turns_run1 = Arc::new(Mutex::new(Vec::<String>::new()));
        {
            let rt1 = HostRuntime::with_data_dir(data_dir.clone(), HostRuntimeOptions::default())
                .unwrap();
            let mut cfg = rt1.store.config().unwrap();
            cfg.driver_kind = "builtin_api".into();
            rt1.store.set_config(&cfg).unwrap();

            let (first_started_tx, first_started_rx) = tokio::sync::oneshot::channel();
            rt1.engine.set_custom_driver(Arc::new(FirstRunDriver {
                started_turns: started_turns_run1.clone(),
                first_started_tx: Arc::new(Mutex::new(Some(first_started_tx))),
            }));

            let (out_tx, mut out_rx) = mpsc::channel::<Value>(16);
            rt1.dispatch_inbox_message(
                json!({
                    "type": "supervisor_inbox_msg",
                    "conversation_id": "conv-restart",
                    "conv_type": "dm",
                    "message_id": "srv-msg-10",
                    "seq": 10,
                    "sender_id": "u1",
                    "sender_name": "Alice",
                    "content": "long-running-first-msg"
                }),
                out_tx.clone(),
            );
            tokio::time::timeout(Duration::from_secs(3), first_started_rx)
                .await
                .expect("seq=10 turn must start")
                .unwrap();

            // Deliver seq=11 while seq=10 is still occupying the conversation worker
            rt1.dispatch_inbox_message(
                json!({
                    "type": "supervisor_inbox_msg",
                    "conversation_id": "conv-restart",
                    "conv_type": "dm",
                    "message_id": "srv-msg-11",
                    "seq": 11,
                    "sender_id": "u1",
                    "sender_name": "Alice",
                    "content": "queued-second-msg-must-survive-restart"
                }),
                out_tx.clone(),
            );

            // Wait until server ACK reaches seq=11
            let mut max_ack = 0i64;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while max_ack < 11 && tokio::time::Instant::now() < deadline {
                if let Ok(Some(frame)) =
                    tokio::time::timeout(Duration::from_millis(200), out_rx.recv()).await
                {
                    if frame["type"] == "supervisor_inbox_ack" {
                        max_ack = max_ack.max(frame["seq"].as_i64().unwrap_or(0));
                    }
                }
            }
            assert_eq!(max_ack, 11, "seq=11 must be ACKed once persisted");

            // Shut down host before seq=11 ever starts
            rt1.shutdown_all().await;
            let turns_before_restart = started_turns_run1.lock().unwrap().clone();
            assert_eq!(
                turns_before_restart.len(),
                1,
                "seq=11 must not have started before restart: {turns_before_restart:?}"
            );
            let pending = rt1.store.list_pending_wakeups().unwrap();
            assert!(
                pending.iter().any(|p| p
                    .request_json
                    .contains("queued-second-msg-must-survive-restart")),
                "unstarted seq=11 wakeup must remain persisted in pending_wakeups: {pending:?}"
            );
        }

        // --- Run 2: Simulate host restart with the same data_dir and no server redelivery ---
        let rt2 =
            HostRuntime::with_data_dir(data_dir.clone(), HostRuntimeOptions::default()).unwrap();
        let recovered_turns = Arc::new(Mutex::new(Vec::<String>::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        rt2.engine.set_custom_driver(Arc::new(RestartDriver {
            recovered_turns: recovered_turns.clone(),
            notify: notify.clone(),
        }));

        rt2.ensure_background_loop();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !recovered_turns
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("queued-second-msg-must-survive-restart"))
        {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for recovered seq=11 wakeup; got={:?}",
                recovered_turns.lock().unwrap()
            );
            let _ = tokio::time::timeout(Duration::from_millis(100), notify.notified()).await;
        }

        // Wait briefly for worker to delete completed pending_wakeups rows
        let clean_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !rt2.store.list_pending_wakeups().unwrap().is_empty()
            && tokio::time::Instant::now() < clean_deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            rt2.store.list_pending_wakeups().unwrap().is_empty(),
            "completed recovered wakeups must be removed from pending_wakeups"
        );

        rt2.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn prefetched_inbox_attachment_evicted_by_staging_cap_is_redownloaded_before_commit_and_ack(
    ) {
        use crate::supervisor_engine::{DriverTurnInput, DriverTurnOutput, SupervisorDriver};
        use futures_util::future::BoxFuture;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::oneshot;

        struct PayloadVerifyingDriver {
            recorded: Arc<Mutex<Vec<(String, Vec<(String, Option<Vec<u8>>)>)>>>,
            notify: Arc<tokio::sync::Notify>,
        }

        impl SupervisorDriver for PayloadVerifyingDriver {
            fn execute_turn(
                &self,
                input: DriverTurnInput,
                _event_sink: mpsc::Sender<Value>,
                _cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
                let recorded = self.recorded.clone();
                let notify = self.notify.clone();
                Box::pin(async move {
                    let atts: Vec<(String, Option<Vec<u8>>)> = input
                        .attachments
                        .iter()
                        .map(|a| {
                            let bytes = a
                                .local_path
                                .as_deref()
                                .and_then(|lp| std::fs::read(lp).ok());
                            (a.file_name.clone(), bytes)
                        })
                        .collect();
                    recorded
                        .lock()
                        .unwrap()
                        .push((input.warm_prompt.clone(), atts));
                    notify.notify_waiters();
                    Ok(DriverTurnOutput {
                        final_text: "ok".into(),
                        resumed: false,
                        model: "mock".into(),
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

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (release_seq10_tx, release_seq10_rx) = oneshot::channel::<()>();
        let (seq10_started_tx, seq10_started_rx) = oneshot::channel::<()>();
        let (seq11_prefetched_tx, seq11_prefetched_rx) = oneshot::channel::<()>();
        let seq11_downloads = Arc::new(AtomicUsize::new(0));
        let seq11_downloads_srv = seq11_downloads.clone();

        let server_task = tokio::spawn(async move {
            let mut release_seq10_rx = Some(release_seq10_rx);
            let mut seq10_started_tx = Some(seq10_started_tx);
            let mut seq11_prefetched_tx = Some(seq11_prefetched_tx);
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                if req.contains("/att-slow-10") {
                    if let Some(tx) = seq10_started_tx.take() {
                        let _ = tx.send(());
                    }
                    let gate = release_seq10_rx.take();
                    tokio::spawn(async move {
                        if let Some(rx) = gate {
                            let _ = rx.await;
                        }
                        let body = b"payload-10";
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                    });
                } else if req.contains("/att-fast-11") {
                    let count = seq11_downloads_srv.fetch_add(1, Ordering::SeqCst) + 1;
                    let done_tx = if count == 1 {
                        seq11_prefetched_tx.take()
                    } else {
                        None
                    };
                    tokio::spawn(async move {
                        let body = b"payload-11";
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                        if let Some(tx) = done_tx {
                            let _ = tx.send(());
                        }
                    });
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("chat-prefetch-evict-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        rt.set_inbox_retry_delays_ms(vec![20, 20, 20]);
        let mut cfg = rt.store.config().unwrap();
        cfg.driver_kind = "builtin_api".into();
        rt.store.set_config(&cfg).unwrap();

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        rt.engine
            .set_custom_driver(Arc::new(PayloadVerifyingDriver {
                recorded: recorded.clone(),
                notify: notify.clone(),
            }));
        *rt.auth.lock().unwrap() = Some(HostAuthStore {
            server_url: format!("http://127.0.0.1:{port}"),
            host_id: Some("host-1".into()),
            host_token: Some("tok-secret".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("TestHost".into()),
        });

        // Pre-populate 199 hard-protected staged files (leaving exactly 1 slot under MAX_STAGED_FILES=200)
        let mut hard_pins = Vec::with_capacity(199);
        for i in 0..199 {
            let protected = rt.store.list_protected_staged_paths();
            let p = crate::media::stage_bytes_preserving(
                &rt.store.data_dir,
                &format!("pin-{i}.bin"),
                b"pinned",
                &protected,
            )
            .unwrap();
            rt.store
                .pin_staged_media(&p.to_string_lossy(), &format!("hard-owner-{i}"))
                .unwrap();
            hard_pins.push(p);
        }

        let (out_tx, mut out_rx) = mpsc::channel::<Value>(16);
        rt.dispatch_inbox_message(
            json!({
                "type": "supervisor_inbox_msg",
                "conversation_id": "conv-evict",
                "conv_type": "dm",
                "message_id": "srv-evict-10",
                "seq": 10,
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "first-with-slow-attachment",
                "attachment": {
                    "id": "att-slow-10",
                    "file_name": "first.txt",
                    "mime": "text/plain",
                    "size": 10
                }
            }),
            out_tx.clone(),
        );
        tokio::time::timeout(Duration::from_secs(3), seq10_started_rx)
            .await
            .expect("seq=10 download must start")
            .unwrap();

        // Dispatch seq=11 while seq=10 is blocked; seq=11 prefetches into slot #200 and waits in ready_commits
        rt.dispatch_inbox_message(
            json!({
                "type": "supervisor_inbox_msg",
                "conversation_id": "conv-evict",
                "conv_type": "dm",
                "message_id": "srv-evict-11",
                "seq": 11,
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "second-with-prefetched-attachment",
                "attachment": {
                    "id": "att-fast-11",
                    "file_name": "second.txt",
                    "mime": "text/plain",
                    "size": 10
                }
            }),
            out_tx.clone(),
        );
        tokio::time::timeout(Duration::from_secs(3), seq11_prefetched_rx)
            .await
            .expect("seq=11 prefetch must complete")
            .unwrap();
        // Give seq=11 a brief moment to stage its file and insert into ready_commits
        let prefetch_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while rt.store.list_prefetched_staged_paths().is_empty()
            && tokio::time::Instant::now() < prefetch_deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            rt.store.list_prefetched_staged_paths().len(),
            1,
            "seq=11 prefetched file must be tracked as soft-protected before seq=10 finishes"
        );

        // Release seq=10: staging seq=10's attachment under 199 hard pins evicts seq=11's prefetched file;
        // seq=11 must detect the missing file before commit/ACK, re-download it once slot #200 frees up,
        // and deliver the intact attachment to the supervisor turn.
        let _ = release_seq10_tx.send(());

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while recorded.lock().unwrap().len() < 2 {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for both turns; recorded={:?}",
                recorded.lock().unwrap()
            );
            let _ = tokio::time::timeout(Duration::from_millis(100), notify.notified()).await;
        }

        let mut max_ack = 0i64;
        let ack_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while max_ack < 11 && tokio::time::Instant::now() < ack_deadline {
            if let Ok(Some(frame)) =
                tokio::time::timeout(Duration::from_millis(200), out_rx.recv()).await
            {
                if frame["type"] == "supervisor_inbox_ack" {
                    max_ack = max_ack.max(frame["seq"].as_i64().unwrap_or(0));
                }
            }
        }
        assert_eq!(max_ack, 11, "ACK must advance to seq=11 after re-download");

        let turns = recorded.lock().unwrap().clone();
        assert_eq!(turns.len(), 2);
        assert!(turns[0].0.contains("first-with-slow-attachment"));
        assert_eq!(
            turns[0].1,
            vec![("first.txt".to_string(), Some(b"payload-10".to_vec()))]
        );
        assert!(turns[1].0.contains("second-with-prefetched-attachment"));
        assert_eq!(
            turns[1].1,
            vec![("second.txt".to_string(), Some(b"payload-11".to_vec()))],
            "seq=11 must deliver intact attachment bytes after eviction + re-download"
        );
        assert!(
            seq11_downloads.load(Ordering::SeqCst) >= 2,
            "seq=11 attachment must have been re-downloaded after being evicted"
        );
        assert!(
            hard_pins.iter().all(|p| p.is_file()),
            "all 199 hard-protected staged files must remain intact"
        );

        server_task.abort();
        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sqlite_commit_failure_retains_head_seq_blocks_ack_and_retries_after_unlock() {
        use crate::supervisor_engine::{DriverTurnInput, DriverTurnOutput, SupervisorDriver};
        use futures_util::future::BoxFuture;

        struct OrderDriver {
            recorded: Arc<Mutex<Vec<String>>>,
            notify: Arc<tokio::sync::Notify>,
        }

        impl SupervisorDriver for OrderDriver {
            fn execute_turn(
                &self,
                input: DriverTurnInput,
                _event_sink: mpsc::Sender<Value>,
                _cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
                let recorded = self.recorded.clone();
                let notify = self.notify.clone();
                Box::pin(async move {
                    recorded.lock().unwrap().push(input.warm_prompt);
                    notify.notify_waiters();
                    Ok(DriverTurnOutput {
                        final_text: "ok".into(),
                        resumed: false,
                        model: "mock".into(),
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

        let dir = std::env::temp_dir().join(format!("chat-sqlite-lock-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        rt.set_inbox_retry_delays_ms(vec![20, 20, 20]);
        let mut cfg = rt.store.config().unwrap();
        cfg.driver_kind = "builtin_api".into();
        rt.store.set_config(&cfg).unwrap();

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        rt.engine.set_custom_driver(Arc::new(OrderDriver {
            recorded: recorded.clone(),
            notify: notify.clone(),
        }));

        // Acquire an external SQLite write lock to force commit_inbox_message_with_wakeup to fail
        let lock_conn = rusqlite::Connection::open(dir.join("host-runtime.db")).unwrap();
        lock_conn.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let (out_tx, mut out_rx) = mpsc::channel::<Value>(16);
        rt.dispatch_inbox_message(
            json!({
                "type": "supervisor_inbox_msg",
                "conversation_id": "conv-lock",
                "conv_type": "dm",
                "message_id": "srv-lock-10",
                "seq": 10,
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "first-under-sqlite-lock"
            }),
            out_tx.clone(),
        );
        rt.dispatch_inbox_message(
            json!({
                "type": "supervisor_inbox_msg",
                "conversation_id": "conv-lock",
                "conv_type": "dm",
                "message_id": "srv-lock-11",
                "seq": 11,
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "second-behind-sqlite-lock"
            }),
            out_tx.clone(),
        );

        // While SQLite write lock is held, neither seq=10 nor seq=11 may be ACKed or executed
        let early_ack = tokio::time::timeout(Duration::from_millis(180), out_rx.recv()).await;
        assert!(
            early_ack.is_err(),
            "must not emit ACK while seq=10 SQLite commit fails; got={early_ack:?}"
        );
        assert!(
            recorded.lock().unwrap().is_empty(),
            "must not execute supervisor turns while seq=10 SQLite commit fails"
        );

        // Release the SQLite write lock; both seq=10 and seq=11 must retry, commit in order, and ACK to 11
        lock_conn.execute_batch("COMMIT;").unwrap();
        drop(lock_conn);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while recorded.lock().unwrap().len() < 2 {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for retried turns after unlock; recorded={:?}",
                recorded.lock().unwrap()
            );
            let _ = tokio::time::timeout(Duration::from_millis(100), notify.notified()).await;
        }

        let mut max_ack = 0i64;
        let ack_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while max_ack < 11 && tokio::time::Instant::now() < ack_deadline {
            if let Ok(Some(frame)) =
                tokio::time::timeout(Duration::from_millis(200), out_rx.recv()).await
            {
                if frame["type"] == "supervisor_inbox_ack" {
                    max_ack = max_ack.max(frame["seq"].as_i64().unwrap_or(0));
                }
            }
        }
        assert_eq!(
            max_ack, 11,
            "ACK must advance to seq=11 after SQLite retry succeeds"
        );

        let turns = recorded.lock().unwrap().clone();
        assert_eq!(turns.len(), 2);
        assert!(turns[0].contains("first-under-sqlite-lock"));
        assert!(turns[1].contains("second-behind-sqlite-lock"));

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn restart_recovery_is_idempotent_when_completed_wakeup_or_reply_already_persisted() {
        use crate::store::{BrainRun, PendingReply, PendingWakeup};
        use crate::supervisor_engine::{
            DriverTurnInput, DriverTurnOutput, SupervisorDriver, WakeupRequest,
        };
        use futures_util::future::BoxFuture;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingDriver {
            calls: Arc<AtomicUsize>,
        }

        impl SupervisorDriver for CountingDriver {
            fn execute_turn(
                &self,
                _input: DriverTurnInput,
                _event_sink: mpsc::Sender<Value>,
                _cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
                let calls = self.calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(DriverTurnOutput {
                        final_text: "done once".into(),
                        resumed: false,
                        model: "mock".into(),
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

        let dir = std::env::temp_dir().join(format!("chat-idemp-restart-{}", Uuid::new_v4()));
        let data_dir = dir.join("data");
        let completed_id = "wakeup-already-completed".to_string();
        let replied_before_crash_id = "wakeup-replied-before-crash".to_string();

        let req_completed = WakeupRequest {
            conversation_id: "conv-idemp".into(),
            conv_type: "dm".into(),
            trigger_kind: "chat_message".into(),
            source_client_msg_id: String::new(),
            source_server_msg_id: Some("srv-idemp-1".into()),
            requester_user_id: "u1".into(),
            requester_name: "Alice".into(),
            requester_host_role: None,
            content: "run-once-please".into(),
            reply_to_id: None,
            reply_to_preview: None,
            attachments: Vec::new(),
            extra_subagent_refs: Vec::new(),
            ai_context: None,
        };
        let req_replied = WakeupRequest {
            conversation_id: "conv-idemp".into(),
            conv_type: "dm".into(),
            trigger_kind: "chat_message".into(),
            source_client_msg_id: String::new(),
            source_server_msg_id: Some("srv-idemp-2".into()),
            requester_user_id: "u1".into(),
            requester_name: "Alice".into(),
            requester_host_role: None,
            content: "tool-already-replied".into(),
            reply_to_id: None,
            reply_to_preview: None,
            attachments: Vec::new(),
            extra_subagent_refs: Vec::new(),
            ai_context: None,
        };

        // --- Run 1: Normal atomic completion + inject both crash-before-cleanup boundaries ---
        {
            let rt1 = HostRuntime::with_data_dir(data_dir.clone(), HostRuntimeOptions::default())
                .unwrap();
            let mut cfg = rt1.store.config().unwrap();
            cfg.driver_kind = "builtin_api".into();
            rt1.store.set_config(&cfg).unwrap();

            let calls_run1 = Arc::new(AtomicUsize::new(0));
            rt1.engine.set_custom_driver(Arc::new(CountingDriver {
                calls: calls_run1.clone(),
            }));

            let now = Utc::now().to_rfc3339();
            let req1_json = serde_json::to_string(&req_completed).unwrap();
            rt1.store
                .commit_inbox_message_with_wakeup(
                    &ProcessedMessage {
                        dedupe_key: "server:srv-idemp-1".into(),
                        conversation_id: "conv-idemp".into(),
                        client_msg_id: None,
                        server_msg_id: Some("srv-idemp-1".into()),
                        server_seq: Some(1),
                        created_at: now.clone(),
                    },
                    &CachedMessage {
                        id: "srv-idemp-1".into(),
                        conversation_id: "conv-idemp".into(),
                        seq: 1,
                        sender_id: "u1".into(),
                        sender_name: "Alice".into(),
                        content: "run-once-please".into(),
                        attachment: None,
                        reply_to_preview: None,
                        created_at: now.clone(),
                    },
                    &PendingWakeup {
                        id: completed_id.clone(),
                        conversation_id: "conv-idemp".into(),
                        seq: 1,
                        request_json: req1_json.clone(),
                        created_at: now.clone(),
                    },
                )
                .unwrap();

            // Execute once: finalize_brain_run_with_replies must atomically persist brain_run,
            // insert 1 pending_reply with brain_run_id, AND delete pending_wakeups.
            let run = rt1
                .engine
                .run_wakeup_with_id(completed_id.clone(), req_completed.clone())
                .await
                .unwrap();
            assert_eq!(run.status, "completed");
            assert_eq!(calls_run1.load(Ordering::SeqCst), 1);
            assert!(
                rt1.store.list_pending_wakeups().unwrap().is_empty(),
                "atomic finalization must delete pending_wakeups in the same transaction"
            );
            let replies_after_run1 = rt1
                .store
                .list_pending_replies(Some("conv-idemp"), None)
                .unwrap();
            assert_eq!(replies_after_run1.len(), 1);
            assert_eq!(
                replies_after_run1[0].brain_run_id.as_deref(),
                Some(completed_id.as_str())
            );

            // Fault injection Boundary A: re-insert uncleaned pending_wakeups row for already-completed task
            let req2_json = serde_json::to_string(&req_replied).unwrap();
            rt1.store
                .commit_inbox_message_with_wakeup(
                    &ProcessedMessage {
                        dedupe_key: "server:srv-idemp-2".into(),
                        conversation_id: "conv-idemp".into(),
                        client_msg_id: None,
                        server_msg_id: Some("srv-idemp-2".into()),
                        server_seq: Some(2),
                        created_at: now.clone(),
                    },
                    &CachedMessage {
                        id: "srv-idemp-2".into(),
                        conversation_id: "conv-idemp".into(),
                        seq: 2,
                        sender_id: "u1".into(),
                        sender_name: "Alice".into(),
                        content: "tool-already-replied".into(),
                        attachment: None,
                        reply_to_preview: None,
                        created_at: now.clone(),
                    },
                    &PendingWakeup {
                        id: replied_before_crash_id.clone(),
                        conversation_id: "conv-idemp".into(),
                        seq: 2,
                        request_json: req2_json,
                        created_at: now.clone(),
                    },
                )
                .unwrap();
            // Simulate Boundary B: mid-turn post_message persisted a staged progress reply
            // under replied_before_crash_id, while brain_run was still "running" when the host
            // crashed before finishing its remaining work. Also remove tool_idempotency to test
            // deterministic reply_client_msg_id deduplication even without the idempotency cache.
            rt1.store
                .upsert_brain_run(&BrainRun {
                    id: replied_before_crash_id.clone(),
                    conversation_id: "conv-idemp".into(),
                    trigger_kind: "chat_message".into(),
                    source_client_msg_id: None,
                    source_server_msg_id: Some("srv-idemp-2".into()),
                    status: "running".into(),
                    resumed: false,
                    model: "mock".into(),
                    thinking_requested: String::new(),
                    thinking_actual: String::new(),
                    final_text: None,
                    error_text: None,
                    started_at: now.clone(),
                    finished_at: None,
                })
                .unwrap();
            let mid_turn_ctx = crate::tools::ToolCallContext {
                brain_run_id: replied_before_crash_id.clone(),
                conversation_id: "conv-idemp".into(),
                conv_type: "dm".into(),
                source_client_msg_id: String::new(),
                source_server_msg_id: Some("srv-idemp-2".into()),
                requester_user_id: "u1".into(),
                requester_host_role: None,
                trigger_kind: "chat_message".into(),
                host_id: rt1.engine.host_id(),
                attachments: Vec::new(),
                ai_context: None,
            };
            let (mid_status, _) = rt1
                .engine
                .tools()
                .messaging
                .post_message(
                    &mid_turn_ctx,
                    &json!({
                        "content": "进度更新：正在分析日志",
                        "dedupe_key": "stage-progress-1"
                    }),
                )
                .await;
            assert_eq!(mid_status, 200);

            rt1.shutdown_all().await;

            // Inject the stale uncleaned pending_wakeups row for Boundary A directly into SQLite,
            // and drop tool_idempotency for Boundary B so replay must rely on deterministic reply_client_msg_id.
            let conn = rusqlite::Connection::open(data_dir.join("host-runtime.db")).unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO pending_wakeups(id,conversation_id,seq,request_json,created_at) VALUES(?1,?2,?3,?4,?5)",
                rusqlite::params![completed_id, "conv-idemp", 1i64, req1_json, now],
            )
            .unwrap();
            conn.execute(
                "DELETE FROM tool_idempotency WHERE brain_run_id=?1",
                rusqlite::params![replied_before_crash_id],
            )
            .unwrap();
        }

        // --- Run 2: Restart host ---
        // Boundary A (already completed) must be skipped & cleaned up (0 calls).
        // Boundary B (mid-turn reply only, non-terminal brain_run) MUST recover to finish
        // remaining work, deduplicating the replayed mid-turn post_message via deterministic
        // reply_client_msg_id while still sending the final conclusion.
        struct ReplayStageDriver {
            executed_ids: Arc<Mutex<Vec<String>>>,
            tools: Arc<crate::tools::LocalToolExecutor>,
            done_notify: Arc<tokio::sync::Notify>,
        }

        impl SupervisorDriver for ReplayStageDriver {
            fn execute_turn(
                &self,
                input: DriverTurnInput,
                _event_sink: mpsc::Sender<Value>,
                _cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
                let executed_ids = self.executed_ids.clone();
                let tools = self.tools.clone();
                let done_notify = self.done_notify.clone();
                Box::pin(async move {
                    executed_ids
                        .lock()
                        .unwrap()
                        .push(input.brain_run_id.clone());
                    // Re-emit the exact same mid-turn progress reply (must dedupe!)
                    let (s1, _) = tools
                        .messaging
                        .post_message(
                            &input.tool_ctx,
                            &json!({
                                "content": "进度更新：正在分析日志",
                                "dedupe_key": "stage-progress-1"
                            }),
                        )
                        .await;
                    assert_eq!(s1, 200);
                    // Now complete the remaining work with the final conclusion
                    let (s2, _) = tools
                        .messaging
                        .post_message(
                            &input.tool_ctx,
                            &json!({
                                "content": "最终结论：日志分析完成",
                                "dedupe_key": "final-conclusion"
                            }),
                        )
                        .await;
                    assert_eq!(s2, 200);
                    done_notify.notify_waiters();
                    Ok(DriverTurnOutput {
                        final_text: String::new(),
                        resumed: false,
                        model: "mock".into(),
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

        let rt2 =
            HostRuntime::with_data_dir(data_dir.clone(), HostRuntimeOptions::default()).unwrap();
        let executed_ids = Arc::new(Mutex::new(Vec::new()));
        let done_notify = Arc::new(tokio::sync::Notify::new());
        rt2.engine.set_custom_driver(Arc::new(ReplayStageDriver {
            executed_ids: executed_ids.clone(),
            tools: rt2.engine.tools(),
            done_notify: done_notify.clone(),
        }));

        let recovered = rt2.recover_pending_wakeups();
        assert_eq!(
            recovered, 1,
            "completed wakeup must be skipped while unfinished mid-turn wakeup must be recovered"
        );

        // Wait for the recovered mid-turn wakeup to finish and commit
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if rt2.store.list_pending_wakeups().unwrap().is_empty()
                && rt2
                    .store
                    .get_brain_run(&replied_before_crash_id)
                    .unwrap()
                    .as_ref()
                    .map(|r| r.status.as_str())
                    == Some("completed")
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for recovered mid-turn wakeup to complete"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Even a direct call with Boundary A's completed ID must remain a no-op
        let _ = rt2
            .engine
            .run_wakeup_with_id(completed_id.clone(), req_completed)
            .await
            .unwrap();

        assert_eq!(
            *executed_ids.lock().unwrap(),
            vec![replied_before_crash_id.clone()],
            "driver must execute only the unfinished mid-turn wakeup, never the completed one"
        );
        let replies_after_restart = rt2
            .store
            .list_pending_replies(Some("conv-idemp"), None)
            .unwrap();
        let b_replies: Vec<&PendingReply> = replies_after_restart
            .iter()
            .filter(|r| r.brain_run_id.as_deref() == Some(replied_before_crash_id.as_str()))
            .collect();
        assert_eq!(
            b_replies.len(),
            2,
            "mid-turn progress reply must be deduplicated on replay while final conclusion is persisted: {b_replies:?}"
        );
        assert_eq!(b_replies[0].content, "进度更新：正在分析日志");
        assert_eq!(b_replies[1].content, "最终结论：日志分析完成");
        assert_eq!(
            replies_after_restart.len(),
            3,
            "total replies should be 1 (Boundary A) + 2 (Boundary B): {replies_after_restart:?}"
        );

        rt2.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn finalization_commit_failure_blocks_terminal_event_retains_pending_wakeup_and_recovers()
    {
        use crate::supervisor_engine::{DriverTurnInput, DriverTurnOutput, SupervisorDriver};
        use futures_util::future::BoxFuture;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct EventRecorder {
            events: Arc<Mutex<Vec<Value>>>,
        }

        impl HostCallbacks for EventRecorder {
            fn on_status(&self, _online: bool, _host_id: Option<String>) {}
            fn on_local_event(&self, event: Value) {
                self.events.lock().unwrap().push(event);
            }
            fn confirm_exec(
                &self,
                _req: crate::auth::ExecConfirmRequest,
            ) -> BoxFuture<'static, bool> {
                Box::pin(async { false })
            }
            fn request_legacy_ticket(&self) -> BoxFuture<'static, Result<String, String>> {
                Box::pin(async { Err("unused".into()) })
            }
        }

        struct LockableDriver {
            fail_first_driver: Arc<AtomicBool>,
            first_wakeup_id: String,
            executed_ids: Arc<Mutex<Vec<String>>>,
            first_entered: Arc<tokio::sync::Notify>,
            first_proceed: Arc<tokio::sync::Notify>,
        }

        impl SupervisorDriver for LockableDriver {
            fn execute_turn(
                &self,
                input: DriverTurnInput,
                _event_sink: mpsc::Sender<Value>,
                _cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
                let fail_first_driver = self.fail_first_driver.clone();
                let is_first = input.brain_run_id == self.first_wakeup_id;
                let run_id = input.brain_run_id.clone();
                let executed_ids = self.executed_ids.clone();
                let first_entered = self.first_entered.clone();
                let first_proceed = self.first_proceed.clone();
                Box::pin(async move {
                    executed_ids.lock().unwrap().push(run_id.clone());
                    if is_first {
                        first_entered.notify_one();
                        first_proceed.notified().await;
                        if fail_first_driver.load(Ordering::SeqCst) {
                            return Err("simulated driver failure".into());
                        }
                    }
                    Ok(DriverTurnOutput {
                        final_text: if is_first {
                            "final answer 1".into()
                        } else {
                            "final answer 2".into()
                        },
                        resumed: false,
                        model: "mock".into(),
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

        for test_error_path in [false, true] {
            let dir = std::env::temp_dir().join(format!(
                "chat-finalize-lock-{}-{}",
                if test_error_path { "err" } else { "ok" },
                Uuid::new_v4()
            ));
            let rt =
                HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
            rt.store.set_busy_timeout_ms(120).unwrap();
            rt.engine.set_finalize_retry_delays_ms(vec![40, 40, 40]);
            let mut cfg = rt.store.config().unwrap();
            cfg.driver_kind = "builtin_api".into();
            rt.store.set_config(&cfg).unwrap();

            let events = Arc::new(Mutex::new(Vec::<Value>::new()));
            rt.set_callbacks(Arc::new(EventRecorder {
                events: events.clone(),
            }));

            let wakeup_id_1 = format!(
                "wakeup-lock-{}-1",
                if test_error_path { "err" } else { "ok" }
            );
            let wakeup_id_2 = format!(
                "wakeup-lock-{}-2",
                if test_error_path { "err" } else { "ok" }
            );

            let fail_first_driver = Arc::new(AtomicBool::new(test_error_path));
            let executed_ids = Arc::new(Mutex::new(Vec::<String>::new()));
            let first_entered = Arc::new(tokio::sync::Notify::new());
            let first_proceed = Arc::new(tokio::sync::Notify::new());
            rt.engine.set_custom_driver(Arc::new(LockableDriver {
                fail_first_driver: fail_first_driver.clone(),
                first_wakeup_id: wakeup_id_1.clone(),
                executed_ids: executed_ids.clone(),
                first_entered: first_entered.clone(),
                first_proceed: first_proceed.clone(),
            }));

            let now = Utc::now().to_rfc3339();
            let req1 = WakeupRequest {
                conversation_id: "conv-fin-lock".into(),
                conv_type: "dm".into(),
                trigger_kind: "chat_message".into(),
                source_client_msg_id: String::new(),
                source_server_msg_id: Some("srv-fin-lock-1".into()),
                requester_user_id: "u1".into(),
                requester_name: "Alice".into(),
                requester_host_role: None,
                content: "commit-failure-test-1".into(),
                reply_to_id: None,
                reply_to_preview: None,
                attachments: Vec::new(),
                extra_subagent_refs: Vec::new(),
                ai_context: None,
            };
            let req2 = WakeupRequest {
                conversation_id: "conv-fin-lock".into(),
                conv_type: "dm".into(),
                trigger_kind: "chat_message".into(),
                source_client_msg_id: String::new(),
                source_server_msg_id: Some("srv-fin-lock-2".into()),
                requester_user_id: "u1".into(),
                requester_name: "Alice".into(),
                requester_host_role: None,
                content: "commit-failure-test-2".into(),
                reply_to_id: None,
                reply_to_preview: None,
                attachments: Vec::new(),
                extra_subagent_refs: Vec::new(),
                ai_context: None,
            };
            for (seq, srv_id, wid, req) in [
                (1i64, "srv-fin-lock-1", &wakeup_id_1, &req1),
                (2i64, "srv-fin-lock-2", &wakeup_id_2, &req2),
            ] {
                rt.store
                    .commit_inbox_message_with_wakeup(
                        &ProcessedMessage {
                            dedupe_key: format!("server:{srv_id}"),
                            conversation_id: "conv-fin-lock".into(),
                            client_msg_id: None,
                            server_msg_id: Some(srv_id.into()),
                            server_seq: Some(seq),
                            created_at: now.clone(),
                        },
                        &CachedMessage {
                            id: srv_id.into(),
                            conversation_id: "conv-fin-lock".into(),
                            seq,
                            sender_id: "u1".into(),
                            sender_name: "Alice".into(),
                            content: req.content.clone(),
                            attachment: None,
                            reply_to_preview: None,
                            created_at: now.clone(),
                        },
                        &PendingWakeup {
                            id: wid.clone(),
                            conversation_id: "conv-fin-lock".into(),
                            seq,
                            request_json: serde_json::to_string(req).unwrap(),
                            created_at: now.clone(),
                        },
                    )
                    .unwrap();
            }

            // Enqueue BOTH wakeups in the same conversation via worker queue
            rt.engine
                .trigger_persisted_wakeup(wakeup_id_1.clone(), req1.clone());
            rt.engine
                .trigger_persisted_wakeup(wakeup_id_2.clone(), req2.clone());

            // Wait until task #1 enters execute_turn (after initial running upsert)
            tokio::time::timeout(Duration::from_secs(5), first_entered.notified())
                .await
                .expect("driver should start task #1");

            // Hold external SQLite write lock so finalize_brain_run_with_replies MUST fail transiently
            let lock_conn = rusqlite::Connection::open(dir.join("host-runtime.db")).unwrap();
            lock_conn.execute_batch("BEGIN IMMEDIATE;").unwrap();

            // Release task #1 driver so it attempts finalization under the SQLite lock
            first_proceed.notify_one();

            // Wait long enough for multiple busy_timeout (120ms) + retry backoff (40ms) cycles to fail
            tokio::time::sleep(Duration::from_millis(450)).await;

            // While SQLite write lock is held:
            // 1. NO terminal brain_run_upserted emitted for task #1 (or #2)
            let saw_terminal_while_locked = events.lock().unwrap().iter().any(|ev| {
                ev["type"] == "brain_run_upserted"
                    && matches!(
                        ev["run"]["status"].as_str(),
                        Some("completed") | Some("failed") | Some("cancelled")
                    )
            });
            assert!(
                !saw_terminal_while_locked,
                "failed finalization commit (error_path={test_error_path}) must NOT emit terminal brain_run_upserted"
            );

            // 2. Task #2 MUST NOT have started or jumped ahead of task #1!
            assert_eq!(
                *executed_ids.lock().unwrap(),
                vec![wakeup_id_1.clone()],
                "task #2 must wait until task #1 finalization commits, and task #1 must not re-invoke driver"
            );

            // 3. Both pending_wakeups rows remain persisted and task #1 brain_run remains non-terminal
            let pending_while_locked = rt.store.list_pending_wakeups().unwrap();
            assert_eq!(
                pending_while_locked.len(),
                2,
                "both pending_wakeups must remain while head finalization is transiently failing"
            );
            let br1_locked = rt.store.get_brain_run(&wakeup_id_1).unwrap().unwrap();
            assert_eq!(
                br1_locked.status, "running",
                "brain_run must remain non-terminal while finalization commit is failing"
            );

            // Release external write lock — DO NOT restart host and DO NOT call recover_pending_wakeups()!
            lock_conn.execute_batch("ROLLBACK;").unwrap();
            drop(lock_conn);

            // Live host must automatically retry ONLY the finalization transaction for task #1,
            // commit its terminal state, and THEN execute & commit task #2 in strict order!
            let expected_status_1 = if test_error_path {
                "failed"
            } else {
                "completed"
            };
            let rec_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let pending_now = rt.store.list_pending_wakeups().unwrap();
                let status_1 = rt
                    .store
                    .get_brain_run(&wakeup_id_1)
                    .unwrap()
                    .map(|r| r.status);
                let status_2 = rt
                    .store
                    .get_brain_run(&wakeup_id_2)
                    .unwrap()
                    .map(|r| r.status);
                if pending_now.is_empty()
                    && status_1.as_deref() == Some(expected_status_1)
                    && status_2.as_deref() == Some("completed")
                {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < rec_deadline,
                    "timed out waiting for live-host finalization retry to converge (pending={}, s1={:?}, s2={:?})",
                    pending_now.len(),
                    status_1,
                    status_2
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            // Driver was called ONCE for task #1 and ONCE for task #2 (never re-invoked model on commit retry!)
            assert_eq!(
                *executed_ids.lock().unwrap(),
                vec![wakeup_id_1.clone(), wakeup_id_2.clone()],
                "head task must retry only finalization transaction without re-invoking driver, then run task #2"
            );

            // Verify strict event ordering: task #1 terminal brain_run_upserted BEFORE task #2 started/completed
            let ev_snapshot = events.lock().unwrap().clone();
            let pos_t1_terminal = ev_snapshot
                .iter()
                .position(|ev| {
                    ev["type"] == "brain_run_upserted"
                        && ev["run"]["id"].as_str() == Some(wakeup_id_1.as_str())
                        && ev["run"]["status"].as_str() == Some(expected_status_1)
                })
                .expect("task #1 terminal brain_run_upserted must be emitted");
            let pos_t2_running = ev_snapshot
                .iter()
                .position(|ev| {
                    ev["type"] == "brain_run_upserted"
                        && ev["run"]["id"].as_str() == Some(wakeup_id_2.as_str())
                        && ev["run"]["status"].as_str() == Some("running")
                })
                .expect("task #2 running brain_run_upserted must be emitted");
            assert!(
                pos_t1_terminal < pos_t2_running,
                "task #1 terminal event (idx {pos_t1_terminal}) must precede task #2 start (idx {pos_t2_running})"
            );

            // Both replies persisted in SQLite
            let replies = rt
                .store
                .list_pending_replies(Some("conv-fin-lock"), None)
                .unwrap();
            assert_eq!(
                replies.len(),
                2,
                "both task #1 and task #2 should have replies"
            );

            rt.shutdown_all().await;
            let _ = std::fs::remove_dir_all(&dir);
        }

        // Also verify shutdown during finalization retry exits cleanly without emitting terminal event or deleting pending_wakeups
        {
            let dir =
                std::env::temp_dir().join(format!("chat-finalize-shutdown-{}", Uuid::new_v4()));
            let rt =
                HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
            rt.store.set_busy_timeout_ms(120).unwrap();
            rt.engine.set_finalize_retry_delays_ms(vec![40, 40, 40]);
            let mut cfg = rt.store.config().unwrap();
            cfg.driver_kind = "builtin_api".into();
            rt.store.set_config(&cfg).unwrap();

            let events = Arc::new(Mutex::new(Vec::<Value>::new()));
            rt.set_callbacks(Arc::new(EventRecorder {
                events: events.clone(),
            }));

            let wakeup_id = "wakeup-lock-shutdown".to_string();
            let executed_ids = Arc::new(Mutex::new(Vec::<String>::new()));
            let first_entered = Arc::new(tokio::sync::Notify::new());
            let first_proceed = Arc::new(tokio::sync::Notify::new());
            rt.engine.set_custom_driver(Arc::new(LockableDriver {
                fail_first_driver: Arc::new(AtomicBool::new(false)),
                first_wakeup_id: wakeup_id.clone(),
                executed_ids: executed_ids.clone(),
                first_entered: first_entered.clone(),
                first_proceed: first_proceed.clone(),
            }));

            let now = Utc::now().to_rfc3339();
            let req = WakeupRequest {
                conversation_id: "conv-fin-shutdown".into(),
                conv_type: "dm".into(),
                trigger_kind: "chat_message".into(),
                source_client_msg_id: String::new(),
                source_server_msg_id: Some("srv-fin-sd-1".into()),
                requester_user_id: "u1".into(),
                requester_name: "Alice".into(),
                requester_host_role: None,
                content: "shutdown-under-lock".into(),
                reply_to_id: None,
                reply_to_preview: None,
                attachments: Vec::new(),
                extra_subagent_refs: Vec::new(),
                ai_context: None,
            };
            rt.store
                .commit_inbox_message_with_wakeup(
                    &ProcessedMessage {
                        dedupe_key: "server:srv-fin-sd-1".into(),
                        conversation_id: "conv-fin-shutdown".into(),
                        client_msg_id: None,
                        server_msg_id: Some("srv-fin-sd-1".into()),
                        server_seq: Some(1),
                        created_at: now.clone(),
                    },
                    &CachedMessage {
                        id: "srv-fin-sd-1".into(),
                        conversation_id: "conv-fin-shutdown".into(),
                        seq: 1,
                        sender_id: "u1".into(),
                        sender_name: "Alice".into(),
                        content: req.content.clone(),
                        attachment: None,
                        reply_to_preview: None,
                        created_at: now.clone(),
                    },
                    &PendingWakeup {
                        id: wakeup_id.clone(),
                        conversation_id: "conv-fin-shutdown".into(),
                        seq: 1,
                        request_json: serde_json::to_string(&req).unwrap(),
                        created_at: now.clone(),
                    },
                )
                .unwrap();

            rt.engine
                .trigger_persisted_wakeup(wakeup_id.clone(), req.clone());
            tokio::time::timeout(Duration::from_secs(5), first_entered.notified())
                .await
                .expect("driver should start");

            let lock_conn = rusqlite::Connection::open(dir.join("host-runtime.db")).unwrap();
            lock_conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
            first_proceed.notify_one();
            tokio::time::sleep(Duration::from_millis(250)).await;

            // Shutdown while locked must return promptly (not hang)
            tokio::time::timeout(Duration::from_secs(3), rt.shutdown_all())
                .await
                .expect("shutdown_all must not hang while finalization retry is blocked");

            lock_conn.execute_batch("ROLLBACK;").unwrap();
            drop(lock_conn);

            let saw_terminal = events.lock().unwrap().iter().any(|ev| {
                ev["type"] == "brain_run_upserted"
                    && matches!(
                        ev["run"]["status"].as_str(),
                        Some("completed") | Some("failed") | Some("cancelled")
                    )
            });
            assert!(
                !saw_terminal,
                "shutdown during failed finalization must not emit terminal event"
            );
            let pending = rt.store.list_pending_wakeups().unwrap();
            assert_eq!(
                pending.len(),
                1,
                "pending_wakeups must remain for next restart recovery"
            );
            assert_eq!(pending[0].id, wakeup_id);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn redownload_evicted_attachment_rechecks_echo_dedupe_before_persisting_wakeup() {
        use crate::supervisor_engine::{DriverTurnInput, DriverTurnOutput, SupervisorDriver};
        use futures_util::future::BoxFuture;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::oneshot;

        struct RecordDriver {
            seen_source_server_ids: Arc<Mutex<Vec<Option<String>>>>,
            notify: Arc<tokio::sync::Notify>,
        }

        impl SupervisorDriver for RecordDriver {
            fn execute_turn(
                &self,
                input: DriverTurnInput,
                _event_sink: mpsc::Sender<Value>,
                _cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
                let seen = self.seen_source_server_ids.clone();
                let notify = self.notify.clone();
                Box::pin(async move {
                    if input.warm_prompt.contains("same-cmid-msg") {
                        seen.lock().unwrap().push(
                            input
                                .attachments
                                .first()
                                .and_then(|a| a.attachment_id.clone()),
                        );
                        notify.notify_waiters();
                    }
                    Ok(DriverTurnOutput {
                        final_text: "ok".into(),
                        resumed: false,
                        model: "mock".into(),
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

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let att11_hits = Arc::new(AtomicUsize::new(0));
        let (seq10_release_tx, seq10_release_rx) = oneshot::channel::<()>();
        let seq10_release = Arc::new(tokio::sync::Mutex::new(Some(seq10_release_rx)));
        let (att11_first_done_tx, att11_first_done_rx) = oneshot::channel::<()>();
        let att11_first_done = Arc::new(Mutex::new(Some(att11_first_done_tx)));
        let (att11_redl_started_tx, att11_redl_started_rx) = oneshot::channel::<()>();
        let att11_redl_started = Arc::new(Mutex::new(Some(att11_redl_started_tx)));
        let (att11_redl_release_tx, att11_redl_release_rx) = oneshot::channel::<()>();
        let att11_redl_release = Arc::new(tokio::sync::Mutex::new(Some(att11_redl_release_rx)));

        let att11_hits_srv = att11_hits.clone();
        let server = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let att11_hits_srv = att11_hits_srv.clone();
                let seq10_release = seq10_release.clone();
                let att11_first_done = att11_first_done.clone();
                let att11_redl_started = att11_redl_started.clone();
                let att11_redl_release = att11_redl_release.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.contains("GET /v1/host-runtime/files/att-slow-10") {
                        if let Some(rx) = seq10_release.lock().await.take() {
                            let _ = rx.await;
                        }
                        let body = b"slow-10";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                    } else if req.contains("GET /v1/host-runtime/files/att-redl-11") {
                        let hit = att11_hits_srv.fetch_add(1, Ordering::SeqCst) + 1;
                        if hit == 2 {
                            if let Some(tx) = att11_redl_started.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            if let Some(rx) = att11_redl_release.lock().await.take() {
                                let _ = rx.await;
                            }
                        }
                        let body = b"redl-11";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                        if hit == 1 {
                            if let Some(tx) = att11_first_done.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                        }
                    }
                });
            }
        });

        let dir = std::env::temp_dir().join(format!("chat-redl-echo-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        rt.set_inbox_retry_delays_ms(vec![20, 20, 20]);
        *rt.auth.lock().unwrap() = Some(HostAuthStore {
            server_url: format!("http://{addr}"),
            host_id: Some("h-redl".into()),
            host_token: Some("tok-redl".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("TestHost".into()),
        });
        let mut cfg = rt.store.config().unwrap();
        cfg.driver_kind = "builtin_api".into();
        rt.store.set_config(&cfg).unwrap();

        let seen = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        rt.engine.set_custom_driver(Arc::new(RecordDriver {
            seen_source_server_ids: seen.clone(),
            notify: notify.clone(),
        }));

        // Fill 199 hard-protected staged slots so seq=10 evicts seq=11's prefetched attachment
        for i in 0..199 {
            let p = crate::media::stage_bytes(&dir, &format!("hard_{i:03}.bin"), b"hard-pinned")
                .unwrap();
            rt.store
                .pin_staged_media(&p.to_string_lossy(), &format!("hard-owner-{i}"))
                .unwrap();
        }

        let (out_tx, mut out_rx) = mpsc::channel::<Value>(16);
        rt.dispatch_inbox_message(
            json!({
                "type": "supervisor_inbox_msg",
                "conversation_id": "conv-redl-echo",
                "conv_type": "dm",
                "message_id": "srv-10",
                "seq": 10,
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "first-slow-msg",
                "attachment": {
                    "id": "att-slow-10",
                    "file_name": "slow10.png",
                    "mime": "image/png",
                    "size": 7
                }
            }),
            out_tx.clone(),
        );
        rt.dispatch_inbox_message(
            json!({
                "type": "supervisor_inbox_msg",
                "conversation_id": "conv-redl-echo",
                "conv_type": "dm",
                "message_id": "msg-11",
                "client_msg_id": "cmid-redl-11",
                "seq": 11,
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "same-cmid-msg",
                "attachment": {
                    "id": "att-redl-11",
                    "file_name": "redl11.png",
                    "mime": "image/png",
                    "size": 7
                }
            }),
            out_tx.clone(),
        );

        // Wait for seq=11's initial prefetch to finish, then release seq=10 so seq=10 evicts seq=11's file
        tokio::time::timeout(Duration::from_secs(3), att11_first_done_rx)
            .await
            .unwrap()
            .unwrap();
        let _ = seq10_release_tx.send(());

        // Wait until seq=11 enters commit-time re-download (GET #2 paused)
        tokio::time::timeout(Duration::from_secs(3), att11_redl_started_rx)
            .await
            .unwrap()
            .unwrap();

        // While GET #2 is paused, desktop IPC processes the exact same client_msg_id
        rt.send_local_supervisor_message(
            "conv-redl-echo",
            "cmid-redl-11",
            "same-cmid-msg",
            "u1",
            "Alice",
            None,
            None,
            None,
        )
        .unwrap();

        // Release GET #2; commit_prepared_inbox_item must re-check echo dedupe and NOT enqueue a second turn
        let _ = att11_redl_release_tx.send(());

        let mut max_ack = 0i64;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while max_ack < 11 && tokio::time::Instant::now() < deadline {
            if let Ok(Some(frame)) =
                tokio::time::timeout(Duration::from_millis(200), out_rx.recv()).await
            {
                if frame["type"] == "supervisor_inbox_ack" {
                    max_ack = max_ack.max(frame["seq"].as_i64().unwrap_or(0));
                }
            }
        }
        assert_eq!(max_ack, 11, "ACK must advance to seq=11");

        // Wait until the single local turn runs, then give a short window to verify no second turn fires
        let turn_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while seen.lock().unwrap().is_empty() && tokio::time::Instant::now() < turn_deadline {
            let _ = tokio::time::timeout(Duration::from_millis(100), notify.notified()).await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;

        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "same client_msg_id must only wake supervisor once even when local IPC races with commit-time re-download; got={:?}",
            seen.lock().unwrap()
        );
        let proc = rt
            .store
            .get_processed_by_client_id("cmid-redl-11")
            .unwrap()
            .expect("processed row for cmid-redl-11");
        assert_eq!(proc.server_msg_id.as_deref(), Some("msg-11"));
        assert_eq!(proc.server_seq, Some(11));

        rt.shutdown_all().await;
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn shutdown_during_hanging_history_fetch_cancels_promptly_and_runs_driver_shutdown() {
        use crate::supervisor_engine::{
            DriverTurnInput, DriverTurnOutput, EngineBridge, SupervisorDriver,
        };
        use futures_util::future::BoxFuture;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct ShutdownSpyDriver {
            execute_calls: Arc<AtomicUsize>,
            shutdown_called: Arc<AtomicBool>,
        }
        impl SupervisorDriver for ShutdownSpyDriver {
            fn execute_turn(
                &self,
                _input: DriverTurnInput,
                _event_sink: mpsc::Sender<Value>,
                _cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
                let calls = self.execute_calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(DriverTurnOutput {
                        final_text: "should-not-run".into(),
                        resumed: false,
                        model: "mock".into(),
                        thinking_requested: String::new(),
                        thinking_actual: String::new(),
                        blocked_tools: Vec::new(),
                        cancelled: false,
                    })
                })
            }
            fn invalidate_session(&self, _conv_id: &str) -> BoxFuture<'static, ()> {
                Box::pin(async {})
            }
            fn shutdown(&self) -> BoxFuture<'static, ()> {
                let flag = self.shutdown_called.clone();
                Box::pin(async move {
                    flag.store(true, Ordering::SeqCst);
                })
            }
        }

        struct EventRecorder {
            events: Arc<Mutex<Vec<Value>>>,
        }
        impl HostCallbacks for EventRecorder {
            fn on_status(&self, _online: bool, _host_id: Option<String>) {}
            fn on_local_event(&self, event: Value) {
                self.events.lock().unwrap().push(event);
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

        let dir = std::env::temp_dir().join(format!("chat-shutdown-hist-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        let mut cfg = rt.store.config().unwrap();
        cfg.driver_kind = "builtin_api".into();
        rt.store.set_config(&cfg).unwrap();

        let events = Arc::new(Mutex::new(Vec::<Value>::new()));
        rt.set_callbacks(Arc::new(EventRecorder {
            events: events.clone(),
        }));

        let fetch_entered = Arc::new(tokio::sync::Notify::new());
        let fetch_entered_cb = fetch_entered.clone();
        rt.engine.set_bridge(EngineBridge {
            fetch_recent: Some(Arc::new(move |_conv_id, _limit| {
                let notify = fetch_entered_cb.clone();
                Box::pin(async move {
                    notify.notify_one();
                    // Simulate a hanging 5s+ HTTP history request
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    None
                })
            })),
            ..Default::default()
        });

        let execute_calls = Arc::new(AtomicUsize::new(0));
        let shutdown_called = Arc::new(AtomicBool::new(false));
        rt.engine.set_custom_driver(Arc::new(ShutdownSpyDriver {
            execute_calls: execute_calls.clone(),
            shutdown_called: shutdown_called.clone(),
        }));

        let wakeup_id = "wakeup-hanging-history".to_string();
        let now = Utc::now().to_rfc3339();
        let req = WakeupRequest {
            conversation_id: "conv-hang-hist".into(),
            conv_type: "dm".into(),
            trigger_kind: "chat_message".into(),
            source_client_msg_id: String::new(),
            source_server_msg_id: Some("srv-hist-1".into()),
            requester_user_id: "u1".into(),
            requester_name: "Alice".into(),
            requester_host_role: None,
            content: "hello".into(),
            reply_to_id: None,
            reply_to_preview: None,
            attachments: Vec::new(),
            extra_subagent_refs: Vec::new(),
            ai_context: None,
        };
        rt.store
            .commit_inbox_message_with_wakeup(
                &ProcessedMessage {
                    dedupe_key: "server:srv-hist-1".into(),
                    conversation_id: "conv-hang-hist".into(),
                    client_msg_id: None,
                    server_msg_id: Some("srv-hist-1".into()),
                    server_seq: Some(1),
                    created_at: now.clone(),
                },
                &CachedMessage {
                    id: "srv-hist-1".into(),
                    conversation_id: "conv-hang-hist".into(),
                    seq: 1,
                    sender_id: "u1".into(),
                    sender_name: "Alice".into(),
                    content: req.content.clone(),
                    attachment: None,
                    reply_to_preview: None,
                    created_at: now.clone(),
                },
                &PendingWakeup {
                    id: wakeup_id.clone(),
                    conversation_id: "conv-hang-hist".into(),
                    seq: 1,
                    request_json: serde_json::to_string(&req).unwrap(),
                    created_at: now.clone(),
                },
            )
            .unwrap();

        rt.engine
            .trigger_persisted_wakeup(wakeup_id.clone(), req.clone());
        tokio::time::timeout(Duration::from_secs(2), fetch_entered.notified())
            .await
            .expect("worker must enter fetch_recent");

        // Shutdown must cancel the hanging history fetch promptly (well under the 3s desktop budget)
        // and execute driver shutdown().
        tokio::time::timeout(Duration::from_secs(1), rt.shutdown_all())
            .await
            .expect("shutdown_all must not block on hanging history fetch");

        assert!(
            shutdown_called.load(Ordering::SeqCst),
            "driver shutdown() must run within the shutdown budget"
        );
        assert_eq!(
            execute_calls.load(Ordering::SeqCst),
            0,
            "driver execute_turn must not start after shutdown cancels history fetch"
        );
        let saw_terminal = events.lock().unwrap().iter().any(|ev| {
            ev["type"] == "brain_run_upserted"
                && matches!(
                    ev["run"]["status"].as_str(),
                    Some("completed") | Some("failed") | Some("cancelled")
                )
        });
        assert!(
            !saw_terminal,
            "shutdown during history fetch must not emit terminal brain_run_upserted"
        );
        let pending = rt.store.list_pending_wakeups().unwrap();
        assert_eq!(
            pending.len(),
            1,
            "uncommitted wakeup must remain in pending_wakeups for restart recovery"
        );
        assert_eq!(pending[0].id, wakeup_id);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn shutdown_during_in_flight_sqlite_busy_timeout_runs_driver_shutdown_and_preserves_pending_wakeup(
    ) {
        use crate::supervisor_engine::{DriverTurnInput, DriverTurnOutput, SupervisorDriver};
        use futures_util::future::BoxFuture;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct GatedShutdownDriver {
            entered: Arc<tokio::sync::Notify>,
            proceed: Arc<tokio::sync::Notify>,
            shutdown_called: Arc<AtomicBool>,
        }
        impl SupervisorDriver for GatedShutdownDriver {
            fn execute_turn(
                &self,
                _input: DriverTurnInput,
                _event_sink: mpsc::Sender<Value>,
                _cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
                let entered = self.entered.clone();
                let proceed = self.proceed.clone();
                Box::pin(async move {
                    entered.notify_one();
                    proceed.notified().await;
                    Ok(DriverTurnOutput {
                        final_text: "computed-before-lock".into(),
                        resumed: false,
                        model: "mock".into(),
                        thinking_requested: String::new(),
                        thinking_actual: String::new(),
                        blocked_tools: Vec::new(),
                        cancelled: false,
                    })
                })
            }
            fn invalidate_session(&self, _conv_id: &str) -> BoxFuture<'static, ()> {
                Box::pin(async {})
            }
            fn shutdown(&self) -> BoxFuture<'static, ()> {
                let flag = self.shutdown_called.clone();
                Box::pin(async move {
                    flag.store(true, Ordering::SeqCst);
                })
            }
        }

        struct EventRecorder {
            events: Arc<Mutex<Vec<Value>>>,
        }
        impl HostCallbacks for EventRecorder {
            fn on_status(&self, _online: bool, _host_id: Option<String>) {}
            fn on_local_event(&self, event: Value) {
                self.events.lock().unwrap().push(event);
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

        // Deliberately keep production SQLite PRAGMA busy_timeout = 5000 (> 3s desktop shutdown budget)
        let dir = std::env::temp_dir().join(format!("chat-shutdown-busy5s-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        let mut cfg = rt.store.config().unwrap();
        cfg.driver_kind = "builtin_api".into();
        rt.store.set_config(&cfg).unwrap();

        let events = Arc::new(Mutex::new(Vec::<Value>::new()));
        rt.set_callbacks(Arc::new(EventRecorder {
            events: events.clone(),
        }));

        let entered = Arc::new(tokio::sync::Notify::new());
        let proceed = Arc::new(tokio::sync::Notify::new());
        let shutdown_called = Arc::new(AtomicBool::new(false));
        rt.engine.set_custom_driver(Arc::new(GatedShutdownDriver {
            entered: entered.clone(),
            proceed: proceed.clone(),
            shutdown_called: shutdown_called.clone(),
        }));

        let wakeup_id = "wakeup-busy-5s-shutdown".to_string();
        let now = Utc::now().to_rfc3339();
        let req = WakeupRequest {
            conversation_id: "conv-busy-5s".into(),
            conv_type: "dm".into(),
            trigger_kind: "chat_message".into(),
            source_client_msg_id: String::new(),
            source_server_msg_id: Some("srv-busy-1".into()),
            requester_user_id: "u1".into(),
            requester_name: "Alice".into(),
            requester_host_role: None,
            content: "trigger-busy-5s".into(),
            reply_to_id: None,
            reply_to_preview: None,
            attachments: Vec::new(),
            extra_subagent_refs: Vec::new(),
            ai_context: None,
        };
        rt.store
            .commit_inbox_message_with_wakeup(
                &ProcessedMessage {
                    dedupe_key: "server:srv-busy-1".into(),
                    conversation_id: "conv-busy-5s".into(),
                    client_msg_id: None,
                    server_msg_id: Some("srv-busy-1".into()),
                    server_seq: Some(1),
                    created_at: now.clone(),
                },
                &CachedMessage {
                    id: "srv-busy-1".into(),
                    conversation_id: "conv-busy-5s".into(),
                    seq: 1,
                    sender_id: "u1".into(),
                    sender_name: "Alice".into(),
                    content: req.content.clone(),
                    attachment: None,
                    reply_to_preview: None,
                    created_at: now.clone(),
                },
                &PendingWakeup {
                    id: wakeup_id.clone(),
                    conversation_id: "conv-busy-5s".into(),
                    seq: 1,
                    request_json: serde_json::to_string(&req).unwrap(),
                    created_at: now.clone(),
                },
            )
            .unwrap();

        rt.engine
            .trigger_persisted_wakeup(wakeup_id.clone(), req.clone());
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("driver should start");

        // Hold an external SQLite write lock so the in-flight spawn_blocking finalization blocks
        // inside SQLite's production 5s busy_timeout.
        let lock_conn = rusqlite::Connection::open(dir.join("host-runtime.db")).unwrap();
        lock_conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
        proceed.notify_one();
        // Give the worker time to enter spawn_blocking and block inside SQLite's 5s busy_timeout
        tokio::time::sleep(Duration::from_millis(150)).await;

        // Shutdown while spawn_blocking is blocked in 5s busy_timeout must complete well under 3s
        // and invoke driver shutdown().
        tokio::time::timeout(Duration::from_secs(1), rt.shutdown_all())
            .await
            .expect("shutdown_all must not block on 5s SQLite busy_timeout");

        assert!(
            shutdown_called.load(Ordering::SeqCst),
            "driver shutdown() must run even while SQLite busy_timeout is in flight"
        );

        // Release the external lock; even when the detached spawn_blocking wakes up, it must
        // observe shutting_down and roll back without committing or deleting pending_wakeups.
        lock_conn.execute_batch("ROLLBACK;").unwrap();
        drop(lock_conn);
        tokio::time::sleep(Duration::from_millis(150)).await;

        let saw_terminal = events.lock().unwrap().iter().any(|ev| {
            ev["type"] == "brain_run_upserted"
                && matches!(
                    ev["run"]["status"].as_str(),
                    Some("completed") | Some("failed") | Some("cancelled")
                )
        });
        assert!(
            !saw_terminal,
            "shutdown interrupting an uncommitted finalization must not emit terminal events"
        );
        let run = rt.store.get_brain_run(&wakeup_id).unwrap().unwrap();
        assert_eq!(
            run.status, "running",
            "detached spawn_blocking must roll back instead of committing completed after shutdown"
        );
        let pending = rt.store.list_pending_wakeups().unwrap();
        assert_eq!(
            pending.len(),
            1,
            "pending_wakeups must remain intact when shutdown interrupts an uncommitted retry"
        );
        assert_eq!(pending[0].id, wakeup_id);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn combined_pr53_pr48_echo_dedupe_ordered_ack_and_both_subagent_binding_orderings() {
        let (dir, rt) = temp_rt("combined_pr53_pr48_invariants", false);
        let conv_id = "conv-combined-53-48";
        let calls = Arc::new(AtomicUsize::new(0));
        rt.engine
            .set_custom_driver(Arc::new(CountingDriver(calls.clone())));
        rt.store
            .upsert_agent(&crate::store::LocalAgent {
                id: "ag-combined".into(),
                preset: "custom".into(),
                name: "Test".into(),
                cmd: "echo".into(),
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            })
            .unwrap();
        let mut cfg = crate::store::SupervisorLocalConfig::default();
        cfg.agent_id = Some("ag-combined".into());
        rt.store.set_config(&cfg).unwrap();
        security::record_trusted_agent_config(&rt.store, "echo", &HashMap::new()).unwrap();

        // Seed two locally-processed client messages:
        // - cm-task-first (seq 11): subagent completes BEFORE echo arrives
        // - cm-echo-first (seq 12): echo arrives BEFORE subagent finalizes from stale snapshot
        for cmid in ["cm-task-first", "cm-echo-first"] {
            rt.store
                .record_processed_message(&crate::store::ProcessedMessage {
                    dedupe_key: format!("client:{cmid}"),
                    conversation_id: conv_id.into(),
                    client_msg_id: Some(cmid.into()),
                    server_msg_id: None,
                    server_seq: None,
                    created_at: "2026-12-09T00:00:00Z".into(),
                })
                .unwrap();
        }

        // Ordering A ("task completes first"): run completes before echo arrives
        let mut run_a = crate::store::SubagentRun {
            id: "run-task-first".into(),
            conversation_id: conv_id.into(),
            source_client_msg_id: Some("cm-task-first".into()),
            source_server_msg_id: None,
            status: "completed".into(),
            summary: Some("task-first output".into()),
            finished_at: Some("2026-12-09T00:01:00Z".into()),
            updated_at: "2026-12-09T00:01:00Z".into(),
            ..Default::default()
        };
        rt.store.upsert_subagent_run_monotone(&mut run_a).unwrap();
        let rev_a_before = run_a.status_rev;
        let updated_a_before = run_a.updated_at.clone();

        // Ordering B ("echo arrives first"): run is running and caller holds stale pre-echo snapshot
        let mut run_b = crate::store::SubagentRun {
            id: "run-echo-first".into(),
            conversation_id: conv_id.into(),
            source_client_msg_id: Some("cm-echo-first".into()),
            source_server_msg_id: None,
            status: "running".into(),
            updated_at: "2026-12-09T00:01:00Z".into(),
            ..Default::default()
        };
        rt.store.upsert_subagent_run_monotone(&mut run_b).unwrap();
        let mut stale_run_b = rt
            .store
            .get_subagent_run("run-echo-first")
            .unwrap()
            .unwrap();
        assert!(stale_run_b.source_server_msg_id.is_none());

        // Block seq 10 in SQLite commit so seq 11 & 12 echo ACKs MUST wait and never skip seq 10
        let (out_tx, mut out_rx) = mpsc::channel::<Value>(32);
        let lock_conn = rusqlite::Connection::open(dir.join("host-runtime.db")).unwrap();
        lock_conn.execute_batch("BEGIN EXCLUSIVE;").unwrap();

        rt.dispatch_inbox_message(
            json!({
                "conversation_id": conv_id,
                "message_id": "srv-msg-10",
                "seq": 10,
                "sender_id": "u-remote",
                "sender_name": "Remote",
                "content": "unpersisted earlier message",
            }),
            out_tx.clone(),
        );
        rt.dispatch_inbox_message(
            json!({
                "conversation_id": conv_id,
                "message_id": "srv-msg-11",
                "seq": 11,
                "client_msg_id": "cm-task-first",
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "echo task-first",
            }),
            out_tx.clone(),
        );
        rt.dispatch_inbox_message(
            json!({
                "conversation_id": conv_id,
                "message_id": "srv-msg-12",
                "seq": 12,
                "client_msg_id": "cm-echo-first",
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "echo echo-first",
            }),
            out_tx.clone(),
        );

        // While seq 10 is still unpersisted under SQLite lock, NO ACK may be emitted (cannot skip seq 10)
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            out_rx.try_recv().is_err(),
            "ordered ACK must not skip unpersisted earlier seq 10"
        );

        // Release SQLite lock so seq 10 persists and seq 10 -> 11 -> 12 ACKs drain in strict order
        lock_conn.execute_batch("ROLLBACK;").unwrap();
        drop(lock_conn);

        let mut ack_seqs = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while ack_seqs.last().copied().unwrap_or(0) < 12 && tokio::time::Instant::now() < deadline {
            if let Ok(Some(frame)) =
                tokio::time::timeout(Duration::from_millis(500), out_rx.recv()).await
            {
                if frame["type"] == "supervisor_inbox_ack" && frame["conversation_id"] == conv_id {
                    if let Some(seq) = frame["seq"].as_i64() {
                        ack_seqs.push(seq);
                    }
                }
            }
        }
        assert!(
            !ack_seqs.is_empty()
                && ack_seqs.windows(2).all(|w| w[0] <= w[1])
                && *ack_seqs.last().unwrap() == 12,
            "ACKs must advance monotonically up to 12 after seq 10 persists; got {ack_seqs:?}"
        );

        // Duplicate echo of seq 11 must NOT trigger any extra wakeup
        rt.dispatch_inbox_message(
            json!({
                "conversation_id": conv_id,
                "message_id": "srv-msg-11",
                "seq": 11,
                "client_msg_id": "cm-task-first",
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "duplicate echo task-first",
            }),
            out_tx.clone(),
        );
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "only the remote seq 10 message may wake the supervisor; echoes & duplicates must not"
        );

        // Verify Ordering A ("task completes first"): source_server_msg_id bound, completed data & status_rev untouched
        let stored_a = rt
            .store
            .get_subagent_run("run-task-first")
            .unwrap()
            .unwrap();
        assert_eq!(stored_a.source_server_msg_id.as_deref(), Some("srv-msg-11"));
        assert_eq!(stored_a.status, "completed");
        assert_eq!(stored_a.summary.as_deref(), Some("task-first output"));
        assert_eq!(
            stored_a.finished_at.as_deref(),
            Some("2026-12-09T00:01:00Z")
        );
        assert_eq!(stored_a.updated_at, updated_a_before);
        assert_eq!(stored_a.status_rev, rev_a_before);

        // Verify Ordering B ("echo arrives first"): stale pre-echo run finalizes without losing source_server_msg_id
        stale_run_b.status = "completed".into();
        stale_run_b.summary = Some("echo-first output".into());
        stale_run_b.finished_at = Some("2026-12-09T00:02:00Z".into());
        stale_run_b.updated_at = "2026-12-09T00:02:00Z".into();
        rt.store
            .upsert_subagent_run_monotone(&mut stale_run_b)
            .unwrap();
        assert_eq!(
            stale_run_b.source_server_msg_id.as_deref(),
            Some("srv-msg-12")
        );

        let stored_b = rt
            .store
            .get_subagent_run("run-echo-first")
            .unwrap()
            .unwrap();
        assert_eq!(stored_b.source_server_msg_id.as_deref(), Some("srv-msg-12"));
        assert_eq!(stored_b.status, "completed");
        assert_eq!(stored_b.summary.as_deref(), Some("echo-first output"));
        assert_eq!(stored_b.status_rev, 2);

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn inbox_echo_write_failure_blocks_ack_retries_without_rewake_and_sends_waiting_reply_after_unlock(
    ) {
        use crate::supervisor_engine::{DriverTurnInput, DriverTurnOutput, SupervisorDriver};
        use futures_util::future::BoxFuture;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        struct CountingDriver {
            calls: Arc<AtomicUsize>,
            prompts: Arc<Mutex<Vec<String>>>,
            notify: Arc<tokio::sync::Notify>,
        }

        impl SupervisorDriver for CountingDriver {
            fn execute_turn(
                &self,
                input: DriverTurnInput,
                _event_sink: mpsc::Sender<Value>,
                _cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
                let calls = self.calls.clone();
                let prompts = self.prompts.clone();
                let notify = self.notify.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    prompts.lock().unwrap().push(input.warm_prompt);
                    notify.notify_waiters();
                    Ok(DriverTurnOutput {
                        final_text: "after-echo-ok".into(),
                        resumed: false,
                        model: "mock".into(),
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

        // Mock server for POST /v1/host-runtime/messages
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let posted_messages: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let posted_notify = Arc::new(tokio::sync::Notify::new());
        let posted_clone = posted_messages.clone();
        let posted_notify_clone = posted_notify.clone();
        let server_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 65536];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                if first_line.starts_with("POST /v1/host-runtime/messages") {
                    if let Some((_, body_str)) = req.split_once("\r\n\r\n") {
                        if let Ok(v) = serde_json::from_str::<Value>(body_str.trim()) {
                            posted_clone.lock().unwrap().push(v);
                            posted_notify_clone.notify_waiters();
                        }
                    }
                    let resp_body = json!({ "id": "srv-reply-20", "seq": 22 }).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("chat-echo-lock-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        rt.store.set_busy_timeout_ms(30).unwrap();
        rt.set_inbox_retry_delays_ms(vec![20, 20, 20]);
        let mut cfg = rt.store.config().unwrap();
        cfg.driver_kind = "builtin_api".into();
        rt.store.set_config(&cfg).unwrap();
        *rt.auth.lock().unwrap() = Some(HostAuthStore {
            server_url: format!("http://127.0.0.1:{port}"),
            host_id: Some("host-echo".into()),
            host_token: Some("tok-echo".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("EchoHost".into()),
        });

        let driver_calls = Arc::new(AtomicUsize::new(0));
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let driver_notify = Arc::new(tokio::sync::Notify::new());
        rt.engine.set_custom_driver(Arc::new(CountingDriver {
            calls: driver_calls.clone(),
            prompts: prompts.clone(),
            notify: driver_notify.clone(),
        }));

        struct EventRecorder {
            events: Arc<Mutex<Vec<Value>>>,
        }
        impl HostCallbacks for EventRecorder {
            fn on_status(&self, _online: bool, _host_id: Option<String>) {}
            fn on_local_event(&self, event: Value) {
                self.events.lock().unwrap().push(event);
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

        let local_events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        rt.set_callbacks(Arc::new(EventRecorder {
            events: local_events.clone(),
        }));

        // Seed a locally processed message, a completed subagent bound to its client_msg_id,
        // and a pending reply waiting for the server echo.
        let now = Utc::now().to_rfc3339();
        rt.store
            .record_processed_message(&ProcessedMessage {
                dedupe_key: "client:cm-echo-lock-1".into(),
                conversation_id: "conv-echo-lock".into(),
                client_msg_id: Some("cm-echo-lock-1".into()),
                server_msg_id: None,
                server_seq: None,
                created_at: now.clone(),
            })
            .unwrap();
        rt.store
            .pin_staged_media("/tmp/fake-staged-echo.png", "cm-echo-lock-1")
            .unwrap();
        rt.store
            .upsert_subagent_run(&SubagentRun {
                id: "sub-echo-lock-1".into(),
                conversation_id: "conv-echo-lock".into(),
                source_client_msg_id: Some("cm-echo-lock-1".into()),
                source_server_msg_id: None,
                brain_run_id: Some("br-echo-lock-1".into()),
                status: "completed".into(),
                summary: Some("done".into()),
                updated_at: now.clone(),
                ..Default::default()
            })
            .unwrap();
        rt.store
            .insert_pending_reply(&PendingReply {
                id: "rep-echo-lock-1".into(),
                conversation_id: "conv-echo-lock".into(),
                source_client_msg_id: "cm-echo-lock-1".into(),
                reply_to_server_msg_id: None,
                server_msg_id: None,
                reply_client_msg_id: "rcm-echo-lock-1".into(),
                content: "reply-waiting-for-echo".into(),
                subagent_refs: Value::Null,
                status: "waiting_echo".into(),
                error_text: None,
                attempts: 0,
                created_at: now.clone(),
                updated_at: now.clone(),
                attachment_path: None,
                attachment_name: None,
                attachment_mime: None,
                attachment_id: None,
                brain_run_id: Some("br-echo-lock-1".into()),
            })
            .unwrap();

        // Hold an external SQLite write lock so the echo's own persistence fails.
        let lock_conn = rusqlite::Connection::open(dir.join("host-runtime.db")).unwrap();
        lock_conn.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let (out_tx, mut out_rx) = mpsc::channel::<Value>(16);
        rt.dispatch_inbox_message(
            json!({
                "type": "supervisor_inbox_msg",
                "conversation_id": "conv-echo-lock",
                "conv_type": "dm",
                "message_id": "srv-echo-20",
                "client_msg_id": "cm-echo-lock-1",
                "seq": 20,
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "local-sent-msg"
            }),
            out_tx.clone(),
        );
        rt.dispatch_inbox_message(
            json!({
                "type": "supervisor_inbox_msg",
                "conversation_id": "conv-echo-lock",
                "conv_type": "dm",
                "message_id": "srv-after-21",
                "seq": 21,
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "message-after-echo"
            }),
            out_tx.clone(),
        );

        // While SQLite is write-locked, neither seq=20 (echo) nor seq=21 may ACK,
        // message_id_bound must not be emitted, and waiting_echo reply must remain intact.
        let early_ack = tokio::time::timeout(Duration::from_millis(200), out_rx.recv()).await;
        assert!(
            early_ack.is_err(),
            "must not ACK echo or subsequent frames while echo write fails; got={early_ack:?}"
        );
        assert!(
            !local_events
                .lock()
                .unwrap()
                .iter()
                .any(|ev| ev["type"] == "message_id_bound"),
            "must not emit message_id_bound before echo binding commits"
        );
        assert!(
            posted_messages.lock().unwrap().is_empty(),
            "must not send reply while echo binding failed"
        );
        assert_eq!(
            driver_calls.load(Ordering::SeqCst),
            0,
            "echo must not re-wake supervisor and seq=21 must stay blocked behind seq=20"
        );
        let reply_before = rt
            .store
            .list_pending_replies(Some("conv-echo-lock"), None)
            .unwrap();
        assert_eq!(reply_before.len(), 1);
        assert_eq!(reply_before[0].status, "waiting_echo");
        assert_eq!(reply_before[0].reply_to_server_msg_id, None);
        let proc_before = rt
            .store
            .get_processed_by_client_id("cm-echo-lock-1")
            .unwrap()
            .unwrap();
        assert_eq!(proc_before.server_msg_id, None);

        // Release SQLite write lock: head-of-line retry must persist echo binding + ready state,
        // send the waiting reply, ACK through seq=21, and never re-wake the supervisor for the echo.
        lock_conn.execute_batch("COMMIT;").unwrap();
        drop(lock_conn);

        let mut max_ack = 0i64;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while max_ack < 21 {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for ACK to reach 21 (max_ack={max_ack})"
            );
            if let Ok(Some(frame)) = tokio::time::timeout(rem, out_rx.recv()).await {
                if frame["type"] == "supervisor_inbox_ack"
                    && frame["conversation_id"] == "conv-echo-lock"
                {
                    max_ack = max_ack.max(frame["seq"].as_i64().unwrap_or(0));
                }
            }
        }

        // Wait for the waiting reply to be posted and seq=21's turn to execute.
        let reply_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while posted_messages.lock().unwrap().is_empty() {
            let rem = reply_deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for waiting_echo reply to be sent"
            );
            let _ = tokio::time::timeout(rem, posted_notify.notified()).await;
        }
        let turn_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while driver_calls.load(Ordering::SeqCst) < 1 {
            let rem = turn_deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for seq=21 supervisor turn"
            );
            let _ = tokio::time::timeout(rem, driver_notify.notified()).await;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;

        assert_eq!(
            driver_calls.load(Ordering::SeqCst),
            1,
            "echo must never trigger a second supervisor wakeup; only seq=21 should run"
        );
        assert!(
            prompts.lock().unwrap()[0].contains("message-after-echo"),
            "the only driver turn must be seq=21"
        );

        let proc_after = rt
            .store
            .get_processed_by_client_id("cm-echo-lock-1")
            .unwrap()
            .unwrap();
        assert_eq!(proc_after.server_msg_id.as_deref(), Some("srv-echo-20"));
        assert_eq!(proc_after.server_seq, Some(20));

        let sub_after = rt
            .store
            .get_subagent_run("sub-echo-lock-1")
            .unwrap()
            .unwrap();
        assert_eq!(
            sub_after.source_server_msg_id.as_deref(),
            Some("srv-echo-20")
        );
        assert_eq!(sub_after.status, "completed");
        assert_eq!(sub_after.summary.as_deref(), Some("done"));

        let reply_after = rt
            .store
            .list_pending_replies(Some("conv-echo-lock"), None)
            .unwrap()
            .into_iter()
            .find(|r| r.id == "rep-echo-lock-1")
            .expect("original waiting_echo reply must exist");
        assert_eq!(reply_after.status, "synced");
        assert!(
            !rt.store
                .list_protected_staged_paths()
                .contains(&std::path::PathBuf::from("/tmp/fake-staged-echo.png")),
            "staged_media_pins for cm-echo-lock-1 must be cleaned up on echo commit"
        );
        assert_eq!(
            reply_after.reply_to_server_msg_id.as_deref(),
            Some("srv-echo-20")
        );
        assert_eq!(reply_after.server_msg_id.as_deref(), Some("srv-reply-20"));

        let posted = posted_messages.lock().unwrap();
        let echo_reply_post = posted
            .iter()
            .find(|m| m["client_msg_id"] == "rcm-echo-lock-1")
            .expect("waiting_echo reply must be posted to /v1/host-runtime/messages");
        assert_eq!(echo_reply_post["reply_to_id"], "srv-echo-20");
        assert_eq!(echo_reply_post["content"], "reply-waiting-for-echo");

        let bound_events = local_events
            .lock()
            .unwrap()
            .iter()
            .filter(|ev| ev["type"] == "message_id_bound")
            .count();
        assert_eq!(
            bound_events, 1,
            "message_id_bound must be emitted once after commit"
        );

        server_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn inbox_echo_advances_normally_when_unrelated_subagent_run_record_is_corrupt() {
        use crate::supervisor_engine::{DriverTurnInput, DriverTurnOutput, SupervisorDriver};
        use futures_util::future::BoxFuture;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        struct CountingDriver {
            calls: Arc<AtomicUsize>,
            prompts: Arc<Mutex<Vec<String>>>,
            notify: Arc<tokio::sync::Notify>,
        }

        impl SupervisorDriver for CountingDriver {
            fn execute_turn(
                &self,
                input: DriverTurnInput,
                _event_sink: mpsc::Sender<Value>,
                _cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
                let calls = self.calls.clone();
                let prompts = self.prompts.clone();
                let notify = self.notify.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    prompts.lock().unwrap().push(input.warm_prompt);
                    notify.notify_waiters();
                    Ok(DriverTurnOutput {
                        final_text: "after-corrupt-echo-ok".into(),
                        resumed: false,
                        model: "mock".into(),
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

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let posted_messages: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let posted_notify = Arc::new(tokio::sync::Notify::new());
        let posted_clone = posted_messages.clone();
        let posted_notify_clone = posted_notify.clone();
        let server_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 65536];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                if first_line.starts_with("POST /v1/host-runtime/messages") {
                    if let Some((_, body_str)) = req.split_once("\r\n\r\n") {
                        if let Ok(v) = serde_json::from_str::<Value>(body_str.trim()) {
                            posted_clone.lock().unwrap().push(v);
                            posted_notify_clone.notify_waiters();
                        }
                    }
                    let resp_body = json!({ "id": "srv-reply-corrupt-30", "seq": 32 }).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("chat-echo-corrupt-sub-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        let mut cfg = rt.store.config().unwrap();
        cfg.driver_kind = "builtin_api".into();
        rt.store.set_config(&cfg).unwrap();
        *rt.auth.lock().unwrap() = Some(HostAuthStore {
            server_url: format!("http://127.0.0.1:{port}"),
            host_id: Some("host-corrupt".into()),
            host_token: Some("tok-corrupt".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("CorruptSubHost".into()),
        });

        let driver_calls = Arc::new(AtomicUsize::new(0));
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let driver_notify = Arc::new(tokio::sync::Notify::new());
        rt.engine.set_custom_driver(Arc::new(CountingDriver {
            calls: driver_calls.clone(),
            prompts: prompts.clone(),
            notify: driver_notify.clone(),
        }));

        let now = Utc::now().to_rfc3339();
        rt.store
            .record_processed_message(&ProcessedMessage {
                dedupe_key: "client:cm-echo-ok-1".into(),
                conversation_id: "conv-echo-ok".into(),
                client_msg_id: Some("cm-echo-ok-1".into()),
                server_msg_id: None,
                server_seq: None,
                created_at: now.clone(),
            })
            .unwrap();
        rt.store
            .upsert_subagent_run(&SubagentRun {
                id: "sub-echo-ok-1".into(),
                conversation_id: "conv-echo-ok".into(),
                source_client_msg_id: Some("cm-echo-ok-1".into()),
                source_server_msg_id: None,
                brain_run_id: Some("br-echo-ok-1".into()),
                status: "completed".into(),
                summary: Some("healthy-run".into()),
                updated_at: now.clone(),
                ..Default::default()
            })
            .unwrap();
        rt.store
            .insert_pending_reply(&PendingReply {
                id: "rep-echo-ok-1".into(),
                conversation_id: "conv-echo-ok".into(),
                source_client_msg_id: "cm-echo-ok-1".into(),
                reply_to_server_msg_id: None,
                server_msg_id: None,
                reply_client_msg_id: "rcm-echo-ok-1".into(),
                content: "reply-after-isolated-corrupt-subagent".into(),
                subagent_refs: Value::Null,
                status: "waiting_echo".into(),
                error_text: None,
                attempts: 0,
                created_at: now.clone(),
                updated_at: now.clone(),
                attachment_path: None,
                attachment_name: None,
                attachment_mime: None,
                attachment_id: None,
                brain_run_id: Some("br-echo-ok-1".into()),
            })
            .unwrap();

        // Inject unrelated undecodable subagent_run rows:
        // 1. Completely malformed JSON in entity_json
        // 2. Valid JSON in another conversation whose schema cannot deserialize into SubagentRun
        // 3. Valid JSON in the same conversation for a different source_client_msg_id that cannot deserialize
        {
            let raw_conn = rusqlite::Connection::open(dir.join("host-runtime.db")).unwrap();
            raw_conn
                .execute(
                    "INSERT INTO entity_json(kind,id,payload,created_at,updated_at) VALUES('subagent_run','sub-corrupt-json','{broken-json',?1,?1)",
                    [&now],
                )
                .unwrap();
            raw_conn
                .execute(
                    "INSERT INTO entity_json(kind,id,payload,created_at,updated_at) VALUES('subagent_run','sub-corrupt-other-conv',?1,?2,?2)",
                    rusqlite::params![
                        r#"{"id":"sub-corrupt-other-conv","conversation_id":"conv-other","source_client_msg_id":"cm-other","attempts":"not-an-array"}"#,
                        &now
                    ],
                )
                .unwrap();
            raw_conn
                .execute(
                    "INSERT INTO entity_json(kind,id,payload,created_at,updated_at) VALUES('subagent_run','sub-corrupt-other-source',?1,?2,?2)",
                    rusqlite::params![
                        r#"{"id":"sub-corrupt-other-source","conversation_id":"conv-echo-ok","source_client_msg_id":"cm-other-source","attempts":"not-an-array"}"#,
                        &now
                    ],
                )
                .unwrap();
        }

        let (out_tx, mut out_rx) = mpsc::channel::<Value>(16);
        rt.dispatch_inbox_message(
            json!({
                "type": "supervisor_inbox_msg",
                "conversation_id": "conv-echo-ok",
                "conv_type": "dm",
                "message_id": "srv-echo-30",
                "client_msg_id": "cm-echo-ok-1",
                "seq": 30,
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "local-sent-msg"
            }),
            out_tx.clone(),
        );
        rt.dispatch_inbox_message(
            json!({
                "type": "supervisor_inbox_msg",
                "conversation_id": "conv-echo-ok",
                "conv_type": "dm",
                "message_id": "srv-msg-31",
                "seq": 31,
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "next-message-must-not-stall"
            }),
            out_tx,
        );

        let mut acked_seqs = Vec::new();
        let ack_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !acked_seqs.contains(&31) {
            let rem = ack_deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !rem.is_zero(),
                "echo queue stalled despite unrelated corrupt subagent_run records; acks={acked_seqs:?}"
            );
            if let Ok(Some(frame)) = tokio::time::timeout(rem, out_rx.recv()).await {
                if frame["type"] == "supervisor_inbox_ack"
                    && frame["conversation_id"] == "conv-echo-ok"
                {
                    if let Some(s) = frame["seq"].as_i64() {
                        acked_seqs.push(s);
                    }
                }
            }
        }

        let post_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !posted_messages
            .lock()
            .unwrap()
            .iter()
            .any(|m| m["client_msg_id"] == "rcm-echo-ok-1")
        {
            let rem = post_deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for waiting_echo reply sync"
            );
            let _ = tokio::time::timeout(rem, posted_notify.notified()).await;
        }
        let turn_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while driver_calls.load(Ordering::SeqCst) < 1 {
            let rem = turn_deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for seq=31 supervisor turn"
            );
            let _ = tokio::time::timeout(rem, driver_notify.notified()).await;
        }

        assert_eq!(driver_calls.load(Ordering::SeqCst), 1);
        assert!(prompts.lock().unwrap()[0].contains("next-message-must-not-stall"));

        let proc_after = rt
            .store
            .get_processed_by_client_id("cm-echo-ok-1")
            .unwrap()
            .unwrap();
        assert_eq!(proc_after.server_msg_id.as_deref(), Some("srv-echo-30"));
        assert_eq!(proc_after.server_seq, Some(30));

        let sub_after = rt.store.get_subagent_run("sub-echo-ok-1").unwrap().unwrap();
        assert_eq!(
            sub_after.source_server_msg_id.as_deref(),
            Some("srv-echo-30")
        );
        assert_eq!(sub_after.status, "completed");
        assert_eq!(sub_after.summary.as_deref(), Some("healthy-run"));

        let reply_after = rt
            .store
            .list_pending_replies(Some("conv-echo-ok"), None)
            .unwrap()
            .into_iter()
            .find(|r| r.id == "rep-echo-ok-1")
            .expect("waiting_echo reply must exist");
        assert_eq!(reply_after.status, "synced");
        assert_eq!(
            reply_after.reply_to_server_msg_id.as_deref(),
            Some("srv-echo-30")
        );

        server_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn host_upsert_agent_returns_queryable_pending_operation_for_desktop_confirm() {
        struct DelayedConfirmCallbacks {
            approve: bool,
        }
        impl HostCallbacks for DelayedConfirmCallbacks {
            fn on_status(&self, _online: bool, _host_id: Option<String>) {}
            fn on_local_event(&self, _event: Value) {}
            fn confirm_exec(
                &self,
                _req: crate::auth::ExecConfirmRequest,
            ) -> futures_util::future::BoxFuture<'static, bool> {
                let approve = self.approve;
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    approve
                })
            }
            fn request_legacy_ticket(
                &self,
            ) -> futures_util::future::BoxFuture<'static, Result<String, String>> {
                Box::pin(async { Err("unused".into()) })
            }
        }

        let dir = std::env::temp_dir().join(format!("chat-pending-op-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(
            dir.clone(),
            HostRuntimeOptions {
                trust_agents: false,
                ..Default::default()
            },
        )
        .unwrap();

        // 1. Approved case: RPC returns immediately with pending_confirmation + op_id,
        //    and polling host_get_operation eventually yields status=completed with redacted agent.
        rt.set_callbacks(Arc::new(DelayedConfirmCallbacks { approve: true }));
        let initial = rt
            .handle_rpc(
                "host_upsert_agent",
                json!({
                    "agent": {
                        "id": "ag-confirm-ok",
                        "preset": "custom",
                        "name": "Custom Approved",
                        "cmd": "/usr/local/bin/custom-agent",
                        "env": { "API_TOKEN": "top-secret" }
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(initial["status"], "pending_confirmation");
        let op_id = initial["op_id"].as_str().unwrap().to_string();
        assert!(rt.store.get_agent("ag-confirm-ok").unwrap().is_none());

        let mut final_op = json!({});
        for _ in 0..20 {
            let op = rt
                .handle_rpc("host_get_operation", json!({ "op_id": op_id }))
                .await
                .unwrap();
            if op["status"] != "pending_confirmation" {
                final_op = op;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(final_op["status"], "completed");
        assert_eq!(final_op["result"]["id"], "ag-confirm-ok");
        assert_eq!(final_op["result"]["env"], json!({}));
        assert_eq!(final_op["result"]["has_env_secrets"], true);
        assert!(rt.store.get_agent("ag-confirm-ok").unwrap().is_some());

        // 2. Rejected case: polling host_get_operation yields status=rejected and agent is NOT saved.
        rt.set_callbacks(Arc::new(DelayedConfirmCallbacks { approve: false }));
        let initial_rej = rt
            .handle_rpc(
                "host_upsert_agent",
                json!({
                    "agent": {
                        "id": "ag-confirm-deny",
                        "preset": "custom",
                        "name": "Custom Denied",
                        "cmd": "/usr/local/bin/denied-agent"
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(initial_rej["status"], "pending_confirmation");
        let op_id_rej = initial_rej["op_id"].as_str().unwrap().to_string();

        let mut final_rej = json!({});
        for _ in 0..20 {
            let op = rt
                .handle_rpc("host_get_operation", json!({ "op_id": op_id_rej }))
                .await
                .unwrap();
            if op["status"] != "pending_confirmation" {
                final_rej = op;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(final_rej["status"], "rejected");
        assert!(final_rej["error"].as_str().is_some());
        assert!(rt.store.get_agent("ag-confirm-deny").unwrap().is_none());

        // 3. Remote supervisor config response uses explicit allowlist
        let cfg_res = rt
            .handle_rpc("host_get_supervisor_config", json!({}))
            .await
            .unwrap();
        let cfg_obj = cfg_res.as_object().unwrap();
        let expected_fields = std::collections::BTreeSet::from([
            "agent_id",
            "allowed_global_mcp_prefixes",
            "api_base_url",
            "api_max_steps",
            "api_timeout_secs",
            "approval_timeout_secs",
            "config_version",
            "driver_kind",
            "has_api_key",
            "isolate_default_customizations",
            "max_blocked_tool_calls",
            "max_parallel_subagents",
            "model",
            "profile_md",
            "thinking_level",
            "warm_max_turns",
            "warm_ttl_secs",
        ]);
        let actual_fields: std::collections::BTreeSet<_> =
            cfg_obj.keys().map(String::as_str).collect();
        assert_eq!(actual_fields, expected_fields);
        assert!(!cfg_obj.contains_key("api_key"));
        assert_eq!(cfg_res["has_api_key"], false);

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn host_upsert_async_confirm_rejects_stale_overwrite_on_concurrent_update() {
        struct GateConfirmCallbacks {
            notify: Arc<tokio::sync::Notify>,
        }
        impl HostCallbacks for GateConfirmCallbacks {
            fn on_status(&self, _online: bool, _host_id: Option<String>) {}
            fn on_local_event(&self, _event: Value) {}
            fn confirm_exec(
                &self,
                _req: crate::auth::ExecConfirmRequest,
            ) -> futures_util::future::BoxFuture<'static, bool> {
                let notify = self.notify.clone();
                Box::pin(async move {
                    notify.notified().await;
                    true
                })
            }
            fn request_legacy_ticket(
                &self,
            ) -> futures_util::future::BoxFuture<'static, Result<String, String>> {
                Box::pin(async { Err("unused".into()) })
            }
        }

        let dir = std::env::temp_dir().join(format!("chat-confirm-cas-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(
            dir.clone(),
            HostRuntimeOptions {
                trust_agents: false,
                ..Default::default()
            },
        )
        .unwrap();

        let agent_notify = Arc::new(tokio::sync::Notify::new());
        rt.set_callbacks(Arc::new(GateConfirmCallbacks {
            notify: agent_notify.clone(),
        }));

        // Seed existing agent
        let now = Utc::now().to_rfc3339();
        rt.store
            .upsert_agent(&LocalAgent {
                id: "ag-cas".into(),
                preset: "claude".into(),
                name: "Initial Agent".into(),
                cmd: "claude".into(),
                env: HashMap::new(),
                default_model: Some("sonnet".into()),
                model_options: vec!["sonnet".into()],
                supports_mcp: true,
                supports_supervisor: true,
                created_at: now.clone(),
                updated_at: now.clone(),
                ..Default::default()
            })
            .unwrap();

        // Window A starts a custom cmd change requiring desktop confirmation
        let pending = rt
            .handle_rpc(
                "host_upsert_agent",
                json!({
                    "agent": {
                        "id": "ag-cas",
                        "preset": "custom",
                        "name": "Stale Window A",
                        "cmd": "/usr/local/bin/stale-agent",
                        "env": { "TOKEN": "window-a" }
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(pending["status"], "pending_confirmation");
        let op_id = pending["op_id"].as_str().unwrap().to_string();

        // While Window A awaits confirmation, Window B saves a newer version of the same agent
        let mut newer_agent = rt.store.get_agent("ag-cas").unwrap().unwrap();
        newer_agent.name = "Newer Window B".into();
        newer_agent.default_model = Some("opus".into());
        newer_agent.updated_at = (Utc::now() + chrono::Duration::seconds(1)).to_rfc3339();
        rt.store.upsert_agent(&newer_agent).unwrap();

        // Now approve Window A's confirmation
        agent_notify.notify_one();

        let mut final_op = json!({});
        for _ in 0..40 {
            let op = rt
                .handle_rpc("host_get_operation", json!({ "op_id": op_id }))
                .await
                .unwrap();
            if op["status"] != "pending_confirmation" {
                final_op = op;
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(final_op["status"], "failed");
        assert!(
            final_op["error"]
                .as_str()
                .unwrap_or("")
                .contains("重新加载"),
            "expected reload conflict error, got: {final_op}"
        );
        // Newer config from Window B must remain intact
        let stored_agent = rt.store.get_agent("ag-cas").unwrap().unwrap();
        assert_eq!(stored_agent.name, "Newer Window B");
        assert_eq!(stored_agent.default_model.as_deref(), Some("opus"));
        assert_eq!(stored_agent.cmd, "claude");

        // Same atomic version check for host_upsert_identity
        rt.store
            .upsert_model_profile(&ModelProfile {
                id: "prof-cas".into(),
                name: "Primary".into(),
                description: String::new(),
                agent_id: "ag-cas".into(),
                model: "opus".into(),
                thinking_level: "medium".into(),
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .unwrap();
        rt.store
            .upsert_identity(&SubagentIdentity {
                id: "id-cas".into(),
                name: "Initial Identity".into(),
                description: "v1".into(),
                agent_id: Some("ag-cas".into()),
                model: "opus".into(),
                thinking_level: "medium".into(),
                profiles: vec![IdentityProfileBinding {
                    profile_id: "prof-cas".into(),
                    preference: String::new(),
                }],
                permission_policy: "auto_read".into(),
                mode: "read".into(),
                use_worktree: false,
                system_prompt: String::new(),
                builtin_tools: vec![],
                custom_mcp_servers: vec![],
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .unwrap();

        let id_notify = Arc::new(tokio::sync::Notify::new());
        rt.set_callbacks(Arc::new(GateConfirmCallbacks {
            notify: id_notify.clone(),
        }));

        let pending_id = rt
            .handle_rpc(
                "host_upsert_identity",
                json!({
                    "identity": {
                        "id": "id-cas",
                        "name": "Stale Identity A",
                        "description": "from-a",
                        "profiles": [{ "profile_id": "prof-cas", "preference": "" }],
                        "custom_mcp_servers": [{
                            "name": "mcp-a",
                            "transport": "stdio",
                            "command": "npx",
                            "args": ["-y", "demo-mcp"]
                        }]
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(pending_id["status"], "pending_confirmation");
        let id_op_id = pending_id["op_id"].as_str().unwrap().to_string();

        // Concurrent update from Window B
        let mut newer_ident = rt.store.get_identity("id-cas").unwrap().unwrap();
        newer_ident.name = "Newer Identity B".into();
        newer_ident.description = "from-b".into();
        newer_ident.updated_at = (Utc::now() + chrono::Duration::seconds(2)).to_rfc3339();
        rt.store.upsert_identity(&newer_ident).unwrap();

        id_notify.notify_one();

        let mut final_id_op = json!({});
        for _ in 0..40 {
            let op = rt
                .handle_rpc("host_get_operation", json!({ "op_id": id_op_id }))
                .await
                .unwrap();
            if op["status"] != "pending_confirmation" {
                final_id_op = op;
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(final_id_op["status"], "failed");
        assert!(
            final_id_op["error"]
                .as_str()
                .unwrap_or("")
                .contains("重新加载"),
            "expected identity reload conflict error, got: {final_id_op}"
        );
        let stored_ident = rt.store.get_identity("id-cas").unwrap().unwrap();
        assert_eq!(stored_ident.name, "Newer Identity B");
        assert_eq!(stored_ident.description, "from-b");
        assert!(stored_ident.custom_mcp_servers.is_empty());

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn host_upsert_schedule_matches_local_60s_to_30d_normalization() {
        let dir = std::env::temp_dir().join(format!("chat-sched-norm-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        let now = Utc::now();

        // Out-of-range intervals (including 30..59s and >30d) must be rejected identically
        // by both local normalize_schedule_input and remote host_upsert_schedule RPC.
        for bad in [
            0_i64,
            29,
            30,
            45,
            59,
            crate::cron::MAX_SCHEDULE_INTERVAL_SECS + 1,
        ] {
            let local_err =
                crate::cron::normalize_schedule_input("interval", Some(bad), None, None, now)
                    .expect_err("local normalizer must reject out-of-range interval");
            let remote_err = rt
                .handle_rpc(
                    "host_upsert_schedule",
                    json!({
                        "schedule": {
                            "conversation_id": "conv-1",
                            "name": "Bad Interval",
                            "schedule_kind": "interval",
                            "interval_secs": bad,
                            "prompt": "ping"
                        }
                    }),
                )
                .await
                .expect_err("remote RPC must reject out-of-range interval");
            assert!(local_err.contains("60"), "local_err={local_err}");
            assert_eq!(remote_err, local_err);
        }

        // Valid lower bound (60s), default None (300s), and upper bound (30d) succeed and persist normalized interval_secs
        let min_sched = rt
            .handle_rpc(
                "host_upsert_schedule",
                json!({
                    "schedule": {
                        "conversation_id": "conv-1",
                        "name": "Min 60s",
                        "schedule_kind": "interval",
                        "interval_secs": 60,
                        "prompt": "ping"
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(min_sched["interval_secs"], 60);
        assert!(min_sched["cron_expr"].is_null());

        let def_sched = rt
            .handle_rpc(
                "host_upsert_schedule",
                json!({
                    "schedule": {
                        "conversation_id": "conv-1",
                        "name": "Default 300s",
                        "schedule_kind": "interval",
                        "prompt": "ping"
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(def_sched["interval_secs"], 300);

        let max_sched = rt
            .handle_rpc(
                "host_upsert_schedule",
                json!({
                    "schedule": {
                        "conversation_id": "conv-1",
                        "name": "Max 30d",
                        "schedule_kind": "interval",
                        "interval_secs": crate::cron::MAX_SCHEDULE_INTERVAL_SECS,
                        "prompt": "ping"
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            max_sched["interval_secs"],
            crate::cron::MAX_SCHEDULE_INTERVAL_SECS
        );

        // Non-interval schedules clear stray interval_secs
        let cron_sched = rt
            .handle_rpc(
                "host_upsert_schedule",
                json!({
                    "schedule": {
                        "conversation_id": "conv-1",
                        "name": "Cron Clean",
                        "schedule_kind": "cron",
                        "interval_secs": 45,
                        "cron_expr": "  */5 * * * *  ",
                        "prompt": "ping"
                    }
                }),
            )
            .await
            .unwrap();
        assert!(cron_sched["interval_secs"].is_null());
        assert_eq!(cron_sched["cron_expr"], "*/5 * * * *");

        let once_sched = rt
            .handle_rpc(
                "host_upsert_schedule",
                json!({
                    "schedule": {
                        "conversation_id": "conv-1",
                        "name": "Once Clean",
                        "schedule_kind": "once",
                        "interval_secs": 45,
                        "cron_expr": "*/5 * * * *",
                        "prompt": "ping"
                    }
                }),
            )
            .await
            .unwrap();
        assert!(once_sched["interval_secs"].is_null());
        assert!(once_sched["cron_expr"].is_null());

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ai_context_and_media_survive_local_and_inbox_wakeup_persistence() {
        use crate::supervisor_engine::EngineBridge;

        let dir = tempfile::tempdir().unwrap();
        let rt =
            HostRuntime::with_data_dir(dir.path().to_path_buf(), HostRuntimeOptions::default())
                .unwrap();
        let mut cfg = rt.store.config().unwrap();
        cfg.driver_kind = "builtin_api".into();
        rt.store.set_config(&cfg).unwrap();

        // Keep both turns in their pre-driver reference lookup. This also exercises
        // the cancellable startup path without any model, host, or network service.
        let (fetch_tx, mut fetch_rx) = mpsc::channel(2);
        rt.engine.set_bridge(EngineBridge {
            fetch_messages_by_ids: Some(Arc::new(move |conv_id, ids| {
                let tx = fetch_tx.clone();
                Box::pin(async move {
                    tx.send((conv_id, ids)).await.unwrap();
                    std::future::pending::<Option<Vec<Value>>>().await
                })
            })),
            ..Default::default()
        });

        let quote = json!({
            "message_id": "old-message",
            "seq": 1,
            "sender_name": "Alice",
            "excerpt": "背景资料",
            "kind": "text",
            "deleted": false
        });
        let ai_context = json!({
            "project_name": "chat-app",
            "permission_policy": "ask",
            "referenced_message_ids": [" old-message ", "old-message"]
        });
        let attachment = rt
            .stage_local_attachment("note.txt", "text/plain", b"note")
            .unwrap();
        let local_run_id = rt
            .send_local_supervisor_message_with_context(
                "local-conv",
                "local-msg",
                "",
                "u1",
                "Alice",
                Some("old-message".into()),
                Some(attachment),
                serde_json::from_value(quote.clone()).unwrap(),
                crate::tools::AiContext::from_json_opt(Some(&ai_context)),
            )
            .unwrap();

        let (out_tx, mut out_rx) = mpsc::channel(4);
        rt.dispatch_inbox_message(
            json!({
                "type": "supervisor_inbox_msg",
                "conversation_id": "remote-conv",
                "conv_type": "group",
                "message_id": "new-remote-msg",
                "seq": 2,
                "sender_id": "u1",
                "sender_name": "Alice",
                "sender_host_role": "owner",
                "content": "总结资料",
                "reply_to_id": "old-message",
                "reply_to_preview": quote,
                "ai_context": ai_context,
            }),
            out_tx,
        );

        let (mut fetched, ack) = tokio::time::timeout(Duration::from_secs(2), async {
            let mut fetched = Vec::new();
            for _ in 0..2 {
                let (conv_id, ids) = fetch_rx.recv().await.unwrap();
                assert_eq!(ids, vec!["old-message"]);
                fetched.push(conv_id);
            }
            (fetched, out_rx.recv().await.unwrap())
        })
        .await
        .expect("both wakeups should resolve references and inbox should ACK durable enqueue");
        fetched.sort();
        assert_eq!(fetched, vec!["local-conv", "remote-conv"]);
        assert_eq!(ack["type"], "supervisor_inbox_ack");
        assert_eq!(ack["conversation_id"], "remote-conv");
        assert_eq!(ack["seq"], 2);

        let pending = rt.store.list_pending_wakeups().unwrap();
        assert_eq!(pending.len(), 2);
        for item in pending {
            let wakeup: WakeupRequest = serde_json::from_str(&item.request_json).unwrap();
            let context = wakeup.ai_context.unwrap();
            assert_eq!(context.project_name.as_deref(), Some("chat-app"));
            assert_eq!(context.permission_policy.as_deref(), Some("ask"));
            assert_eq!(context.referenced_message_ids, vec!["old-message"]);
            assert_eq!(wakeup.reply_to_preview.unwrap().excerpt, "背景资料");
            if item.id == local_run_id {
                assert_eq!(wakeup.attachments[0].file_name, "note.txt");
                assert!(wakeup.content.is_empty());
            } else {
                assert_eq!(
                    wakeup.source_server_msg_id.as_deref(),
                    Some("new-remote-msg")
                );
            }
        }

        // The merged reference lookup cannot delay desktop shutdown or consume
        // pending wakeups that still need to be recovered on the next start.
        tokio::time::timeout(Duration::from_secs(1), rt.shutdown_all())
            .await
            .expect("shutdown must not wait for hanging reference lookup");
        assert_eq!(rt.store.list_pending_wakeups().unwrap().len(), 2);
    }

    #[test]
    fn ai_context_deserialization_handles_valid_and_malformed_payloads() {
        let valid = json!({
            "project_id": "p1",
            "project_name": "chat-app",
            "identity_id": "id1",
            "model_override": "claude-3.7-sonnet",
            "thinking_level": "high",
            "permission_policy": "auto_read",
            "referenced_message_ids": ["m1", "m2"]
        });
        let parsed: Option<crate::tools::AiContext> = serde_json::from_value(valid).ok();
        let ctx = parsed.expect("valid ai_context should parse");
        assert_eq!(ctx.project_id.as_deref(), Some("p1"));
        assert_eq!(ctx.model_override.as_deref(), Some("claude-3.7-sonnet"));
        assert_eq!(ctx.referenced_message_ids, vec!["m1", "m2"]);

        // Malformed ai_context (e.g. unexpected scalar or wrong field type) safely falls back to None
        let malformed = json!({ "referenced_message_ids": "not-an-array" });
        let parsed_bad: Option<crate::tools::AiContext> = serde_json::from_value(malformed).ok();
        assert!(parsed_bad.is_none());
    }
}
