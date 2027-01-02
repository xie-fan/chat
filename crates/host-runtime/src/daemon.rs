//! Unified slim Host Runtime daemon (shared by Tauri desktop embedded host and headless `chat-host` CLI).
//!
//! Runs ONLY the built-in `DirectApiDriver` host agent with 6 native local tools.
//! All legacy external CLI/ACP/Pi/subagent/worktree orchestration has been removed.

use crate::antigravity::bridge::AntigravitySidecarBridge;
use crate::antigravity::AntigravitySidecarStatus;
use crate::auth::{HostAuthStore, HostCallbacks};
use crate::dirs;
use crate::pa_executor::PaCancelScopeFilter;
use crate::personal_agent::{
    normalize_server_url, HarnessTogglePatch, LocalAccountScope, PersonalAgentLocalSettings,
    PersonalAgentLocalSettingsPatch, PersonalAgentProject, PersonalAgentScope,
};
use crate::store::{
    CachedMessage, GrantEntry, HostStore, LocalPolicy, PendingReply, ProcessedMessage,
    QuotedMessagePreview, Schedule, StagedAttachment, SupervisorLocalConfig,
};
use crate::supervisor_engine::{EngineBridge, SupervisorEngine, WakeupRequest};
use crate::{host_data_dir, http_client_for_url};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message as WsMessage;

#[derive(Debug, Deserialize)]
struct UpsertSchedulePayload {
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
    #[serde(default)]
    expires_at: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnOutcome {
    Stop,
    Reconnect { was_ready: bool },
}

fn is_fatal_ws_close_code(code: u16) -> bool {
    matches!(code, 4001..=4004)
}

pub fn redact_remote_supervisor_config(cfg: &SupervisorLocalConfig, version: u64) -> Value {
    json!({
        "driver_kind": "builtin_api",
        "model": cfg.model,
        "thinking_level": cfg.thinking_level,
        "profile_md": cfg.profile_md,
        "allow_local_tools": cfg.allow_local_tools,
        "max_blocked_tool_calls": cfg.max_blocked_tool_calls,
        "api_base_url": cfg.api_base_url,
        "has_api_key": !cfg.api_key.trim().is_empty(),
        "api_timeout_secs": cfg.api_timeout_secs,
        "api_max_steps": cfg.api_max_steps,
        "config_version": version,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PairStatus {
    pub paired: bool,
    pub online: bool,
    pub server_url: Option<String>,
    pub host_id: Option<String>,
    pub host_name: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HostRuntimeOptions {
    pub server_url: Option<String>,
    pub host_name: Option<String>,
    pub grace: Duration,
    /// When true (desktop app mode), do not auto-load global `host-auth.json` on boot;
    /// credentials activate only for the logged-in desktop account.
    pub desktop_account_scoped: bool,
    /// Optional isolated home directory override (used for controlled Sidecar/CLI testing/isolation).
    pub home_dir_override: Option<PathBuf>,
    /// Optional isolated CLI binary search path override (for deterministic CLI testing without touching OS PATH).
    pub cli_search_paths_override: Option<Vec<PathBuf>>,
    /// Per-turn execution timeout for local CLI Harness adapters (default 600s to allow slow cold starts).
    pub cli_timeout: Duration,
}

impl Default for HostRuntimeOptions {
    fn default() -> Self {
        Self {
            server_url: None,
            host_name: None,
            grace: Duration::from_secs(5),
            desktop_account_scoped: false,
            home_dir_override: None,
            cli_search_paths_override: None,
            cli_timeout: Duration::from_secs(600),
        }
    }
}

#[derive(Clone)]
pub struct HostRuntime {
    pub data_dir: PathBuf,
    pub store: Arc<HostStore>,
    pub engine: Arc<SupervisorEngine>,
    _options: Arc<HostRuntimeOptions>,
    desktop_account_scoped: bool,
    auth: Arc<Mutex<Option<HostAuthStore>>>,
    active_account: Arc<Mutex<Option<LocalAccountScope>>>,
    account_epoch: Arc<AtomicU64>,
    conn_epoch: Arc<AtomicU64>,
    account_transition_lock: Arc<Mutex<()>>,
    account_sync_lock: Arc<tokio::sync::Mutex<()>>,
    status: Arc<Mutex<PairStatus>>,
    callbacks: Arc<Mutex<Option<Arc<dyn HostCallbacks>>>>,
    conn_stop: Arc<Mutex<Option<watch::Sender<bool>>>>,
    conn_done: Arc<Mutex<Option<tokio::sync::watch::Receiver<bool>>>>,
    pub(crate) live_out_tx: Arc<Mutex<Option<mpsc::Sender<Value>>>>,
    bg_started: Arc<Mutex<Option<watch::Sender<bool>>>>,
    pub(crate) running_pa_ops: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    pub(crate) pa_outbox_flush_lock: Arc<tokio::sync::Mutex<()>>,
    ready_reply_sync_lock: Arc<tokio::sync::Mutex<()>>,
    pa_session_locks: Arc<Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>>,
    cli_probe_cache: Arc<crate::pa_executor::cli_resolve::CliProbeCache>,
    sidecar_bridge: Arc<AntigravitySidecarBridge>,
    #[cfg(test)]
    cli_test_seed_env: Arc<Mutex<Vec<(String, String)>>>,
}

impl HostRuntime {
    pub fn new() -> Self {
        Self::with_options(HostRuntimeOptions::default())
    }

    pub fn with_options(options: HostRuntimeOptions) -> Self {
        Self::with_data_dir(host_data_dir(), options).expect("failed to open host runtime store")
    }

    pub fn with_data_dir(data_dir: PathBuf, options: HostRuntimeOptions) -> Result<Self, String> {
        let store = Arc::new(HostStore::open(&data_dir)?);
        let _ = store.pa_recover_interrupted_operations();
        crate::pa_attachments::cleanup_terminal_staged_attachments(&store);
        let base_roots = store.pa_list_known_staging_base_roots().unwrap_or_default();
        crate::pa_attachments::cleanup_stale_staged_attachments(
            &store,
            &base_roots,
            Duration::from_secs(24 * 3600),
        );
        let engine = SupervisorEngine::new(store.clone());
        let sidecar_bridge = Arc::new(AntigravitySidecarBridge::new(data_dir.clone()));
        let desktop_account_scoped = options.desktop_account_scoped;
        let auth_path = data_dir.join("host-auth.json");
        let auth_loaded = if desktop_account_scoped {
            None
        } else {
            HostAuthStore::load_from(&auth_path)
        };
        let mut st = PairStatus::default();
        if let Some(ref a) = auth_loaded {
            st.paired = a.paired();
            st.server_url = Some(a.server_url.clone());
            st.host_id = a.host_id.clone();
            st.host_name = a.host_name.clone();
            if let Some(ref hid) = a.host_id {
                engine.set_host_id(hid.clone());
            }
        }
        Ok(Self {
            data_dir,
            store,
            engine,
            _options: Arc::new(options),
            desktop_account_scoped,
            auth: Arc::new(Mutex::new(auth_loaded)),
            active_account: Arc::new(Mutex::new(None)),
            account_epoch: Arc::new(AtomicU64::new(0)),
            conn_epoch: Arc::new(AtomicU64::new(0)),
            account_transition_lock: Arc::new(Mutex::new(())),
            account_sync_lock: Arc::new(tokio::sync::Mutex::new(())),
            status: Arc::new(Mutex::new(st)),
            callbacks: Arc::new(Mutex::new(None)),
            conn_stop: Arc::new(Mutex::new(None)),
            conn_done: Arc::new(Mutex::new(None)),
            live_out_tx: Arc::new(Mutex::new(None)),
            bg_started: Arc::new(Mutex::new(None)),
            running_pa_ops: Arc::new(Mutex::new(HashMap::new())),
            pa_outbox_flush_lock: Arc::new(tokio::sync::Mutex::new(())),
            ready_reply_sync_lock: Arc::new(tokio::sync::Mutex::new(())),
            pa_session_locks: Arc::new(Mutex::new(HashMap::new())),
            cli_probe_cache: Arc::new(crate::pa_executor::cli_resolve::CliProbeCache::default()),
            sidecar_bridge,
            #[cfg(test)]
            cli_test_seed_env: Arc::new(Mutex::new(Vec::new())),
        })
    }

    pub fn home_dir(&self) -> Option<PathBuf> {
        self._options
            .home_dir_override
            .clone()
            .or_else(::dirs::home_dir)
    }

    pub(crate) fn cli_search_paths_override(&self) -> Option<&[PathBuf]> {
        self._options.cli_search_paths_override.as_deref()
    }

    pub(crate) fn home_dir_override_ref(&self) -> Option<&std::path::Path> {
        self._options.home_dir_override.as_deref()
    }

    pub(crate) fn cli_execution_timeout(&self) -> Duration {
        self._options.cli_timeout
    }

    #[cfg(test)]
    pub(crate) fn set_cli_test_seed_env(&self, seed: Vec<(String, String)>) {
        *self.cli_test_seed_env.lock().unwrap() = seed;
    }

    #[cfg(test)]
    pub(crate) fn cli_test_seed_env(&self) -> Vec<(String, String)> {
        self.cli_test_seed_env.lock().unwrap().clone()
    }

    pub(crate) fn acquire_pa_session_mutex(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self.pa_session_locks.lock().unwrap();
        guard.retain(|_, w| w.strong_count() > 0);
        if let Some(existing) = guard.get(key).and_then(|w| w.upgrade()) {
            return existing;
        }
        let mutex = Arc::new(tokio::sync::Mutex::new(()));
        guard.insert(key.to_string(), Arc::downgrade(&mutex));
        mutex
    }

    pub async fn refresh_cli_probe_cache(&self, settings: &PersonalAgentLocalSettings) -> bool {
        use crate::pa_executor::cli_resolve::is_cli_harness;
        #[cfg(not(test))]
        use crate::pa_executor::cli_resolve::probe_cli_status;
        #[cfg(test)]
        use crate::pa_executor::cli_resolve::probe_cli_status_with_seed_env;
        let mut forbidden = settings.authorized_roots();
        forbidden.push(self.data_dir.clone());
        let enabled_clis: Vec<String> = settings
            .harnesses
            .iter()
            .filter(|h| h.enabled && is_cli_harness(&h.id))
            .map(|h| h.id.clone())
            .collect();
        if enabled_clis.is_empty() {
            return false;
        }
        let futs: Vec<_> = enabled_clis
            .into_iter()
            .map(|id| {
                let cache = self.cli_probe_cache.clone();
                let search_override = self._options.cli_search_paths_override.clone();
                let home_override = self._options.home_dir_override.clone();
                let forbidden_dirs = forbidden.clone();
                #[cfg(test)]
                let seed_env = self.cli_test_seed_env();
                async move {
                    let before = cache.get_any(&id);
                    #[cfg(not(test))]
                    let after = probe_cli_status(
                        &id,
                        &cache,
                        search_override.as_deref(),
                        &forbidden_dirs,
                        home_override.as_deref(),
                    )
                    .await;
                    #[cfg(test)]
                    let after = probe_cli_status_with_seed_env(
                        &id,
                        &cache,
                        search_override.as_deref(),
                        &forbidden_dirs,
                        home_override.as_deref(),
                        &seed_env,
                    )
                    .await;
                    before.as_ref().map(|b| {
                        (b.installed, b.available, b.version.as_deref(), b.unavailable_code.as_deref())
                    }) != Some((
                        after.installed,
                        after.available,
                        after.version.as_deref(),
                        after.unavailable_code.as_deref(),
                    ))
                }
            })
            .collect();
        futures_util::future::join_all(futs)
            .await
            .into_iter()
            .any(|changed| changed)
    }

    pub fn sidecar_bridge(&self) -> &Arc<AntigravitySidecarBridge> {
        &self.sidecar_bridge
    }

    pub async fn ensure_sidecar_bridge(&self) -> Result<u16, String> {
        self.sidecar_bridge.ensure_started().await
    }

    pub fn antigravity_sidecar_status(
        &self,
        home_dir: Option<&std::path::Path>,
        harness_enabled: Option<bool>,
    ) -> Result<AntigravitySidecarStatus, String> {
        let resolved_home = match home_dir {
            Some(p) => p.to_path_buf(),
            None => self.home_dir().ok_or_else(|| "无法获取用户目录".to_string())?,
        };
        Ok(crate::antigravity::install::inspect_sidecar(
            &self.sidecar_bridge.config_path(),
            &resolved_home,
            self.sidecar_bridge.runtime_snapshot(),
            harness_enabled,
        ))
    }

    pub async fn install_antigravity_sidecar(
        &self,
        home_dir: Option<&std::path::Path>,
        harness_enabled: Option<bool>,
    ) -> Result<AntigravitySidecarStatus, String> {
        let resolved_home = match home_dir {
            Some(p) => p.to_path_buf(),
            None => self.home_dir().ok_or_else(|| "无法获取用户目录".to_string())?,
        };
        let _ = self.sidecar_bridge.ensure_started().await?;
        let status = crate::antigravity::install::install_sidecar(
            &self.sidecar_bridge.config_path(),
            &resolved_home,
            self.sidecar_bridge.runtime_snapshot(),
            harness_enabled,
        )?;
        self.push_live_capabilities_refresh();
        Ok(status)
    }

    pub fn uninstall_antigravity_sidecar(
        &self,
        home_dir: Option<&std::path::Path>,
        harness_enabled: Option<bool>,
    ) -> Result<AntigravitySidecarStatus, String> {
        let resolved_home = match home_dir {
            Some(p) => p.to_path_buf(),
            None => self.home_dir().ok_or_else(|| "无法获取用户目录".to_string())?,
        };
        let status = crate::antigravity::install::uninstall_sidecar(
            &self.sidecar_bridge.config_path(),
            &resolved_home,
            self.sidecar_bridge.runtime_snapshot(),
            harness_enabled,
        )?;
        self.push_live_capabilities_refresh();
        Ok(status)
    }

    pub fn push_live_capabilities_refresh(&self) {
        let Some(auth) = self.current_auth() else {
            return;
        };
        let Some(host_id) = auth.host_id.as_deref() else {
            return;
        };
        if let Some(tx) = self.live_out_tx.lock().unwrap().clone() {
            self.push_all_personal_agent_syncs(&auth.server_url, host_id, &tx);
        }
    }

    pub fn enrich_pa_capabilities(
        &self,
        settings: &PersonalAgentLocalSettings,
        payload: &mut Value,
    ) {
        use crate::pa_executor::cli_resolve::{
            cli_capabilities, is_cli_harness, resolve_cli_program, CliProbeSnapshot,
        };

        let ag_enabled = settings
            .harnesses
            .iter()
            .find(|h| h.id == "antigravity")
            .map(|h| h.enabled);
        let ag_status = self.antigravity_sidecar_status(None, ag_enabled).ok();
        if let Some(ref st) = ag_status {
            if let Some(caps) = payload.get_mut("capabilities").and_then(Value::as_object_mut) {
                caps.insert(
                    "antigravity_sidecar".into(),
                    json!({
                        "sidecar_id": st.sidecar_id,
                        "detected": st.detected,
                        "install_status": st.install_status,
                        "bridge_running": st.bridge_running,
                        "connected": st.connected,
                        "agentapi_available": st.agentapi_available,
                        "agentapi_error": st.agentapi_error,
                        "supports_continue": st.supports_continue,
                        "supports_create_in_existing_project": false,
                    }),
                );
            }
        }

        let mut forbidden = settings.authorized_roots();
        forbidden.push(self.data_dir.clone());
        let mut cli_summary = serde_json::Map::new();

        if let Some(arr) = payload.get_mut("harnesses").and_then(Value::as_array_mut) {
            for h in arr {
                let id = h
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let enabled = h.get("enabled").and_then(Value::as_bool).unwrap_or(false);
                if id == "antigravity" {
                    if let Some(ref st) = ag_status {
                        let mut caps = vec!["continue_only".to_string()];
                        if st.supports_continue {
                            caps.push("continue_session".to_string());
                        }
                        if let Some(obj) = h.as_object_mut() {
                            obj.insert("capabilities".into(), json!(caps));
                            obj.insert("installed".into(), json!(st.detected));
                            obj.insert("available".into(), json!(st.supports_continue));
                            obj.insert("supports_create".into(), json!(false));
                            if !st.supports_continue {
                                obj.insert("unavailable_code".into(), json!("antigravity_sidecar_unavailable"));
                                if let Some(ref err) = st.agentapi_error {
                                    obj.insert("unavailable_reason".into(), json!(err));
                                }
                            }
                        }
                    }
                } else if is_cli_harness(&id) {
                    let caps = cli_capabilities(&id);
                    if let Some(obj) = h.as_object_mut() {
                        obj.insert("capabilities".into(), json!(caps));
                        obj.insert("supports_create".into(), json!(true));
                        if enabled {
                            let snap = self.cli_probe_cache.get_any(&id).unwrap_or_else(|| {
                                match resolve_cli_program(
                                    &id,
                                    self.cli_search_paths_override(),
                                    &forbidden,
                                ) {
                                    Ok(r) => CliProbeSnapshot {
                                        installed: true,
                                        available: true,
                                        version: None,
                                        mode: Some(r.mode.to_string()),
                                        unavailable_code: None,
                                        unavailable_reason: None,
                                        verified_at: None,
                                    },
                                    Err(err) => CliProbeSnapshot {
                                        installed: false,
                                        available: false,
                                        version: None,
                                        mode: None,
                                        unavailable_code: Some(err.code().to_string()),
                                        unavailable_reason: Some(err.message().to_string()),
                                        verified_at: None,
                                    },
                                }
                            });
                            obj.insert("installed".into(), json!(snap.installed));
                            obj.insert("available".into(), json!(snap.available));
                            if let Some(ref ver) = snap.version {
                                obj.insert("version".into(), json!(ver));
                            }
                            if let Some(ref va) = snap.verified_at {
                                obj.insert("verified_at".into(), json!(va));
                            }
                            if let Some(ref uc) = snap.unavailable_code {
                                obj.insert("unavailable_code".into(), json!(uc));
                            }
                            if let Some(ref ur) = snap.unavailable_reason {
                                obj.insert("unavailable_reason".into(), json!(ur));
                            }
                            cli_summary.insert(id, json!(snap));
                        }
                    }
                }
            }
        }

        if !cli_summary.is_empty() {
            if let Some(caps) = payload.get_mut("capabilities").and_then(Value::as_object_mut) {
                caps.insert("cli_harnesses".into(), Value::Object(cli_summary));
            }
        }
    }

    pub(crate) fn live_out_tx_clone(&self) -> Option<mpsc::Sender<Value>> {
        self.live_out_tx.lock().unwrap().clone()
    }

    #[cfg(test)]
    pub(crate) async fn handle_frame_for_test(
        &self,
        text: &str,
        auth: &HostAuthStore,
        out_tx: &mpsc::Sender<Value>,
    ) -> bool {
        self.handle_frame_fenced(text, auth, out_tx, out_tx, None, None)
            .await
    }

    pub fn install_id(&self) -> uuid::Uuid {
        crate::install_id_in(&self.data_dir)
    }

    pub fn desktop_account_scoped(&self) -> bool {
        self.desktop_account_scoped
    }

    /// Guards desktop-only local IPC commands so switching accounts, logging out, or having
    /// the current desktop user disabled/revoked immediately restricts local host operations.
    fn verify_desktop_session_in_memory(&self) -> Result<Option<(LocalAccountScope, HostAuthStore)>, String> {
        if !self.desktop_account_scoped {
            return Ok(None);
        }
        let Some(active) = self.active_account() else {
            return Err("当前未登录账号，本机宿主命令已受限".into());
        };
        let Some(auth) = self.current_auth().filter(|a| a.paired()) else {
            return Err("当前账号尚未配对本机宿主".into());
        };
        if normalize_server_url(&auth.server_url) != active.server_url {
            return Err("当前已配对宿主的服务器与登录账号不一致".into());
        }
        if let Some(ref auth_uid) = auth.account_user_id {
            if auth_uid != &active.user_id {
                return Err("当前已配对宿主的归属账号与登录账号不一致".into());
            }
        }
        Ok(Some((active, auth)))
    }

    pub fn verify_desktop_session_access(&self) -> Result<(), String> {
        let Some((active, auth)) = self.verify_desktop_session_in_memory()? else {
            return Ok(());
        };
        let cur_hid = auth.host_id.as_deref().unwrap_or("");
        if !cur_hid.is_empty()
            && self
                .store
                .is_account_revoked(&auth.server_url, cur_hid, &active.user_id)?
        {
            return Err("当前账号已失去该宿主的本机操作权限".into());
        }
        if let Some(meta) = self.store.grant_cache_meta()? {
            if !cur_hid.is_empty() && meta.host_id == cur_hid {
                match self.store.grant_role(&active.user_id)?.as_deref() {
                    Some("owner") | Some("operator") => {}
                    _ => return Err("当前账号已失去该宿主的本机操作权限".into()),
                }
            }
        }
        Ok(())
    }

    fn auth_file_path(&self) -> PathBuf {
        self.data_dir.join("host-auth.json")
    }

    pub fn ensure_background_loop(&self) {
        let mut guard = self.bg_started.lock().unwrap();
        if guard.is_some() {
            return;
        }
        let (tx, rx) = watch::channel(false);
        self.engine.spawn_background_loop(rx.clone());
        let store = self.store.clone();
        let mut stop_rx = rx;
        tokio::spawn(async move {
            let start = tokio::time::Instant::now() + Duration::from_secs(3600);
            let mut ticker = tokio::time::interval_at(start, Duration::from_secs(3600));
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        if *stop_rx.borrow() {
                            break;
                        }
                        let st = store.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            crate::pa_attachments::cleanup_terminal_staged_attachments(&st);
                            let base_roots = st.pa_list_known_staging_base_roots().unwrap_or_default();
                            crate::pa_attachments::cleanup_stale_staged_attachments(
                                &st,
                                &base_roots,
                                Duration::from_secs(24 * 3600),
                            );
                        })
                        .await;
                    }
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                }
            }
        });
        *guard = Some(tx);
    }

    pub fn set_callbacks(&self, callbacks: Arc<dyn HostCallbacks>) {
        *self.callbacks.lock().unwrap() = Some(callbacks.clone());
        self.engine.set_callbacks(Some(callbacks));
    }

    pub fn callbacks(&self) -> Option<Arc<dyn HostCallbacks>> {
        self.callbacks.lock().unwrap().clone()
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

    pub fn set_cloud_control(&self, enabled: bool) -> Result<LocalPolicy, String> {
        let mut p = self.local_policy();
        p.cloud_control_enabled = enabled;
        self.store.set_local_policy(&p)?;
        if !enabled {
            self.stop_ws_only();
            self.cancel_active_pa_ops(PaCancelScopeFilter::All, "宿主机已关闭云端控制");
            self.sidecar_bridge.stop();
        } else if self.status().paired {
            let _ = self.start_embedded();
        }
        Ok(p)
    }

    pub fn active_account(&self) -> Option<LocalAccountScope> {
        self.active_account.lock().unwrap().clone()
    }

    pub fn current_auth(&self) -> Option<HostAuthStore> {
        self.auth.lock().unwrap().clone()
    }

    fn clear_active_auth_state_locked(&self, server_url: Option<String>) {
        *self.auth.lock().unwrap() = None;
        *self.status.lock().unwrap() = PairStatus {
            server_url,
            ..PairStatus::default()
        };
        self.engine.set_host_id("");
    }

    fn set_auth_locked(&self, auth: HostAuthStore) {
        let changed = {
            let cur = self.auth.lock().unwrap();
            cur.as_ref().map(|a| (&a.server_url, &a.host_id))
                != Some((&auth.server_url, &auth.host_id))
        };
        if changed {
            let _ = self.store.clear_grant_cache();
        }
        if let Some(ref hid) = auth.host_id {
            self.engine.set_host_id(hid.clone());
        } else {
            self.engine.set_host_id("");
        }
        {
            let mut st = self.status.lock().unwrap();
            st.paired = auth.paired();
            st.server_url = Some(auth.server_url.clone());
            st.host_id = auth.host_id.clone();
            st.host_name = auth.host_name.clone();
            st.last_error = None;
        }
        *self.auth.lock().unwrap() = Some(auth);
    }

    fn stop_ws_only_locked(&self) -> (u64, Option<watch::Sender<bool>>, Option<Option<String>>) {
        let conn_gen = self.conn_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let old_stop = self.conn_stop.lock().unwrap().take();
        *self.live_out_tx.lock().unwrap() = None;
        self.engine.set_bridge(EngineBridge::default());
        let was_online_hid = {
            let mut st = self.status.lock().unwrap();
            let was = st.online;
            st.online = false;
            was.then(|| st.host_id.clone())
        };
        (conn_gen, old_stop, was_online_hid)
    }

    fn finish_stop_ws_only(
        &self,
        old_stop: Option<watch::Sender<bool>>,
        was_online_hid: Option<Option<String>>,
    ) {
        if let Some(tx) = old_stop {
            let _ = tx.send(true);
        }
        if let Some(hid) = was_online_hid {
            if let Some(cb) = self.callbacks() {
                cb.on_status(false, hid);
            }
        }
    }

    fn cancel_outgoing_account_pa_ops(
        &self,
        next_account: Option<&LocalAccountScope>,
        prev_account: Option<LocalAccountScope>,
        prev_auth: Option<HostAuthStore>,
    ) {
        if next_account.is_none() {
            self.cancel_active_pa_ops(PaCancelScopeFilter::All, "桌面端账号已退出登录");
            self.sidecar_bridge.stop();
        } else if let (Some(prev), Some(pa)) = (prev_account, prev_auth) {
            if let Some(hid) = pa.host_id {
                self.cancel_active_pa_ops(
                    PaCancelScopeFilter::Accounts {
                        server_url: prev.server_url,
                        host_id: hid,
                        user_ids: vec![prev.user_id],
                    },
                    "桌面端已切换账号",
                );
            }
        }
    }

    fn is_connection_current(
        &self,
        conn_gen: u64,
        acct_gen: u64,
        stop_rx: &watch::Receiver<bool>,
    ) -> bool {
        self.conn_epoch.load(Ordering::SeqCst) == conn_gen
            && self.account_epoch.load(Ordering::SeqCst) == acct_gen
            && !*stop_rx.borrow()
            && self.local_policy().cloud_control_enabled
    }

    fn try_load_verified_local_auth(
        &self,
        acc: &LocalAccountScope,
    ) -> Result<Option<HostAuthStore>, String> {
        if let Some(stored) = self.store.get_account_host_auth(acc)? {
            return Ok(Some(stored));
        }
        if let Some(legacy) = HostAuthStore::load_from(self.auth_file_path()) {
            if normalize_server_url(&legacy.server_url) == acc.server_url
                && legacy.paired()
                && legacy.account_user_id.as_deref() == Some(acc.user_id.as_str())
            {
                let _ = self.store.set_account_host_auth(acc, &legacy);
                return Ok(Some(legacy));
            }
        }
        Ok(None)
    }

    /// Switches or clears the active desktop account synchronously without claiming
    /// unowned legacy `host-auth.json` files (never blindly claims legacy credentials).
    pub fn set_active_account(
        &self,
        account: Option<LocalAccountScope>,
    ) -> Result<PairStatus, String> {
        let (epoch, prev_account, prev_auth, old_stop, was_online_hid, has_auth) = {
            let _guard = self.account_transition_lock.lock().unwrap();
            let same = *self.active_account.lock().unwrap() == account;
            if same && (account.is_some() || self.auth.lock().unwrap().is_none()) {
                return Ok(self.status());
            }
            let prev_account = self.active_account.lock().unwrap().clone();
            let prev_auth = self.auth.lock().unwrap().clone();
            let epoch = self.account_epoch.fetch_add(1, Ordering::SeqCst) + 1;
            let (_conn_gen, old_stop, was_online_hid) = self.stop_ws_only_locked();
            let _ = self.store.clear_grant_cache();
            *self.active_account.lock().unwrap() = account.clone();

            let has_auth = if let Some(ref acc) = account {
                if let Some(auth) = self.try_load_verified_local_auth(acc)? {
                    self.set_auth_locked(auth);
                    true
                } else {
                    self.clear_active_auth_state_locked(Some(acc.server_url.clone()));
                    false
                }
            } else {
                self.clear_active_auth_state_locked(None);
                false
            };
            (epoch, prev_account, prev_auth, old_stop, was_online_hid, has_auth)
        };

        self.finish_stop_ws_only(old_stop, was_online_hid);
        self.cancel_outgoing_account_pa_ops(account.as_ref(), prev_account, prev_auth);

        if has_auth
            && self.account_epoch.load(Ordering::SeqCst) == epoch
            && self.local_policy().cloud_control_enabled
        {
            let _ = self.start_embedded();
        }
        Ok(self.status())
    }

    /// Async desktop account switch with server-verified legacy `host-auth.json` migration.
    /// Legacy files without `account_user_id` are migrated ONLY when the server verifies
    /// active owner grant + `acp_host_tokens.created_by_user_id` (or sole legacy owner) +
    /// valid `host_token` + matching `install_id`. Otherwise the legacy file stays untouched.
    pub async fn set_active_account_verified(
        &self,
        account: Option<LocalAccountScope>,
        access_token: Option<&str>,
    ) -> Result<PairStatus, String> {
        let token = access_token.map(str::trim).filter(|s| !s.is_empty());
        let (same, epoch, prev_account, prev_auth, old_stop, was_online_hid, fast_loaded) = {
            let _guard = self.account_transition_lock.lock().unwrap();
            let same = *self.active_account.lock().unwrap() == account;
            let cur_has_auth = self.auth.lock().unwrap().is_some();
            if same {
                if account.is_none() {
                    if !cur_has_auth {
                        return Ok(self.status());
                    }
                } else if cur_has_auth {
                    return Ok(self.status());
                } else if token.is_none() {
                    drop(_guard);
                    let _sync = self.account_sync_lock.lock().await;
                    return Ok(self.status());
                }
            }

            let prev_account = self.active_account.lock().unwrap().clone();
            let prev_auth = self.auth.lock().unwrap().clone();
            let epoch = self.account_epoch.fetch_add(1, Ordering::SeqCst) + 1;
            let (old_stop, was_online_hid) = if !same {
                let (_cg, old_stop, was_online_hid) = self.stop_ws_only_locked();
                let _ = self.store.clear_grant_cache();
                *self.active_account.lock().unwrap() = account.clone();
                (old_stop, was_online_hid)
            } else {
                (None, None)
            };

            let fast_loaded = if let Some(ref acc) = account {
                if let Some(auth) = self.try_load_verified_local_auth(acc)? {
                    self.set_auth_locked(auth);
                    true
                } else {
                    self.clear_active_auth_state_locked(Some(acc.server_url.clone()));
                    false
                }
            } else {
                self.clear_active_auth_state_locked(None);
                false
            };
            (
                same,
                epoch,
                prev_account,
                prev_auth,
                old_stop,
                was_online_hid,
                fast_loaded,
            )
        };

        if !same {
            self.finish_stop_ws_only(old_stop, was_online_hid);
            self.cancel_outgoing_account_pa_ops(account.as_ref(), prev_account, prev_auth);
        } else if account.is_none() {
            self.cancel_outgoing_account_pa_ops(None, prev_account, prev_auth);
        }

        let Some(acc) = account else {
            return Ok(self.status());
        };
        if fast_loaded {
            if self.account_epoch.load(Ordering::SeqCst) == epoch
                && self.local_policy().cloud_control_enabled
            {
                let _ = self.start_embedded();
            }
            return Ok(self.status());
        }

        let Some(token) = token else {
            return Ok(self.status());
        };

        // Check whether an unowned legacy `host-auth.json` exists for this exact server.
        let has_legacy_candidate = HostAuthStore::load_from(self.auth_file_path()).is_some_and(
            |legacy| {
                legacy.paired()
                    && legacy.account_user_id.is_none()
                    && normalize_server_url(&legacy.server_url) == acc.server_url
            },
        );
        if !has_legacy_candidate {
            return Ok(self.status());
        }

        let _sync = self.account_sync_lock.lock().await;
        {
            let _guard = self.account_transition_lock.lock().unwrap();
            if self.account_epoch.load(Ordering::SeqCst) != epoch {
                return Ok(self.status());
            }
            if let Some(auth) = self.try_load_verified_local_auth(&acc)? {
                self.set_auth_locked(auth);
                drop(_guard);
                if self.account_epoch.load(Ordering::SeqCst) == epoch
                    && self.local_policy().cloud_control_enabled
                {
                    let _ = self.start_embedded();
                }
                return Ok(self.status());
            }
        }

        let Some(mut legacy) = HostAuthStore::load_from(self.auth_file_path()).filter(|l| {
            l.paired()
                && l.account_user_id.is_none()
                && normalize_server_url(&l.server_url) == acc.server_url
        }) else {
            return Ok(self.status());
        };
        let Some(host_id) = legacy
            .host_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            return Ok(self.status());
        };
        let Some(host_token) = legacy
            .host_token
            .as_deref()
            .map(str::trim)
            .filter(|s| s.starts_with("chost_"))
            .map(str::to_owned)
        else {
            return Ok(self.status());
        };

        let verified = verify_legacy_host_claim_remote(
            &acc.server_url,
            &host_id,
            &host_token,
            self.install_id(),
            token,
        )
        .await
        .unwrap_or(false);

        {
            let _guard = self.account_transition_lock.lock().unwrap();
            if self.account_epoch.load(Ordering::SeqCst) != epoch {
                return Ok(self.status());
            }
            if !verified {
                // Insufficient proof or verification unavailable: keep legacy `host-auth.json` untouched.
                return Ok(self.status());
            }

            legacy.server_url = acc.server_url.clone();
            legacy.account_user_id = Some(acc.user_id.clone());
            self.store.set_account_host_auth(&acc, &legacy)?;
            let _ = legacy.save_to(self.auth_file_path());
            self.set_auth_locked(legacy);
        }

        if self.account_epoch.load(Ordering::SeqCst) == epoch
            && self.local_policy().cloud_control_enabled
        {
            let _ = self.start_embedded();
        }
        Ok(self.status())
    }

    pub fn set_auth(&self, auth: HostAuthStore) {
        let _guard = self.account_transition_lock.lock().unwrap();
        self.set_auth_locked(auth);
    }

    pub async fn pair(
        &self,
        server_url: &str,
        code: &str,
        host_name: Option<&str>,
    ) -> Result<PairStatus, String> {
        let auth = HostAuthStore::pair_with_code_in(
            &http_client_for_url(server_url),
            &self.data_dir,
            server_url,
            code,
            host_name,
        )
        .await?;
        {
            let _guard = self.account_transition_lock.lock().unwrap();
            self.account_epoch.fetch_add(1, Ordering::SeqCst);
            if let Some(ref hid) = auth.host_id {
                let _ = self.store.clear_account_revoked(
                    &auth.server_url,
                    hid,
                    auth.account_user_id.as_deref(),
                );
            }
            self.set_auth_locked(auth);
        }
        Ok(self.status())
    }

    pub fn pair_local(
        &self,
        server_url: &str,
        host_id: &str,
        host_token: &str,
        host_name: Option<&str>,
    ) -> Result<PairStatus, String> {
        self.pair_local_for_account(server_url, host_id, host_token, host_name, None)
    }

    pub fn pair_local_for_account(
        &self,
        server_url: &str,
        host_id: &str,
        host_token: &str,
        host_name: Option<&str>,
        account_user_id: Option<&str>,
    ) -> Result<PairStatus, String> {
        let _ = HostAuthStore::validate_server_url(server_url)?;
        let norm_server = normalize_server_url(server_url);
        let epoch = {
            let _guard = self.account_transition_lock.lock().unwrap();
            let resolved_account = account_user_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    self.active_account
                        .lock()
                        .unwrap()
                        .as_ref()
                        .filter(|a| a.server_url == norm_server)
                        .map(|a| a.user_id.clone())
                });
            if self.desktop_account_scoped && resolved_account.is_none() {
                return Err("当前未登录账号，无法配对本机宿主".into());
            }
            let epoch = self.account_epoch.fetch_add(1, Ordering::SeqCst) + 1;
            let auth = HostAuthStore {
                server_url: norm_server.clone(),
                host_id: Some(host_id.trim().into()),
                host_token: Some(host_token.trim().into()),
                access_token: String::new(),
                refresh_token: None,
                host_name: host_name
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                account_user_id: resolved_account.clone(),
            };
            if let Some(ref uid) = resolved_account {
                let scope = LocalAccountScope::new(&norm_server, uid)?;
                self.store.set_account_host_auth(&scope, &auth)?;
                *self.active_account.lock().unwrap() = Some(scope);
            }
            let should_write_legacy_file = if let Some(ref uid) = resolved_account {
                match HostAuthStore::load_from(self.auth_file_path()) {
                    None => true,
                    Some(disk) => {
                        normalize_server_url(&disk.server_url) == norm_server
                            && disk.account_user_id.as_deref() == Some(uid.as_str())
                    }
                }
            } else {
                true
            };
            if should_write_legacy_file {
                auth.save_to(self.auth_file_path())?;
            }
            let _ = self.store.clear_account_revoked(
                &norm_server,
                host_id,
                resolved_account.as_deref(),
            );
            self.set_auth_locked(auth);
            epoch
        };
        if self.account_epoch.load(Ordering::SeqCst) == epoch {
            let _ = self.start_embedded();
        }
        Ok(self.status())
    }

    pub fn unpair(&self) -> Result<(), String> {
        let (prev_auth, old_stop, was_online_hid) = {
            let _guard = self.account_transition_lock.lock().unwrap();
            let prev_auth = self.auth.lock().unwrap().clone();
            let active = self.active_account.lock().unwrap().clone();
            self.account_epoch.fetch_add(1, Ordering::SeqCst);
            let (_cg, old_stop, was_online_hid) = self.stop_ws_only_locked();
            self.cli_probe_cache.clear();
            let _ = self.store.clear_grant_cache();
            if let Some(ref acc) = active {
                self.store.delete_account_host_auth(acc)?;
                if let Some(disk) = HostAuthStore::load_from(self.auth_file_path()) {
                    if normalize_server_url(&disk.server_url) == acc.server_url
                        && disk.account_user_id.as_deref() == Some(acc.user_id.as_str())
                    {
                        HostAuthStore::clear_at(self.auth_file_path())?;
                    }
                }
            } else if !self.desktop_account_scoped {
                HostAuthStore::clear_at(self.auth_file_path())?;
            }
            self.clear_active_auth_state_locked(active.map(|a| a.server_url));
            (prev_auth, old_stop, was_online_hid)
        };
        self.finish_stop_ws_only(old_stop, was_online_hid);
        if let Some(pa) = prev_auth {
            if let Some(hid) = pa.host_id {
                self.cancel_active_pa_ops(
                    PaCancelScopeFilter::Host {
                        server_url: pa.server_url,
                        host_id: hid,
                    },
                    "宿主机已取消配对",
                );
            } else {
                self.cancel_active_pa_ops(PaCancelScopeFilter::All, "宿主机已取消配对");
            }
        }
        self.sidecar_bridge.stop();
        Ok(())
    }

    pub fn resolve_personal_agent_scope(
        &self,
        server_url: Option<&str>,
        account_user_id: Option<&str>,
    ) -> Result<PersonalAgentScope, String> {
        let auth = self
            .current_auth()
            .filter(|a| a.paired())
            .ok_or_else(|| "宿主机尚未配对，无法配置个人 Agent 本机权限".to_string())?;
        let host_id = auth
            .host_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "当前宿主机缺少 host_id".to_string())?;
        let auth_server = normalize_server_url(&auth.server_url);
        let target_server = server_url
            .map(normalize_server_url)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| auth_server.clone());
        if target_server != auth_server {
            return Err("目标服务器与当前已配对宿主的服务器不一致".into());
        }
        let active = self.active_account();
        let target_account = account_user_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                active
                    .as_ref()
                    .filter(|a| a.server_url == target_server)
                    .map(|a| a.user_id.clone())
            })
            .or_else(|| auth.account_user_id.clone())
            .ok_or_else(|| "缺少当前登录账号标识".to_string())?;
        if let Some(ref acc) = active {
            if acc.server_url != target_server || acc.user_id != target_account {
                return Err("目标账号或服务器与当前登录会话不一致".into());
            }
        }
        PersonalAgentScope::new(&target_server, host_id, &target_account)
    }

    pub fn get_personal_agent_settings(
        &self,
        scope: &PersonalAgentScope,
    ) -> Result<PersonalAgentLocalSettings, String> {
        self.store.personal_agent_settings(scope)
    }

    pub fn record_discovered_project_from_hook(
        &self,
        expected_server_url: &str,
        expected_account_user_id: &str,
        expected_host_id: &str,
        input: crate::pa_discovery::DiscoveredProjectInput,
        extra_blocked_dirs: &[PathBuf],
        binding_still_valid: impl FnOnce() -> bool,
    ) -> Result<bool, String> {
        use crate::pa_discovery::{build_discovered_candidates, canonical_harness_id};

        let Some(harness_id) = canonical_harness_id(&input.harness) else {
            return Ok(false);
        };
        if self.verify_desktop_session_access().is_err() {
            return Ok(false);
        }
        let Ok(scope) = self.resolve_personal_agent_scope(
            Some(expected_server_url),
            Some(expected_account_user_id),
        ) else {
            return Ok(false);
        };
        if scope.host_id != expected_host_id.trim() {
            return Ok(false);
        }
        let settings = self.store.personal_agent_settings(&scope)?;
        if !settings
            .harnesses
            .iter()
            .any(|h| h.id == harness_id && h.enabled)
        {
            return Ok(false);
        }

        let mut blocked = Vec::with_capacity(extra_blocked_dirs.len() + 1);
        blocked.push(self.data_dir.clone());
        blocked.extend(extra_blocked_dirs.iter().cloned());
        let candidates = build_discovered_candidates(&input, self.home_dir().as_deref(), &blocked);
        if candidates.is_empty() {
            return Ok(false);
        }

        let changed = self.store.upsert_discovered_projects_if(
            &scope,
            harness_id,
            &candidates,
            || {
                binding_still_valid()
                    && self.verify_desktop_session_in_memory().is_ok()
                    && self
                        .resolve_personal_agent_scope(
                            Some(expected_server_url),
                            Some(expected_account_user_id),
                        )
                        .ok()
                        .is_some_and(|cur| cur == scope)
            },
        )?;
        if changed {
            if let Some(cb) = self.callbacks() {
                cb.on_local_event(json!({
                    "type": "pa_discovered_projects_updated",
                    "host_id": scope.host_id,
                    "account_user_id": scope.account_user_id,
                }));
            }
        }
        Ok(changed)
    }

    pub fn list_discovered_projects_for_scope(
        &self,
        scope: &PersonalAgentScope,
        settings: &PersonalAgentLocalSettings,
        extra_blocked_dirs: &[PathBuf],
        prune_stale: bool,
    ) -> Result<Vec<crate::pa_discovery::DiscoveredProjectView>, String> {
        let mut blocked = Vec::with_capacity(extra_blocked_dirs.len() + 1);
        blocked.push(self.data_dir.clone());
        blocked.extend(extra_blocked_dirs.iter().cloned());
        let stored = self.store.list_discovered_projects(scope)?;
        let reconciled = crate::pa_discovery::reconcile_discovered_projects(
            stored,
            settings,
            self.home_dir().as_deref(),
            &blocked,
        );
        if prune_stale {
            let _ = self.store.prune_discovered_projects(
                scope,
                &reconciled.removed_keys,
                &reconciled.updated_rows,
            );
        }
        Ok(reconciled.views)
    }

    pub fn clear_discovered_projects(&self, scope: &PersonalAgentScope) -> Result<(), String> {
        self.store.clear_discovered_projects(scope)
    }

    pub fn update_personal_agent_settings(
        &self,
        scope: &PersonalAgentScope,
        patch: PersonalAgentLocalSettingsPatch,
    ) -> Result<PersonalAgentLocalSettings, String> {
        let saved = self.store.update_personal_agent_settings(scope, patch)?;
        self.push_personal_agent_sync(scope, &saved);
        if self.live_out_tx.lock().unwrap().is_some()
            && tokio::runtime::Handle::try_current().is_ok()
            && saved
                .harnesses
                .iter()
                .any(|h| h.enabled && crate::pa_executor::cli_resolve::is_cli_harness(&h.id))
        {
            let rt = self.clone();
            let saved_clone = saved.clone();
            tokio::spawn(async move {
                if rt.refresh_cli_probe_cache(&saved_clone).await {
                    rt.push_live_capabilities_refresh();
                }
            });
        }
        Ok(saved)
    }

    fn push_personal_agent_sync(
        &self,
        scope: &PersonalAgentScope,
        settings: &PersonalAgentLocalSettings,
    ) {
        let matches_live = self.current_auth().is_some_and(|a| {
            normalize_server_url(&a.server_url) == scope.server_url
                && a.host_id.as_deref() == Some(scope.host_id.as_str())
        });
        if !matches_live {
            return;
        }
        if let Some(tx) = self.live_out_tx.lock().unwrap().clone() {
            let mut frame = settings.sync_frame(&scope.host_id, &scope.account_user_id);
            self.enrich_pa_capabilities(settings, &mut frame);
            let _ = tx.try_send(frame);
        }
    }

    fn push_all_personal_agent_syncs(
        &self,
        server_url: &str,
        host_id: &str,
        out_tx: &mpsc::Sender<Value>,
    ) {
        let active = self.active_account();
        if let Some(ref acc) = active {
            if acc.server_url == normalize_server_url(server_url) {
                if let Ok(scope) = PersonalAgentScope::new(server_url, host_id, &acc.user_id) {
                    if let Ok(settings) = self.store.personal_agent_settings(&scope) {
                        let mut frame = settings.sync_frame(host_id, &acc.user_id);
                        self.enrich_pa_capabilities(&settings, &mut frame);
                        let _ = out_tx.try_send(frame);
                    }
                }
            }
            return;
        }
        if let Ok(entries) = self
            .store
            .list_personal_agent_accounts_for_host(server_url, host_id)
        {
            for (uid, settings) in entries {
                let mut frame = settings.sync_frame(host_id, &uid);
                self.enrich_pa_capabilities(&settings, &mut frame);
                let _ = out_tx.try_send(frame);
            }
        }
    }

    pub fn start_embedded(&self) -> Result<(), String> {
        self.ensure_background_loop();
        if !self.local_policy().cloud_control_enabled {
            return Ok(());
        }
        let (conn_gen, acct_gen, expected_account, stop_rx, done_tx, old_stop, was_online_hid) = {
            let _guard = self.account_transition_lock.lock().unwrap();
            if self.auth.lock().unwrap().is_none() {
                return Err("宿主机尚未配对".into());
            }
            let (conn_gen, old_stop, was_online_hid) = self.stop_ws_only_locked();
            let acct_gen = self.account_epoch.load(Ordering::SeqCst);
            let expected_account = self.active_account.lock().unwrap().clone();
            let (stop_tx, stop_rx) = watch::channel(false);
            let (done_tx, done_rx) = watch::channel(false);
            *self.conn_stop.lock().unwrap() = Some(stop_tx);
            *self.conn_done.lock().unwrap() = Some(done_rx);
            (
                conn_gen,
                acct_gen,
                expected_account,
                stop_rx,
                done_tx,
                old_stop,
                was_online_hid,
            )
        };
        self.finish_stop_ws_only(old_stop, was_online_hid);

        let rt_bridge = self.clone();
        tokio::spawn(async move {
            if rt_bridge.conn_epoch.load(Ordering::SeqCst) != conn_gen
                || rt_bridge.account_epoch.load(Ordering::SeqCst) != acct_gen
                || !rt_bridge.local_policy().cloud_control_enabled
            {
                return;
            }
            let _ = rt_bridge.sidecar_bridge.ensure_started().await;
            if rt_bridge.conn_epoch.load(Ordering::SeqCst) != conn_gen
                || rt_bridge.account_epoch.load(Ordering::SeqCst) != acct_gen
            {
                if !rt_bridge.local_policy().cloud_control_enabled
                    || rt_bridge.auth.lock().unwrap().is_none()
                {
                    rt_bridge.sidecar_bridge.stop();
                }
            }
        });

        let rt = self.clone();
        tokio::spawn(async move {
            rt.connection_loop(stop_rx, conn_gen, acct_gen, expected_account)
                .await;
            let _ = done_tx.send(true);
        });
        Ok(())
    }

    pub fn stop_ws_only(&self) {
        let (_conn_gen, old_stop, was_online_hid) = {
            let _guard = self.account_transition_lock.lock().unwrap();
            self.stop_ws_only_locked()
        };
        self.finish_stop_ws_only(old_stop, was_online_hid);
    }

    pub fn stop(&self, keep_paired: bool) {
        self.stop_ws_only();
        if !keep_paired {
            let _ = self.unpair();
        }
    }

    pub async fn wait_for_connection_exit(&self) {
        let rx = self.conn_done.lock().unwrap().clone();
        if let Some(mut rx) = rx {
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        }
    }

    pub async fn shutdown_all(&self) {
        self.stop_ws_only();
        self.cancel_active_pa_ops(PaCancelScopeFilter::All, "宿主机已关闭");
        self.cli_probe_cache.clear();
        self.sidecar_bridge.stop();
        if let Some(tx) = self.bg_started.lock().unwrap().take() {
            let _ = tx.send(true);
        }
        self.engine.set_bridge(EngineBridge::default());
        self.engine.shutdown().await;
    }

    pub fn stage_local_attachment(
        &self,
        file_name: &str,
        mime: Option<&str>,
        bytes: &[u8],
    ) -> Result<StagedAttachment, String> {
        crate::media::stage_bytes(&self.data_dir, file_name, mime, bytes)
    }

    pub fn read_staged_attachment(&self, local_path: &str) -> Result<Vec<u8>, String> {
        crate::media::read_staged_file(&self.data_dir, local_path)
    }

    pub fn send_local_supervisor_message(
        &self,
        conversation_id: &str,
        client_msg_id: &str,
        sender_id: &str,
        sender_name: &str,
        content: &str,
        reply_to_id: Option<String>,
        reply_to_preview: Option<QuotedMessagePreview>,
        attachments: Vec<StagedAttachment>,
    ) -> Result<String, String> {
        if self.engine.remote_supervisor_disabled() {
            return Err("该机器内置主管已停用".into());
        }
        self.verify_desktop_session_access()?;
        if let Some(active) = self.active_account() {
            if sender_id.trim() != active.user_id {
                return Err("发送者与当前桌面端登录账号不一致".into());
            }
        }
        if let Some(auth) = self.current_auth() {
            let cur_hid = auth.host_id.as_deref().unwrap_or("");
            if !cur_hid.is_empty()
                && self
                    .store
                    .is_account_revoked(&auth.server_url, cur_hid, sender_id.trim())?
            {
                return Err("当前账号无本机操作权限".into());
            }
        }
        let cached_role = self.store.grant_role(sender_id)?;
        if let Some(meta) = self.store.grant_cache_meta()? {
            let cur_hid = self.engine.host_id();
            if cur_hid.is_empty() || meta.host_id == cur_hid {
                if !matches!(cached_role.as_deref(), Some("owner" | "operator")) {
                    return Err("当前账号无本机操作权限".into());
                }
            }
        } else if let Some(ref role) = cached_role {
            if !matches!(role.as_str(), "owner" | "operator") {
                return Err("当前账号无本机操作权限".into());
            }
        }
        let dedupe_key = format!("client:{conversation_id}:{client_msg_id}");
        let inserted = self.store.record_processed_message(&ProcessedMessage {
            dedupe_key,
            conversation_id: conversation_id.to_string(),
            client_msg_id: client_msg_id.to_string(),
            server_msg_id: None,
            server_seq: None,
            created_at: Utc::now().to_rfc3339(),
        })?;
        if !inserted {
            return Ok(String::new());
        }

        let role = cached_role.unwrap_or_else(|| "owner".into());
        let run_id = self.engine.trigger_wakeup(WakeupRequest {
            conversation_id: conversation_id.to_string(),
            conv_type: "dm".into(),
            trigger_kind: "chat_message".into(),
            source_client_msg_id: client_msg_id.to_string(),
            source_server_msg_id: None,
            requester_user_id: sender_id.to_string(),
            requester_name: sender_name.to_string(),
            requester_host_role: Some(role),
            content: content.to_string(),
            reply_to_id,
            reply_to_preview,
            attachments,
        });
        Ok(run_id)
    }

    pub fn discard_local_supervisor_message(&self, client_msg_id: &str) -> Result<(), String> {
        let count = self.store.mark_replies_local_only(client_msg_id)?;
        if count > 0 {
            self.engine.emit_local(json!({
                "type": "supervisor_replies_local_only",
                "source_client_msg_id": client_msg_id,
                "count": count,
            }));
        }
        Ok(())
    }

    pub fn apply_supervisor_config_sync(&self, sup_val: &Value) {
        self.engine.set_remote_supervisor_meta(Some(sup_val.clone()));
    }

    #[cfg(test)]
    async fn handle_inbox_message(&self, v: &Value, out_tx: &mpsc::Sender<Value>) {
        self.handle_inbox_message_fenced(v, out_tx, out_tx, None, None)
            .await;
    }

    async fn send_inbox_ack(
        ack_tx: &mpsc::Sender<Value>,
        ack: Value,
        stop_rx: Option<&watch::Receiver<bool>>,
    ) {
        if let Some(rx) = stop_rx {
            if *rx.borrow() {
                return;
            }
            let mut rx = rx.clone();
            tokio::select! {
                biased;
                _ = async {
                    while rx.changed().await.is_ok() {
                        if *rx.borrow() {
                            break;
                        }
                    }
                } => {}
                _ = ack_tx.send(ack) => {}
            }
        } else {
            let _ = ack_tx.send(ack).await;
        }
    }

    async fn handle_inbox_message_fenced(
        &self,
        v: &Value,
        _out_tx: &mpsc::Sender<Value>,
        ack_tx: &mpsc::Sender<Value>,
        conn_fence: Option<(u64, u64)>,
        stop_rx: Option<watch::Receiver<bool>>,
    ) {
        let is_current = || {
            conn_fence.is_none_or(|(cg, ag)| {
                self.conn_epoch.load(Ordering::SeqCst) == cg
                    && self.account_epoch.load(Ordering::SeqCst) == ag
                    && self.local_policy().cloud_control_enabled
            })
        };
        if !is_current() {
            return;
        }
        let Some(conv_id) = v["conversation_id"].as_str() else {
            return;
        };
        let Some(msg_id) = v["message_id"].as_str() else {
            return;
        };
        let seq = v["seq"].as_i64().unwrap_or(0);
        let client_msg_id = v["client_msg_id"].as_str().unwrap_or("");
        let sender_id = v["sender_id"].as_str().unwrap_or("");
        let sender_name = v["sender_name"]
            .as_str()
            .or_else(|| v["sender_username"].as_str())
            .unwrap_or("用户");
        let content = v["content"].as_str().unwrap_or("");
        let conv_type = v["conv_type"].as_str().unwrap_or("dm");
        let sender_role = v["sender_host_role"].as_str().map(str::to_owned);
        let reply_to_id = v["reply_to_id"].as_str().map(str::to_owned);
        let created_at = v["created_at"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| Utc::now().to_rfc3339());

        let _ = self.store.cache_message(&CachedMessage {
            conversation_id: conv_id.into(),
            message_id: msg_id.into(),
            seq,
            sender_id: sender_id.into(),
            sender_name: sender_name.into(),
            content: content.into(),
            created_at: created_at.clone(),
        });

        // Echo-driven dedupe: if already processed locally via Tauri IPC, bind server_msg_id & flush replies.
        if !client_msg_id.is_empty() {
            let client_key = format!("client:{conv_id}:{client_msg_id}");
            if self.store.has_processed_message(&client_key).unwrap_or(false) {
                if let Ok(ready) =
                    self.store
                        .bind_echo_server_message(conv_id, client_msg_id, msg_id, seq)
                {
                    self.engine.emit_local(json!({
                        "type": "message_id_bound",
                        "conversation_id": conv_id,
                        "client_msg_id": client_msg_id,
                        "server_msg_id": msg_id,
                        "server_seq": seq,
                    }));
                    for reply in ready {
                        self.emit_reply_status(&reply, &reply.status, None, reply.error_text.as_deref());
                        let rt = self.clone();
                        tokio::spawn(async move {
                            rt.sync_pending_reply_fenced(reply, conn_fence).await;
                        });
                    }
                }
                Self::send_inbox_ack(
                    ack_tx,
                    json!({
                        "type": "supervisor_inbox_ack",
                        "conversation_id": conv_id,
                        "seq": seq,
                    }),
                    stop_rx.as_ref(),
                )
                .await;
                return;
            }
        }

        let server_key = format!("server:{conv_id}:{msg_id}");
        let inserted = self
            .store
            .record_processed_message(&ProcessedMessage {
                dedupe_key: server_key,
                conversation_id: conv_id.into(),
                client_msg_id: client_msg_id.into(),
                server_msg_id: Some(msg_id.into()),
                server_seq: Some(seq),
                created_at,
            })
            .unwrap_or(false);

        Self::send_inbox_ack(
            ack_tx,
            json!({
                "type": "supervisor_inbox_ack",
                "conversation_id": conv_id,
                "seq": seq,
            }),
            stop_rx.as_ref(),
        )
        .await;

        if !inserted || self.engine.remote_supervisor_disabled() || !is_current() {
            return;
        }

        self.engine.trigger_wakeup(WakeupRequest {
            conversation_id: conv_id.into(),
            conv_type: conv_type.into(),
            trigger_kind: "chat_message".into(),
            source_client_msg_id: client_msg_id.into(),
            source_server_msg_id: Some(msg_id.into()),
            requester_user_id: sender_id.into(),
            requester_name: sender_name.into(),
            requester_host_role: sender_role,
            content: content.into(),
            reply_to_id,
            reply_to_preview: None,
            attachments: vec![],
        });
    }

    pub async fn flush_ready_replies(&self) {
        self.flush_ready_replies_fenced(None).await;
    }

    async fn flush_ready_replies_fenced(&self, conn_fence: Option<(u64, u64)>) {
        let ready = self
            .store
            .list_pending_replies_by_status(Some("ready"))
            .unwrap_or_default();
        for r in ready {
            if !self.status().online {
                return;
            }
            if let Some((cg, ag)) = conn_fence {
                if self.conn_epoch.load(Ordering::SeqCst) != cg
                    || self.account_epoch.load(Ordering::SeqCst) != ag
                {
                    return;
                }
            }
            self.sync_pending_reply_fenced(r, conn_fence).await;
        }
    }

    fn emit_reply_status(
        &self,
        reply: &PendingReply,
        status: &str,
        server_msg_id: Option<&str>,
        error_text: Option<&str>,
    ) {
        self.engine.emit_local(json!({
            "type": "reply_status_updated",
            "id": reply.id,
            "conversation_id": reply.conversation_id,
            "reply_client_msg_id": reply.reply_client_msg_id,
            "status": status,
            "server_msg_id": server_msg_id,
            "error_text": error_text,
        }));
    }

    fn is_reply_sync_current(
        &self,
        acct_gen: u64,
        auth: &HostAuthStore,
        conn_fence: Option<(u64, u64)>,
    ) -> bool {
        if self.account_epoch.load(Ordering::SeqCst) != acct_gen {
            return false;
        }
        if let Some((cg, ag)) = conn_fence {
            if self.conn_epoch.load(Ordering::SeqCst) != cg
                || self.account_epoch.load(Ordering::SeqCst) != ag
            {
                return false;
            }
        }
        self.auth.lock().unwrap().as_ref().is_some_and(|cur| {
            normalize_server_url(&cur.server_url) == normalize_server_url(&auth.server_url)
                && cur.host_id == auth.host_id
                && cur.account_user_id == auth.account_user_id
                && cur.host_token == auth.host_token
        })
    }

    pub async fn sync_pending_reply(&self, reply: PendingReply) {
        self.sync_pending_reply_fenced(reply, None).await;
    }

    async fn sync_pending_reply_fenced(
        &self,
        reply: PendingReply,
        conn_fence: Option<(u64, u64)>,
    ) {
        let (acct_gen, auth) = {
            let _guard = self.account_transition_lock.lock().unwrap();
            if let Some((cg, ag)) = conn_fence {
                if self.conn_epoch.load(Ordering::SeqCst) != cg
                    || self.account_epoch.load(Ordering::SeqCst) != ag
                {
                    return;
                }
            }
            let acct_gen = self.account_epoch.load(Ordering::SeqCst);
            let Some(auth) = self.auth.lock().unwrap().clone() else {
                return;
            };
            (acct_gen, auth)
        };
        let _sync_guard = self.ready_reply_sync_lock.lock().await;
        if !self.is_reply_sync_current(acct_gen, &auth, conn_fence) {
            return;
        }
        let still_ready = self
            .store
            .list_pending_replies_by_status(Some("ready"))
            .unwrap_or_default()
            .into_iter()
            .any(|r| r.id == reply.id);
        if !still_ready {
            return;
        }
        let Some(token) = auth.host_token.clone() else {
            return;
        };
        let base = auth.server_url.trim_end_matches('/');

        let mut uploaded_att_id: Option<String> = None;
        if let Some(ref local_path) = reply.attachment_path {
            if !self.is_reply_sync_current(acct_gen, &auth, conn_fence) {
                return;
            }
            let bytes = match std::fs::read(local_path) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let err = "附件本地文件不存在，无法补传".to_string();
                    let _ = self.store.update_pending_reply_status(
                        &reply.id,
                        "local_only",
                        Some(&err),
                        true,
                    );
                    self.emit_reply_status(&reply, "local_only", None, Some(&err));
                    return;
                }
                Err(e) => {
                    let err = format!("读取本地附件失败：{e}");
                    let _ = self.store.update_pending_reply_status(
                        &reply.id,
                        "ready",
                        Some(&err),
                        true,
                    );
                    self.emit_reply_status(&reply, "ready", None, Some(&err));
                    return;
                }
            };
            let fname = reply
                .attachment_name
                .clone()
                .unwrap_or_else(|| "attachment".into());
            let mime = reply
                .attachment_mime
                .clone()
                .unwrap_or_else(|| "application/octet-stream".into());
            let part = match reqwest::multipart::Part::bytes(bytes.clone())
                .file_name(fname.clone())
                .mime_str(&mime)
            {
                Ok(p) => p,
                Err(_) => reqwest::multipart::Part::bytes(bytes).file_name(fname),
            };
            let form = reqwest::multipart::Form::new()
                .text("conversation_id", reply.conversation_id.clone())
                .part("file", part);
            match http_client_for_url(base)
                .post(format!("{base}/v1/host-runtime/files"))
                .bearer_auth(&token)
                .multipart(form)
                .send()
                .await
            {
                Ok(resp) => {
                    if !self.is_reply_sync_current(acct_gen, &auth, conn_fence) {
                        return;
                    }
                    let status = resp.status();
                    if status.is_success() {
                        let parsed = resp.json::<Value>().await.ok();
                        let att_id = parsed
                            .as_ref()
                            .and_then(|v| v["id"].as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        if let Some(id) = att_id {
                            uploaded_att_id = Some(id);
                        } else {
                            let err = "附件上传响应缺少有效 id".to_string();
                            let _ = self.store.update_pending_reply_status(
                                &reply.id,
                                "ready",
                                Some(&err),
                                true,
                            );
                            self.emit_reply_status(&reply, "ready", None, Some(&err));
                            return;
                        }
                    } else if matches!(status.as_u16(), 400 | 403 | 404 | 413) {
                        let err = format!("服务端拒绝附件补传 ({status})");
                        let _ = self.store.update_pending_reply_status(
                            &reply.id,
                            "local_only",
                            Some(&err),
                            true,
                        );
                        self.emit_reply_status(&reply, "local_only", None, Some(&err));
                        return;
                    } else {
                        let err = format!("附件补传失败 ({status})");
                        let _ = self.store.update_pending_reply_status(
                            &reply.id,
                            "ready",
                            Some(&err),
                            true,
                        );
                        self.emit_reply_status(&reply, "ready", None, Some(&err));
                        return;
                    }
                }
                Err(e) => {
                    if !self.is_reply_sync_current(acct_gen, &auth, conn_fence) {
                        return;
                    }
                    let err = format!("附件补传网络异常：{e}");
                    let _ = self.store.update_pending_reply_status(
                        &reply.id,
                        "ready",
                        Some(&err),
                        true,
                    );
                    self.emit_reply_status(&reply, "ready", None, Some(&err));
                    return;
                }
            }
        }

        if !self.is_reply_sync_current(acct_gen, &auth, conn_fence) {
            return;
        }

        let mut body = json!({
            "conversation_id": reply.conversation_id,
            "content": reply.content,
            "client_msg_id": reply.reply_client_msg_id,
        });
        if let Some(ref rto) = reply.reply_to_server_msg_id {
            body["reply_to_id"] = json!(rto);
        }
        if let Some(ref att) = uploaded_att_id {
            body["attachment_id"] = json!(att);
        }

        match http_client_for_url(base)
            .post(format!("{base}/v1/host-runtime/messages"))
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                let server_msg_id = resp
                    .json::<Value>()
                    .await
                    .ok()
                    .and_then(|v| v["id"].as_str().map(str::to_owned));
                if !self.is_reply_sync_current(acct_gen, &auth, conn_fence) {
                    return;
                }
                let _ = self
                    .store
                    .update_pending_reply_status(&reply.id, "synced", None, false);
                self.emit_reply_status(&reply, "synced", server_msg_id.as_deref(), None);
            }
            Ok(resp) if resp.status().as_u16() == 403 || resp.status().as_u16() == 404 => {
                if !self.is_reply_sync_current(acct_gen, &auth, conn_fence) {
                    return;
                }
                let err = format!("服务端拒绝发信 ({})", resp.status());
                let _ = self.store.update_pending_reply_status(
                    &reply.id,
                    "local_only",
                    Some(&err),
                    true,
                );
                self.emit_reply_status(&reply, "local_only", None, Some(&err));
            }
            Ok(resp) => {
                if !self.is_reply_sync_current(acct_gen, &auth, conn_fence) {
                    return;
                }
                let err = format!("补传失败 ({})", resp.status());
                let _ = self
                    .store
                    .update_pending_reply_status(&reply.id, "ready", Some(&err), true);
                self.emit_reply_status(&reply, "ready", None, Some(&err));
            }
            Err(e) => {
                if !self.is_reply_sync_current(acct_gen, &auth, conn_fence) {
                    return;
                }
                let err = format!("网络异常：{e}");
                let _ = self
                    .store
                    .update_pending_reply_status(&reply.id, "ready", Some(&err), true);
                self.emit_reply_status(&reply, "ready", None, Some(&err));
            }
        }
    }

    async fn connection_loop(
        &self,
        mut stop_rx: watch::Receiver<bool>,
        conn_gen: u64,
        acct_gen: u64,
        expected_account: Option<LocalAccountScope>,
    ) {
        let mut backoff = Duration::from_secs(1);
        loop {
            if !self.is_connection_current(conn_gen, acct_gen, &stop_rx) {
                break;
            }
            let mut auth = {
                let _guard = self.account_transition_lock.lock().unwrap();
                if !self.is_connection_current(conn_gen, acct_gen, &stop_rx) {
                    break;
                }
                let Some(a) = self.auth.lock().unwrap().clone() else {
                    break;
                };
                a
            };
            let cb = self.callbacks();
            let ws_url = match acquire_ws_url(&mut auth, cb.as_deref()).await {
                Ok(url) => url,
                Err(err) => {
                    if !self.is_connection_current(conn_gen, acct_gen, &stop_rx) {
                        break;
                    }
                    let msg = format!("获取连接凭证失败：{err}");
                    self.status.lock().unwrap().last_error = Some(msg);
                    if let Some(cb) = cb {
                        cb.on_status(false, auth.host_id.clone());
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {}
                        res = stop_rx.changed() => {
                            if res.is_err() || *stop_rx.borrow() { break; }
                        }
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(20));
                    continue;
                }
            };
            {
                let _guard = self.account_transition_lock.lock().unwrap();
                if !self.is_connection_current(conn_gen, acct_gen, &stop_rx) {
                    break;
                }
                let cur_matches = self.auth.lock().unwrap().as_ref().is_some_and(|cur| {
                    normalize_server_url(&cur.server_url) == normalize_server_url(&auth.server_url)
                        && cur.account_user_id == auth.account_user_id
                        && (cur.host_id.is_none() || cur.host_id == auth.host_id)
                });
                if !cur_matches {
                    break;
                }
                *self.auth.lock().unwrap() = Some(auth.clone());
                if let Some(ref hid) = auth.host_id {
                    self.engine.set_host_id(hid.clone());
                    let mut st = self.status.lock().unwrap();
                    if st.host_id.is_none() {
                        st.host_id = Some(hid.clone());
                    }
                }
            }
            let outcome = self
                .run_connection(
                    &auth,
                    &ws_url,
                    &mut stop_rx,
                    conn_gen,
                    acct_gen,
                    expected_account.as_ref(),
                )
                .await;
            let did_cleanup = {
                let _guard = self.account_transition_lock.lock().unwrap();
                if self.conn_epoch.load(Ordering::SeqCst) == conn_gen
                    && self.account_epoch.load(Ordering::SeqCst) == acct_gen
                {
                    *self.live_out_tx.lock().unwrap() = None;
                    self.status.lock().unwrap().online = false;
                    self.engine.set_bridge(EngineBridge::default());
                    true
                } else {
                    false
                }
            };
            if did_cleanup
                && self.conn_epoch.load(Ordering::SeqCst) == conn_gen
                && self.account_epoch.load(Ordering::SeqCst) == acct_gen
            {
                if let Some(cb) = self.callbacks() {
                    cb.on_status(false, auth.host_id.clone());
                }
            }
            match outcome {
                ConnOutcome::Stop => break,
                ConnOutcome::Reconnect { was_ready } => {
                    if !self.is_connection_current(conn_gen, acct_gen, &stop_rx) {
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
                    if res.is_err() || *stop_rx.borrow() { break; }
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
        conn_gen: u64,
        acct_gen: u64,
        expected_account: Option<&LocalAccountScope>,
    ) -> ConnOutcome {
        if !self.is_connection_current(conn_gen, acct_gen, stop_rx) {
            return ConnOutcome::Stop;
        }
        let (socket, _) = match tokio_tungstenite::connect_async(ws_url).await {
            Ok(pair) => pair,
            Err(err) => {
                if !self.is_connection_current(conn_gen, acct_gen, stop_rx) {
                    return ConnOutcome::Stop;
                }
                self.status.lock().unwrap().last_error = Some(format!("WebSocket 连接失败：{err}"));
                return ConnOutcome::Reconnect { was_ready: false };
            }
        };
        if !self.is_connection_current(conn_gen, acct_gen, stop_rx) {
            return ConnOutcome::Stop;
        }
        let (mut sink, mut stream) = socket.split();
        let mut hello = auth.host_hello_with_install_id(self.install_id(), dirs::roots(), None);
        if let Some(obj) = hello.as_object_mut() {
            obj.insert(
                "desktop_account_scoped".into(),
                json!(self.desktop_account_scoped),
            );
            if let Some(active) = expected_account {
                obj.insert("active_account_user_id".into(), json!(active.user_id));
            }
        }
        if let Err(err) = sink.send(WsMessage::Text(hello.to_string().into())).await {
            if !self.is_connection_current(conn_gen, acct_gen, stop_rx) {
                return ConnOutcome::Stop;
            }
            self.status.lock().unwrap().last_error = Some(format!("发送 host_hello 失败：{err}"));
            return ConnOutcome::Reconnect { was_ready: false };
        }
        let (out_tx, mut out_rx) = mpsc::channel::<Value>(256);
        let (ack_tx, mut ack_rx) = mpsc::channel::<Value>(256);
        let mut pa_outbox_tick = tokio::time::interval(Duration::from_secs(2));
        pa_outbox_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut was_ready = false;
        loop {
            tokio::select! {
                biased;
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        let _ = sink.send(WsMessage::Close(None)).await;
                        return ConnOutcome::Stop;
                    }
                }
                Some(ack) = ack_rx.recv() => {
                    if !self.is_connection_current(conn_gen, acct_gen, stop_rx) {
                        let _ = sink.send(WsMessage::Close(None)).await;
                        return ConnOutcome::Stop;
                    }
                    if let Err(err) = sink.send(WsMessage::Text(ack.to_string().into())).await {
                        if !self.is_connection_current(conn_gen, acct_gen, stop_rx) {
                            return ConnOutcome::Stop;
                        }
                        self.status.lock().unwrap().last_error = Some(format!("WebSocket 发送失败：{err}"));
                        return ConnOutcome::Reconnect { was_ready };
                    }
                }
                Some(value) = out_rx.recv() => {
                    if !self.is_connection_current(conn_gen, acct_gen, stop_rx) {
                        let _ = sink.send(WsMessage::Close(None)).await;
                        return ConnOutcome::Stop;
                    }
                    if let Err(err) = sink.send(WsMessage::Text(value.to_string().into())).await {
                        if !self.is_connection_current(conn_gen, acct_gen, stop_rx) {
                            return ConnOutcome::Stop;
                        }
                        self.status.lock().unwrap().last_error = Some(format!("WebSocket 发送失败：{err}"));
                        return ConnOutcome::Reconnect { was_ready };
                    }
                }
                _ = pa_outbox_tick.tick(), if was_ready => {
                    let rt = self.clone();
                    tokio::spawn(async move {
                        if rt.conn_epoch.load(Ordering::SeqCst) == conn_gen
                            && rt.account_epoch.load(Ordering::SeqCst) == acct_gen
                        {
                            rt.flush_pa_outbox_due().await;
                        }
                    });
                }
                frame = stream.next() => match frame {
                    Some(Ok(WsMessage::Ping(data))) => {
                        if sink.send(WsMessage::Pong(data)).await.is_err() {
                            return ConnOutcome::Reconnect { was_ready };
                        }
                    }
                    Some(Ok(WsMessage::Text(text))) => {
                        let mut frame_stop_rx = stop_rx.clone();
                        let should_stop = if *frame_stop_rx.borrow_and_update() {
                            true
                        } else {
                            let frame_fut = self.handle_frame_fenced(
                                &text,
                                auth,
                                &out_tx,
                                &ack_tx,
                                Some((conn_gen, acct_gen)),
                                Some(stop_rx.clone()),
                            );
                            tokio::select! {
                                biased;
                                _ = async {
                                    while frame_stop_rx.changed().await.is_ok() {
                                        if *frame_stop_rx.borrow() {
                                            break;
                                        }
                                    }
                                } => true,
                                stop = frame_fut => stop,
                            }
                        };
                        if should_stop {
                            while let Ok(ack) = ack_rx.try_recv() {
                                if sink.send(WsMessage::Text(ack.to_string().into())).await.is_err() {
                                    break;
                                }
                            }
                            while let Ok(value) = out_rx.try_recv() {
                                if sink.send(WsMessage::Text(value.to_string().into())).await.is_err() {
                                    break;
                                }
                            }
                            let _ = sink.send(WsMessage::Close(None)).await;
                            return ConnOutcome::Stop;
                        }
                        if !was_ready
                            && self.is_connection_current(conn_gen, acct_gen, stop_rx)
                            && self.status.lock().unwrap().online
                        {
                            was_ready = true;
                        }
                    }
                    Some(Ok(WsMessage::Close(frame))) => {
                        let code_u16 = frame.as_ref().map(|f| u16::from(f.code));
                        if code_u16.is_some_and(is_fatal_ws_close_code) {
                            if self.is_connection_current(conn_gen, acct_gen, stop_rx) {
                                let hid = auth
                                    .host_id
                                    .as_deref()
                                    .filter(|s| !s.trim().is_empty())
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| self.engine.host_id());
                                if !hid.is_empty() {
                                    let _ = self.store.mark_account_revoked(
                                        &auth.server_url,
                                        &hid,
                                        None,
                                    );
                                    if let Some(active) = self.active_account() {
                                        let _ = self.store.mark_account_revoked(
                                            &auth.server_url,
                                            &hid,
                                            Some(&active.user_id),
                                        );
                                    }
                                    if let Some(ref uid) = auth.account_user_id {
                                        let _ = self.store.mark_account_revoked(
                                            &auth.server_url,
                                            &hid,
                                            Some(uid),
                                        );
                                    }
                                    self.cancel_active_pa_ops(
                                        PaCancelScopeFilter::Host {
                                            server_url: auth.server_url.clone(),
                                            host_id: hid,
                                        },
                                        "宿主连接被服务端拒绝",
                                    );
                                } else {
                                    self.cancel_active_pa_ops(
                                        PaCancelScopeFilter::All,
                                        "宿主连接被服务端拒绝",
                                    );
                                }
                                let _ = self.store.clear_grant_cache();
                                self.sidecar_bridge.stop();
                                self.status.lock().unwrap().last_error =
                                    Some("宿主连接被服务端拒绝，请重新配对".into());
                            }
                            return ConnOutcome::Stop;
                        }
                        return ConnOutcome::Reconnect { was_ready };
                    }
                    Some(Err(_)) | None => {
                        return ConnOutcome::Reconnect { was_ready };
                    }
                    _ => {}
                }
            }
        }
    }

    fn install_online_bridge(
        &self,
        auth: &HostAuthStore,
        out_tx: &mpsc::Sender<Value>,
        conn_fence: Option<(u64, u64)>,
    ) {
        let tx_act = out_tx.clone();
        let rt_reply = self.clone();
        let base_url = auth.server_url.trim_end_matches('/').to_string();
        let host_token = auth.host_token.clone();

        self.engine.set_bridge(EngineBridge {
            on_remote_activity: Some(Arc::new(move |ev| {
                let _ = tx_act.try_send(ev);
            })),
            on_sync_reply: Some(Arc::new(move |reply| {
                let rt = rt_reply.clone();
                Box::pin(async move {
                    rt.sync_pending_reply_fenced(reply, conn_fence).await;
                })
            })),
            fetch_recent: Some(Arc::new(move |conv_id, limit| {
                let base = base_url.clone();
                let tok = host_token.clone();
                Box::pin(async move {
                    let tok = tok?;
                    let resp = http_client_for_url(&base)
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
        });
    }

    #[cfg(test)]
    async fn handle_frame(
        &self,
        text: &str,
        auth: &HostAuthStore,
        out_tx: &mpsc::Sender<Value>,
    ) -> bool {
        self.handle_frame_fenced(text, auth, out_tx, out_tx, None, None)
            .await
    }

    async fn handle_frame_fenced(
        &self,
        text: &str,
        auth: &HostAuthStore,
        out_tx: &mpsc::Sender<Value>,
        ack_tx: &mpsc::Sender<Value>,
        conn_fence: Option<(u64, u64)>,
        stop_rx: Option<watch::Receiver<bool>>,
    ) -> bool {
        let is_conn_current = || {
            conn_fence.is_none_or(|(cg, ag)| {
                self.conn_epoch.load(Ordering::SeqCst) == cg
                    && self.account_epoch.load(Ordering::SeqCst) == ag
                    && self.local_policy().cloud_control_enabled
            })
        };
        if !is_conn_current() {
            return true;
        }
        let Ok(v) = serde_json::from_str::<Value>(text) else {
            return false;
        };
        let kind = v["type"].as_str().unwrap_or("");
        match kind {
            "host_ready" => {
                let hid = v["host_id"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| auth.host_id.clone());
                {
                    let _guard = self.account_transition_lock.lock().unwrap();
                    if !is_conn_current() {
                        return true;
                    }
                    if let Some(ref h) = hid {
                        self.engine.set_host_id(h.clone());
                        let mut guard = self.auth.lock().unwrap();
                        if let Some(ref mut a) = *guard {
                            if a.host_id.is_none() {
                                a.host_id = Some(h.clone());
                            }
                        }
                    }
                    {
                        let mut st = self.status.lock().unwrap();
                        st.online = true;
                        st.host_id = hid.clone();
                        st.last_error = None;
                    }
                    *self.live_out_tx.lock().unwrap() = Some(out_tx.clone());
                    self.install_online_bridge(auth, out_tx, conn_fence);
                }
                if let Some(ref h) = hid {
                    self.push_all_personal_agent_syncs(&auth.server_url, h, out_tx);
                    let rt_probe = self.clone();
                    let srv_url = auth.server_url.clone();
                    let hid_clone = h.clone();
                    tokio::spawn(async move {
                        let is_still_current = || {
                            conn_fence.is_none_or(|(cg, ag)| {
                                rt_probe.conn_epoch.load(Ordering::SeqCst) == cg
                                    && rt_probe.account_epoch.load(Ordering::SeqCst) == ag
                                    && rt_probe.local_policy().cloud_control_enabled
                            })
                        };
                        if !is_still_current() {
                            return;
                        }
                        let mut changed = false;
                        if let Some(acc) = rt_probe.active_account() {
                            if acc.server_url == normalize_server_url(&srv_url) {
                                if let Ok(scope) =
                                    PersonalAgentScope::new(&srv_url, &hid_clone, &acc.user_id)
                                {
                                    if let Ok(settings) =
                                        rt_probe.store.personal_agent_settings(&scope)
                                    {
                                        changed |= rt_probe.refresh_cli_probe_cache(&settings).await;
                                    }
                                }
                            }
                        } else if let Ok(entries) = rt_probe
                            .store
                            .list_personal_agent_accounts_for_host(&srv_url, &hid_clone)
                        {
                            for (_uid, settings) in entries {
                                changed |= rt_probe.refresh_cli_probe_cache(&settings).await;
                            }
                        }
                        if changed
                            && is_still_current()
                            && rt_probe.current_auth().is_some_and(|a| {
                                normalize_server_url(&a.server_url) == normalize_server_url(&srv_url)
                                    && a.host_id.as_deref() == Some(hid_clone.as_str())
                            })
                        {
                            rt_probe.push_live_capabilities_refresh();
                        }
                    });
                }
                if is_conn_current() {
                    if let Some(cb) = self.callbacks() {
                        cb.on_status(true, hid.clone());
                    }
                }
                if let Some(ref h) = hid {
                    let _ = self.store.pa_reset_outbox_backoff(&auth.server_url, h);
                }
                let rt = self.clone();
                tokio::spawn(async move {
                    if conn_fence.is_some_and(|(cg, ag)| {
                        rt.conn_epoch.load(Ordering::SeqCst) != cg
                            || rt.account_epoch.load(Ordering::SeqCst) != ag
                    }) {
                        return;
                    }
                    rt.flush_ready_replies_fenced(conn_fence).await;
                    rt.flush_pa_outbox().await;
                });
            }
            "host_grants_sync" => {
                if !is_conn_current() {
                    return true;
                }
                let ver = v["grants_version"].as_i64().unwrap_or(1);
                let ttl_secs = v["ttl_secs"].as_i64().unwrap_or(24 * 3600);
                let current_hid = self.engine.host_id();
                let sync_hid = v["host_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| auth.host_id.as_deref())
                    .unwrap_or(&current_hid);
                if !current_hid.is_empty() && !sync_hid.is_empty() && sync_hid != current_hid {
                    return false;
                }
                let entries: Vec<GrantEntry> = v["grants"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| {
                                Some(GrantEntry {
                                    user_id: x["user_id"].as_str()?.to_string(),
                                    role: x["role"].as_str()?.to_string(),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let _ = self
                    .store
                    .sync_grants_for_host(sync_hid, ver, ttl_secs, &entries);
                for entry in &entries {
                    if matches!(entry.role.as_str(), "owner" | "operator") {
                        let _ = self.store.clear_account_revoked(
                            &auth.server_url,
                            sync_hid,
                            Some(&entry.user_id),
                        );
                    } else {
                        let _ = self.store.mark_account_revoked(
                            &auth.server_url,
                            sync_hid,
                            Some(&entry.user_id),
                        );
                    }
                }
                // 桌面登录模式下，当前账号一旦被停用或失去 owner/operator 授权，立即断开旧会话。
                if let Some(active) = self.active_account() {
                    let still_allowed = active.server_url == normalize_server_url(&auth.server_url)
                        && entries.iter().any(|e| {
                            e.user_id == active.user_id
                                && matches!(e.role.as_str(), "owner" | "operator")
                        });
                    if !still_allowed {
                        let _ = self.store.mark_account_revoked(
                            &auth.server_url,
                            sync_hid,
                            Some(&active.user_id),
                        );
                        if !sync_hid.is_empty() {
                            self.cancel_active_pa_ops(
                                PaCancelScopeFilter::Accounts {
                                    server_url: auth.server_url.clone(),
                                    host_id: sync_hid.to_string(),
                                    user_ids: vec![active.user_id],
                                },
                                "当前账号的宿主授权已撤销或账号已停用",
                            );
                        }
                        {
                            let _guard = self.account_transition_lock.lock().unwrap();
                            if !is_conn_current() {
                                return true;
                            }
                            self.sidecar_bridge.stop();
                            self.status.lock().unwrap().last_error =
                                Some("当前账号的宿主授权已撤销或账号已停用".into());
                            let _ = self.store.clear_grant_cache();
                        }
                        self.flush_pa_outbox().await;
                        return true;
                    }
                } else if !sync_hid.is_empty() {
                    // 无头 CLI 模式：仅取消失去 owner/operator 授权的用户名下的活跃操作，不影响其他有效用户。
                    let active_users = self
                        .store
                        .pa_list_active_operation_users(&auth.server_url, sync_hid)
                        .unwrap_or_default();
                    let revoked_users: Vec<String> = active_users
                        .into_iter()
                        .filter(|uid| {
                            !entries.iter().any(|e| {
                                e.user_id == *uid
                                    && matches!(e.role.as_str(), "owner" | "operator")
                            })
                        })
                        .collect();
                    for uid in &revoked_users {
                        let _ = self.store.mark_account_revoked(
                            &auth.server_url,
                            sync_hid,
                            Some(uid),
                        );
                    }
                    if !revoked_users.is_empty() {
                        self.cancel_active_pa_ops(
                            PaCancelScopeFilter::Accounts {
                                server_url: auth.server_url.clone(),
                                host_id: sync_hid.to_string(),
                                user_ids: revoked_users,
                            },
                            "当前账号的宿主授权已撤销",
                        );
                        self.flush_pa_outbox().await;
                        if !is_conn_current() {
                            return true;
                        }
                    }
                }
                if !sync_hid.is_empty() && is_conn_current() {
                    self.resume_readonly_accepted_ops(&auth.server_url, sync_hid);
                }
            }
            "pa_task_event_ack" => {
                if !is_conn_current() {
                    return true;
                }
                self.handle_pa_task_event_ack(&v, auth);
            }
            "pa_op_settled" => {
                if !is_conn_current() {
                    return true;
                }
                self.handle_pa_op_settled(&v, auth);
            }
            "supervisor_config_sync" => {
                if !is_conn_current() {
                    return true;
                }
                if let Some(sup) = v.get("supervisor") {
                    self.apply_supervisor_config_sync(sup);
                } else {
                    self.apply_supervisor_config_sync(&v);
                }
            }
            "supervisor_inbox_msg" => {
                if !is_conn_current() {
                    return true;
                }
                self.handle_inbox_message_fenced(&v, out_tx, ack_tx, conn_fence, stop_rx)
                    .await;
            }
            "rpc_call" | "rpc_req" => {
                if !is_conn_current() {
                    return true;
                }
                let allow_personal_agent = kind == "rpc_call";
                let reply_type = if allow_personal_agent {
                    "rpc_result"
                } else {
                    "rpc_res"
                };
                let Some(req_id) = v
                    .get("req_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                else {
                    return false;
                };
                let method = v
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let params = v.get("params").cloned().unwrap_or(Value::Null);
                let rt = self.clone();
                let tx = out_tx.clone();
                tokio::spawn(async move {
                    let is_still_current = || {
                        conn_fence.is_none_or(|(cg, ag)| {
                            rt.conn_epoch.load(Ordering::SeqCst) == cg
                                && rt.account_epoch.load(Ordering::SeqCst) == ag
                                && rt.local_policy().cloud_control_enabled
                        })
                    };
                    if !is_still_current() {
                        return;
                    }
                    let resp = match rt
                        .handle_rpc_with_dialect(&method, params, allow_personal_agent)
                        .await
                    {
                        Ok(data) => json!({
                            "type": reply_type,
                            "req_id": req_id,
                            "ok": true,
                            "data": data,
                        }),
                        Err(err) => json!({
                            "type": reply_type,
                            "req_id": req_id,
                            "ok": false,
                            "error": err,
                        }),
                    };
                    if is_still_current() {
                        let _ = tx.send(resp).await;
                    }
                });
            }
            "host_revoked" | "kicked" | "force_logout" => {
                if !is_conn_current() {
                    return true;
                }
                let reason = v["reason"].as_str().unwrap_or("revoked");
                let hid = auth
                    .host_id
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.engine.host_id());
                if !hid.is_empty() {
                    let _ = self
                        .store
                        .mark_account_revoked(&auth.server_url, &hid, None);
                    if let Some(active) = self.active_account() {
                        let _ = self.store.mark_account_revoked(
                            &auth.server_url,
                            &hid,
                            Some(&active.user_id),
                        );
                    }
                    if let Some(ref uid) = auth.account_user_id {
                        let _ = self
                            .store
                            .mark_account_revoked(&auth.server_url, &hid, Some(uid));
                    }
                    self.cancel_active_pa_ops(
                        PaCancelScopeFilter::Host {
                            server_url: auth.server_url.clone(),
                            host_id: hid,
                        },
                        reason,
                    );
                } else {
                    self.cancel_active_pa_ops(PaCancelScopeFilter::All, reason);
                }
                {
                    let _guard = self.account_transition_lock.lock().unwrap();
                    if !is_conn_current() {
                        return true;
                    }
                    self.sidecar_bridge.stop();
                    self.status.lock().unwrap().last_error =
                        Some(format!("宿主连接已终止：{reason}"));
                    let _ = self.store.clear_grant_cache();
                }
                self.flush_pa_outbox().await;
                return true;
            }
            "host_superseded" => {
                if !is_conn_current() {
                    return true;
                }
                self.status.lock().unwrap().last_error = Some("宿主连接已被新连接接管".into());
                return true;
            }
            _ => {}
        }
        false
    }

    pub async fn handle_rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        self.handle_rpc_with_dialect(method, params, true).await
    }

    async fn handle_rpc_with_dialect(
        &self,
        method: &str,
        params: Value,
        allow_personal_agent: bool,
    ) -> Result<Value, String> {
        let method = method.trim();
        if method.is_empty() {
            return Err("缺少或无效的宿主 RPC 方法".into());
        }
        let params = match params {
            Value::Null => json!({}),
            Value::Object(_) => params,
            _ => return Err("宿主 RPC 参数必须为 JSON 对象".into()),
        };
        if crate::pa_executor::PA_RPC_METHODS.contains(&method) {
            if !allow_personal_agent {
                return Err("旧版 rpc_req 通道不支持 personal_agent_v1 方法".into());
            }
            return self.handle_pa_rpc(method, params).await;
        }
        match method {
            "host_status" => Ok(json!({
                "status": self.status(),
                "host_id": self.engine.host_id(),
                "os": crate::host_os_label(),
                "protocol_version": 3,
            })),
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
            "brain_cancel" => {
                let run_id = params["run_id"].as_str();
                let conv_id = params["conversation_id"].as_str();
                let reason = params["reason"].as_str();
                self.engine.cancel_brain_run(run_id, conv_id, reason)
            }
            "supervisor_summary" => {
                let cfg = self.store.config().unwrap_or_default();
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
                Ok(json!({
                    "schedules": schedules,
                    "supervisor_model": cfg.model,
                    "supervisor_thinking_level": cfg.thinking_level,
                    "allow_local_tools": cfg.allow_local_tools,
                }))
            }
            "host_get_supervisor_config" => {
                let cfg = self.store.config()?;
                Ok(redact_remote_supervisor_config(&cfg, cfg.config_version))
            }
            "host_list_direct_api_models" => {
                let cfg = self.store.config()?;
                let res = crate::llm_provider::list_direct_api_models(&cfg).await?;
                Ok(serde_json::to_value(res).unwrap_or_else(|_| json!({ "models": [] })))
            }
            "host_set_supervisor_config" => {
                if !self.local_policy().cloud_control_enabled {
                    return Err("宿主机已关闭云端控制".into());
                }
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
                let clear_api_key = obj.get("clear_api_key").and_then(Value::as_bool);
                let provided_api_key = obj
                    .get("api_key")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if clear_api_key == Some(true) && provided_api_key.is_some() {
                    return Err("不能同时指定 api_key 和 clear_api_key".into());
                }
                let (saved, next_ver) = self.store.set_config_checked(expected_version, |cfg| {
                    cfg.driver_kind = "builtin_api".into();
                    if let Some(v) = obj.get("model").and_then(Value::as_str) {
                        cfg.model = v.to_string();
                    }
                    if let Some(v) = obj.get("thinking_level").and_then(Value::as_str) {
                        cfg.thinking_level = v.to_string();
                    }
                    if let Some(v) = obj.get("profile_md").and_then(Value::as_str) {
                        cfg.profile_md = v.to_string();
                    }
                    if let Some(v) = obj.get("allow_local_tools").and_then(Value::as_bool) {
                        cfg.allow_local_tools = v;
                    }
                    if let Some(v) = obj.get("max_blocked_tool_calls").and_then(Value::as_u64) {
                        cfg.max_blocked_tool_calls = v.clamp(1, 50) as u32;
                    }
                    let prev_url = crate::store::normalize_api_base_url(&cfg.api_base_url);
                    if let Some(v) = obj.get("api_base_url").and_then(Value::as_str) {
                        let s = v.trim();
                        if !s.is_empty() {
                            let lower = s.to_ascii_lowercase();
                            if lower.starts_with("http:///") || lower.starts_with("https:///") {
                                return Err("api_base_url 缺少有效主机名".into());
                            }
                            let parsed = url::Url::parse(s)
                                .map_err(|e| format!("api_base_url 格式无效：{e}"))?;
                            if !matches!(parsed.scheme(), "http" | "https") {
                                return Err("api_base_url 必须使用 http:// 或 https:// 协议".into());
                            }
                            if parsed.host_str().is_none_or(|h| h.is_empty()) {
                                return Err("api_base_url 缺少有效主机名".into());
                            }
                            if !parsed.username().is_empty() || parsed.password().is_some() {
                                return Err("api_base_url 不允许包含内嵌用户名或密码".into());
                            }
                        }
                        cfg.api_base_url = s.to_string();
                    }
                    let next_url = crate::store::normalize_api_base_url(&cfg.api_base_url);
                    if clear_api_key == Some(true) {
                        cfg.api_key.clear();
                    } else if let Some(new_key) = provided_api_key {
                        cfg.api_key = new_key.to_string();
                    } else if prev_url != next_url {
                        cfg.api_key.clear();
                    }
                    if let Some(v) = obj.get("api_timeout_secs") {
                        cfg.api_timeout_secs = match v {
                            Value::Null => None,
                            _ => Some(
                                v.as_u64()
                                    .ok_or_else(|| "api_timeout_secs 必须为正整数".to_string())?
                                    .clamp(10, 600),
                            ),
                        };
                    }
                    if let Some(v) = obj.get("api_max_steps") {
                        cfg.api_max_steps = match v {
                            Value::Null => None,
                            _ => Some(
                                v.as_u64()
                                    .ok_or_else(|| "api_max_steps 必须为正整数".to_string())?
                                    .clamp(1, 64) as u32,
                            ),
                        };
                    }
                    Ok(())
                })?;
                Ok(redact_remote_supervisor_config(&saved, next_ver))
            }
            "host_list_schedules" => {
                let schedules = self.store.list_schedules(None)?;
                Ok(json!({ "schedules": schedules }))
            }
            "host_upsert_schedule" => {
                if !self.local_policy().cloud_control_enabled {
                    return Err("宿主机已关闭云端控制".into());
                }
                let raw = params.get("schedule").cloned().unwrap_or(params);
                let payload: UpsertSchedulePayload =
                    serde_json::from_value(raw).map_err(|e| format!("定时任务参数无效：{e}"))?;
                let now = Utc::now();
                let now_iso = now.to_rfc3339();
                let kind = payload.schedule_kind.trim().to_string();
                let (interval_secs, cron_expr, next_run_at) =
                    crate::cron::normalize_schedule_input(
                        &kind,
                        payload.interval_secs,
                        payload.cron_expr.as_deref(),
                        payload.next_run_at.as_deref(),
                        now,
                    )?;
                let mut sched = Schedule {
                    id: payload
                        .id
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                    conversation_id: payload.conversation_id.trim().to_string(),
                    name: payload.name.trim().to_string(),
                    schedule_kind: kind,
                    interval_secs,
                    cron_expr,
                    prompt: payload.prompt.trim().to_string(),
                    enabled: payload.enabled.unwrap_or(true),
                    max_runs: payload.max_runs,
                    run_count: 0,
                    next_run_at,
                    last_run_at: None,
                    expires_at: payload.expires_at,
                    created_at: now_iso.clone(),
                    updated_at: now_iso,
                };
                if sched.conversation_id.is_empty()
                    || sched.name.is_empty()
                    || sched.prompt.is_empty()
                {
                    return Err("定时任务缺少 conversation_id、name 或 prompt".into());
                }
                crate::guardrails::validate_schedule_bounds(&self.store, &mut sched)
                    .map_err(|(_, v)| v["error"].as_str().unwrap_or("参数校验失败").to_string())?;
                let saved = self.store.save_schedule_definition(sched)?;
                Ok(json!({ "schedule": saved }))
            }
            "host_delete_schedule" => {
                if !self.local_policy().cloud_control_enabled {
                    return Err("宿主机已关闭云端控制".into());
                }
                let id = params["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 schedule id")?;
                let deleted = self.store.delete_schedule(id)?;
                Ok(json!({ "deleted": deleted }))
            }
            other => Err(format!("不支持的宿主 RPC 方法：{other}")),
        }
    }
}

async fn verify_legacy_host_claim_remote(
    server_url: &str,
    host_id: &str,
    host_token: &str,
    install_id: uuid::Uuid,
    access_token: &str,
) -> Result<bool, String> {
    let host_uuid = uuid::Uuid::parse_str(host_id.trim())
        .map_err(|_| "旧宿主 host_id 无效".to_string())?;
    let raw_host_token = host_token.trim();
    let raw_access_token = access_token.trim();
    if !raw_host_token.starts_with("chost_") || raw_access_token.is_empty() {
        return Ok(false);
    }
    let _ = HostAuthStore::validate_server_url(server_url)?;
    let base = normalize_server_url(server_url);
    let client = http_client_for_url(&base);
    let resp = client
        .post(format!(
            "{base}/v1/personal-agent/hosts/{host_uuid}/verify-legacy"
        ))
        .bearer_auth(raw_access_token)
        .timeout(Duration::from_secs(8))
        .json(&json!({
            "host_token": raw_host_token,
            "install_id": install_id,
        }))
        .send()
        .await
        .map_err(|e| format!("旧宿主归属校验请求失败：{e}"))?;
    if !resp.status().is_success() {
        return Ok(false);
    }
    let body: Value = resp
        .json()
        .await
        .map_err(|e| format!("旧宿主归属校验响应无效：{e}"))?;
    Ok(body.get("verified").and_then(Value::as_bool) == Some(true)
        && body.get("host_id").and_then(Value::as_str) == Some(&host_uuid.to_string()))
}

async fn acquire_ws_url(
    auth: &mut HostAuthStore,
    callbacks: Option<&dyn HostCallbacks>,
) -> Result<String, String> {
    let client = http_client_for_url(&auth.server_url);
    let (ticket, _hid) = auth.acquire_ticket(&client, callbacks).await?;
    let mut url = HostAuthStore::validate_server_url(&auth.server_url)?;
    let ws_scheme = match url.scheme() {
        "https" | "wss" => "wss",
        _ => "ws",
    };
    let _ = url.set_scheme(ws_scheme);
    let prefix = url.path().trim_end_matches('/');
    url.set_path(&format!("{prefix}/v1/ws"));
    url.set_query(Some(&format!("ticket={ticket}&role=host")));
    Ok(url.to_string())
}

struct CliLogCallbacks;
impl HostCallbacks for CliLogCallbacks {
    fn on_status(&self, online: bool, host_id: Option<String>) {
        println!(
            "[chat-host] 状态={} host_id={}",
            if online { "在线" } else { "离线" },
            host_id.as_deref().unwrap_or("-")
        );
    }
    fn on_local_event(&self, _event: Value) {}
}

const CLI_USAGE: &str = "\
chat-host — 无头宿主机内置 Agent 运行时

用法:
  chat-host [--server <URL>] [--pair <CODE>] [--token <HOST_TOKEN>] [--name <HOST_NAME>] [--no-run]

说明:
  仅运行内置直连模型 API 驱动（builtin_api）与 6 项原生本机工具。
  环境变量: CHAT_SUPERVISOR_API_BASE_URL / CHAT_SUPERVISOR_API_KEY / CHAT_SUPERVISOR_API_MODEL
";

pub fn run_cli() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut server: Option<String> = None;
    let mut pair: Option<String> = None;
    let mut token: Option<String> = None;
    let mut name: Option<String> = None;
    let mut no_run = false;
    let mut pa_account: Option<String> = None;
    let mut pa_local_tools: Option<bool> = None;
    let mut pa_first_harness_local_tools: Option<bool> = None;
    let mut pa_approval_mode: Option<String> = None;
    let mut pa_allow_roots: Vec<String> = Vec::new();
    let mut pa_default_harness: Option<String> = None;
    let mut pa_harnesses: Vec<HarnessTogglePatch> = Vec::new();
    let mut pa_projects: Vec<PersonalAgentProject> = Vec::new();
    let mut pa_home_dir: Option<PathBuf> = None;
    let mut pa_cli_paths: Vec<PathBuf> = Vec::new();
    let mut pa_cli_timeout_secs: Option<u64> = None;
    let mut install_ag_sidecar = false;

    let parse_on_off = |raw: &str, flag: &str| -> bool {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "on" | "yes" => true,
            "0" | "false" | "off" | "no" => false,
            _ => {
                eprintln!("{flag} 需要 on/off 或 true/false，收到：{raw}");
                std::process::exit(1);
            }
        }
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("{CLI_USAGE}");
                return;
            }
            "--acp-host" => {}
            "--no-run" => no_run = true,
            "--server" if i + 1 < args.len() => {
                i += 1;
                server = Some(args[i].clone());
            }
            "--pair" if i + 1 < args.len() => {
                i += 1;
                pair = Some(args[i].clone());
            }
            "--token" if i + 1 < args.len() => {
                i += 1;
                token = Some(args[i].clone());
            }
            "--name" if i + 1 < args.len() => {
                i += 1;
                name = Some(args[i].clone());
            }
            "--pa-account" if i + 1 < args.len() => {
                i += 1;
                pa_account = Some(args[i].clone());
            }
            "--pa-local-tools" if i + 1 < args.len() => {
                i += 1;
                pa_local_tools = Some(parse_on_off(&args[i], "--pa-local-tools"));
            }
            "--pa-first-harness-local-tools" if i + 1 < args.len() => {
                i += 1;
                pa_first_harness_local_tools =
                    Some(parse_on_off(&args[i], "--pa-first-harness-local-tools"));
            }
            "--pa-approval-mode" if i + 1 < args.len() => {
                i += 1;
                pa_approval_mode = Some(args[i].clone());
            }
            "--pa-allow-root" if i + 1 < args.len() => {
                i += 1;
                pa_allow_roots.push(args[i].clone());
            }
            "--pa-default-harness" if i + 1 < args.len() => {
                i += 1;
                pa_default_harness = Some(args[i].clone());
            }
            "--pa-harness" if i + 1 < args.len() => {
                i += 1;
                let Some((hid, state)) = args[i].split_once('=') else {
                    eprintln!("--pa-harness 格式应为 <id>=on|off");
                    std::process::exit(1);
                };
                pa_harnesses.push(HarnessTogglePatch {
                    id: hid.trim().to_string(),
                    enabled: Some(parse_on_off(state, "--pa-harness")),
                    ..Default::default()
                });
            }
            "--pa-project" if i + 1 < args.len() => {
                i += 1;
                match serde_json::from_str::<PersonalAgentProject>(&args[i]) {
                    Ok(p) => pa_projects.push(p),
                    Err(e) => {
                        eprintln!("--pa-project JSON 无效：{e}");
                        std::process::exit(1);
                    }
                }
            }
            "--pa-home-dir" if i + 1 < args.len() => {
                i += 1;
                pa_home_dir = Some(PathBuf::from(&args[i]));
            }
            "--pa-cli-path" if i + 1 < args.len() => {
                i += 1;
                pa_cli_paths.push(PathBuf::from(&args[i]));
            }
            "--pa-cli-timeout-secs" if i + 1 < args.len() => {
                i += 1;
                match args[i].trim().parse::<u64>() {
                    Ok(v) if v >= 1 => pa_cli_timeout_secs = Some(v.clamp(1, 3600)),
                    _ => {
                        eprintln!("--pa-cli-timeout-secs 需要正整数秒数，收到：{}", args[i]);
                        std::process::exit(1);
                    }
                }
            }
            "--install-antigravity-sidecar" => {
                install_ag_sidecar = true;
            }
            other => {
                eprintln!("未知参数：{other}\n\n{CLI_USAGE}");
                std::process::exit(1);
            }
        }
        i += 1;
    }

    let runtime = HostRuntime::with_options(HostRuntimeOptions {
        server_url: server.clone(),
        host_name: name.clone(),
        grace: Duration::from_secs(5),
        desktop_account_scoped: false,
        home_dir_override: pa_home_dir,
        cli_search_paths_override: (!pa_cli_paths.is_empty()).then_some(pa_cli_paths),
        cli_timeout: Duration::from_secs(pa_cli_timeout_secs.unwrap_or(600)),
    });
    runtime.set_callbacks(Arc::new(CliLogCallbacks));

    let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    else {
        eprintln!("无法初始化 Tokio 运行时");
        std::process::exit(1);
    };

    let exit_code = rt.block_on(async move {
        if let (Some(server_url), Some(code)) = (server.as_deref(), pair.as_deref()) {
            match runtime.pair(server_url, code, name.as_deref()).await {
                Ok(st) => println!(
                    "[chat-host] 配对成功：host_id={} server={server_url}",
                    st.host_id.as_deref().unwrap_or("-")
                ),
                Err(e) => {
                    eprintln!("配对失败：{e}");
                    return 1;
                }
            }
        } else if let (Some(server_url), Some(tok)) = (server.as_deref(), token.as_deref()) {
            let store = HostAuthStore {
                server_url: server_url.trim_end_matches('/').into(),
                host_id: None,
                host_token: Some(tok.into()),
                access_token: String::new(),
                refresh_token: None,
                host_name: name.clone(),
                account_user_id: None,
            };
            if let Err(e) = store.save() {
                eprintln!("保存宿主凭据失败：{e}");
                return 1;
            }
            runtime.set_auth(store);
        }

        let has_pa_patch = pa_local_tools.is_some()
            || pa_first_harness_local_tools.is_some()
            || pa_approval_mode.is_some()
            || !pa_allow_roots.is_empty()
            || pa_default_harness.is_some()
            || !pa_harnesses.is_empty()
            || !pa_projects.is_empty();
        if has_pa_patch {
            let Some(acc_id) = pa_account.as_deref() else {
                eprintln!("修改个人 Agent 本机配置时必须提供 --pa-account <USER_ID>");
                return 1;
            };
            let scope = match runtime.resolve_personal_agent_scope(server.as_deref(), Some(acc_id))
            {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("解析个人 Agent 本机作用域失败：{e}");
                    return 1;
                }
            };
            let patch = PersonalAgentLocalSettingsPatch {
                local_tools_enabled: pa_local_tools,
                enable_local_tools_on_first_harness: pa_first_harness_local_tools,
                approval_mode: pa_approval_mode,
                allowed_roots: (!pa_allow_roots.is_empty()).then_some(pa_allow_roots),
                default_harness: pa_default_harness,
                harnesses: (!pa_harnesses.is_empty()).then_some(pa_harnesses),
                projects: (!pa_projects.is_empty()).then_some(pa_projects),
            };
            if let Err(e) = runtime.update_personal_agent_settings(&scope, patch) {
                eprintln!("保存个人 Agent 本机配置失败：{e}");
                return 1;
            }
        }
        if install_ag_sidecar {
            if let Err(e) = runtime.install_antigravity_sidecar(None, None).await {
                eprintln!("安装 Antigravity Sidecar 失败：{e}");
                return 1;
            }
        }
        if no_run {
            return 0;
        }
        let _ = runtime.ensure_sidecar_bridge().await;
        if let Err(e) = runtime.start_embedded() {
            eprintln!("启动宿主失败：{e}");
            return 1;
        }
        runtime.wait_for_connection_exit().await;
        0
    });
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor_engine::{DriverTurnInput, DriverTurnOutput, SupervisorDriver};
    use futures_util::future::BoxFuture;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;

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

    #[tokio::test]
    async fn rpc_config_redacts_api_key_and_enforces_cas() {
        let dir = tempdir().unwrap();
        let rt = HostRuntime::with_data_dir(dir.path().to_path_buf(), Default::default()).unwrap();
        let mut cfg = rt.store.config().unwrap();
        cfg.api_key = "sk-secret-key".into();
        rt.store.set_config(cfg).unwrap();

        let view = rt
            .handle_rpc("host_get_supervisor_config", json!({}))
            .await
            .unwrap();
        assert_eq!(view["driver_kind"], "builtin_api");
        assert_eq!(view["has_api_key"], true);
        assert!(view.get("api_key").is_none());

        let updated = rt
            .handle_rpc(
                "host_set_supervisor_config",
                json!({
                    "expected_version": 1,
                    "patch": { "model": "gpt-5.4", "allow_local_tools": false }
                }),
            )
            .await
            .unwrap();
        assert_eq!(updated["model"], "gpt-5.4");
        assert_eq!(updated["allow_local_tools"], false);
        assert_eq!(updated["config_version"], 2);

        let err = rt
            .handle_rpc(
                "host_set_supervisor_config",
                json!({ "expected_version": 1, "patch": { "model": "stale" } }),
            )
            .await
            .unwrap_err();
        assert!(err.contains("冲突"));
    }

    #[tokio::test]
    async fn local_send_dedupes_on_server_echo() {
        let dir = tempdir().unwrap();
        let rt = HostRuntime::with_data_dir(dir.path().to_path_buf(), Default::default()).unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        rt.engine
            .set_custom_driver(Arc::new(CountingDriver(count.clone())));

        let run_id = rt
            .send_local_supervisor_message("c1", "cid-1", "u1", "Alice", "hello", None, None, vec![])
            .unwrap();
        assert!(!run_id.is_empty());
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(count.load(Ordering::SeqCst), 1);

        let (tx, mut rx) = mpsc::channel(16);
        rt.handle_inbox_message(
            &json!({
                "conversation_id": "c1",
                "message_id": "smsg-1",
                "seq": 10,
                "client_msg_id": "cid-1",
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "hello",
            }),
            &tx,
        )
        .await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
        let ack = rx.recv().await.unwrap();
        assert_eq!(ack["type"], "supervisor_inbox_ack");
        assert_eq!(ack["seq"], 10);
    }

    #[tokio::test]
    async fn local_events_match_desktop_host_bridge_contract() {
        struct RecordingCallbacks(Arc<Mutex<Vec<Value>>>);
        impl HostCallbacks for RecordingCallbacks {
            fn on_status(&self, _online: bool, _host_id: Option<String>) {}
            fn on_local_event(&self, event: Value) {
                self.0.lock().unwrap().push(event);
            }
        }

        let dir = tempdir().unwrap();
        let rt = HostRuntime::with_data_dir(dir.path().to_path_buf(), Default::default()).unwrap();
        let local_events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let remote_events = Arc::new(Mutex::new(Vec::<Value>::new()));
        rt.set_callbacks(Arc::new(RecordingCallbacks(local_events.clone())));
        let remote_clone = remote_events.clone();
        rt.engine.set_bridge(EngineBridge {
            on_remote_activity: Some(Arc::new(move |ev| {
                remote_clone.lock().unwrap().push(ev);
            })),
            ..Default::default()
        });
        let count = Arc::new(AtomicUsize::new(0));
        rt.engine
            .set_custom_driver(Arc::new(CountingDriver(count.clone())));

        let run_id = rt
            .send_local_supervisor_message("c1", "cid-ev-1", "u1", "Alice", "hello", None, None, vec![])
            .unwrap();
        assert!(!run_id.is_empty());
        tokio::time::sleep(Duration::from_millis(80)).await;

        let (tx, _rx) = mpsc::channel(16);
        rt.handle_inbox_message(
            &json!({
                "conversation_id": "c1",
                "message_id": "smsg-ev-1",
                "seq": 42,
                "client_msg_id": "cid-ev-1",
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "hello",
            }),
            &tx,
        )
        .await;

        let local = local_events.lock().unwrap().clone();
        let remote = remote_events.lock().unwrap().clone();

        assert!(
            local.iter().any(|e| e["type"] == "supervisor_step" && e["conversation_id"] == "c1"),
            "desktop local event must emit type=supervisor_step; got: {local:?}"
        );
        assert!(
            remote.iter().any(|e| e["type"] == "supervisor_activity" && e["conversation_id"] == "c1"),
            "remote bridge event must keep type=supervisor_activity; got: {remote:?}"
        );
        assert!(
            local.iter().any(|e| {
                e["type"] == "supervisor_local_reply"
                    && e["conversation_id"] == "c1"
                    && e["content"] == "local-done"
                    && e.get("reply_client_msg_id").and_then(Value::as_str).is_some()
            }),
            "supervisor_local_reply must flatten PendingReply fields at top level; got: {local:?}"
        );
        assert!(
            local.iter().any(|e| {
                e["type"] == "message_id_bound"
                    && e["conversation_id"] == "c1"
                    && e["client_msg_id"] == "cid-ev-1"
                    && e["server_msg_id"] == "smsg-ev-1"
                    && e["server_seq"] == 42
            }),
            "message_id_bound must include server_seq; got: {local:?}"
        );
        assert!(
            local.iter().any(|e| {
                e["type"] == "reply_status_updated"
                    && e["conversation_id"] == "c1"
                    && e["status"] == "ready"
            }),
            "echo binding must emit reply_status_updated; got: {local:?}"
        );
    }

    #[tokio::test]
    async fn handle_frame_rpc_dialects_errors_and_parallel_req_ids() {
        let dir = tempdir().unwrap();
        let rt = HostRuntime::with_data_dir(dir.path().to_path_buf(), Default::default()).unwrap();
        let auth = HostAuthStore {
            server_url: "http://127.0.0.1:3000".into(),
            host_id: Some("host-rpc-1".into()),
            host_token: Some("tok-test".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("TestHost".into()),
            account_user_id: None,
        };
        rt.set_auth(auth.clone());
        let mut cfg = rt.store.config().unwrap();
        cfg.model = "test-model-v1".into();
        cfg.api_key = "sk-local-secret".into();
        rt.store.set_config(cfg).unwrap();

        let (tx, mut rx) = mpsc::channel(32);
        assert!(
            !rt.handle_frame(
                &json!({ "type": "host_ready", "host_id": "host-rpc-1" }).to_string(),
                &auth,
                &tx,
            )
            .await
        );

        let frames = [
            json!({ "type": "rpc_call", "req_id": "c-status", "method": "host_status" }),
            json!({ "type": "rpc_call", "req_id": "c-cfg", "method": "host_get_supervisor_config", "params": null }),
            json!({ "type": "rpc_call", "req_id": "c-summary", "method": "supervisor_summary", "params": {} }),
            json!({ "type": "rpc_req", "req_id": "l-status", "method": "host_status", "params": {} }),
            json!({ "type": "rpc_call", "req_id": "c-unknown", "method": "run_command", "params": {} }),
            json!({ "type": "rpc_req", "req_id": "l-unknown", "method": "no_such_method", "params": {} }),
            json!({ "type": "rpc_call", "req_id": "c-empty-method", "method": "   ", "params": {} }),
            json!({ "type": "rpc_call", "req_id": "c-bad-params", "method": "host_status", "params": ["bad"] }),
        ];
        for f in &frames {
            rt.handle_frame(&f.to_string(), &auth, &tx).await;
        }
        // Missing or blank req_id must be ignored without emitting a reply
        for malformed in [
            json!({ "type": "rpc_call", "method": "host_status", "params": {} }),
            json!({ "type": "rpc_req", "req_id": "   ", "method": "host_status", "params": {} }),
        ] {
            rt.handle_frame(&malformed.to_string(), &auth, &tx).await;
        }

        let mut got = std::collections::HashMap::new();
        for _ in 0..frames.len() {
            let reply = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            got.insert(reply["req_id"].as_str().unwrap().to_string(), reply);
        }
        assert!(tokio::time::timeout(Duration::from_millis(60), rx.recv())
            .await
            .is_err());

        assert_eq!(got["c-status"]["type"], "rpc_result");
        assert_eq!(got["c-status"]["ok"], true);
        assert_eq!(got["c-status"]["data"]["host_id"], "host-rpc-1");
        assert_eq!(got["c-status"]["data"]["status"]["online"], true);

        assert_eq!(got["c-cfg"]["type"], "rpc_result");
        assert_eq!(got["c-cfg"]["ok"], true);
        assert_eq!(got["c-cfg"]["data"]["model"], "test-model-v1");
        assert_eq!(got["c-cfg"]["data"]["has_api_key"], true);
        assert!(got["c-cfg"]["data"].get("api_key").is_none());

        assert_eq!(got["c-summary"]["type"], "rpc_result");
        assert_eq!(got["c-summary"]["ok"], true);
        assert!(got["c-summary"]["data"]["schedules"].is_array());

        assert_eq!(got["l-status"]["type"], "rpc_res");
        assert_eq!(got["l-status"]["ok"], true);
        assert_eq!(got["l-status"]["data"]["host_id"], "host-rpc-1");

        for (id, want_type, want_err) in [
            ("c-unknown", "rpc_result", "不支持"),
            ("l-unknown", "rpc_res", "不支持"),
            ("c-empty-method", "rpc_result", "缺少或无效"),
            ("c-bad-params", "rpc_result", "JSON 对象"),
        ] {
            assert_eq!(got[id]["type"], want_type, "id={id}");
            assert_eq!(got[id]["ok"], false, "id={id}");
            assert!(
                got[id]["error"].as_str().is_some_and(|e| e.contains(want_err)),
                "id={id} reply={}",
                got[id]
            );
        }
    }

    async fn run_pa_local_tool(
        rt: &HostRuntime,
        host_id: &str,
        requester_user_id: &str,
        grants_version: i64,
        executor: &str,
        args: Value,
    ) -> Result<Value, String> {
        let task_id = uuid::Uuid::new_v4().to_string();
        let op_id = uuid::Uuid::new_v4().to_string();
        let _ = rt
            .handle_rpc(
                "pa_op_submit",
                json!({
                    "protocol": "personal_agent_v1",
                    "host_id": host_id,
                    "requester_user_id": requester_user_id,
                    "grants_version": grants_version,
                    "task_id": task_id,
                    "operation_id": op_id,
                    "kind": "create",
                    "task_kind": "local_tool",
                    "executor": executor,
                    "params": args,
                }),
            )
            .await?;
        let wait_budget = if cfg!(windows) {
            Duration::from_secs(30)
        } else {
            Duration::from_secs(10)
        };
        let mut last_status = Value::Null;
        let status = tokio::time::timeout(wait_budget, async {
            loop {
                let s = rt
                    .handle_rpc(
                        "pa_op_status",
                        json!({
                            "protocol": "personal_agent_v1",
                            "host_id": host_id,
                            "requester_user_id": requester_user_id,
                            "grants_version": grants_version,
                            "task_id": task_id,
                            "operation_id": op_id,
                        }),
                    )
                    .await?;
                match s["status"].as_str() {
                    Some("completed") => return Ok(s),
                    Some("failed") => {
                        let code = s["error_code"].as_str().unwrap_or("local_tool_failed");
                        let msg = s["error_message"].as_str().unwrap_or("failed");
                        return Err(format!("{code}: {msg}"));
                    }
                    Some("canceled") => return Err(format!("canceled: {s}")),
                    _ => {
                        last_status = s;
                        tokio::time::sleep(Duration::from_millis(15)).await;
                    }
                }
            }
        })
        .await
        .map_err(|_| {
            format!(
                "pa_op_status timeout after {}s for executor={executor}, last={last_status}",
                wait_budget.as_secs()
            )
        })??;
        Ok(status)
    }

    #[tokio::test]
    async fn personal_agent_grant_cache_isolation_tools_approval_timeout_and_replay() {
        let dir = tempdir().unwrap();
        let data_dir = dir.path().join("host-data");
        let sandbox = dir.path().join("sandbox");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(sandbox.join("note.txt"), "alpha\nbeta\ngamma").unwrap();
        std::fs::write(sandbox.join(".env"), "SECRET=1").unwrap();
        std::fs::write(outside.join("secret.txt"), "nope").unwrap();

        let rt = HostRuntime::with_data_dir(data_dir.clone(), Default::default()).unwrap();
        let auth = HostAuthStore {
            server_url: "http://127.0.0.1:3000".into(),
            host_id: Some("host-pa-1".into()),
            host_token: Some("chost_test_token".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("PAHost".into()),
            account_user_id: Some("owner-a".into()),
        };
        assert!(auth
            .host_hello(vec![], None)["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "personal_agent_v1"));
        rt.set_auth(auth.clone());

        let (tx, mut rx) = mpsc::channel(32);
        rt.handle_frame(
            &json!({ "type": "host_ready", "host_id": "host-pa-1" }).to_string(),
            &auth,
            &tx,
        )
        .await;

        // Legacy rpc_req MUST reject pa_* methods while rpc_call handles them
        rt.handle_frame(
            &json!({
                "type": "rpc_req",
                "req_id": "legacy-pa",
                "method": "pa_get_capabilities",
                "params": {
                    "protocol": "personal_agent_v1",
                    "host_id": "host-pa-1",
                    "requester_user_id": "owner-a",
                    "grants_version": 1
                }
            })
            .to_string(),
            &auth,
            &tx,
        )
        .await;
        let legacy_reply = rx.recv().await.unwrap();
        assert_eq!(legacy_reply["type"], "rpc_res");
        assert_eq!(legacy_reply["ok"], false);

        // Before grant_cache sync -> stale_grants_cache
        let err = rt
            .handle_rpc(
                "pa_get_capabilities",
                json!({
                    "protocol": "personal_agent_v1",
                    "host_id": "host-pa-1",
                    "requester_user_id": "owner-a",
                    "grants_version": 1
                }),
            )
            .await
            .unwrap_err();
        assert!(err.starts_with("stale_grants_cache:"), "{err}");

        // Sync grants v1: owner-a=owner, op-b=operator, viewer-c=viewer
        rt.handle_frame(
            &json!({
                "type": "host_grants_sync",
                "host_id": "host-pa-1",
                "grants_version": 1,
                "ttl_secs": 3600,
                "grants": [
                    { "user_id": "owner-a", "role": "owner" },
                    { "user_id": "op-b", "role": "operator" },
                    { "user_id": "viewer-c", "role": "viewer" }
                ]
            })
            .to_string(),
            &auth,
            &tx,
        )
        .await;

        // Remote supervisor config MUST NOT enable Personal Agent local_tools_enabled
        rt.handle_rpc(
            "host_set_supervisor_config",
            json!({ "patch": { "allow_local_tools": true } }),
        )
        .await
        .unwrap();
        let err = run_pa_local_tool(
            &rt,
            "host-pa-1",
            "owner-a",
            1,
            "list_dir",
            json!({ "path": sandbox.to_string_lossy() }),
        )
        .await
        .unwrap_err();
        assert!(err.starts_with("local_tools_disabled:"), "{err}");

        // Legacy synchronous pa_exec_local_tool path is removed
        let legacy_err = rt
            .handle_rpc(
                "pa_exec_local_tool",
                json!({
                    "protocol": "personal_agent_v1",
                    "host_id": "host-pa-1",
                    "requester_user_id": "owner-a",
                    "grants_version": 1,
                    "tool": "list_dir",
                    "args": { "path": sandbox.to_string_lossy() }
                }),
            )
            .await
            .unwrap_err();
        assert!(legacy_err.contains("不支持"), "{legacy_err}");

        // Viewer is rejected even if spoofing role/trigger_kind/approved/local_tools_enabled
        let err = rt
            .handle_rpc(
                "pa_op_submit",
                json!({
                    "protocol": "personal_agent_v1",
                    "host_id": "host-pa-1",
                    "requester_user_id": "viewer-c",
                    "grants_version": 1,
                    "role": "owner",
                    "trigger_kind": "cron",
                    "local_tools_enabled": true,
                    "approved": true,
                    "task_id": uuid::Uuid::new_v4().to_string(),
                    "operation_id": uuid::Uuid::new_v4().to_string(),
                    "kind": "create",
                    "task_kind": "local_tool",
                    "executor": "list_dir",
                    "params": { "path": sandbox.to_string_lossy() }
                }),
            )
            .await
            .unwrap_err();
        assert!(err.starts_with("unauthorized_host_role:"), "{err}");

        // Locally enable personal agent for owner-a ONLY (op-b remains default OFF!)
        let scope_a = PersonalAgentScope::new("http://127.0.0.1:3000", "host-pa-1", "owner-a").unwrap();
        rt.update_personal_agent_settings(
            &scope_a,
            PersonalAgentLocalSettingsPatch {
                local_tools_enabled: Some(true),
                allowed_roots: Some(vec![sandbox.to_string_lossy().into_owned()]),
                ..Default::default()
            },
        )
        .unwrap();
        // Live update emits pa_capabilities_sync frame over out_tx
        let sync_frame = rx.recv().await.unwrap();
        assert_eq!(sync_frame["type"], "pa_capabilities_sync");
        assert_eq!(sync_frame["account_user_id"], "owner-a");
        assert_eq!(sync_frame["local_tools_enabled"], true);

        // Account isolation: op-b is still disabled locally until explicitly configured for op-b
        let err = run_pa_local_tool(
            &rt,
            "host-pa-1",
            "op-b",
            1,
            "list_dir",
            json!({ "path": sandbox.to_string_lossy() }),
        )
        .await
        .unwrap_err();
        assert!(err.starts_with("local_tools_disabled:"), "{err}");

        // Default approval_mode=auto_read: list_dir & read_file work, write_file & run_command require approval
        let listed = run_pa_local_tool(
            &rt,
            "host-pa-1",
            "owner-a",
            1,
            "list_dir",
            json!({ "path": sandbox.to_string_lossy() }),
        )
        .await
        .unwrap();
        // .env is hidden by sensitive filter, leaving note.txt
        assert_eq!(listed["result"]["count"], 1);
        assert!(listed["result"].get("entries").is_none());
        assert!(listed["latest_event"]["content"]
            .as_str()
            .unwrap()
            .contains("note.txt"));

        let read = run_pa_local_tool(
            &rt,
            "host-pa-1",
            "owner-a",
            1,
            "read_file",
            json!({ "path": sandbox.join("note.txt").to_string_lossy(), "start_line": 2, "end_line": 2 }),
        )
        .await
        .unwrap();
        assert!(read["result"].get("content").is_none());
        assert_eq!(read["latest_event"]["content"], "beta");

        let need_approval = run_pa_local_tool(
            &rt,
            "host-pa-1",
            "owner-a",
            1,
            "write_file",
            json!({ "path": sandbox.join("out.txt").to_string_lossy(), "content": "ok" }),
        )
        .await
        .unwrap_err();
        assert!(need_approval.starts_with("approval_required:"), "{need_approval}");

        // Switch approval_mode=allow_all locally and verify write_file, run_command, boundary, sensitive & timeout
        rt.update_personal_agent_settings(
            &scope_a,
            PersonalAgentLocalSettingsPatch {
                approval_mode: Some("allow_all".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let _ = rx.recv().await;

        // Sensitive .env & host data_dir & outside directory MUST be blocked
        let env_err = run_pa_local_tool(
            &rt,
            "host-pa-1",
            "owner-a",
            1,
            "read_file",
            json!({ "path": sandbox.join(".env").to_string_lossy() }),
        )
        .await
        .unwrap_err();
        assert!(env_err.starts_with("sensitive_path:"), "{env_err}");

        let outside_err = run_pa_local_tool(
            &rt,
            "host-pa-1",
            "owner-a",
            1,
            "read_file",
            json!({ "path": outside.join("secret.txt").to_string_lossy() }),
        )
        .await
        .unwrap_err();
        assert!(outside_err.starts_with("path_outside_authorized_dirs:"), "{outside_err}");

        let escape_dir = dir.path().join("escaped_new_dir");
        let write_escape = run_pa_local_tool(
            &rt,
            "host-pa-1",
            "owner-a",
            1,
            "write_file",
            json!({
                "path": sandbox.join("..").join("escaped_new_dir").join("pwn.txt").to_string_lossy(),
                "content": "nope",
                "create_dirs": true
            }),
        )
        .await
        .unwrap_err();
        assert!(write_escape.starts_with("path_outside_authorized_dirs:"), "{write_escape}");
        assert!(!escape_dir.exists(), "must reject escape BEFORE creating parent dir");

        let wrote = run_pa_local_tool(
            &rt,
            "host-pa-1",
            "owner-a",
            1,
            "write_file",
            json!({ "path": sandbox.join("sub").join("out.txt").to_string_lossy(), "content": "hello-pa" }),
        )
        .await
        .unwrap();
        assert_eq!(wrote["result"]["ok"], true);
        assert_eq!(std::fs::read_to_string(sandbox.join("sub/out.txt")).unwrap(), "hello-pa");

        let cmd_ok = run_pa_local_tool(
            &rt,
            "host-pa-1",
            "owner-a",
            1,
            "run_command",
            json!({ "command": "echo pa_cmd_ok", "cwd": sandbox.to_string_lossy() }),
        )
        .await
        .unwrap();
        assert_eq!(cmd_ok["result"]["exit_code"], 0);
        assert!(cmd_ok["result"].get("stdout").is_none());
        assert!(cmd_ok["latest_event"]["content"]
            .as_str()
            .unwrap()
            .contains("pa_cmd_ok"));

        let slow_cmd = if cfg!(windows) {
            "Start-Sleep -Seconds 15"
        } else {
            "sleep 15"
        };
        let cmd_timeout_err = run_pa_local_tool(
            &rt,
            "host-pa-1",
            "owner-a",
            1,
            "run_command",
            json!({ "command": slow_cmd, "cwd": sandbox.to_string_lossy(), "timeout_secs": 1 }),
        )
        .await
        .unwrap_err();
        assert!(cmd_timeout_err.starts_with("command_timed_out:"), "{cmd_timeout_err}");

        // Revoke op-b at grants_version=2 -> old grants_version=1 replay MUST be rejected!
        rt.handle_frame(
            &json!({
                "type": "host_grants_sync",
                "host_id": "host-pa-1",
                "grants_version": 2,
                "ttl_secs": 3600,
                "grants": [{ "user_id": "owner-a", "role": "owner" }]
            })
            .to_string(),
            &auth,
            &tx,
        )
        .await;
        let replay_err = run_pa_local_tool(
            &rt,
            "host-pa-1",
            "owner-a",
            1,
            "list_dir",
            json!({ "path": sandbox.to_string_lossy() }),
        )
        .await
        .unwrap_err();
        assert!(replay_err.starts_with("stale_request_grants_version:"), "{replay_err}");

        // Switching desktop account clears grant_cache and isolates pairing status
        let acc_b = LocalAccountScope::new("http://127.0.0.1:3000", "other-user").unwrap();
        let st_b = rt.set_active_account(Some(acc_b)).unwrap();
        assert!(!st_b.paired);
        assert!(rt.store.grant_cache_meta().unwrap().is_none());
    }

    #[tokio::test]
    async fn legacy_host_auth_requires_server_proof_and_desktop_vs_cli_boundaries() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let host_id = uuid::Uuid::new_v4().to_string();
        let expected_install = crate::install_id_in(dir.path());
        let expected_host_id = host_id.clone();

        // Lightweight local HTTP mock for POST /v1/personal-agent/hosts/{host_id}/verify-legacy
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let srv_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let expected_host_id = expected_host_id.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let has_owner_jwt = req
                        .lines()
                        .any(|l| l.eq_ignore_ascii_case("authorization: bearer jwt-owner-a"));
                    let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    let body: Value = serde_json::from_str(body_str).unwrap_or(Value::Null);
                    let token_ok = body["host_token"].as_str() == Some("chost_legacy_secret");
                    let inst_ok =
                        body["install_id"].as_str() == Some(&expected_install.to_string());
                    let path_ok = req.starts_with(&format!(
                        "POST /v1/personal-agent/hosts/{expected_host_id}/verify-legacy "
                    ));
                    let (status, payload) = if path_ok && has_owner_jwt && token_ok && inst_ok {
                        (
                            "200 OK",
                            json!({
                                "verified": true,
                                "host_id": expected_host_id,
                                "my_role": "owner"
                            })
                            .to_string(),
                        )
                    } else {
                        (
                            "403 Forbidden",
                            json!({ "error": "legacy_claim_unverified" }).to_string(),
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        // Pre-upgrade legacy host-auth.json without account_user_id
        let legacy_path = dir.path().join("host-auth.json");
        let legacy = HostAuthStore {
            server_url: base.clone(),
            host_id: Some(host_id.clone()),
            host_token: Some("chost_legacy_secret".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("LegacyDesktop".into()),
            account_user_id: None,
        };
        legacy.save_to(&legacy_path).unwrap();

        // Desktop-scoped runtime MUST NOT auto-load host-auth.json before login
        let rt = HostRuntime::with_data_dir(
            dir.path().to_path_buf(),
            HostRuntimeOptions {
                desktop_account_scoped: true,
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();
        rt.set_cloud_control(false).unwrap();
        assert!(!rt.pair_status().paired);
        assert!(rt.pair_status().host_id.is_none());
        assert!(rt.verify_desktop_session_access().is_err());

        // User B cannot claim User A's legacy host-auth.json; file remains untouched on disk
        let acc_b = LocalAccountScope::new(&base, "user-b").unwrap();
        let st_b = rt
            .set_active_account_verified(Some(acc_b.clone()), Some("jwt-user-b"))
            .await
            .unwrap();
        assert!(!st_b.paired);
        assert!(rt.verify_desktop_session_access().is_err());
        let still_legacy = HostAuthStore::load_from(&legacy_path).unwrap();
        assert!(still_legacy.account_user_id.is_none());

        // User B calling unpair() MUST NOT delete unclaimed legacy host-auth.json
        rt.unpair().unwrap();
        assert!(HostAuthStore::load_from(&legacy_path)
            .unwrap()
            .account_user_id
            .is_none());

        // User A without token cannot blindly claim legacy file either
        let acc_a = LocalAccountScope::new(&base, "user-a").unwrap();
        let st_a_notok = rt
            .set_active_account_verified(Some(acc_a.clone()), None)
            .await
            .unwrap();
        assert!(!st_a_notok.paired);

        // User A with valid JWT proves ownership -> migrates & stamps account_user_id
        let st_a = rt
            .set_active_account_verified(Some(acc_a.clone()), Some("jwt-owner-a"))
            .await
            .unwrap();
        assert!(st_a.paired);
        assert_eq!(st_a.host_id.as_deref(), Some(host_id.as_str()));
        assert!(rt.verify_desktop_session_access().is_ok());
        let stamped = HostAuthStore::load_from(&legacy_path).unwrap();
        assert_eq!(stamped.account_user_id.as_deref(), Some("user-a"));

        // Desktop logged-in mode rejects other requesters AND stops session when active user is disabled/revoked
        rt.store
            .set_local_policy(&LocalPolicy {
                cloud_control_enabled: true,
                ..LocalPolicy::default()
            })
            .unwrap();
        let (tx, _rx) = mpsc::channel(8);
        let active_auth = rt.current_auth().unwrap();
        let stop_v1 = rt
            .handle_frame(
                &json!({
                    "type": "host_grants_sync",
                    "host_id": host_id,
                    "grants_version": 1,
                    "ttl_secs": 3600,
                    "grants": [
                        { "user_id": "user-a", "role": "owner" },
                        { "user_id": "user-b", "role": "operator" }
                    ]
                })
                .to_string(),
                &active_auth,
                &tx,
            )
            .await;
        assert!(!stop_v1);
        let other_req_err = rt
            .handle_rpc(
                "pa_get_capabilities",
                json!({
                    "protocol": "personal_agent_v1",
                    "host_id": host_id,
                    "requester_user_id": "user-b",
                    "grants_version": 1
                }),
            )
            .await
            .unwrap_err();
        assert!(other_req_err.starts_with("unauthorized_host_role:"), "{other_req_err}");

        // Server disables user-a -> grants_sync omits user-a -> desktop closes WS and blocks local commands!
        let stop_v2 = rt
            .handle_frame(
                &json!({
                    "type": "host_grants_sync",
                    "host_id": host_id,
                    "grants_version": 2,
                    "ttl_secs": 3600,
                    "grants": [{ "user_id": "user-b", "role": "owner" }]
                })
                .to_string(),
                &active_auth,
                &tx,
            )
            .await;
        assert!(stop_v2, "desktop WS must close when active account is disabled/revoked");
        assert!(rt.verify_desktop_session_access().is_err());
        let local_send_err = rt
            .send_local_supervisor_message(
                "conv-1",
                "cm-1",
                "user-a",
                "User A",
                "still allowed?",
                None,
                None,
                vec![],
            )
            .unwrap_err();
        assert!(
            local_send_err.contains("权限"),
            "disabled user must not fall back to owner: {local_send_err}"
        );

        // Headless CLI mode (desktop_account_scoped = false, active_account = None) maintains distinct per-requester permissions
        let cli_dir = tempfile::tempdir().unwrap();
        let cli_rt = HostRuntime::with_data_dir(
            cli_dir.path().join("host_data"),
            HostRuntimeOptions::default(),
        )
        .unwrap();
        cli_rt.set_cloud_control(false).unwrap();
        let cli_auth = HostAuthStore {
            server_url: base.clone(),
            host_id: Some("cli-host-1".into()),
            host_token: Some("chost_cli_secret".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("HeadlessCLI".into()),
            account_user_id: None,
        };
        cli_rt.set_auth(cli_auth.clone());
        let stop_cli = cli_rt
            .handle_frame(
                &json!({
                    "type": "host_grants_sync",
                    "host_id": "cli-host-1",
                    "grants_version": 1,
                    "ttl_secs": 3600,
                    "grants": [
                        { "user_id": "owner-1", "role": "owner" },
                        { "user_id": "op-2", "role": "operator" }
                    ]
                })
                .to_string(),
                &cli_auth,
                &tx,
            )
            .await;
        assert!(!stop_cli);
        let dir_owner = cli_dir.path().join("owner_ws");
        let dir_op = cli_dir.path().join("op_ws");
        std::fs::create_dir_all(&dir_owner).unwrap();
        std::fs::create_dir_all(&dir_op).unwrap();
        let scope_owner = PersonalAgentScope::new(&base, "cli-host-1", "owner-1").unwrap();
        let scope_op = PersonalAgentScope::new(&base, "cli-host-1", "op-2").unwrap();
        cli_rt
            .update_personal_agent_settings(
                &scope_owner,
                PersonalAgentLocalSettingsPatch {
                    local_tools_enabled: Some(true),
                    approval_mode: Some("allow_all".into()),
                    allowed_roots: Some(vec![dir_owner.to_string_lossy().into_owned()]),
                    ..Default::default()
                },
            )
            .unwrap();
        cli_rt
            .update_personal_agent_settings(
                &scope_op,
                PersonalAgentLocalSettingsPatch {
                    local_tools_enabled: Some(true),
                    approval_mode: Some("ask".into()),
                    allowed_roots: Some(vec![dir_op.to_string_lossy().into_owned()]),
                    ..Default::default()
                },
            )
            .unwrap();
        cli_rt
            .store
            .set_local_policy(&LocalPolicy {
                cloud_control_enabled: true,
                ..LocalPolicy::default()
            })
            .unwrap();
        // Owner can list dir_owner; operator has independent scope (can't read owner's dir, and gets ask approval error)
        let ok_owner = run_pa_local_tool(
            &cli_rt,
            "cli-host-1",
            "owner-1",
            1,
            "list_dir",
            json!({ "path": dir_owner.to_string_lossy() }),
        )
        .await
        .unwrap();
        assert_eq!(ok_owner["verified_role"], "owner");
        let op_caps = cli_rt
            .handle_rpc(
                "pa_get_capabilities",
                json!({
                    "protocol": "personal_agent_v1",
                    "host_id": "cli-host-1",
                    "requester_user_id": "op-2",
                    "grants_version": 1
                }),
            )
            .await
            .unwrap();
        assert_eq!(op_caps["verified_role"], "operator");
        assert_eq!(op_caps["approval_mode"], "ask");
        let op_ask_err = run_pa_local_tool(
            &cli_rt,
            "cli-host-1",
            "op-2",
            1,
            "list_dir",
            json!({ "path": dir_op.to_string_lossy() }),
        )
        .await
        .unwrap_err();
        assert!(op_ask_err.starts_with("approval_required:"), "{op_ask_err}");

        srv_task.abort();
    }

    async fn spawn_mock_models_capture_server(
        models_body: &'static str,
    ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_srv = captured.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let captured_conn = captured_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    captured_conn
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[..n]).to_string());
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{models_body}",
                        models_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://{addr}/v1"), captured, handle)
    }

    #[tokio::test]
    async fn host_set_supervisor_config_clears_api_key_on_base_url_change_and_validates_url() {
        let dir = tempdir().unwrap();
        let rt = HostRuntime::with_data_dir(dir.path().to_path_buf(), Default::default()).unwrap();
        let (mock_url, captured_reqs, srv_handle) =
            spawn_mock_models_capture_server(r#"{"data":[{"id":"local-model"}]}"#).await;

        // Seed initial endpoint + secret key
        let mut init_cfg = rt.store.config().unwrap();
        init_cfg.api_base_url = "https://old.example.com/v1".into();
        init_cfg.api_key = "sk-old-secret".into();
        rt.store.set_config(init_cfg).unwrap();

        // 1. Equivalent canonical URL (trailing slash + uppercase) preserves existing key
        let same_url = rt
            .handle_rpc(
                "host_set_supervisor_config",
                json!({
                    "expected_version": 1,
                    "patch": { "api_base_url": "HTTPS://OLD.EXAMPLE.COM/v1/" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(same_url["has_api_key"], true);
        assert_eq!(same_url["config_version"], 2);

        // 2. Changing api_base_url without api_key clears stored api_key and sends NO Authorization header
        let changed = rt
            .handle_rpc(
                "host_set_supervisor_config",
                json!({
                    "expected_version": 2,
                    "patch": { "api_base_url": mock_url }
                }),
            )
            .await
            .unwrap();
        assert_eq!(changed["has_api_key"], false);
        assert_eq!(changed["config_version"], 3);
        assert!(rt.store.config().unwrap().api_key.is_empty());

        let models_res = rt
            .handle_rpc("host_list_direct_api_models", json!({}))
            .await
            .unwrap();
        assert_eq!(models_res["models"], json!(["local-model"]));
        {
            let reqs = captured_reqs.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            assert!(
                !reqs[0].to_ascii_lowercase().contains("authorization:"),
                "must NOT send Authorization header after base_url changed without api_key: {}",
                reqs[0]
            );
        }

        // 3. Changing api_base_url WITH explicit new api_key stores and sends the new key
        let (mock_url_2, captured_reqs_2, srv_handle_2) =
            spawn_mock_models_capture_server(r#"{"data":[{"id":"new-model"}]}"#).await;
        let with_new_key = rt
            .handle_rpc(
                "host_set_supervisor_config",
                json!({
                    "expected_version": 3,
                    "patch": {
                        "api_base_url": mock_url_2,
                        "api_key": "sk-new-secret"
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(with_new_key["has_api_key"], true);
        assert_eq!(with_new_key["config_version"], 4);

        let models_res_2 = rt
            .handle_rpc("host_list_direct_api_models", json!({}))
            .await
            .unwrap();
        assert_eq!(models_res_2["models"], json!(["new-model"]));
        {
            let reqs = captured_reqs_2.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            assert!(
                reqs[0]
                    .to_ascii_lowercase()
                    .contains("authorization: bearer sk-new-secret"),
                "expected new bearer token: {}",
                reqs[0]
            );
        }

        // 4. Changing api_base_url with explicit replacement key equal to prior key keeps it
        let reentered = rt
            .handle_rpc(
                "host_set_supervisor_config",
                json!({
                    "expected_version": 4,
                    "patch": {
                        "api_base_url": "https://reentered.example.com/v1",
                        "api_key": "sk-new-secret"
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(reentered["has_api_key"], true);
        assert_eq!(reentered["config_version"], 5);

        // 5. Conflicting flags (clear_api_key: true + non-empty api_key) and invalid URLs fail without mutating
        let conflict_flags = rt
            .handle_rpc(
                "host_set_supervisor_config",
                json!({
                    "expected_version": 5,
                    "patch": {
                        "api_key": "sk-abc",
                        "clear_api_key": true
                    }
                }),
            )
            .await
            .unwrap_err();
        assert!(conflict_flags.contains("不能同时指定"), "{conflict_flags}");

        for bad_url in [
            "ftp://example.com/v1",
            "https://user:pass@example.com/v1",
            "http://",
            "http:///v1",
            "not-a-url",
        ] {
            let err = rt
                .handle_rpc(
                    "host_set_supervisor_config",
                    json!({
                        "expected_version": 5,
                        "patch": { "api_base_url": bad_url }
                    }),
                )
                .await
                .unwrap_err();
            assert!(
                err.contains("api_base_url"),
                "bad_url={bad_url}, err={err}"
            );
        }
        assert_eq!(rt.store.config().unwrap().config_version, 5);

        // 6. clear_api_key: true clears api_key
        let cleared = rt
            .handle_rpc(
                "host_set_supervisor_config",
                json!({
                    "expected_version": 5,
                    "patch": { "clear_api_key": true }
                }),
            )
            .await
            .unwrap();
        assert_eq!(cleared["has_api_key"], false);
        assert_eq!(cleared["config_version"], 6);
        assert!(rt.store.config().unwrap().api_key.is_empty());

        srv_handle.abort();
        srv_handle_2.abort();
    }

    #[tokio::test]
    async fn concurrent_host_set_supervisor_config_with_same_expected_version_allows_one_winner() {
        let dir = tempdir().unwrap();
        let rt = HostRuntime::with_data_dir(dir.path().to_path_buf(), Default::default()).unwrap();

        let barrier = Arc::new(tokio::sync::Barrier::new(4));
        let mut futs = Vec::new();
        for idx in 0..4 {
            let rt_clone = rt.clone();
            let b = barrier.clone();
            futs.push(tokio::spawn(async move {
                b.wait().await;
                rt_clone
                    .handle_rpc(
                        "host_set_supervisor_config",
                        json!({
                            "expected_version": 0,
                            "patch": { "model": format!("winner-{idx}") }
                        }),
                    )
                    .await
            }));
        }

        let mut ok_count = 0usize;
        let mut err_count = 0usize;
        for f in futs {
            match f.await.unwrap() {
                Ok(v) => {
                    assert_eq!(v["config_version"], 1);
                    ok_count += 1;
                }
                Err(e) => {
                    assert!(e.contains("冲突"), "unexpected error: {e}");
                    err_count += 1;
                }
            }
        }
        assert_eq!(ok_count, 1);
        assert_eq!(err_count, 3);
        assert_eq!(rt.store.config().unwrap().config_version, 1);
    }

    #[tokio::test]
    async fn h15_slow_account_a_ticket_ws_and_reply_sync_cannot_clobber_account_b_and_cli_token_mode_works() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::Notify;

        struct StatusEvents(Arc<Mutex<Vec<(bool, Option<String>)>>>);
        impl HostCallbacks for StatusEvents {
            fn on_status(&self, online: bool, host_id: Option<String>) {
                self.0.lock().unwrap().push((online, host_id));
            }
            fn on_local_event(&self, _event: Value) {}
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let a_ticket_started = Arc::new(Notify::new());
        let release_a_ticket = Arc::new(Notify::new());
        let ws_hellos = Arc::new(Mutex::new(Vec::<Value>::new()));
        let reply_posts = Arc::new(Mutex::new(Vec::<String>::new()));

        let a_started_srv = a_ticket_started.clone();
        let release_a_srv = release_a_ticket.clone();
        let ws_hellos_srv = ws_hellos.clone();
        let reply_posts_srv = reply_posts.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let a_started = a_started_srv.clone();
                let release_a = release_a_srv.clone();
                let hellos = ws_hellos_srv.clone();
                let posts = reply_posts_srv.clone();
                tokio::spawn(async move {
                    let mut peek_buf = [0u8; 512];
                    let pn = stream.peek(&mut peek_buf).await.unwrap_or(0);
                    let peek_str = String::from_utf8_lossy(&peek_buf[..pn]);
                    if peek_str.starts_with("GET /v1/ws") {
                        let first_line = peek_str.lines().next().unwrap_or("").to_string();
                        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                            return;
                        };
                        let hello_msg = ws.next().await;
                        if let Some(Ok(WsMessage::Text(txt))) = hello_msg {
                            if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                                hellos.lock().unwrap().push(val);
                            }
                        }
                        let hid = if first_line.contains("ticket=ticket-b") {
                            "host-b"
                        } else if first_line.contains("ticket=ticket-cli") {
                            "host-cli-discovered"
                        } else {
                            "host-a"
                        };
                        let _ = ws
                            .send(WsMessage::Text(
                                json!({ "type": "host_ready", "host_id": hid })
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                        while let Some(Ok(msg)) = ws.next().await {
                            if matches!(msg, WsMessage::Close(_)) {
                                break;
                            }
                        }
                        return;
                    }

                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let lower = req.to_ascii_lowercase();
                    if req.starts_with("POST /v1/acp/hosts/ws-ticket ") {
                        let body = if lower.contains("authorization: bearer chost_a") {
                            a_started.notify_one();
                            release_a.notified().await;
                            json!({ "ticket": "ticket-a", "host_id": "host-a" }).to_string()
                        } else if lower.contains("authorization: bearer chost_b") {
                            json!({ "ticket": "ticket-b", "host_id": "host-b" }).to_string()
                        } else {
                            json!({ "ticket": "ticket-cli", "host_id": "host-cli-discovered" })
                                .to_string()
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if req.starts_with("POST /v1/host-runtime/messages ") {
                        posts.lock().unwrap().push(req);
                        let body = json!({ "id": "smsg-posted" }).to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let dir = tempdir().unwrap();
        let rt = HostRuntime::with_data_dir(
            dir.path().to_path_buf(),
            HostRuntimeOptions {
                desktop_account_scoped: true,
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();
        let status_log = Arc::new(Mutex::new(Vec::new()));
        rt.set_callbacks(Arc::new(StatusEvents(status_log.clone())));

        rt.pair_local_for_account(&base, "host-a", "chost_a", Some("HostA"), Some("user-a"))
            .unwrap();
        rt.pair_local_for_account(&base, "host-b", "chost_b", Some("HostB"), Some("user-b"))
            .unwrap();
        rt.set_active_account(None).unwrap();

        // Start Account A (ticket request stalls inside mock server)
        let acc_a = LocalAccountScope::new(&base, "user-a").unwrap();
        rt.set_active_account(Some(acc_a)).unwrap();
        a_ticket_started.notified().await;

        // While A's acquire_ws_url is in flight, switch to Account B
        let acc_b = LocalAccountScope::new(&base, "user-b").unwrap();
        rt.set_active_account(Some(acc_b.clone())).unwrap();

        // Wait for Account B to become online
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let st = rt.status();
                if st.online && st.host_id.as_deref() == Some("host-b") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("Account B should connect cleanly");

        // Now release Account A's slow ticket response -> MUST be discarded by conn_epoch/account_epoch
        release_a_ticket.notify_waiters();
        tokio::time::sleep(Duration::from_millis(150)).await;

        let st_after = rt.status();
        assert!(st_after.online);
        assert_eq!(st_after.host_id.as_deref(), Some("host-b"));
        assert_eq!(rt.active_account().as_ref(), Some(&acc_b));
        assert_eq!(
            rt.current_auth().and_then(|a| a.account_user_id).as_deref(),
            Some("user-b")
        );
        assert!(rt.live_out_tx_clone().is_some());
        // No host-a hello should have been sent, and no offline callback for host-a after host-b came online
        {
            let hellos = ws_hellos.lock().unwrap();
            assert!(
                hellos.iter().all(|h| h["active_account_user_id"] == "user-b"),
                "stale Account A should not connect WS: {hellos:?}"
            );
            let logs = status_log.lock().unwrap();
            let b_online_idx = logs
                .iter()
                .position(|(on, hid)| *on && hid.as_deref() == Some("host-b"))
                .unwrap();
            assert!(
                !logs[b_online_idx + 1..].iter().any(|(on, _)| !*on),
                "stale Account A exit must not emit offline status after B connected: {logs:?}"
            );
        }

        // Stale handle_frame_fenced with old (conn_gen=0, acct_gen=0) cannot mutate B or fire RPC/revocation
        let (stale_tx, mut stale_rx) = mpsc::channel(8);
        let auth_a = HostAuthStore {
            server_url: base.clone(),
            host_id: Some("host-a".into()),
            host_token: Some("chost_a".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("HostA".into()),
            account_user_id: Some("user-a".into()),
        };
        assert!(
            rt.handle_frame_fenced(
                &json!({ "type": "host_revoked", "reason": "stale_a" }).to_string(),
                &auth_a,
                &stale_tx,
                &stale_tx,
                Some((0, 0)),
                None,
            )
            .await
        );
        assert!(rt.status().online);
        assert_eq!(rt.status().host_id.as_deref(), Some("host-b"));
        assert!(!rt.store.is_account_revoked(&base, "host-b", "user-b").unwrap());

        assert!(
            rt.handle_frame_fenced(
                &json!({ "type": "rpc_call", "req_id": "stale-rpc", "method": "host_status", "params": {} }).to_string(),
                &auth_a,
                &stale_tx,
                &stale_tx,
                Some((0, 0)),
                None,
            )
            .await
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(stale_rx.try_recv().is_err());

        // Stale sync_pending_reply_fenced cannot post or emit when conn_fence is stale
        let pending = PendingReply {
            id: "pr-stale".into(),
            conversation_id: "conv-1".into(),
            source_client_msg_id: "cm-1".into(),
            reply_to_server_msg_id: Some("sm-1".into()),
            reply_client_msg_id: "rcm-1".into(),
            content: "stale reply".into(),
            attachment_path: None,
            attachment_name: None,
            attachment_mime: None,
            status: "ready".into(),
            error_text: None,
            attempts: 0,
            created_at: Utc::now().to_rfc3339(),
            updated_at: Utc::now().to_rfc3339(),
        };
        rt.store.insert_pending_reply(&pending).unwrap();
        rt.sync_pending_reply_fenced(pending.clone(), Some((0, 0)))
            .await;
        assert!(reply_posts.lock().unwrap().is_empty());
        assert_eq!(
            rt.store
                .list_pending_replies_by_status(Some("ready"))
                .unwrap()
                .len(),
            1
        );

        rt.shutdown_all().await;

        // Headless CLI `--token` mode (`host_id: None` before acquire_ws_url -> populated on connect)
        let cli_dir = tempdir().unwrap();
        let cli_rt = HostRuntime::with_data_dir(
            cli_dir.path().to_path_buf(),
            HostRuntimeOptions::default(),
        )
        .unwrap();
        cli_rt.set_auth(HostAuthStore {
            server_url: base.clone(),
            host_id: None,
            host_token: Some("chost_cli".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("CliTokenHost".into()),
            account_user_id: None,
        });
        cli_rt.start_embedded().unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let st = cli_rt.status();
                if st.online && st.host_id.as_deref() == Some("host-cli-discovered") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("CLI --token mode should discover host_id and go online");
        assert_eq!(
            cli_rt.current_auth().and_then(|a| a.host_id).as_deref(),
            Some("host-cli-discovered")
        );
        cli_rt.shutdown_all().await;
        srv.abort();
    }

    #[tokio::test]
    async fn m22_persistent_revocation_blocks_switch_back_and_restart_until_reauthorized() {
        let dir = tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let server_url = "https://chat.example.com";

        let rt = HostRuntime::with_data_dir(
            data_dir.clone(),
            HostRuntimeOptions {
                desktop_account_scoped: true,
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();
        rt.set_cloud_control(false).unwrap();

        let acc_a = LocalAccountScope::new(server_url, "user-a").unwrap();
        let acc_b = LocalAccountScope::new(server_url, "user-b").unwrap();

        rt.pair_local_for_account(server_url, "host-a", "chost_a", Some("HostA"), Some("user-a"))
            .unwrap();
        rt.pair_local_for_account(server_url, "host-b", "chost_b", Some("HostB"), Some("user-b"))
            .unwrap();
        rt.set_active_account(Some(acc_a.clone())).unwrap();
        assert!(rt.verify_desktop_session_access().is_ok());

        // Revoke via host_revoked frame
        let (tx, _rx) = mpsc::channel(8);
        let auth_a = rt.current_auth().unwrap();
        assert!(
            rt.handle_frame(
                &json!({ "type": "host_revoked", "reason": "admin_revoked" }).to_string(),
                &auth_a,
                &tx,
            )
            .await
        );
        assert!(rt.verify_desktop_session_access().is_err());
        let send_err = rt
            .send_local_supervisor_message(
                "conv-1",
                "cmsg-1",
                "user-a",
                "User A",
                "blocked?",
                None,
                None,
                vec![],
            )
            .unwrap_err();
        assert!(send_err.contains("权限"), "{send_err}");

        // Switch A -> B -> A: B still works, switching back to A still rejects (never clears revocation)!
        rt.set_active_account(Some(acc_b.clone())).unwrap();
        assert!(rt.verify_desktop_session_access().is_ok());
        rt.set_active_account(Some(acc_a.clone())).unwrap();
        assert!(rt.verify_desktop_session_access().is_err());
        assert!(rt
            .send_local_supervisor_message(
                "conv-1",
                "cmsg-2",
                "user-a",
                "User A",
                "still blocked?",
                None,
                None,
                vec![],
            )
            .is_err());

        // Reopen HostRuntime on same data_dir (desktop restart) -> A is STILL blocked!
        rt.shutdown_all().await;
        let weak_store = Arc::downgrade(&rt.store);
        drop(rt);
        tokio::time::timeout(Duration::from_secs(2), async {
            while weak_store.strong_count() > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let rt2 = HostRuntime::with_data_dir(
            data_dir.clone(),
            HostRuntimeOptions {
                desktop_account_scoped: true,
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();
        rt2.set_cloud_control(false).unwrap();
        rt2.set_active_account(Some(acc_a.clone())).unwrap();
        assert!(rt2.verify_desktop_session_access().is_err());
        assert!(rt2
            .send_local_supervisor_message(
                "conv-1",
                "cmsg-3",
                "user-a",
                "User A",
                "blocked after restart?",
                None,
                None,
                vec![],
            )
            .is_err());

        // Fresh host_grants_sync granting owner clears revocation and restores access
        let auth_a2 = rt2.current_auth().unwrap();
        assert!(
            !rt2
                .handle_frame(
                    &json!({
                        "type": "host_grants_sync",
                        "host_id": "host-a",
                        "grants_version": 5,
                        "ttl_secs": 3600,
                        "grants": [{ "user_id": "user-a", "role": "owner" }]
                    })
                    .to_string(),
                    &auth_a2,
                    &tx,
                )
                .await
        );
        assert!(rt2.verify_desktop_session_access().is_ok());

        // Test host_grants_sync denial persists across A -> B -> A as well
        assert!(
            rt2.handle_frame(
                &json!({
                    "type": "host_grants_sync",
                    "host_id": "host-a",
                    "grants_version": 6,
                    "ttl_secs": 3600,
                    "grants": [{ "user_id": "user-b", "role": "owner" }]
                })
                .to_string(),
                &auth_a2,
                &tx,
            )
            .await
        );
        rt2.set_active_account(Some(acc_b)).unwrap();
        rt2.set_active_account(Some(acc_a.clone())).unwrap();
        assert!(rt2.verify_desktop_session_access().is_err());

        // Fresh pairing also clears revocation
        rt2.pair_local_for_account(
            server_url,
            "host-a",
            "chost_a_new",
            Some("HostA"),
            Some("user-a"),
        )
        .unwrap();
        assert!(rt2.verify_desktop_session_access().is_ok());
        rt2.shutdown_all().await;
    }

    #[tokio::test]
    async fn h15_post_flush_pa_outbox_and_connection_exit_cannot_clobber_account_b() {
        use crate::pa_executor::PaOutboxEvent;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = tempdir().unwrap();
        let server_url = "https://chat.example.com";
        let rt = HostRuntime::with_data_dir(
            dir.path().to_path_buf(),
            HostRuntimeOptions {
                desktop_account_scoped: true,
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();
        rt.set_cloud_control(false).unwrap();

        let acc_a = LocalAccountScope::new(server_url, "user-a").unwrap();
        let acc_b = LocalAccountScope::new(server_url, "user-b").unwrap();
        rt.pair_local_for_account(server_url, "host-a", "chost_a", Some("HostA"), Some("user-a"))
            .unwrap();
        rt.pair_local_for_account(server_url, "host-b", "chost_b", Some("HostB"), Some("user-b"))
            .unwrap();
        rt.set_active_account(Some(acc_a.clone())).unwrap();
        let auth_a = rt.current_auth().unwrap();

        // Prepare a capacity-1 mpsc channel pre-filled with 1 dummy frame so `flush_pa_outbox().await`
        // suspends mid-send until we drain it after switching to Account B.
        let (tx_a, mut rx_a) = mpsc::channel::<Value>(1);
        tx_a.send(json!({ "type": "filler" })).await.unwrap();
        {
            let _guard = rt.account_transition_lock.lock().unwrap();
            *rt.live_out_tx.lock().unwrap() = Some(tx_a.clone());
        }

        // Insert a pending outbox event for Account A so `flush_pa_outbox().await` attempts `out_tx.send(frame)`.
        let scope_a = PersonalAgentScope::new(server_url, "host-a", "user-a").unwrap();
        let op_req = json!({ "task_id": "t-flush-1", "executor": "read_file" });
        let op_hash = crate::pa_executor::compute_pa_request_hash(&op_req);
        rt.store
            .pa_submit_operation(
                &scope_a,
                "op-flush-1",
                "t-flush-1",
                "create",
                "local_tool",
                "read_file",
                &op_hash,
                &op_req.to_string(),
                None,
                None,
                None,
                false,
            )
            .unwrap();
        let ev = PaOutboxEvent {
            event_id: "pa:op-flush-1:final".into(),
            server_url: scope_a.server_url.clone(),
            host_id: "host-a".into(),
            account_user_id: "user-a".into(),
            task_id: "t-flush-1".into(),
            operation_id: "op-flush-1".into(),
            kind: "completed".into(),
            native_session_id: None,
            native_turn_id: None,
            summary: "done".into(),
            content: "done".into(),
            artifacts_json: "[]".into(),
            payload_json: "{}".into(),
            occurred_at: Utc::now().to_rfc3339(),
            acked_at: None,
            attempts: 0,
            last_sent_at: None,
            created_at: Utc::now().to_rfc3339(),
        };
        rt.store
            .pa_finish_operation_with_event(
                &scope_a,
                "op-flush-1",
                "completed",
                Some("done"),
                None,
                None,
                None,
                &ev,
            )
            .unwrap();

        let conn_gen_a = rt.conn_epoch.load(Ordering::SeqCst);
        let acct_gen_a = rt.account_epoch.load(Ordering::SeqCst);
        let rt_rev = rt.clone();
        let auth_a_clone = auth_a.clone();
        let tx_a_clone = tx_a.clone();
        let revoked_task = tokio::spawn(async move {
            rt_rev
                .handle_frame_fenced(
                    &json!({ "type": "host_revoked", "reason": "stale_a_after_flush" })
                        .to_string(),
                    &auth_a_clone,
                    &tx_a_clone,
                    &tx_a_clone,
                    Some((conn_gen_a, acct_gen_a)),
                    None,
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(40)).await;

        // Switch to Account B while A's `host_revoked` is suspended inside `flush_pa_outbox().await`
        rt.set_active_account(Some(acc_b.clone())).unwrap();
        let auth_b = rt.current_auth().unwrap();
        let (tx_b, _rx_b) = mpsc::channel::<Value>(16);
        rt.sidecar_bridge().ensure_started().await.unwrap();
        assert!(rt.sidecar_bridge().runtime_snapshot().bridge_running);
        assert!(
            !rt.handle_frame(
                &json!({ "type": "host_ready", "host_id": "host-b" }).to_string(),
                &auth_b,
                &tx_b,
            )
            .await
        );
        assert!(
            !rt.handle_frame(
                &json!({
                    "type": "host_grants_sync",
                    "host_id": "host-b",
                    "grants_version": 1,
                    "ttl_secs": 3600,
                    "grants": [{ "user_id": "user-b", "role": "owner" }]
                })
                .to_string(),
                &auth_b,
                &tx_b,
            )
            .await
        );

        // Unblock A's `flush_pa_outbox().await`
        let _ = rx_a.recv().await;
        assert!(revoked_task.await.unwrap());

        // Account B's sidecar_bridge, grant_cache, status, online, and live_out_tx MUST remain intact
        assert!(rt.sidecar_bridge().runtime_snapshot().bridge_running);
        assert_eq!(
            rt.store.grant_cache_meta().unwrap().map(|m| m.host_id),
            Some("host-b".to_string())
        );
        let st_b = rt.status();
        assert!(st_b.online);
        assert_eq!(st_b.host_id.as_deref(), Some("host-b"));
        assert!(st_b.last_error.is_none(), "got last_error: {:?}", st_b.last_error);
        assert!(rt.live_out_tx_clone().is_some());

        // Now also test stale `host_grants_sync` (!still_allowed) post-`flush_pa_outbox().await`
        rt.set_active_account(Some(acc_a.clone())).unwrap();
        let (tx_a2, mut rx_a2) = mpsc::channel::<Value>(1);
        tx_a2.send(json!({ "type": "filler" })).await.unwrap();
        {
            let _guard = rt.account_transition_lock.lock().unwrap();
            *rt.live_out_tx.lock().unwrap() = Some(tx_a2.clone());
        }
        let op_req2 = json!({ "task_id": "t-flush-2", "executor": "read_file" });
        let op_hash2 = crate::pa_executor::compute_pa_request_hash(&op_req2);
        rt.store
            .pa_submit_operation(
                &scope_a,
                "op-flush-2",
                "t-flush-2",
                "create",
                "local_tool",
                "read_file",
                &op_hash2,
                &op_req2.to_string(),
                None,
                None,
                None,
                false,
            )
            .unwrap();
        let conn_gen_a2 = rt.conn_epoch.load(Ordering::SeqCst);
        let acct_gen_a2 = rt.account_epoch.load(Ordering::SeqCst);
        let rt_sync = rt.clone();
        let auth_a_clone2 = auth_a.clone();
        let tx_a2_clone = tx_a2.clone();
        let grants_task = tokio::spawn(async move {
            rt_sync
                .handle_frame_fenced(
                    &json!({
                        "type": "host_grants_sync",
                        "host_id": "host-a",
                        "grants_version": 9,
                        "ttl_secs": 3600,
                        "grants": []
                    })
                    .to_string(),
                    &auth_a_clone2,
                    &tx_a2_clone,
                    &tx_a2_clone,
                    Some((conn_gen_a2, acct_gen_a2)),
                    None,
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(40)).await;

        rt.set_active_account(Some(acc_b.clone())).unwrap();
        assert!(
            !rt.handle_frame(
                &json!({ "type": "host_ready", "host_id": "host-b" }).to_string(),
                &auth_b,
                &tx_b,
            )
            .await
        );
        let _ = rx_a2.recv().await;
        assert!(grants_task.await.unwrap());
        let st_b2 = rt.status();
        assert!(st_b2.online);
        assert!(st_b2.last_error.is_none(), "got last_error: {:?}", st_b2.last_error);

        // Also test `connection_loop` exit cleanup when Account B starts while A's WS is shutting down
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_base = format!("http://{}", ws_listener.local_addr().unwrap());
        let a_ws_connected = Arc::new(tokio::sync::Notify::new());
        let a_ws_connected_srv = a_ws_connected.clone();
        let ws_srv = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = ws_listener.accept().await else {
                    break;
                };
                let notify_a = a_ws_connected_srv.clone();
                tokio::spawn(async move {
                    let mut peek_buf = [0u8; 512];
                    let pn = stream.peek(&mut peek_buf).await.unwrap_or(0);
                    let peek_str = String::from_utf8_lossy(&peek_buf[..pn]);
                    if peek_str.starts_with("GET /v1/ws") {
                        let is_a = peek_str.contains("ticket=t-a");
                        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                            return;
                        };
                        let _ = ws.next().await;
                        let hid = if is_a { "host-ws-a" } else { "host-ws-b" };
                        let _ = ws
                            .send(WsMessage::Text(
                                json!({ "type": "host_ready", "host_id": hid })
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                        if is_a {
                            notify_a.notify_one();
                        }
                        while let Some(Ok(msg)) = ws.next().await {
                            if matches!(msg, WsMessage::Close(_)) {
                                break;
                            }
                        }
                        return;
                    }
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    let body = if req.contains("authorization: bearer chost_ws_a") {
                        json!({ "ticket": "t-a", "host_id": "host-ws-a" }).to_string()
                    } else {
                        json!({ "ticket": "t-b", "host_id": "host-ws-b" }).to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir2 = tempdir().unwrap();
        let rt_ws = HostRuntime::with_data_dir(
            dir2.path().to_path_buf(),
            HostRuntimeOptions {
                desktop_account_scoped: true,
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();
        let ws_acc_a = LocalAccountScope::new(&ws_base, "user-a").unwrap();
        let ws_acc_b = LocalAccountScope::new(&ws_base, "user-b").unwrap();
        rt_ws
            .pair_local_for_account(&ws_base, "host-ws-a", "chost_ws_a", None, Some("user-a"))
            .unwrap();
        rt_ws
            .pair_local_for_account(&ws_base, "host-ws-b", "chost_ws_b", None, Some("user-b"))
            .unwrap();
        rt_ws.set_active_account(Some(ws_acc_a)).unwrap();
        a_ws_connected.notified().await;
        tokio::time::timeout(Duration::from_secs(3), async {
            while !rt_ws.status().online {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        // Rapid switch to B while A's connection_loop exits run_connection
        rt_ws.set_active_account(Some(ws_acc_b)).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let st = rt_ws.status();
                if st.online && st.host_id.as_deref() == Some("host-ws-b") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(rt_ws.status().online);
        assert_eq!(rt_ws.status().host_id.as_deref(), Some("host-ws-b"));
        assert!(rt_ws.live_out_tx_clone().is_some());

        ws_srv.abort();
        rt_ws.shutdown_all().await;
        rt.shutdown_all().await;
    }

    #[tokio::test]
    async fn h16_inbox_ack_decoupled_from_full_out_tx_and_stop_rx_aborts_promptly() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = tempdir().unwrap();
        let rt = HostRuntime::with_data_dir(dir.path().to_path_buf(), Default::default()).unwrap();
        let auth = HostAuthStore {
            server_url: "http://127.0.0.1:3000".into(),
            host_id: Some("host-h16".into()),
            host_token: Some("chost_h16".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("H16Host".into()),
            account_user_id: None,
        };
        rt.set_auth(auth.clone());

        // 1. Direct handle_frame_fenced test with full out_tx (cap 256/256): ACK goes via ack_tx without deadlock.
        let (full_out_tx, mut full_out_rx) = mpsc::channel::<Value>(256);
        for idx in 0..256 {
            full_out_tx
                .try_send(json!({ "type": "filler", "idx": idx }))
                .unwrap();
        }
        let (ack_tx, mut ack_rx) = mpsc::channel::<Value>(256);
        let (_stop_tx, stop_rx) = watch::channel(false);

        let should_stop = tokio::time::timeout(
            Duration::from_secs(1),
            rt.handle_frame_fenced(
                &json!({
                    "type": "supervisor_inbox_msg",
                    "conversation_id": "conv-h16",
                    "message_id": "smsg-h16-1",
                    "seq": 7,
                    "client_msg_id": "cmsg-h16-1",
                    "sender_id": "u1",
                    "sender_name": "Alice",
                    "content": "ping"
                })
                .to_string(),
                &auth,
                &full_out_tx,
                &ack_tx,
                None,
                Some(stop_rx.clone()),
            ),
        )
        .await
        .expect("handle_frame_fenced must not deadlock when out_tx is 256/256");
        assert!(!should_stop);

        let ack = tokio::time::timeout(Duration::from_secs(1), ack_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ack["type"], "supervisor_inbox_ack");
        assert_eq!(ack["conversation_id"], "conv-h16");
        assert_eq!(ack["seq"], 7);
        while full_out_rx.try_recv().is_ok() {}

        // 2. When ack_tx is also full, stop_rx aborts send_inbox_ack immediately.
        let (full_ack_tx, _full_ack_rx) = mpsc::channel::<Value>(1);
        full_ack_tx.try_send(json!({ "type": "ack-filler" })).unwrap();
        let (stop_tx2, stop_rx2) = watch::channel(false);
        let rt_clone = rt.clone();
        let auth_clone = auth.clone();
        let blocked_ack_task = tokio::spawn(async move {
            rt_clone
                .handle_frame_fenced(
                    &json!({
                        "type": "supervisor_inbox_msg",
                        "conversation_id": "conv-h16",
                        "message_id": "smsg-h16-2",
                        "seq": 8,
                        "client_msg_id": "cmsg-h16-2",
                        "sender_id": "u1",
                        "sender_name": "Alice",
                        "content": "ping2"
                    })
                    .to_string(),
                    &auth_clone,
                    &full_out_tx,
                    &full_ack_tx,
                    None,
                    Some(stop_rx2),
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        stop_tx2.send(true).unwrap();
        let aborted = tokio::time::timeout(Duration::from_secs(1), blocked_ack_task)
            .await
            .expect("stop_rx must abort blocked ack_tx send")
            .unwrap();
        assert!(!aborted);

        // 3. End-to-end connection_loop: pre-fill live_out_tx to 256/256, receive supervisor_inbox_msg,
        // verify ACK is prioritized and delivered to WS server, and stop_ws_only exits promptly.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let ws_ready_notify = Arc::new(tokio::sync::Notify::new());
        let trigger_inbox = Arc::new(tokio::sync::Notify::new());
        let ack_received = Arc::new(Mutex::new(None::<Value>));
        let ack_notify = Arc::new(tokio::sync::Notify::new());

        let ws_ready_srv = ws_ready_notify.clone();
        let trigger_inbox_srv = trigger_inbox.clone();
        let ack_received_srv = ack_received.clone();
        let ack_notify_srv = ack_notify.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let ws_ready_srv = ws_ready_srv.clone();
                let trigger_inbox_srv = trigger_inbox_srv.clone();
                let ack_received_srv = ack_received_srv.clone();
                let ack_notify_srv = ack_notify_srv.clone();
                tokio::spawn(async move {
                    let mut peek_buf = [0u8; 512];
                    let pn = stream.peek(&mut peek_buf).await.unwrap_or(0);
                    let peek_str = String::from_utf8_lossy(&peek_buf[..pn]);
                    if peek_str.starts_with("GET /v1/ws") {
                        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                            return;
                        };
                        let _ = ws.next().await;
                        let _ = ws
                            .send(WsMessage::Text(
                                json!({ "type": "host_ready", "host_id": "host-ws-h16" })
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                        ws_ready_srv.notify_one();
                        trigger_inbox_srv.notified().await;
                        let _ = ws
                            .send(WsMessage::Text(
                                json!({
                                    "type": "supervisor_inbox_msg",
                                    "conversation_id": "conv-ws-h16",
                                    "message_id": "smsg-ws-1",
                                    "seq": 99,
                                    "client_msg_id": "cmsg-ws-1",
                                    "sender_id": "u1",
                                    "sender_name": "Alice",
                                    "content": "hello-ws"
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        while let Some(Ok(msg)) = ws.next().await {
                            match msg {
                                WsMessage::Text(txt) => {
                                    if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                        if v["type"] == "supervisor_inbox_ack" {
                                            *ack_received_srv.lock().unwrap() = Some(v);
                                            ack_notify_srv.notify_one();
                                        }
                                    }
                                }
                                WsMessage::Close(_) => break,
                                _ => {}
                            }
                        }
                        return;
                    }
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let body = json!({ "ticket": "ticket-h16", "host_id": "host-ws-h16" }).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir2 = tempdir().unwrap();
        let rt_ws = HostRuntime::with_data_dir(dir2.path().to_path_buf(), Default::default()).unwrap();
        rt_ws
            .pair_local(&base, "host-ws-h16", "chost_ws_h16", Some("H16WS"))
            .unwrap();
        ws_ready_notify.notified().await;
        tokio::time::timeout(Duration::from_secs(3), async {
            while !rt_ws.status().online {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let live_out = rt_ws.live_out_tx_clone().expect("live_out_tx must exist");
        for i in 0..256 {
            let _ = live_out.try_send(json!({ "type": "noise", "i": i }));
        }
        trigger_inbox.notify_one();

        tokio::time::timeout(Duration::from_secs(3), ack_notify.notified())
            .await
            .expect("WS server must receive supervisor_inbox_ack promptly");
        let got_ack = ack_received.lock().unwrap().clone().unwrap();
        assert_eq!(got_ack["conversation_id"], "conv-ws-h16");
        assert_eq!(got_ack["seq"], 99);

        rt_ws.stop_ws_only();
        tokio::time::timeout(Duration::from_secs(2), rt_ws.wait_for_connection_exit())
            .await
            .expect("connection_loop must stop promptly on stop_ws_only");

        srv.abort();
        rt_ws.shutdown_all().await;
        rt.shutdown_all().await;
    }

    #[tokio::test]
    async fn m27_reply_attachment_failure_never_drops_attachment_or_double_sends() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = tempdir().unwrap();
        let att_path = dir.path().join("report.txt");
        std::fs::write(&att_path, b"attachment-bytes").unwrap();

        let files_mode = Arc::new(AtomicUsize::new(0)); // 0 => 500, 1 => 200 {}, 2 => 200 {"id":"att-123"}
        let msg_calls = Arc::new(AtomicUsize::new(0));
        let last_msg_body = Arc::new(Mutex::new(None::<Value>));
        let slow_msg = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let files_mode_srv = files_mode.clone();
        let msg_calls_srv = msg_calls.clone();
        let last_msg_body_srv = last_msg_body.clone();
        let slow_msg_srv = slow_msg.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let files_mode = files_mode_srv.clone();
                let msg_calls = msg_calls_srv.clone();
                let last_msg_body = last_msg_body_srv.clone();
                let slow_msg = slow_msg_srv.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    loop {
                        let n = stream.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(hdr_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let hdrs = String::from_utf8_lossy(&buf[..hdr_end]);
                            let content_len: usize = hdrs
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            if buf.len() >= hdr_end + 4 + content_len {
                                break;
                            }
                        }
                    }
                    let req = String::from_utf8_lossy(&buf).to_string();
                    if req.starts_with("POST /v1/host-runtime/files ") {
                        let mode = files_mode.load(Ordering::SeqCst);
                        let (status, body) = match mode {
                            0 => ("500 Internal Server Error", r#"{"error":"boom"}"#.to_string()),
                            1 => ("200 OK", r#"{}"#.to_string()),
                            _ => ("200 OK", r#"{"id":"att-123"}"#.to_string()),
                        };
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if req.starts_with("POST /v1/host-runtime/messages ") {
                        if slow_msg.load(Ordering::SeqCst) {
                            tokio::time::sleep(Duration::from_millis(80)).await;
                        }
                        msg_calls.fetch_add(1, Ordering::SeqCst);
                        let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("{}");
                        if let Ok(v) = serde_json::from_str::<Value>(body_str) {
                            *last_msg_body.lock().unwrap() = Some(v);
                        }
                        let body = json!({ "id": "smsg-m27-1" }).to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let rt = HostRuntime::with_data_dir(dir.path().to_path_buf(), Default::default()).unwrap();
        rt.set_auth(HostAuthStore {
            server_url: base.clone(),
            host_id: Some("host-m27".into()),
            host_token: Some("chost_m27".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("M27Host".into()),
            account_user_id: None,
        });

        let reply = PendingReply {
            id: "pr-m27-1".into(),
            conversation_id: "conv-m27".into(),
            source_client_msg_id: "cm-m27".into(),
            reply_to_server_msg_id: Some("sm-m27".into()),
            reply_client_msg_id: "rcm-m27".into(),
            content: "here is report".into(),
            attachment_path: Some(att_path.to_string_lossy().into_owned()),
            attachment_name: Some("report.txt".into()),
            attachment_mime: Some("text/plain".into()),
            status: "ready".into(),
            error_text: None,
            attempts: 0,
            created_at: Utc::now().to_rfc3339(),
            updated_at: Utc::now().to_rfc3339(),
        };
        rt.store.insert_pending_reply(&reply).unwrap();

        // /files returns 500 -> /messages NOT called, status stays "ready"
        rt.sync_pending_reply(reply.clone()).await;
        assert_eq!(msg_calls.load(Ordering::SeqCst), 0);
        let ready = rt.store.list_pending_replies_by_status(Some("ready")).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].attempts, 1);

        // /files returns 200 {} (missing id) -> /messages NOT called, status stays "ready"
        files_mode.store(1, Ordering::SeqCst);
        rt.sync_pending_reply(ready[0].clone()).await;
        assert_eq!(msg_calls.load(Ordering::SeqCst), 0);
        let ready2 = rt.store.list_pending_replies_by_status(Some("ready")).unwrap();
        assert_eq!(ready2.len(), 1);
        assert_eq!(ready2[0].attempts, 2);

        // /files returns 200 {"id":"att-123"} -> concurrent syncs only send once with attachment_id!
        files_mode.store(2, Ordering::SeqCst);
        slow_msg.store(true, Ordering::SeqCst);
        let r_a = rt.clone();
        let r_b = rt.clone();
        let rep_a = ready2[0].clone();
        let rep_b = ready2[0].clone();
        let ((), ()) = tokio::join!(
            r_a.sync_pending_reply(rep_a),
            r_b.sync_pending_reply(rep_b)
        );
        assert_eq!(msg_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            last_msg_body.lock().unwrap().as_ref().unwrap()["attachment_id"],
            "att-123"
        );
        assert!(rt
            .store
            .list_pending_replies_by_status(Some("ready"))
            .unwrap()
            .is_empty());

        // Missing local attachment -> marked "local_only", /messages NOT called
        let missing_reply = PendingReply {
            id: "pr-m27-missing".into(),
            conversation_id: "conv-m27".into(),
            source_client_msg_id: "cm-m27-2".into(),
            reply_to_server_msg_id: Some("sm-m27-2".into()),
            reply_client_msg_id: "rcm-m27-2".into(),
            content: "missing file".into(),
            attachment_path: Some(dir.path().join("does-not-exist.txt").to_string_lossy().into_owned()),
            attachment_name: Some("does-not-exist.txt".into()),
            attachment_mime: Some("text/plain".into()),
            status: "ready".into(),
            error_text: None,
            attempts: 0,
            created_at: Utc::now().to_rfc3339(),
            updated_at: Utc::now().to_rfc3339(),
        };
        rt.store.insert_pending_reply(&missing_reply).unwrap();
        rt.sync_pending_reply(missing_reply).await;
        assert_eq!(msg_calls.load(Ordering::SeqCst), 1);
        let local_only = rt
            .store
            .list_pending_replies_by_status(Some("local_only"))
            .unwrap();
        assert_eq!(local_only.len(), 1);
        assert_eq!(local_only[0].id, "pr-m27-missing");

        srv.abort();
        rt.shutdown_all().await;
    }

    #[test]
    fn l14_pa_session_locks_evicts_dropped_keys() {
        let dir = tempdir().unwrap();
        let rt = HostRuntime::with_data_dir(dir.path().to_path_buf(), Default::default()).unwrap();

        let l1 = rt.acquire_pa_session_mutex("sess-1");
        let l2 = rt.acquire_pa_session_mutex("sess-2");
        assert_eq!(rt.pa_session_locks.lock().unwrap().len(), 2);

        let l2_again = rt.acquire_pa_session_mutex("sess-2");
        assert!(Arc::ptr_eq(&l2, &l2_again));
        drop(l2_again);

        drop(l1);
        let _l3 = rt.acquire_pa_session_mutex("sess-3");
        let map = rt.pa_session_locks.lock().unwrap();
        assert!(!map.contains_key("sess-1"));
        assert!(map.contains_key("sess-2"));
        assert!(map.contains_key("sess-3"));
        assert_eq!(map.len(), 2);
    }

    #[tokio::test]
    async fn m28_runtime_pair_uses_data_dir_install_id_and_matches_host_hello() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let custom_dir = tempdir().unwrap();
        let other_dir = tempdir().unwrap();
        let expected_install = crate::install_id_in(custom_dir.path());
        let other_install = crate::install_id_in(other_dir.path());
        assert_ne!(expected_install, other_install);

        let global_auth_path = crate::host_data_dir().join("host-auth.json");
        let global_auth_before = std::fs::read(&global_auth_path).ok();

        let pair_payload = Arc::new(Mutex::new(None::<Value>));
        let hello_payload = Arc::new(Mutex::new(None::<Value>));
        let hello_notify = Arc::new(tokio::sync::Notify::new());

        let pair_payload_srv = pair_payload.clone();
        let hello_payload_srv = hello_payload.clone();
        let hello_notify_srv = hello_notify.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let pair_payload_srv = pair_payload_srv.clone();
                let hello_payload_srv = hello_payload_srv.clone();
                let hello_notify_srv = hello_notify_srv.clone();
                tokio::spawn(async move {
                    let mut peek_buf = [0u8; 512];
                    let pn = stream.peek(&mut peek_buf).await.unwrap_or(0);
                    let peek_str = String::from_utf8_lossy(&peek_buf[..pn]);
                    if peek_str.starts_with("GET /v1/ws") {
                        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                            return;
                        };
                        if let Some(Ok(WsMessage::Text(txt))) = ws.next().await {
                            *hello_payload_srv.lock().unwrap() = serde_json::from_str(&txt).ok();
                            hello_notify_srv.notify_one();
                        }
                        let _ = ws
                            .send(WsMessage::Text(
                                json!({ "type": "host_ready", "host_id": "host-m28-rt" })
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                        while let Some(Ok(msg)) = ws.next().await {
                            if matches!(msg, WsMessage::Close(_)) {
                                break;
                            }
                        }
                        return;
                    }

                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    loop {
                        let n = stream.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(hdr_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let hdrs = String::from_utf8_lossy(&buf[..hdr_end]);
                            let content_len: usize = hdrs
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            if buf.len() >= hdr_end + 4 + content_len {
                                break;
                            }
                        }
                    }
                    let req = String::from_utf8_lossy(&buf);
                    if req.starts_with("POST /v1/acp/hosts/pair ") {
                        let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("{}");
                        *pair_payload_srv.lock().unwrap() = serde_json::from_str(body_str).ok();
                        let resp_body = json!({
                            "host_id": "host-m28-rt",
                            "host_token": "chost_m28_rt",
                            "access_token": "acc-m28-rt",
                            "refresh_token": "ref-m28-rt",
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                            resp_body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if req.starts_with("POST /v1/acp/hosts/ws-ticket ") {
                        let resp_body = json!({
                            "ticket": "ticket-m28-rt",
                            "host_id": "host-m28-rt",
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                            resp_body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let rt = HostRuntime::with_data_dir(custom_dir.path().to_path_buf(), Default::default())
            .unwrap();
        let st = rt.pair(&base, "PAIR-M28", Some("CustomRtHost")).await.unwrap();
        assert!(st.paired);
        assert_eq!(st.host_id.as_deref(), Some("host-m28-rt"));

        let sent_pair = pair_payload.lock().unwrap().clone().unwrap();
        assert_eq!(sent_pair["install_id"], expected_install.to_string());
        assert_ne!(sent_pair["install_id"], other_install.to_string());
        assert_ne!(
            sent_pair["install_id"],
            crate::install_id().to_string(),
            "custom data_dir pairing install_id must be distinct from global host_data_dir()"
        );

        let custom_auth_path = custom_dir.path().join("host-auth.json");
        assert!(custom_auth_path.exists());
        let loaded = HostAuthStore::load_from(&custom_auth_path).unwrap();
        assert_eq!(loaded.host_id.as_deref(), Some("host-m28-rt"));
        assert_eq!(loaded.host_token.as_deref(), Some("chost_m28_rt"));
        assert_eq!(std::fs::read(&global_auth_path).ok(), global_auth_before);

        rt.start_embedded().unwrap();
        tokio::time::timeout(Duration::from_secs(3), hello_notify.notified())
            .await
            .expect("connection_loop should send host_hello");
        let hello = hello_payload.lock().unwrap().clone().unwrap();
        assert_eq!(hello["type"], "host_hello");
        assert_eq!(hello["install_id"], expected_install.to_string());
        assert_eq!(hello["install_id"], sent_pair["install_id"]);

        srv.abort();
        rt.shutdown_all().await;
    }

    #[tokio::test]
    async fn l12_startup_and_background_loop_clean_staged_attachments() {
        let dir = tempdir().unwrap();
        let data_dir = dir.path().join("host-data");
        let work_dir = dir.path().join("workspace");
        std::fs::create_dir_all(&work_dir).unwrap();

        let op_done = uuid::Uuid::new_v4().hyphenated().to_string();
        let staged_done = work_dir
            .join(crate::pa_attachments::STAGING_ROOT_DIR_NAME)
            .join(uuid::Uuid::parse_str(&op_done).unwrap().simple().to_string());
        std::fs::create_dir_all(&staged_done).unwrap();
        std::fs::write(staged_done.join("old.png"), b"old").unwrap();

        {
            let store = HostStore::open(&data_dir).unwrap();
            let scope =
                PersonalAgentScope::new("https://chat.example.com", "host-l12", "user-l12")
                    .unwrap();
            store
                .update_personal_agent_settings(
                    &scope,
                    PersonalAgentLocalSettingsPatch {
                        allowed_roots: Some(vec![work_dir.to_string_lossy().into_owned()]),
                        ..Default::default()
                    },
                )
                .unwrap();
            store
                .pa_record_staged_dir(&op_done, &crate::dirs::clean_path_str(&staged_done))
                .unwrap();
        }

        // Startup cleanup in HostRuntime::with_data_dir removes terminal/orphan staged attachments.
        let rt = HostRuntime::with_data_dir(data_dir, Default::default()).unwrap();
        assert!(!staged_done.exists());
        assert!(!work_dir
            .join(crate::pa_attachments::STAGING_ROOT_DIR_NAME)
            .exists());

        // Background loop starts (spawning schedule + hourly cleanup tasks) and exits cleanly on shutdown.
        rt.ensure_background_loop();
        assert!(rt.bg_started.lock().unwrap().is_some());
        rt.shutdown_all().await;
        assert!(rt.bg_started.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn m33_remote_host_upsert_schedule_partial_payload_preserves_stats_and_tick_advances() {
        let dir = tempdir().unwrap();
        let rt = HostRuntime::with_data_dir(dir.path().to_path_buf(), Default::default()).unwrap();

        // 1. Remote RPC create with partial payload (omitting id, run_count, last_run_at, next_run_at, created_at, updated_at, enabled)
        let created_res = rt
            .handle_rpc(
                "host_upsert_schedule",
                json!({
                    "conversation_id": "conv-m33",
                    "name": "Morning Check",
                    "schedule_kind": "interval",
                    "interval_secs": 120,
                    "prompt": "check system health"
                }),
            )
            .await
            .unwrap();
        let created: Schedule = serde_json::from_value(created_res["schedule"].clone()).unwrap();
        assert_eq!(created.conversation_id, "conv-m33");
        assert_eq!(created.name, "Morning Check");
        assert_eq!(created.schedule_kind, "interval");
        assert_eq!(created.interval_secs, Some(120));
        assert!(created.enabled);
        assert_eq!(created.run_count, 0);
        assert_eq!(created.last_run_at, None);
        assert!(!created.next_run_at.is_empty());
        let original_created_at = created.created_at.clone();

        // 2. Make schedule due and run tick_due_schedules -> advances run_count to 1 and sets last_run_at
        let mut due_sched = created.clone();
        due_sched.next_run_at = (Utc::now() - chrono::Duration::minutes(1)).to_rfc3339();
        rt.store.upsert_schedule(due_sched).unwrap();
        let fired = rt.engine.tick_due_schedules();
        assert_eq!(fired, 1);

        let after_tick = rt.store.list_schedules(Some("conv-m33")).unwrap();
        assert_eq!(after_tick.len(), 1);
        assert_eq!(after_tick[0].run_count, 1);
        let ticked_last_run = after_tick[0].last_run_at.clone().expect("last_run_at set");

        // 3. Partial remote edit payload (omitting run_count/last_run_at/next_run_at/created_at/updated_at/enabled)
        //    must preserve run_count=1, last_run_at, and created_at.
        let edited_res = rt
            .handle_rpc(
                "host_upsert_schedule",
                json!({
                    "id": created.id,
                    "conversation_id": "conv-m33",
                    "name": "Morning Check v2",
                    "schedule_kind": "cron",
                    "cron_expr": "*/15 * * * *",
                    "prompt": "check system health and disk",
                    "max_runs": 50
                }),
            )
            .await
            .unwrap();
        let edited: Schedule = serde_json::from_value(edited_res["schedule"].clone()).unwrap();
        assert_eq!(edited.id, created.id);
        assert_eq!(edited.name, "Morning Check v2");
        assert_eq!(edited.schedule_kind, "cron");
        assert_eq!(edited.interval_secs, None);
        assert_eq!(edited.cron_expr.as_deref(), Some("*/15 * * * *"));
        assert_eq!(edited.prompt, "check system health and disk");
        assert_eq!(edited.max_runs, Some(50));
        assert!(edited.enabled);
        assert_eq!(edited.run_count, 1);
        assert_eq!(edited.last_run_at.as_deref(), Some(ticked_last_run.as_str()));
        assert_eq!(edited.created_at, original_created_at);

        // 4. Even if a client sends stale run_count=0 / last_run_at=null, stats stay preserved
        let stale_res = rt
            .handle_rpc(
                "host_upsert_schedule",
                json!({
                    "schedule": {
                        "id": created.id,
                        "conversation_id": "conv-m33",
                        "name": "Morning Check v3",
                        "schedule_kind": "interval",
                        "interval_secs": 300,
                        "prompt": "check v3",
                        "enabled": false,
                        "run_count": 0,
                        "last_run_at": null,
                        "created_at": "1999-01-01T00:00:00Z"
                    }
                }),
            )
            .await
            .unwrap();
        let stale: Schedule = serde_json::from_value(stale_res["schedule"].clone()).unwrap();
        assert_eq!(stale.name, "Morning Check v3");
        assert!(!stale.enabled);
        assert_eq!(stale.run_count, 1);
        assert_eq!(stale.last_run_at.as_deref(), Some(ticked_last_run.as_str()));
        assert_eq!(stale.created_at, original_created_at);

        // 5. Validation errors are surfaced cleanly
        assert!(rt
            .handle_rpc(
                "host_upsert_schedule",
                json!({
                    "conversation_id": "conv-m33",
                    "name": "Bad Interval",
                    "schedule_kind": "interval",
                    "interval_secs": 5,
                    "prompt": "too frequent"
                }),
            )
            .await
            .is_err());
        assert!(rt
            .handle_rpc(
                "host_upsert_schedule",
                json!({
                    "conversation_id": "conv-m33",
                    "name": "Bad Cron",
                    "schedule_kind": "cron",
                    "cron_expr": "not a cron",
                    "prompt": "bad cron"
                }),
            )
            .await
            .is_err());

        rt.shutdown_all().await;
    }
}
