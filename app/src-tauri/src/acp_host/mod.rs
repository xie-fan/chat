//! Slim Tauri desktop IPC layer for the embedded Built-in Host Agent (`crates/host-runtime`).

use base64::Engine as _;
use host_runtime::auth::HostCallbacks;
use host_runtime::chrono::Utc;
use host_runtime::daemon::{HostRuntime, HostRuntimeOptions, PairStatus};
use host_runtime::llm_provider::DirectApiModelsResult;
use host_runtime::personal_agent::{
    normalize_server_url, LocalAccountScope, PersonalAgentLocalSettingsPatch,
};
use host_runtime::store::{
    LocalPolicy, PendingReply, QuotedMessagePreview, Schedule, StagedAttachment,
    SupervisorConfigCasResult, SupervisorLocalConfig,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock,
};
use tauri::{AppHandle, Emitter, Manager, State};
use uuid::Uuid;

pub fn maybe_run_cli() -> bool {
    host_runtime::maybe_run_acp_host_cli()
}

#[derive(Serialize)]
pub struct LocalPolicyView {
    pub allow_all_local: bool,
    pub cloud_control_enabled: bool,
    pub approved_count: usize,
}

impl LocalPolicyView {
    fn from_policy(p: LocalPolicy) -> Self {
        Self {
            allow_all_local: p.allow_all_local,
            cloud_control_enabled: p.cloud_control_enabled,
            approved_count: 0,
        }
    }
}

struct TauriHostCallbacks {
    app: AppHandle,
}

impl HostCallbacks for TauriHostCallbacks {
    fn on_status(&self, online: bool, host_id: Option<String>) {
        let _ = self.app.emit(
            "host:event",
            json!({
                "type": "host_status",
                "online": online,
                "host_id": host_id,
            }),
        );
    }

    fn on_local_event(&self, event: Value) {
        let _ = self.app.emit("host:event", event);
    }
}

#[derive(Default)]
struct AccountSwitchState {
    session_seq: u64,
    target: Option<LocalAccountScope>,
}

pub struct AcpHostState {
    runtime: OnceLock<HostRuntime>,
    callbacks_installed: Mutex<bool>,
    account_switch_state: Mutex<AccountSwitchState>,
    embedded_started: AtomicBool,
    stopped_explicitly: AtomicBool,
    was_embedded_before_update: AtomicBool,
    was_sidecar_before_update: AtomicBool,
}

impl AcpHostState {
    pub fn new() -> Self {
        Self {
            runtime: OnceLock::new(),
            callbacks_installed: Mutex::new(false),
            account_switch_state: Mutex::new(AccountSwitchState::default()),
            embedded_started: AtomicBool::new(false),
            stopped_explicitly: AtomicBool::new(false),
            was_embedded_before_update: AtomicBool::new(false),
            was_sidecar_before_update: AtomicBool::new(false),
        }
    }

    pub fn begin_account_switch(&self, next_target: Option<LocalAccountScope>) -> u64 {
        let mut state = self.account_switch_state.lock().unwrap();
        if state.target != next_target {
            state.session_seq += 1;
            state.target = next_target;
        }
        state.session_seq
    }

    pub fn is_account_switch_current(
        &self,
        expected_seq: u64,
        expected_scope: &Option<LocalAccountScope>,
    ) -> bool {
        let state = self.account_switch_state.lock().unwrap();
        state.session_seq == expected_seq && state.target == *expected_scope
    }

    fn rt(&self) -> &HostRuntime {
        self.runtime.get_or_init(|| {
            HostRuntime::with_options(HostRuntimeOptions {
                desktop_account_scoped: true,
                ..HostRuntimeOptions::default()
            })
        })
    }

    pub fn bind_app(&self, app: &AppHandle) -> &HostRuntime {
        let rt = self.rt();
        let mut installed = self.callbacks_installed.lock().unwrap();
        if !*installed {
            rt.set_callbacks(Arc::new(TauriHostCallbacks { app: app.clone() }));
            *installed = true;
        }
        // 防御性兜底：即便未来有人从非 Tokio 线程误调 bind_app，也切入 Tauri 的 Tokio runtime，
        // 避免 `ensure_background_loop` 内部 `tokio::spawn` panic 跨 FFI 边界导致进程 abort。
        if tokio::runtime::Handle::try_current().is_ok() {
            rt.ensure_background_loop();
        } else {
            let tauri::async_runtime::RuntimeHandle::Tokio(handle) =
                tauri::async_runtime::handle();
            let _guard = handle.enter();
            rt.ensure_background_loop();
        }
        rt
    }

    pub async fn shutdown_async(&self) {
        if let Some(rt) = self.runtime.get() {
            let rt = rt.clone();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(3), rt.shutdown_all()).await;
        }
    }

    pub fn shutdown_sync(&self) {
        if let Some(rt) = self.runtime.get() {
            let rt = rt.clone();
            tauri::async_runtime::block_on(async move {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(3), rt.shutdown_all())
                    .await;
            });
        }
    }

    #[allow(dead_code)]
    pub fn shutdown_for_update(&self) {
        let Some(rt) = self.runtime.get() else {
            self.was_embedded_before_update.store(false, Ordering::SeqCst);
            self.was_sidecar_before_update.store(false, Ordering::SeqCst);
            return;
        };
        let st = rt.status();
        let sidecar_running = rt.sidecar_bridge().runtime_snapshot().bridge_running;
        let was_embedded = self.embedded_started.load(Ordering::SeqCst)
            || (!self.stopped_explicitly.load(Ordering::SeqCst)
                && (st.online || st.paired || sidecar_running));
        self.was_embedded_before_update
            .store(was_embedded, Ordering::SeqCst);
        self.was_sidecar_before_update
            .store(sidecar_running, Ordering::SeqCst);

        rt.stop_ws_only();
        rt.cancel_active_pa_ops(
            host_runtime::pa_executor::PaCancelScopeFilter::All,
            "应用正在更新",
        );
        rt.sidecar_bridge().stop();
    }

    #[allow(dead_code)]
    pub fn recover_after_failed_update(&self, app: &AppHandle) {
        let should_recover = self.was_embedded_before_update.swap(false, Ordering::SeqCst);
        let should_recover_sidecar = self.was_sidecar_before_update.swap(false, Ordering::SeqCst);
        if !should_recover && !should_recover_sidecar {
            return;
        }
        if self.runtime.get().is_none() {
            return;
        }
        let rt = self.bind_app(app).clone();
        self.recover_runtime(rt, should_recover, should_recover_sidecar);
    }

    #[allow(dead_code)]
    fn recover_runtime(
        &self,
        rt: HostRuntime,
        should_recover: bool,
        should_recover_sidecar: bool,
    ) {
        if should_recover {
            self.stopped_explicitly.store(false, Ordering::SeqCst);
            self.embedded_started.store(true, Ordering::SeqCst);
            let start = || {
                if rt.current_auth().is_some() {
                    let _ = rt.start_embedded();
                } else {
                    rt.ensure_background_loop();
                }
            };
            if tokio::runtime::Handle::try_current().is_ok() {
                start();
            } else {
                let tauri::async_runtime::RuntimeHandle::Tokio(handle) =
                    tauri::async_runtime::handle();
                let _guard = handle.enter();
                start();
            }
        }
        if should_recover_sidecar {
            let rt_sidecar = rt.clone();
            if tokio::runtime::Handle::try_current().is_ok() {
                tokio::spawn(async move {
                    let _ = rt_sidecar.ensure_sidecar_bridge().await;
                });
            } else {
                tauri::async_runtime::spawn(async move {
                    let _ = rt_sidecar.ensure_sidecar_bridge().await;
                });
            }
        }
    }

    pub async fn set_active_account_verified(
        &self,
        app: &AppHandle,
        account: Option<(&str, &str)>,
        access_token: Option<&str>,
    ) -> Result<PairStatus, String> {
        let scope = match account {
            Some((server_url, user_id)) => Some(LocalAccountScope::new(server_url, user_id)?),
            None => None,
        };
        let my_seq = self.begin_account_switch(scope.clone());
        if scope.is_none() && self.runtime.get().is_none() {
            return Ok(PairStatus::default());
        }
        let resolved_token = match &scope {
            Some(acc) => {
                resolve_desktop_access_token(app, &acc.server_url, &acc.user_id, access_token)
                    .await
            }
            None => None,
        };
        if !self.is_account_switch_current(my_seq, &scope) {
            return Err("当前账号已切换".into());
        }
        let status = self
            .bind_app(app)
            .set_active_account_verified(scope.clone(), resolved_token.as_deref())
            .await?;
        if scope.is_none() {
            self.embedded_started.store(false, Ordering::SeqCst);
            self.stopped_explicitly.store(false, Ordering::SeqCst);
        } else if status.paired {
            self.stopped_explicitly.store(false, Ordering::SeqCst);
            self.embedded_started.store(true, Ordering::SeqCst);
        }
        Ok(status)
    }

    pub(crate) fn runtime_if_initialized(&self) -> Option<HostRuntime> {
        self.runtime.get().cloned()
    }

    pub fn clear_active_account(&self) {
        self.begin_account_switch(None);
        self.embedded_started.store(false, Ordering::SeqCst);
        self.stopped_explicitly.store(false, Ordering::SeqCst);
        if let Some(rt) = self.runtime.get() {
            let _ = rt.set_active_account(None);
        }
    }

    pub fn current_paired_host_id(&self, server_url: &str, user_id: &str) -> Option<Uuid> {
        let rt = self.runtime.get()?;
        let active = rt.active_account()?;
        let norm_server = normalize_server_url(server_url);
        if active.server_url != norm_server || active.user_id != user_id.trim() {
            return None;
        }
        let auth = rt.current_auth()?;
        if !auth.paired() || normalize_server_url(&auth.server_url) != norm_server {
            return None;
        }
        if let Some(ref auth_uid) = auth.account_user_id {
            if auth_uid != &active.user_id {
                return None;
            }
        }
        auth.host_id
            .as_deref()
            .and_then(|s| Uuid::parse_str(s.trim()).ok())
    }
}

async fn resolve_desktop_access_token(
    app: &AppHandle,
    server_url: &str,
    user_id: &str,
    provided: Option<&str>,
) -> Option<String> {
    let direct = provided
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    #[cfg(target_os = "windows")]
    {
        if direct.is_some() {
            return direct;
        }
        let norm = normalize_server_url(server_url);
        match app.try_state::<crate::native_core::Core>() {
            Some(core) => core.access_token_for(&norm, user_id).await,
            None => None,
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (app, server_url, user_id);
        direct
    }
}

fn binding_http_client(server_url: &str) -> Result<reqwest::Client, String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10));
    if url::Url::parse(server_url.trim())
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| matches!(h, "localhost" | "127.0.0.1" | "::1" | "[::1]"))
        })
        .unwrap_or(false)
    {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|e| format!("初始化网络客户端失败：{e}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BindMachineError {
    message: String,
    binding_invalidated: bool,
}

impl BindMachineError {
    fn recoverable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            binding_invalidated: false,
        }
    }

    fn invalidated(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            binding_invalidated: true,
        }
    }
}

async fn bind_machine_on_server(
    rt: &HostRuntime,
    install_id: Uuid,
    account: &crate::local_mcp::Account,
    machine_id: Uuid,
    access_token: &str,
) -> Result<(Uuid, Value), BindMachineError> {
    let access_token = access_token.trim();
    if access_token.is_empty() {
        return Err(BindMachineError::recoverable("缺少当前登录用户凭据"));
    }
    rt.verify_desktop_session_access()
        .map_err(BindMachineError::recoverable)?;
    let auth = rt
        .current_auth()
        .filter(|a| a.paired())
        .ok_or_else(|| BindMachineError::recoverable("宿主机尚未配对，无法绑定机器通知身份"))?;
    let host_id_str = auth
        .host_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BindMachineError::recoverable("宿主机缺少 host_id"))?;
    let host_id = Uuid::parse_str(host_id_str)
        .map_err(|_| BindMachineError::recoverable("宿主机 host_id 格式无效"))?;
    let host_token = auth
        .host_token
        .as_deref()
        .map(str::trim)
        .filter(|s| s.starts_with("chost_"))
        .ok_or_else(|| BindMachineError::recoverable("宿主机缺少有效配对凭据"))?;
    let server_url = normalize_server_url(&account.server_url);
    if normalize_server_url(&auth.server_url) != server_url {
        return Err(BindMachineError::recoverable(
            "当前已配对宿主的服务器与登录账号不一致",
        ));
    }
    let expected_uid = account.user_id.to_string();
    if let Some(active) = rt.active_account() {
        if active.user_id != expected_uid || active.server_url != server_url {
            return Err(BindMachineError::recoverable(
                "当前宿主机登录账号与机器通知账号不一致",
            ));
        }
    }
    if let Some(ref auth_uid) = auth.account_user_id {
        if auth_uid != &expected_uid {
            return Err(BindMachineError::recoverable(
                "当前已配对宿主的归属账号与登录账号不一致",
            ));
        }
    }

    let client = binding_http_client(&server_url).map_err(BindMachineError::recoverable)?;
    let resp = client
        .put(format!("{server_url}/v1/personal-agent/hosts/{host_id}/binding"))
        .bearer_auth(access_token)
        .json(&json!({
            "machine_id": machine_id,
            "host_token": host_token,
            "install_id": install_id,
        }))
        .send()
        .await
        .map_err(|e| BindMachineError::recoverable(format!("绑定宿主请求失败：{e}")))?;
    let status = resp.status();
    let body: Value = resp
        .json()
        .await
        .unwrap_or_else(|_| json!({ "error": format!("服务端返回状态 {status}") }));
    if !status.is_success() {
        let msg = body["error"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("宿主归属绑定被服务端拒绝");
        let formatted = format!("{msg} ({status})");
        if matches!(status.as_u16(), 403 | 404) {
            return Err(BindMachineError::invalidated(formatted));
        }
        return Err(BindMachineError::recoverable(formatted));
    }
    Ok((host_id, body))
}

async fn unbind_machine_on_server(
    server_url: &str,
    host_id: Uuid,
    access_token: &str,
) -> Result<(), String> {
    let access_token = access_token.trim();
    if access_token.is_empty() {
        return Err("缺少当前登录用户凭据，无法解绑通知身份".into());
    }
    let server_url = normalize_server_url(server_url);
    let client = binding_http_client(&server_url)?;
    let resp = client
        .delete(format!("{server_url}/v1/personal-agent/hosts/{host_id}/binding"))
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(|e| format!("解绑宿主请求失败：{e}"))?;
    if !resp.status().is_success() && resp.status().as_u16() != 404 {
        return Err(format!("解绑宿主失败 ({})", resp.status()));
    }
    Ok(())
}

#[tauri::command]
pub async fn acp_host_pair_status(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<PairStatus, String> {
    Ok(state.bind_app(&app).pair_status())
}

#[tauri::command]
pub async fn acp_host_pair_local(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    server_url: String,
    host_id: String,
    host_token: String,
    access_token: Option<String>,
    host_name: Option<String>,
    account_user_id: Option<String>,
) -> Result<PairStatus, String> {
    let _ = access_token;
    let status = state.bind_app(&app).pair_local_for_account(
        &server_url,
        &host_id,
        &host_token,
        host_name.as_deref(),
        account_user_id.as_deref(),
    )?;
    state.stopped_explicitly.store(false, Ordering::SeqCst);
    state.embedded_started.store(true, Ordering::SeqCst);
    Ok(status)
}

#[tauri::command]
pub async fn acp_host_unpair_local(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<PairStatus, String> {
    let rt = state.bind_app(&app);
    let old_scope = rt.resolve_personal_agent_scope(None, None).ok();
    let old_host_id = rt
        .status()
        .host_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s).ok());
    rt.unpair()?;
    state.embedded_started.store(false, Ordering::SeqCst);
    state.stopped_explicitly.store(false, Ordering::SeqCst);
    if let Some(mcp) = app.try_state::<crate::local_mcp::McpService>() {
        let _ = mcp.clear_host_id_for_active(old_host_id);
    }
    if let Some(scope) = old_scope {
        let _ = rt.clear_discovered_projects(&scope);
    }
    Ok(rt.pair_status())
}

#[tauri::command]
pub async fn host_set_active_account(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    server_url: Option<String>,
    account_user_id: Option<String>,
    access_token: Option<String>,
) -> Result<PairStatus, String> {
    match (
        server_url.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        account_user_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        (Some(url), Some(uid)) => {
            state
                .set_active_account_verified(&app, Some((url, uid)), access_token.as_deref())
                .await
        }
        (None, None) => {
            state
                .set_active_account_verified(&app, None, None)
                .await
        }
        _ => Err("server_url 和 account_user_id 必须同时提供或同时为空".into()),
    }
}

async fn build_desktop_pa_settings_payload(
    rt: &HostRuntime,
    scope: &host_runtime::personal_agent::PersonalAgentScope,
    settings: &host_runtime::personal_agent::PersonalAgentLocalSettings,
    binding_valid: bool,
    extra_blocked_dirs: Vec<std::path::PathBuf>,
    rediscover: bool,
) -> Value {
    let mut payload = settings.capabilities_payload(&scope.host_id, &scope.account_user_id);
    rt.enrich_pa_capabilities(settings, &mut payload);
    let any_harness_enabled = settings.harnesses.iter().any(|h| h.enabled);
    let discovery_active = binding_valid && any_harness_enabled;
    let discovered_projects = if binding_valid {
        let rt_clone = rt.clone();
        let scope_clone = scope.clone();
        let settings_clone = settings.clone();
        tokio::task::spawn_blocking(move || {
            rt_clone
                .list_discovered_projects_for_scope(
                    &scope_clone,
                    &settings_clone,
                    &extra_blocked_dirs,
                    rediscover,
                )
                .unwrap_or_default()
        })
        .await
        .unwrap_or_default()
    } else {
        Vec::new()
    };
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("discovery_active".into(), json!(discovery_active));
        obj.insert("discovered_projects".into(), json!(discovered_projects));
        if rediscover {
            obj.insert("rediscovered_at".into(), json!(Utc::now().to_rfc3339()));
        }
    }
    payload
}

#[tauri::command]
pub async fn host_get_personal_agent_settings(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    mcp: State<'_, crate::local_mcp::McpService>,
    server_url: Option<String>,
    account_user_id: Option<String>,
    rediscover: Option<bool>,
) -> Result<Value, String> {
    let rt = state.bind_app(&app);
    rt.verify_desktop_session_access()?;
    let scope =
        rt.resolve_personal_agent_scope(server_url.as_deref(), account_user_id.as_deref())?;
    let settings = rt.get_personal_agent_settings(&scope)?;
    rt.refresh_cli_probe_cache(&settings).await;
    let binding_valid =
        mcp.has_valid_binding_for(&scope.server_url, &scope.account_user_id, &scope.host_id);
    let blocked: Vec<std::path::PathBuf> = mcp.config_dir().into_iter().collect();
    let payload = build_desktop_pa_settings_payload(
        rt,
        &scope,
        &settings,
        binding_valid,
        blocked,
        rediscover.unwrap_or(false),
    )
    .await;
    Ok(payload)
}

#[tauri::command]
pub async fn host_update_personal_agent_settings(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    mcp: State<'_, crate::local_mcp::McpService>,
    patch: PersonalAgentLocalSettingsPatch,
    server_url: Option<String>,
    account_user_id: Option<String>,
) -> Result<Value, String> {
    let rt = state.bind_app(&app);
    rt.verify_desktop_session_access()?;
    let scope =
        rt.resolve_personal_agent_scope(server_url.as_deref(), account_user_id.as_deref())?;
    let enabling_harnesses: Vec<String> = patch
        .harnesses
        .as_ref()
        .map(|list| {
            list.iter()
                .filter(|h| h.enabled == Some(true))
                .map(|h| h.id.trim().to_string())
                .filter(|id| !id.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let saved = rt.update_personal_agent_settings(&scope, patch)?;
    if enabling_harnesses.iter().any(|id| id == "antigravity") {
        let _ = rt.ensure_sidecar_bridge().await;
    }
    let hook_upgrades = if enabling_harnesses.is_empty() {
        Vec::new()
    } else {
        mcp.upgrade_outdated_hooks(enabling_harnesses).await
    };
    if rt.refresh_cli_probe_cache(&saved).await {
        rt.push_live_capabilities_refresh();
    }
    let binding_valid =
        mcp.has_valid_binding_for(&scope.server_url, &scope.account_user_id, &scope.host_id);
    let blocked: Vec<std::path::PathBuf> = mcp.config_dir().into_iter().collect();
    let mut payload = build_desktop_pa_settings_payload(
        rt,
        &scope,
        &saved,
        binding_valid,
        blocked,
        false,
    )
    .await;
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("hook_upgrades".into(), json!(hook_upgrades));
    }
    Ok(payload)
}

fn apply_bind_machine_result(
    mcp: &crate::local_mcp::McpService,
    account: &crate::local_mcp::Account,
    active_machine_id: Uuid,
    res: Result<(Uuid, Value), BindMachineError>,
) -> Result<Value, String> {
    match res {
        Ok((host_id, binding_view)) => {
            let _ = mcp.set_binding_host_id(account, active_machine_id, Some(host_id))?;
            Ok(binding_view)
        }
        Err(err) => {
            // 仅在服务端明确返回 403/404 宣告宿主/绑定失效时清除本地 host_id；
            // 401/429/5xx/网络超时等可恢复失败保留现有 host_id 与 discovered_projects。
            if err.binding_invalidated {
                let _ = mcp.set_binding_host_id(account, active_machine_id, None);
            }
            Err(err.message)
        }
    }
}

async fn unbind_machine_and_clear(
    mcp: &crate::local_mcp::McpService,
    runtime: Option<HostRuntime>,
    account: &crate::local_mcp::Account,
    machine_id: Uuid,
    target_host_id: Option<Uuid>,
    resolved_token: Option<&str>,
) -> Result<Value, String> {
    if let Some(hid) = target_host_id {
        let tok = resolved_token
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "缺少当前登录用户凭据，无法解绑通知身份".to_string())?;
        unbind_machine_on_server(&account.server_url, hid, tok).await?;
    }
    let view = mcp.set_binding_host_id(account, machine_id, None)?;
    if let (Some(hid), Some(rt)) = (target_host_id, runtime) {
        if let Ok(scope) = host_runtime::personal_agent::PersonalAgentScope::new(
            &account.server_url,
            &hid.to_string(),
            &account.user_id.to_string(),
        ) {
            let _ = rt.clear_discovered_projects(&scope);
        }
    }
    Ok(json!({
        "unbound_host_id": target_host_id,
        "binding": view["binding"],
    }))
}

#[tauri::command]
pub async fn host_bind_personal_agent_machine(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    mcp: State<'_, crate::local_mcp::McpService>,
    access_token: Option<String>,
    machine_id: Option<Uuid>,
) -> Result<Value, String> {
    let (account, active_machine_id, _) = mcp.active_binding_snapshot()?;
    if let Some(req_id) = machine_id {
        if req_id != active_machine_id {
            return Err("目标 machine_id 与当前登录账号绑定的机器不一致".into());
        }
    }
    let resolved_token = resolve_desktop_access_token(
        &app,
        &account.server_url,
        &account.user_id.to_string(),
        access_token.as_deref(),
    )
    .await
    .unwrap_or_default();
    let rt = state.bind_app(&app);
    let res = bind_machine_on_server(
        rt,
        rt.install_id(),
        &account,
        active_machine_id,
        &resolved_token,
    )
    .await;
    apply_bind_machine_result(&mcp, &account, active_machine_id, res)
}

#[tauri::command]
pub async fn host_unbind_personal_agent_machine(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    mcp: State<'_, crate::local_mcp::McpService>,
    access_token: Option<String>,
) -> Result<Value, String> {
    let (account, machine_id, bound_host_id) = mcp.active_binding_snapshot()?;
    let target_host_id = bound_host_id.or_else(|| {
        state.current_paired_host_id(&account.server_url, &account.user_id.to_string())
    });
    let resolved_token = resolve_desktop_access_token(
        &app,
        &account.server_url,
        &account.user_id.to_string(),
        access_token.as_deref(),
    )
    .await;
    unbind_machine_and_clear(
        &mcp,
        state.runtime_if_initialized(),
        &account,
        machine_id,
        target_host_id,
        resolved_token.as_deref(),
    )
    .await
}

#[tauri::command]
pub async fn acp_host_start_embedded(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<PairStatus, String> {
    let rt = state.bind_app(&app);
    rt.verify_desktop_session_access()?;
    rt.start_embedded()?;
    state.stopped_explicitly.store(false, Ordering::SeqCst);
    state.embedded_started.store(true, Ordering::SeqCst);
    Ok(rt.pair_status())
}

#[tauri::command]
pub async fn acp_host_stop(
    state: State<'_, AcpHostState>,
    keep_paired: Option<bool>,
) -> Result<(), String> {
    state.embedded_started.store(false, Ordering::SeqCst);
    state.stopped_explicitly.store(true, Ordering::SeqCst);
    if let Some(rt) = state.runtime.get() {
        rt.stop(keep_paired.unwrap_or(true));
    }
    Ok(())
}

#[tauri::command]
pub async fn acp_host_info(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<Value, String> {
    let rt = state.bind_app(&app);
    let st = rt.status();
    let default_name = host_runtime::default_host_name();
    Ok(json!({
        "host_id": st.host_id,
        "install_id": rt.install_id().to_string(),
        "name": st.host_name.unwrap_or_else(|| default_name.clone()),
        "default_name": default_name,
        "os": host_runtime::host_os_label(),
        "roots": host_runtime::dirs::roots(),
        "data_dir": rt.data_dir.to_string_lossy(),
    }))
}

#[tauri::command]
pub async fn acp_host_local_policy(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<LocalPolicyView, String> {
    Ok(LocalPolicyView::from_policy(
        state.bind_app(&app).local_policy(),
    ))
}

#[tauri::command]
pub async fn acp_host_set_cloud_control(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    enabled: bool,
) -> Result<LocalPolicyView, String> {
    let rt = state.bind_app(&app);
    if rt.desktop_account_scoped() && rt.active_account().is_none() {
        return Err("当前未登录账号，本机宿主命令已受限".into());
    }
    let p = rt.set_cloud_control(enabled)?;
    if enabled && rt.status().paired {
        state.stopped_explicitly.store(false, Ordering::SeqCst);
        state.embedded_started.store(true, Ordering::SeqCst);
    } else if !enabled {
        state.embedded_started.store(false, Ordering::SeqCst);
    }
    Ok(LocalPolicyView::from_policy(p))
}

#[tauri::command]
pub async fn host_get_supervisor_config(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<SupervisorLocalConfig, String> {
    let rt = state.bind_app(&app);
    rt.verify_desktop_session_access()?;
    rt.store.config()
}

#[tauri::command]
pub async fn host_set_supervisor_config(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    config: SupervisorLocalConfig,
) -> Result<SupervisorLocalConfig, String> {
    let rt = state.bind_app(&app);
    rt.verify_desktop_session_access()?;
    rt.store.set_config(config)
}

#[tauri::command]
pub async fn host_compare_and_swap_supervisor_config(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    expected_version: Option<u64>,
    config: SupervisorLocalConfig,
) -> Result<SupervisorConfigCasResult, String> {
    let rt = state.bind_app(&app);
    rt.verify_desktop_session_access()?;
    rt.store.compare_and_swap_config(expected_version, config)
}

fn prepare_direct_api_models_config(
    mut cfg: SupervisorLocalConfig,
    api_base_url: Option<String>,
    api_key: Option<String>,
) -> SupervisorLocalConfig {
    let stored_key = cfg.api_key.trim().to_string();
    let trimmed_key = api_key
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty());
    let mut base_url_changed = false;
    if let Some(url) = api_base_url {
        let prev_norm = host_runtime::store::normalize_api_base_url(&cfg.api_base_url);
        let next_norm = host_runtime::store::normalize_api_base_url(&url);
        base_url_changed = next_norm != prev_norm;
        cfg.api_base_url = url;
    }
    if base_url_changed {
        match trimmed_key {
            None => cfg.api_key.clear(),
            Some(ref k) if !stored_key.is_empty() && k == &stored_key => cfg.api_key.clear(),
            Some(k) => cfg.api_key = k,
        }
    } else if let Some(k) = trimmed_key {
        cfg.api_key = k;
    }
    cfg
}

#[tauri::command]
pub async fn host_list_direct_api_models(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    api_base_url: Option<String>,
    api_key: Option<String>,
) -> Result<DirectApiModelsResult, String> {
    let rt = state.bind_app(&app);
    rt.verify_desktop_session_access()?;
    let cfg = prepare_direct_api_models_config(rt.store.config()?, api_base_url, api_key);
    host_runtime::llm_provider::list_direct_api_models(&cfg).await
}

#[tauri::command]
pub async fn host_list_schedules(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    conversation_id: Option<String>,
) -> Result<Vec<Schedule>, String> {
    let rt = state.bind_app(&app);
    rt.verify_desktop_session_access()?;
    rt.store.list_schedules(conversation_id.as_deref())
}

#[derive(Deserialize)]
pub struct UpsertSchedulePayload {
    pub id: Option<String>,
    pub conversation_id: String,
    pub name: String,
    pub schedule_kind: String,
    pub interval_secs: Option<i64>,
    pub cron_expr: Option<String>,
    pub prompt: String,
    pub enabled: Option<bool>,
    pub max_runs: Option<i64>,
    pub next_run_at: Option<String>,
    pub expires_at: Option<String>,
}

fn save_schedule_from_payload(
    rt: &HostRuntime,
    schedule: UpsertSchedulePayload,
) -> Result<Schedule, String> {
    let now = Utc::now();
    let now_iso = now.to_rfc3339();
    let kind = schedule.schedule_kind.trim().to_string();
    let (interval_secs, cron_expr, next_run_at) = host_runtime::cron::normalize_schedule_input(
        &kind,
        schedule.interval_secs,
        schedule.cron_expr.as_deref(),
        schedule.next_run_at.as_deref(),
        now,
    )?;
    let mut sched = Schedule {
        id: schedule
            .id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| Uuid::new_v4().to_string()),
        conversation_id: schedule.conversation_id.trim().to_string(),
        name: schedule.name.trim().to_string(),
        schedule_kind: kind,
        interval_secs,
        cron_expr,
        prompt: schedule.prompt.trim().to_string(),
        enabled: schedule.enabled.unwrap_or(true),
        max_runs: schedule.max_runs,
        run_count: 0,
        next_run_at,
        last_run_at: None,
        expires_at: schedule.expires_at,
        created_at: now_iso.clone(),
        updated_at: now_iso,
    };
    if sched.conversation_id.is_empty() || sched.name.is_empty() || sched.prompt.is_empty() {
        return Err("定时任务缺少 conversation_id、name 或 prompt".into());
    }
    host_runtime::guardrails::validate_schedule_bounds(&rt.store, &mut sched)
        .map_err(|(_, v)| v["error"].as_str().unwrap_or("定时任务参数无效").to_string())?;
    rt.store.save_schedule_definition(sched)
}

#[tauri::command]
pub async fn host_upsert_schedule(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    schedule: UpsertSchedulePayload,
) -> Result<Schedule, String> {
    let rt = state.bind_app(&app);
    rt.verify_desktop_session_access()?;
    save_schedule_from_payload(rt, schedule)
}

#[tauri::command]
pub async fn host_delete_schedule(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    id: String,
) -> Result<bool, String> {
    let rt = state.bind_app(&app);
    rt.verify_desktop_session_access()?;
    rt.store.delete_schedule(&id)
}

#[tauri::command]
pub async fn host_supervisor_send_local(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    conversation_id: String,
    client_msg_id: String,
    sender_user_id: String,
    sender_name: String,
    content: String,
    reply_to_id: Option<String>,
    reply_to_preview: Option<QuotedMessagePreview>,
    attachment: Option<StagedAttachment>,
    attachments: Option<Vec<StagedAttachment>>,
    ai_context: Option<Value>,
) -> Result<Value, String> {
    let _ = ai_context;
    let mut merged_attachments = attachments.unwrap_or_default();
    if let Some(att) = attachment {
        merged_attachments.push(att);
    }
    let brain_run_id = state.bind_app(&app).send_local_supervisor_message(
        &conversation_id,
        &client_msg_id,
        &sender_user_id,
        &sender_name,
        &content,
        reply_to_id,
        reply_to_preview,
        merged_attachments,
    )?;
    Ok(json!({ "brain_run_id": brain_run_id }))
}

#[tauri::command]
pub async fn host_supervisor_discard_local(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    client_msg_id: String,
) -> Result<(), String> {
    let rt = state.bind_app(&app);
    rt.verify_desktop_session_access()?;
    rt.discard_local_supervisor_message(&client_msg_id)
}

#[tauri::command]
pub async fn host_stage_local_attachment(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    file_name: String,
    mime: Option<String>,
    data_base64: String,
) -> Result<StagedAttachment, String> {
    let rt = state.bind_app(&app);
    rt.verify_desktop_session_access()?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data_base64.trim())
        .map_err(|e| format!("base64 解码失败：{e}"))?;
    rt.stage_local_attachment(&file_name, mime.as_deref(), &bytes)
}

#[tauri::command]
pub async fn host_read_staged_attachment(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    local_path: String,
) -> Result<String, String> {
    let rt = state.bind_app(&app);
    rt.verify_desktop_session_access()?;
    let bytes = rt.read_staged_attachment(&local_path)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

#[tauri::command]
pub async fn host_cancel_brain_run(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    run_id: Option<String>,
    conversation_id: Option<String>,
    reason: Option<String>,
) -> Result<Value, String> {
    let rt = state.bind_app(&app);
    rt.verify_desktop_session_access()?;
    rt.engine.cancel_brain_run(
        run_id.as_deref(),
        conversation_id.as_deref(),
        reason.as_deref(),
    )
}

#[tauri::command]
pub async fn host_list_brain_runs(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    conversation_id: Option<String>,
    limit: Option<usize>,
) -> Result<Vec<Value>, String> {
    let rt = state.bind_app(&app);
    rt.verify_desktop_session_access()?;
    let runs = rt
        .store
        .list_brain_runs(conversation_id.as_deref(), limit.unwrap_or(20).clamp(1, 100))?;
    let mut out = Vec::with_capacity(runs.len());
    for run in runs {
        let events = rt.store.list_brain_events(&run.id, 200)?;
        let mut val = serde_json::to_value(&run).unwrap_or_else(|_| json!({}));
        if let Some(obj) = val.as_object_mut() {
            obj.insert("events".into(), json!(events));
        }
        out.push(val);
    }
    Ok(out)
}

#[tauri::command]
pub async fn host_list_pending_replies(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    conversation_id: Option<String>,
) -> Result<Vec<PendingReply>, String> {
    let rt = state.bind_app(&app);
    rt.verify_desktop_session_access()?;
    let mut rows = rt
        .store
        .list_pending_replies_for_conversation(conversation_id.as_deref())?;
    rows.retain(|r| r.status != "synced");
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;

    fn assert_is_future<F: Future>(_: F) {}

    /// 回归测试（v0.15.0 启动秒崩 0xc0000409）：
    /// 所有宿主 Tauri command 必须是 `async fn`，确保运行在 Tauri 的 Tokio runtime 内；
    /// 同步 `fn` 会直接在 WebView2 主线程 COM 回调执行，导致 `ensure_background_loop()` 内的
    /// `tokio::spawn` panic 并因跨 FFI 无法 unwind 而 abort。
    #[test]
    fn all_host_tauri_commands_are_async() {
        #[allow(unreachable_code)]
        fn _check(
            app: AppHandle,
            state: State<'_, AcpHostState>,
            mcp: State<'_, crate::local_mcp::McpService>,
        ) {
            assert_is_future(acp_host_pair_status(app.clone(), state.clone()));
            assert_is_future(acp_host_pair_local(
                app.clone(),
                state.clone(),
                String::new(),
                String::new(),
                String::new(),
                None,
                None,
                None,
            ));
            assert_is_future(acp_host_unpair_local(app.clone(), state.clone()));
            assert_is_future(host_set_active_account(
                app.clone(),
                state.clone(),
                None,
                None,
                None,
            ));
            assert_is_future(host_get_personal_agent_settings(
                app.clone(),
                state.clone(),
                mcp.clone(),
                None,
                None,
                None,
            ));
            assert_is_future(host_update_personal_agent_settings(
                app.clone(),
                state.clone(),
                mcp.clone(),
                PersonalAgentLocalSettingsPatch::default(),
                None,
                None,
            ));
            assert_is_future(host_bind_personal_agent_machine(
                app.clone(),
                state.clone(),
                mcp.clone(),
                None,
                None,
            ));
            assert_is_future(host_unbind_personal_agent_machine(
                app.clone(),
                state.clone(),
                mcp,
                None,
            ));
            assert_is_future(acp_host_start_embedded(app.clone(), state.clone()));
            assert_is_future(acp_host_stop(state.clone(), None));
            assert_is_future(acp_host_info(app.clone(), state.clone()));
            assert_is_future(acp_host_local_policy(app.clone(), state.clone()));
            assert_is_future(acp_host_set_cloud_control(app.clone(), state.clone(), true));
            assert_is_future(host_get_supervisor_config(app.clone(), state.clone()));
            assert_is_future(host_set_supervisor_config(
                app.clone(),
                state.clone(),
                SupervisorLocalConfig::default(),
            ));
            assert_is_future(host_compare_and_swap_supervisor_config(
                app.clone(),
                state.clone(),
                None,
                SupervisorLocalConfig::default(),
            ));
            assert_is_future(host_list_direct_api_models(
                app.clone(),
                state.clone(),
                None,
                None,
            ));
            assert_is_future(host_list_schedules(app.clone(), state.clone(), None));
            assert_is_future(host_upsert_schedule(
                app.clone(),
                state.clone(),
                UpsertSchedulePayload {
                    id: None,
                    conversation_id: String::new(),
                    name: String::new(),
                    schedule_kind: "interval".into(),
                    interval_secs: Some(60),
                    cron_expr: None,
                    prompt: String::new(),
                    enabled: Some(true),
                    max_runs: None,
                    next_run_at: None,
                    expires_at: None,
                },
            ));
            assert_is_future(host_delete_schedule(app.clone(), state.clone(), String::new()));
            assert_is_future(host_supervisor_send_local(
                app.clone(),
                state.clone(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                None,
                None,
                None,
                None,
                None,
            ));
            assert_is_future(host_supervisor_discard_local(
                app.clone(),
                state.clone(),
                String::new(),
            ));
            assert_is_future(host_stage_local_attachment(
                app.clone(),
                state.clone(),
                String::new(),
                None,
                String::new(),
            ));
            assert_is_future(host_read_staged_attachment(
                app.clone(),
                state.clone(),
                String::new(),
            ));
            assert_is_future(host_cancel_brain_run(
                app.clone(),
                state.clone(),
                None,
                None,
                None,
            ));
            assert_is_future(host_list_brain_runs(app.clone(), state.clone(), None, None));
            assert_is_future(host_list_pending_replies(app, state, None));
        }
        let _ = _check;
    }

    #[test]
    fn stop_does_not_initialize_unstarted_runtime() {
        let state = AcpHostState::new();
        assert!(state.runtime.get().is_none());
        if let Some(rt) = state.runtime.get() {
            rt.stop(true);
        }
        assert!(state.runtime.get().is_none());
    }

    #[tokio::test]
    async fn ensure_background_loop_succeeds_inside_tokio_runtime() {
        let dir = std::env::temp_dir().join(format!("chat-acp-host-test-{}", Uuid::new_v4()));
        let rt = HostRuntime::with_data_dir(dir.clone(), HostRuntimeOptions::default()).unwrap();
        rt.ensure_background_loop();
        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn desktop_account_switch_isolation_project_dedupe_and_binding_roundtrip() {
        use axum::{extract::Path, http::HeaderMap, routing::put, Json, Router};
        use host_runtime::personal_agent::{
            HarnessTogglePatch, PersonalAgentProject,
        };
        use tokio::net::TcpListener;

        let calls = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let calls_srv = calls.clone();
        let expected_host_id = Uuid::new_v4();
        let expected_install_id = Uuid::new_v4();
        let machine_id = Uuid::new_v4();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/v1/personal-agent/hosts/{host_id}/binding",
            put({
                let calls = calls_srv.clone();
                move |Path(hid): Path<Uuid>, headers: HeaderMap, Json(body): Json<Value>| {
                    let calls = calls.clone();
                    async move {
                        assert_eq!(headers["authorization"], "Bearer user-jwt-a");
                        assert_eq!(hid, expected_host_id);
                        assert_eq!(body["host_token"], "chost_desktop_pair_secret");
                        assert_eq!(body["install_id"], json!(expected_install_id));
                        assert_eq!(body["machine_id"], json!(machine_id));
                        calls.lock().unwrap().push(("bind".into(), body));
                        Json(json!({
                            "host_id": hid,
                            "machine_id": machine_id,
                            "machine_name": "Office",
                            "my_role": "owner",
                            "bound_at": "2026-12-30T08:00:00Z"
                        }))
                    }
                }
            })
            .delete({
                let calls = calls_srv.clone();
                move |Path(hid): Path<Uuid>, headers: HeaderMap| {
                    let calls = calls.clone();
                    async move {
                        assert_eq!(headers["authorization"], "Bearer user-jwt-a");
                        calls.lock().unwrap().push(("unbind".into(), json!({ "host_id": hid })));
                        axum::http::StatusCode::NO_CONTENT
                    }
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let rt = HostRuntime::with_data_dir(dir.path().join("host"), HostRuntimeOptions::default())
            .unwrap();
        rt.set_cloud_control(false).unwrap(); // prevent background WS reconnect attempts in unit test

        let user_a = Uuid::new_v4();
        let user_b = Uuid::new_v4();
        let acc_a = crate::local_mcp::Account {
            server_url: base.clone(),
            user_id: user_a,
        };

        // 1. Account A pairs host and binds machine on server via actual helper
        let st_a = rt
            .pair_local_for_account(
                &base,
                &expected_host_id.to_string(),
                "chost_desktop_pair_secret",
                Some("Office"),
                Some(&user_a.to_string()),
            )
            .unwrap();
        assert!(st_a.paired);
        let (bound_hid, view) =
            bind_machine_on_server(&rt, expected_install_id, &acc_a, machine_id, "user-jwt-a")
                .await
                .unwrap();
        assert_eq!(bound_hid, expected_host_id);
        assert_eq!(view["machine_id"], json!(machine_id));
        assert!(!view.to_string().contains("chost_"));

        // 2. Local settings save handles first-harness local_tools opt-in & many-to-many project dedupe
        let scope_a = rt.resolve_personal_agent_scope(None, None).unwrap();
        let saved = rt
            .update_personal_agent_settings(
                &scope_a,
                PersonalAgentLocalSettingsPatch {
                    enable_local_tools_on_first_harness: Some(true),
                    harnesses: Some(vec![HarnessTogglePatch {
                        id: "antigravity".into(),
                        enabled: Some(true),
                        ..Default::default()
                    }]),
                    projects: Some(vec![
                        PersonalAgentProject {
                            id: String::new(),
                            name: "AG Project 1".into(),
                            aliases: vec!["chat".into(), "CHAT".into()],
                            directories: vec!["C:\\work\\chat\\".into(), "c:/work/chat".into()],
                            native_harness: Some("antigravity".into()),
                            native_project_id: Some("ag-1".into()),
                            preferred_harness: Some("antigravity".into()),
                            source: "discovered".into(),
                        },
                        PersonalAgentProject {
                            id: String::new(),
                            name: "AG Project 2".into(),
                            aliases: vec!["chat-alt".into()],
                            directories: vec!["C:\\work\\chat".into()],
                            native_harness: Some("antigravity".into()),
                            native_project_id: Some("ag-2".into()),
                            preferred_harness: None,
                            source: "discovered".into(),
                        },
                    ]),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(saved.local_tools_enabled);
        assert_eq!(saved.projects.len(), 2, "many-to-many native projects sharing dir must both remain");
        assert_eq!(saved.projects[0].directories.len(), 1);
        assert_eq!(saved.projects[0].aliases, vec!["chat"]);

        // 3. Switch to Account B -> isolated unpaired state; switch back to A -> restores A's pairing
        let st_b = rt
            .set_active_account(Some(
                LocalAccountScope::new(&base, &user_b.to_string()).unwrap(),
            ))
            .unwrap();
        assert!(!st_b.paired);
        assert!(rt.current_auth().is_none());

        let st_a2 = rt
            .set_active_account(Some(
                LocalAccountScope::new(&base, &user_a.to_string()).unwrap(),
            ))
            .unwrap();
        assert!(st_a2.paired);
        assert_eq!(st_a2.host_id.as_deref(), Some(expected_host_id.to_string().as_str()));

        // 4. Unbind on server & logout clears active connection/auth
        unbind_machine_on_server(&base, expected_host_id, "user-jwt-a")
            .await
            .unwrap();
        let st_out = rt.set_active_account(None).unwrap();
        assert!(!st_out.paired);
        assert_eq!(calls.lock().unwrap().len(), 2);

        rt.shutdown_all().await;
    }

    #[tokio::test]
    async fn desktop_scoped_runtime_restricts_commands_and_binding_after_account_switch() {
        let dir = tempfile::tempdir().unwrap();
        let rt = HostRuntime::with_data_dir(
            dir.path().join("host"),
            HostRuntimeOptions {
                desktop_account_scoped: true,
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();
        rt.set_cloud_control(false).unwrap();

        let server = "http://127.0.0.1:18080";
        let user_a = Uuid::new_v4();
        let user_b = Uuid::new_v4();
        let host_a = Uuid::new_v4();

        // Before login, desktop-scoped commands are blocked and pairing requires a logged-in account
        assert!(rt.verify_desktop_session_access().is_err());
        assert!(rt
            .pair_local_for_account(server, &host_a.to_string(), "chost_a", Some("A"), None)
            .is_err());

        // Account A logs in and pairs -> access granted
        rt.pair_local_for_account(
            server,
            &host_a.to_string(),
            "chost_a",
            Some("A"),
            Some(&user_a.to_string()),
        )
        .unwrap();
        assert!(rt.verify_desktop_session_access().is_ok());

        // Mismatched account_user_id in bind_machine_on_server is rejected before any network call
        let acc_b = crate::local_mcp::Account {
            server_url: server.into(),
            user_id: user_b,
        };
        let mismatch = bind_machine_on_server(&rt, rt.install_id(), &acc_b, Uuid::new_v4(), "jwt-b")
            .await
            .unwrap_err();
        assert!(mismatch.message.contains("不一致"), "{}", mismatch.message);
        assert!(!mismatch.binding_invalidated);

        // Switching to Account B immediately restricts desktop commands & clears host_id
        rt.set_active_account(Some(
            LocalAccountScope::new(server, &user_b.to_string()).unwrap(),
        ))
        .unwrap();
        assert!(rt.status().host_id.is_none());
        assert!(rt.verify_desktop_session_access().is_err());

        // AcpHostState::current_paired_host_id checks both server and user_id
        let state = AcpHostState::new();
        let _ = state.runtime.set(rt.clone());
        assert!(state
            .current_paired_host_id(server, &user_a.to_string())
            .is_none());
        rt.set_active_account(Some(
            LocalAccountScope::new(server, &user_a.to_string()).unwrap(),
        ))
        .unwrap();
        assert_eq!(
            state.current_paired_host_id(server, &user_a.to_string()),
            Some(host_a)
        );
        assert!(state
            .current_paired_host_id(server, &user_b.to_string())
            .is_none());

        rt.shutdown_all().await;
    }

    #[tokio::test]
    async fn desktop_pa_settings_payload_gates_discovery_by_binding_and_keeps_sync_frame_clean() {
        use host_runtime::pa_discovery::DiscoveredProjectInput;
        use host_runtime::personal_agent::HarnessTogglePatch;

        let dir = tempfile::tempdir().unwrap();
        let fake_home = dir.path().join("home");
        let proj_dir = fake_home.join("work").join("sample-app");
        std::fs::create_dir_all(&proj_dir).unwrap();

        let rt = HostRuntime::with_data_dir(
            dir.path().join("host"),
            HostRuntimeOptions {
                desktop_account_scoped: true,
                home_dir_override: Some(fake_home.clone()),
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();
        rt.set_cloud_control(false).unwrap();

        let server = "http://127.0.0.1:18081";
        let user_id = Uuid::new_v4().to_string();
        let host_id = Uuid::new_v4().to_string();
        rt.pair_local_for_account(server, &host_id, "chost_test_pa", Some("PC"), Some(&user_id))
            .unwrap();
        let scope = rt.resolve_personal_agent_scope(None, None).unwrap();
        let settings = rt
            .update_personal_agent_settings(
                &scope,
                PersonalAgentLocalSettingsPatch {
                    harnesses: Some(vec![HarnessTogglePatch {
                        id: "codex".into(),
                        enabled: Some(true),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
            )
            .unwrap();

        assert!(rt
            .record_discovered_project_from_hook(
                server,
                &user_id,
                &host_id,
                DiscoveredProjectInput {
                    harness: "Codex".into(),
                    native_project_id: None,
                    directories: vec![proj_dir.to_string_lossy().into_owned()],
                    name_hint: None,
                    source: "hook".into(),
                },
                &[],
                || true,
            )
            .unwrap());

        // Invalid binding -> discovery_active=false, discovered_projects=[]
        let unbound_payload =
            build_desktop_pa_settings_payload(&rt, &scope, &settings, false, vec![], false).await;
        assert_eq!(unbound_payload["discovery_active"], false);
        assert_eq!(unbound_payload["discovered_projects"], json!([]));

        // Valid binding + rediscover=true -> returns discovered candidate and rediscovered_at
        let bound_payload =
            build_desktop_pa_settings_payload(&rt, &scope, &settings, true, vec![], true).await;
        assert_eq!(bound_payload["discovery_active"], true);
        assert!(bound_payload["rediscovered_at"].is_string());
        let list = bound_payload["discovered_projects"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["harness"], "codex");

        // Remote sync_frame MUST NOT contain discovered_projects
        let sync = settings.sync_frame(&scope.host_id, &scope.account_user_id);
        assert!(sync.get("discovered_projects").is_none());
        assert!(settings.authorized_roots().is_empty());

        rt.shutdown_all().await;
    }

    #[tokio::test]
    async fn host_list_direct_api_models_clears_stale_key_when_base_url_changes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_srv = captured.clone();
        let srv = tokio::spawn(async move {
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
                    let body = r#"{"data":[{"id":"ollama-llama3"}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let mock_url = format!("http://{addr}/v1");
        let stored_cfg = SupervisorLocalConfig {
            api_base_url: "https://old-provider.example.com/v1".into(),
            api_key: "sk-old-provider-secret".into(),
            ..Default::default()
        };

        // 1. Changing api_base_url without a new api_key clears stored cfg.api_key and sends NO Authorization header
        let prepared_changed =
            prepare_direct_api_models_config(stored_cfg.clone(), Some(mock_url.clone()), None);
        assert!(prepared_changed.api_key.is_empty());
        let res = host_runtime::llm_provider::list_direct_api_models(&prepared_changed)
            .await
            .unwrap();
        assert_eq!(res.models, vec!["ollama-llama3"]);

        // 2. Blank api_key with changed api_base_url also clears stored cfg.api_key
        let prepared_blank = prepare_direct_api_models_config(
            stored_cfg.clone(),
            Some(mock_url.clone()),
            Some("   ".into()),
        );
        assert!(prepared_blank.api_key.is_empty());

        // 2b. Stale carry-over api_key equal to stored cfg.api_key with changed api_base_url is also cleared
        let prepared_stale_carry = prepare_direct_api_models_config(
            stored_cfg.clone(),
            Some(mock_url.clone()),
            Some("sk-old-provider-secret".into()),
        );
        assert!(prepared_stale_carry.api_key.is_empty());
        let _ = host_runtime::llm_provider::list_direct_api_models(&prepared_stale_carry)
            .await
            .unwrap();

        // 3. Equivalent canonical api_base_url preserves stored cfg.api_key
        let prepared_equiv = prepare_direct_api_models_config(
            stored_cfg.clone(),
            Some("HTTPS://OLD-PROVIDER.EXAMPLE.COM/v1/".into()),
            None,
        );
        assert_eq!(prepared_equiv.api_key, "sk-old-provider-secret");

        // 4. Changing api_base_url WITH an explicit new api_key sends the new key
        let prepared_new = prepare_direct_api_models_config(
            stored_cfg,
            Some(mock_url),
            Some("sk-explicit-new".into()),
        );
        assert_eq!(prepared_new.api_key, "sk-explicit-new");
        let _ = host_runtime::llm_provider::list_direct_api_models(&prepared_new)
            .await
            .unwrap();

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        assert!(
            !reqs[0].to_ascii_lowercase().contains("authorization:"),
            "first request must NOT send stale Authorization header: {}",
            reqs[0]
        );
        assert!(
            !reqs[1].to_ascii_lowercase().contains("authorization:"),
            "stale carry-over request must NOT send stale Authorization header: {}",
            reqs[1]
        );
        assert!(
            reqs[2]
                .to_ascii_lowercase()
                .contains("authorization: bearer sk-explicit-new"),
            "explicit new key request must send explicit Authorization header: {}",
            reqs[2]
        );

        srv.abort();
    }

    #[test]
    fn account_switch_seq_invalidates_stale_a_across_logout_and_shares_concurrent_same_target() {
        let state = AcpHostState::new();
        let server = "http://127.0.0.1:18082";
        let scope_a = Some(LocalAccountScope::new(server, "user-a").unwrap());
        let scope_b = Some(LocalAccountScope::new(server, "user-b").unwrap());

        let seq_a1 = state.begin_account_switch(scope_a.clone());
        assert_eq!(seq_a1, 1);
        // Concurrent call targeting the exact same Some(A) shares session_seq.
        let seq_a1_concurrent = state.begin_account_switch(scope_a.clone());
        assert_eq!(seq_a1_concurrent, seq_a1);
        assert!(state.is_account_switch_current(seq_a1, &scope_a));

        // Logout clears active account and bumps session_seq to None.
        state.clear_active_account();
        assert!(!state.is_account_switch_current(seq_a1, &scope_a));
        assert!(state.is_account_switch_current(2, &None));

        // Re-login as A (A -> logout -> A) must get a fresh session_seq > seq_a1.
        let seq_a2 = state.begin_account_switch(scope_a.clone());
        assert_eq!(seq_a2, 3);
        assert!(!state.is_account_switch_current(seq_a1, &scope_a));
        assert!(state.is_account_switch_current(seq_a2, &scope_a));
        assert_eq!(state.begin_account_switch(scope_a.clone()), seq_a2);

        // Switching to B invalidates seq_a2.
        let seq_b = state.begin_account_switch(scope_b.clone());
        assert_eq!(seq_b, 4);
        assert!(!state.is_account_switch_current(seq_a2, &scope_a));
        assert!(state.is_account_switch_current(seq_b, &scope_b));
    }

    #[tokio::test]
    async fn clear_active_account_bumps_session_seq_and_clears_initialized_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let rt = HostRuntime::with_data_dir(
            dir.path().join("host"),
            HostRuntimeOptions {
                desktop_account_scoped: true,
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();
        rt.set_cloud_control(false).unwrap();

        let server = "http://127.0.0.1:18083";
        let scope_a = LocalAccountScope::new(server, "user-a").unwrap();
        rt.set_active_account(Some(scope_a.clone())).unwrap();
        assert_eq!(rt.active_account(), Some(scope_a.clone()));

        let state = AcpHostState::new();
        let _ = state.runtime.set(rt.clone());
        let seq_a = state.begin_account_switch(Some(scope_a.clone()));
        assert!(state.is_account_switch_current(seq_a, &Some(scope_a.clone())));

        state.clear_active_account();
        assert!(!state.is_account_switch_current(seq_a, &Some(scope_a)));
        assert!(rt.active_account().is_none());

        rt.shutdown_all().await;
    }

    #[tokio::test]
    async fn shutdown_for_update_and_recover_roundtrip_inside_tokio_runtime() {
        // 1. Uninitialized state: shutdown_for_update is a safe no-op and never initializes runtime.
        let uninit = AcpHostState::new();
        uninit.shutdown_for_update();
        assert!(uninit.runtime.get().is_none());
        assert!(!uninit.was_embedded_before_update.load(Ordering::SeqCst));
        assert!(!uninit.was_sidecar_before_update.load(Ordering::SeqCst));

        // 2. Paired runtime with cloud_control_enabled = false + running sidecar bridge:
        //    shutdown_for_update must synchronously stop bridge without block_on panic,
        //    record was_embedded_before_update / was_sidecar_before_update, and recover cleanly.
        let dir = tempfile::tempdir().unwrap();
        let rt = HostRuntime::with_data_dir(
            dir.path().join("host"),
            HostRuntimeOptions {
                desktop_account_scoped: true,
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();
        rt.set_cloud_control(false).unwrap();
        let user_id = Uuid::new_v4().to_string();
        let host_id = Uuid::new_v4().to_string();
        rt.pair_local_for_account(
            "http://127.0.0.1:18084",
            &host_id,
            "chost_update_test",
            Some("PC"),
            Some(&user_id),
        )
        .unwrap();
        let port = rt.ensure_sidecar_bridge().await.unwrap();
        assert!(port > 0);
        assert!(rt.sidecar_bridge().runtime_snapshot().bridge_running);

        let state = AcpHostState::new();
        let _ = state.runtime.set(rt.clone());
        state.embedded_started.store(true, Ordering::SeqCst);

        // Must NOT panic inside Tokio runtime (no block_on).
        state.shutdown_for_update();
        assert!(state.was_embedded_before_update.load(Ordering::SeqCst));
        assert!(state.was_sidecar_before_update.load(Ordering::SeqCst));
        assert!(!rt.sidecar_bridge().runtime_snapshot().bridge_running);

        // Simulate failed update recovery path (clears flags and restarts embedded + sidecar).
        let should_recover = state.was_embedded_before_update.swap(false, Ordering::SeqCst);
        let should_recover_sidecar = state.was_sidecar_before_update.swap(false, Ordering::SeqCst);
        state.recover_runtime(rt.clone(), should_recover, should_recover_sidecar);
        assert!(!state.was_embedded_before_update.load(Ordering::SeqCst));
        assert!(!state.was_sidecar_before_update.load(Ordering::SeqCst));
        assert!(state.embedded_started.load(Ordering::SeqCst));

        // Wait briefly for spawned ensure_sidecar_bridge task to restart bridge.
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !rt.sidecar_bridge().runtime_snapshot().bridge_running {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("sidecar bridge should restart after failed update recovery");

        // 3. Explicit stop prevents recovery from re-arming when unpaired/stopped.
        state.embedded_started.store(false, Ordering::SeqCst);
        state.stopped_explicitly.store(true, Ordering::SeqCst);
        rt.sidecar_bridge().stop();
        state.shutdown_for_update();
        assert!(!state.was_embedded_before_update.load(Ordering::SeqCst));
        assert!(!state.was_sidecar_before_update.load(Ordering::SeqCst));

        rt.shutdown_all().await;
    }

    #[tokio::test]
    async fn bind_machine_preserves_host_and_discovered_on_transient_errors_and_clears_only_on_403_404() {
        use axum::{http::StatusCode, routing::put, Json, Router};
        use host_runtime::pa_discovery::DiscoveredProjectInput;
        use host_runtime::personal_agent::HarnessTogglePatch;
        use std::sync::atomic::{AtomicU16, Ordering};
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let fake_home = dir.path().join("home");
        let proj_dir = fake_home.join("work").join("m32-app");
        std::fs::create_dir_all(&proj_dir).unwrap();

        let rt = HostRuntime::with_data_dir(
            dir.path().join("host"),
            HostRuntimeOptions {
                desktop_account_scoped: true,
                home_dir_override: Some(fake_home.clone()),
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();
        rt.set_cloud_control(false).unwrap();

        let response_code = Arc::new(AtomicU16::new(401));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/v1/personal-agent/hosts/{host_id}/binding",
            put({
                let response_code = response_code.clone();
                move || {
                    let response_code = response_code.clone();
                    async move {
                        let code = StatusCode::from_u16(response_code.load(Ordering::SeqCst))
                            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                        (code, Json(json!({"error": format!("status {code}")})))
                    }
                }
            }),
        );
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let user_id = Uuid::new_v4();
        let host_id = Uuid::new_v4();
        let machine_id = Uuid::new_v4();
        let account = crate::local_mcp::Account {
            server_url: base.clone(),
            user_id,
        };
        rt.pair_local_for_account(
            &base,
            &host_id.to_string(),
            "chost_m32_secret",
            Some("Office"),
            Some(&user_id.to_string()),
        )
        .unwrap();
        let scope = rt.resolve_personal_agent_scope(None, None).unwrap();
        let settings = rt
            .update_personal_agent_settings(
                &scope,
                PersonalAgentLocalSettingsPatch {
                    harnesses: Some(vec![HarnessTogglePatch {
                        id: "codex".into(),
                        enabled: Some(true),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
            )
            .unwrap();

        let seed_discovery = || {
            assert!(rt
                .record_discovered_project_from_hook(
                    &base,
                    &user_id.to_string(),
                    &host_id.to_string(),
                    DiscoveredProjectInput {
                        harness: "Codex".into(),
                        native_project_id: None,
                        directories: vec![proj_dir.to_string_lossy().into_owned()],
                        name_hint: None,
                        source: "hook".into(),
                    },
                    &[],
                    || true,
                )
                .unwrap());
        };
        seed_discovery();

        let mcp = crate::local_mcp::McpService::new_with_host_runtime_for_test(
            dir.path().join("local-mcp.json"),
            rt.clone(),
            account.clone(),
            machine_id,
            Some(host_id),
        )
        .unwrap();

        // Transient / recoverable failures (401, 429, 500, empty token) MUST preserve host_id & discovered_projects
        for status in [401u16, 429, 500, 503] {
            response_code.store(status, Ordering::SeqCst);
            let res =
                bind_machine_on_server(&rt, rt.install_id(), &account, machine_id, "jwt-a").await;
            assert!(apply_bind_machine_result(&mcp, &account, machine_id, res).is_err());
            assert_eq!(
                mcp.binding_host_id_for_test(&account),
                Some(host_id),
                "status {status} must preserve host_id"
            );
            assert_eq!(
                rt.list_discovered_projects_for_scope(&scope, &settings, &[], false)
                    .unwrap()
                    .len(),
                1,
                "status {status} must preserve discovered_projects"
            );
        }

        // Empty access_token during bind must also preserve host_id & discovered_projects
        let empty_tok_res =
            bind_machine_on_server(&rt, rt.install_id(), &account, machine_id, "   ").await;
        assert!(apply_bind_machine_result(&mcp, &account, machine_id, empty_tok_res).is_err());
        assert_eq!(mcp.binding_host_id_for_test(&account), Some(host_id));
        assert_eq!(
            rt.list_discovered_projects_for_scope(&scope, &settings, &[], false)
                .unwrap()
                .len(),
            1
        );

        // Unbind with missing token when bound must fail and preserve host_id & discovered_projects
        assert!(
            unbind_machine_on_server(&base, host_id, "   ")
                .await
                .is_err()
        );
        assert!(
            unbind_machine_and_clear(
                &mcp,
                Some(rt.clone()),
                &account,
                machine_id,
                Some(host_id),
                None,
            )
            .await
            .is_err()
        );
        assert_eq!(mcp.binding_host_id_for_test(&account), Some(host_id));
        assert_eq!(
            rt.list_discovered_projects_for_scope(&scope, &settings, &[], false)
                .unwrap()
                .len(),
            1
        );

        // Definitive 403 and 404 MUST clear host_id and discovered_projects
        for definitive_status in [403u16, 404] {
            mcp.set_binding_host_id(&account, machine_id, Some(host_id))
                .unwrap();
            seed_discovery();
            assert_eq!(
                rt.list_discovered_projects_for_scope(&scope, &settings, &[], false)
                    .unwrap()
                    .len(),
                1
            );
            response_code.store(definitive_status, Ordering::SeqCst);
            let res =
                bind_machine_on_server(&rt, rt.install_id(), &account, machine_id, "jwt-a").await;
            assert!(apply_bind_machine_result(&mcp, &account, machine_id, res).is_err());
            assert_eq!(
                mcp.binding_host_id_for_test(&account),
                None,
                "status {definitive_status} must clear host_id"
            );
            assert!(
                rt.list_discovered_projects_for_scope(&scope, &settings, &[], false)
                    .unwrap()
                    .is_empty(),
                "status {definitive_status} must clear discovered_projects"
            );
        }

        // Network/unreachable error (shut down server) must preserve host_id & discovered_projects
        mcp.set_binding_host_id(&account, machine_id, Some(host_id))
            .unwrap();
        seed_discovery();
        srv.abort();
        let _ = srv.await;
        let net_res =
            bind_machine_on_server(&rt, rt.install_id(), &account, machine_id, "jwt-a").await;
        assert!(apply_bind_machine_result(&mcp, &account, machine_id, net_res).is_err());
        assert_eq!(mcp.binding_host_id_for_test(&account), Some(host_id));
        assert_eq!(
            rt.list_discovered_projects_for_scope(&scope, &settings, &[], false)
                .unwrap()
                .len(),
            1
        );

        rt.shutdown_all().await;
    }

    #[tokio::test]
    async fn host_upsert_schedule_payload_preserves_run_stats_on_same_id_update() {
        let dir = tempfile::tempdir().unwrap();
        let rt = HostRuntime::with_data_dir(
            dir.path().join("host"),
            HostRuntimeOptions {
                desktop_account_scoped: true,
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();
        rt.set_cloud_control(false).unwrap();

        let created = save_schedule_from_payload(
            &rt,
            UpsertSchedulePayload {
                id: None,
                conversation_id: "conv-tauri-m33".into(),
                name: "Disk Check".into(),
                schedule_kind: "interval".into(),
                interval_secs: Some(180),
                cron_expr: None,
                prompt: "check disk".into(),
                enabled: None,
                max_runs: Some(10),
                next_run_at: None,
                expires_at: None,
            },
        )
        .unwrap();
        assert!(created.enabled);
        assert_eq!(created.run_count, 0);
        assert_eq!(created.last_run_at, None);
        let original_created_at = created.created_at.clone();

        // Advance execution stats via tick_due_schedules
        let mut due = created.clone();
        due.next_run_at = (Utc::now() - host_runtime::chrono::Duration::minutes(1)).to_rfc3339();
        rt.store.upsert_schedule(due).unwrap();
        assert_eq!(rt.engine.tick_due_schedules(), 1);
        let ticked = rt
            .store
            .list_schedules(Some("conv-tauri-m33"))
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(ticked.run_count, 1);
        let last_run = ticked.last_run_at.clone().expect("last_run_at set");

        // Edit same schedule ID via UpsertSchedulePayload -> preserves run_count, last_run_at, created_at
        let updated = save_schedule_from_payload(
            &rt,
            UpsertSchedulePayload {
                id: Some(created.id.clone()),
                conversation_id: "conv-tauri-m33".into(),
                name: "Disk Check Edited".into(),
                schedule_kind: "cron".into(),
                interval_secs: None,
                cron_expr: Some("0 * * * *".into()),
                prompt: "check disk edited".into(),
                enabled: Some(false),
                max_runs: Some(20),
                next_run_at: None,
                expires_at: None,
            },
        )
        .unwrap();
        assert_eq!(updated.id, created.id);
        assert_eq!(updated.name, "Disk Check Edited");
        assert_eq!(updated.schedule_kind, "cron");
        assert_eq!(updated.cron_expr.as_deref(), Some("0 * * * *"));
        assert!(!updated.enabled);
        assert_eq!(updated.max_runs, Some(20));
        assert_eq!(updated.run_count, 1);
        assert_eq!(updated.last_run_at.as_deref(), Some(last_run.as_str()));
        assert_eq!(updated.created_at, original_created_at);

        rt.shutdown_all().await;
    }
}
