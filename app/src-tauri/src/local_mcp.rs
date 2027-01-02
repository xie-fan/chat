//! 桌面回环服务。机器凭据留在本机配置里，只有当前登录账号能接收请求。
mod hooks;
mod http;
mod presence;
#[cfg(test)]
mod tests;

use hooks::HarnessHookStatus;
pub(crate) use hooks::OutdatedHookRefresh;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager, State};
use uuid::Uuid;

const NOT_ENABLED: &str = "Chat 桌面端未登录或未启用本机 MCP";

fn enabled() -> bool {
    true
}

#[derive(Clone, Serialize, Deserialize)]
pub struct AccountMachineBinding {
    enabled: bool,
    machine_id: Uuid,
    machine_name: String,
    machine_token: String,
    #[serde(default = "enabled")]
    auto_present_on_focus: bool,
    #[serde(default = "enabled")]
    auto_away_on_lock: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) host_id: Option<Uuid>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Config {
    port: u16,
    local_secret: String,
    bindings: HashMap<String, AccountMachineBinding>,
}

impl Config {
    fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read(path) {
            Ok(bytes) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                        .map_err(|e| e.to_string())?;
                }
                let config: Self = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
                if config.port == 0 || config.local_secret.is_empty() {
                    return Err("本机 MCP 端口或密钥无效".into());
                }
                Ok(config)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let config = Self {
                    port: 17420,
                    local_secret: format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()),
                    bindings: HashMap::new(),
                };
                config.save(path)?;
                Ok(config)
            }
            Err(e) => Err(e.to_string()),
        }
    }

    fn save(&self, path: &Path) -> Result<(), String> {
        let dir = path.parent().ok_or("缺少配置目录")?;
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        // NamedTempFile 在 Unix 上以 0600 创建，完整写入后再原子替换。
        let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
        serde_json::to_writer_pretty(&mut tmp, self).map_err(|e| e.to_string())?;
        tmp.as_file().sync_all().map_err(|e| e.to_string())?;
        tmp.persist(path).map_err(|e| e.error.to_string())?;
        Ok(())
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Account {
    pub(crate) server_url: String,
    pub(crate) user_id: Uuid,
}

impl Account {
    fn key(&self) -> String {
        format!("{}|{}", self.server_url.trim_end_matches('/'), self.user_id)
    }
}

struct Listener {
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Listener {
    async fn shutdown(mut self) {
        let _ = self.stop.send(());
        if tokio::time::timeout(Duration::from_millis(500), &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
            let _ = self.task.await;
        }
    }
}

struct Runtime {
    path: PathBuf,
    config: Config,
    active: Option<Account>,
    generation: u64,
    binding_generation: u64,
    listener: Option<Listener>,
    error: Option<String>,
    sessions: VecDeque<(String, String)>,
    recent_mcp_done: VecDeque<(String, String, Instant)>,
}

impl Runtime {
    fn reset_sessions(&mut self) {
        self.generation += 1;
        self.binding_generation += 1;
        self.sessions.clear();
        self.recent_mcp_done.clear();
    }

    fn bump_binding_generation(&mut self) {
        self.binding_generation += 1;
    }

    fn prune_mcp_done(&mut self) {
        self.recent_mcp_done
            .retain(|(_, _, at)| at.elapsed() < Duration::from_secs(5));
    }

    fn record_mcp_done(&mut self, harness: String, project: String) {
        self.prune_mcp_done();
        if self.recent_mcp_done.len() >= 64 {
            self.recent_mcp_done.pop_front();
        }
        self.recent_mcp_done
            .push_back((harness, project, Instant::now()));
    }

    fn matches_mcp_done(&mut self, harness: &str, project: &str) -> bool {
        self.prune_mcp_done();
        self.recent_mcp_done.iter().any(|(name, repo, _)| {
            repo == project && (name.is_empty() || harness.is_empty() || name == harness)
        })
    }

    fn binding(&self) -> Option<&AccountMachineBinding> {
        self.config.bindings.get(&self.active.as_ref()?.key())
    }

    fn check_account(&self, account: &Account) -> Result<(), String> {
        if self.active.as_ref().map(Account::key) != Some(account.key()) {
            return Err("当前账号已切换".into());
        }
        Ok(())
    }

    fn check_binding(&self, account: &Account, machine_id: Uuid) -> Result<(), String> {
        self.check_account(account)?;
        if self.binding().map(|b| b.machine_id) != Some(machine_id) {
            return Err("本机绑定已变更".into());
        }
        Ok(())
    }

    fn update(&mut self, edit: impl FnOnce(&mut Config)) -> Result<(), String> {
        let mut config = self.config.clone();
        edit(&mut config);
        config.save(&self.path)?;
        self.config = config;
        Ok(())
    }

    fn view(&self) -> Value {
        let binding = self.binding().map(|b| json!({
            "enabled": b.enabled, "machine_id": b.machine_id, "machine_name": b.machine_name,
            "auto_present_on_focus": b.auto_present_on_focus, "auto_away_on_lock": b.auto_away_on_lock,
            "host_id": b.host_id,
        }));
        json!({
            "account": self.active, "binding": binding, "port": self.config.port, "local_secret": self.config.local_secret,
            "config_path": self.path, "hostname": hostname(), "running": self.listener.is_some(), "error": self.error,
            "is_remote_session": presence::is_remote_session(),
        })
    }

    fn target(&self) -> Option<Target> {
        let active = self.active.as_ref()?;
        let binding = self.binding()?.clone();
        if !binding.enabled {
            return None;
        }
        Some(Target {
            generation: self.generation,
            binding_generation: self.binding_generation,
            server: active.server_url.trim_end_matches('/').into(),
            user_id: active.user_id,
            binding,
        })
    }
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .or_else(|| {
            #[cfg(unix)]
            if let Ok(output) = std::process::Command::new("hostname").output() {
                return String::from_utf8(output.stdout).ok();
            }
            None
        })
        .map(|s| s.trim().chars().take(60).collect::<String>())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "本机".into())
}

#[derive(Clone)]
pub(crate) struct Target {
    generation: u64,
    binding_generation: u64,
    server: String,
    user_id: Uuid,
    binding: AccountMachineBinding,
}

impl Target {
    fn request(
        &self,
        client: &reqwest::Client,
        method: reqwest::Method,
        path: &str,
    ) -> reqwest::RequestBuilder {
        client
            .request(method, format!("{}/v1/harness/client/{path}", self.server))
            .bearer_auth(&self.binding.machine_token)
    }
}

type HostRuntimeProvider = Arc<dyn Fn() -> Option<host_runtime::HostRuntime> + Send + Sync>;

#[derive(Clone)]
pub struct LocalMcp {
    inner: Arc<Mutex<Runtime>>,
    port_lock: Arc<tokio::sync::Mutex<()>>,
    hooks_lock: Arc<tokio::sync::Mutex<()>>,
    client: reqwest::Client,
    host_runtime: HostRuntimeProvider,
    home_dir_override: Option<PathBuf>,
    product_version: Arc<str>,
}

impl LocalMcp {
    #[cfg(test)]
    fn new(path: PathBuf) -> Result<Self, String> {
        Self::new_with_provider(path, Arc::new(|| None), None)
    }

    fn new_with_provider(
        path: PathBuf,
        host_runtime: HostRuntimeProvider,
        home_dir_override: Option<PathBuf>,
    ) -> Result<Self, String> {
        Self::new_with_version(
            path,
            host_runtime,
            home_dir_override,
            env!("CARGO_PKG_VERSION").to_string(),
        )
    }

    fn new_with_version(
        path: PathBuf,
        host_runtime: HostRuntimeProvider,
        home_dir_override: Option<PathBuf>,
        product_version: String,
    ) -> Result<Self, String> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let config = Config::load(&path)?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(6))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            inner: Arc::new(Mutex::new(Runtime {
                path,
                config,
                active: None,
                generation: 0,
                binding_generation: 0,
                listener: None,
                error: None,
                sessions: VecDeque::new(),
                recent_mcp_done: VecDeque::new(),
            })),
            port_lock: Default::default(),
            hooks_lock: Default::default(),
            client,
            host_runtime,
            home_dir_override,
            product_version: Arc::from(product_version),
        })
    }

    pub(crate) fn host_runtime(&self) -> Option<host_runtime::HostRuntime> {
        (self.host_runtime)()
    }

    pub(crate) fn config_dir(&self) -> Option<PathBuf> {
        self.inner
            .lock()
            .unwrap()
            .path
            .parent()
            .map(Path::to_path_buf)
    }

    pub(crate) fn begin_account_switch(&self) -> u64 {
        let mut rt = self.inner.lock().unwrap();
        rt.active = None;
        rt.reset_sessions();
        rt.generation
    }

    pub(crate) fn commit_account_if_current(
        &self,
        switch_gen: u64,
        account: Account,
    ) -> Result<Option<Target>, String> {
        let mut rt = self.inner.lock().unwrap();
        if rt.generation != switch_gen {
            return Err("当前账号已切换".into());
        }
        rt.active = Some(account);
        Ok(rt.target())
    }

    pub(crate) async fn verify_and_reconcile_whoami(
        &self,
        account: &Account,
        target: Target,
        paired_host_lookup: impl FnOnce() -> Option<Option<Uuid>>,
    ) -> Result<(), String> {
        enum WhoamiOutcome {
            Invalid,
            Ok(Option<Uuid>),
            Transient,
        }

        let response = target
            .request(&self.client, reqwest::Method::GET, "whoami")
            .timeout(Duration::from_secs(4))
            .send()
            .await;
        // 网络故障保留本地绑定。只有明确失效、机器不匹配或宿主归属变化时才移除/重验。
        let outcome = match response {
            Ok(r) if r.status().as_u16() == 401 => WhoamiOutcome::Invalid,
            Ok(r) if r.status().is_success() => match r.json::<Value>().await {
                Ok(v) if v["machine_id"] != json!(target.binding.machine_id) => {
                    WhoamiOutcome::Invalid
                }
                Ok(v) => {
                    let server_hid = v
                        .get("host_id")
                        .and_then(Value::as_str)
                        .and_then(|s| Uuid::parse_str(s).ok());
                    WhoamiOutcome::Ok(server_hid)
                }
                Err(_) => WhoamiOutcome::Transient,
            },
            _ => WhoamiOutcome::Transient,
        };
        let paired_host_state = paired_host_lookup();
        let (invalid, verified_host_id) = match outcome {
            WhoamiOutcome::Invalid => (true, None),
            WhoamiOutcome::Transient => (false, None),
            WhoamiOutcome::Ok(server_hid) => {
                let reconciled = match (server_hid, paired_host_state) {
                    (Some(sh), Some(Some(ph))) if sh == ph => Some(sh),
                    (Some(_), Some(_)) => None,
                    (Some(sh), None) => Some(sh),
                    (None, _) => None,
                };
                (false, Some(reconciled))
            }
        };
        let cleared_old_host = {
            let mut rt = self.inner.lock().unwrap();
            if target.generation != rt.generation
                || target.binding_generation != rt.binding_generation
            {
                return Err("当前账号已切换".into());
            }
            if invalid {
                let old_hid = rt.config.bindings.get(&account.key()).and_then(|b| b.host_id);
                rt.update(|cfg| {
                    cfg.bindings.remove(&account.key());
                })?;
                rt.reset_sessions();
                old_hid
            } else if let Some(next_host_id) = verified_host_id {
                if let Some(mut cur) = rt.config.bindings.get(&account.key()).cloned() {
                    if cur.host_id != next_host_id {
                        let old_hid = cur.host_id;
                        cur.host_id = next_host_id;
                        rt.update(|cfg| {
                            cfg.bindings.insert(account.key(), cur);
                        })?;
                        rt.bump_binding_generation();
                        old_hid.filter(|&old| next_host_id != Some(old))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(old_hid) = cleared_old_host {
            self.clear_discovered_for_host(account, old_hid);
        }
        Ok(())
    }

    fn clear_discovered_for_host(&self, account: &Account, host_id: Uuid) {
        if let Some(rt) = self.host_runtime() {
            if let Ok(scope) = host_runtime::personal_agent::PersonalAgentScope::new(
                &account.server_url,
                &host_id.to_string(),
                &account.user_id.to_string(),
            ) {
                let _ = rt.clear_discovered_projects(&scope);
            }
        }
    }

    async fn hooks(
        &self,
        action: impl FnOnce(&Path, &Path) -> Result<Vec<HarnessHookStatus>, String> + Send + 'static,
    ) -> Result<Vec<HarnessHookStatus>, String> {
        let path = self.inner.lock().unwrap().path.clone();
        let home_override = self.home_dir_override.clone();
        let guard = self.hooks_lock.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let config_dir = path.parent().ok_or("缺少本机 MCP 配置目录")?;
            let home_dir = home_override
                .or_else(dirs::home_dir)
                .ok_or("无法获取用户目录")?;
            action(config_dir, &home_dir)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub(crate) async fn upgrade_outdated_hooks(
        &self,
        harness_ids: Vec<String>,
    ) -> Vec<OutdatedHookRefresh> {
        if harness_ids.is_empty() {
            return Vec::new();
        }
        let path = self.inner.lock().unwrap().path.clone();
        let home_override = self.home_dir_override.clone();
        let guard = self.hooks_lock.clone().lock_owned().await;
        let ids_fallback = harness_ids.clone();
        match tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let Some(config_dir) = path.parent() else {
                return harness_ids
                    .into_iter()
                    .map(|harness| OutdatedHookRefresh {
                        harness,
                        action: "error".into(),
                        status: "error".into(),
                        error: Some("缺少本机 MCP 配置目录".into()),
                    })
                    .collect();
            };
            let Some(home_dir) = home_override.or_else(dirs::home_dir) else {
                return harness_ids
                    .into_iter()
                    .map(|harness| OutdatedHookRefresh {
                        harness,
                        action: "error".into(),
                        status: "error".into(),
                        error: Some("无法获取用户目录".into()),
                    })
                    .collect();
            };
            hooks::upgrade_outdated(config_dir, &home_dir, &harness_ids)
        })
        .await
        {
            Ok(results) => results,
            Err(err) => ids_fallback
                .into_iter()
                .map(|harness| OutdatedHookRefresh {
                    harness,
                    action: "error".into(),
                    status: "error".into(),
                    error: Some(err.to_string()),
                })
                .collect(),
        }
    }

    async fn set_port(&self, port: u16) -> Result<Value, String> {
        if port == 0 {
            return Err("端口范围为 1 至 65535".into());
        }
        let _serial = self.port_lock.lock().await;
        let retry = {
            let mut rt = self.inner.lock().unwrap();
            if port == rt.config.port {
                if rt.listener.is_some() && rt.error.is_none() {
                    return Ok(rt.view());
                }
                rt.listener.take()
            } else {
                None
            }
        };
        if let Some(old) = retry {
            old.shutdown().await;
        }

        // 占用新端口、持久化并发布新监听器，任何一步失败都保留原有服务。
        let listener = match tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
            .await
        {
            Ok(socket) => socket,
            Err(e) => {
                let message = format!("无法监听 127.0.0.1:{port}，请检查端口占用或更换端口。{e}");
                let mut rt = self.inner.lock().unwrap();
                if rt.listener.is_none() {
                    rt.error = Some(message.clone());
                }
                return Err(message);
            }
        };
        let previous = {
            let mut rt = self.inner.lock().unwrap();
            if port != rt.config.port {
                rt.update(|cfg| cfg.port = port)?;
            }
            rt.reset_sessions();
            let (stop, rx) = tokio::sync::oneshot::channel();
            let state = self.clone();
            let task = tokio::spawn(async move {
                let result = axum::serve(listener, http::router(state.clone()))
                    .with_graceful_shutdown(async {
                        let _ = rx.await;
                    })
                    .await;
                if let Err(e) = result {
                    let mut rt = state.inner.lock().unwrap();
                    if rt.config.port == port {
                        rt.listener = None;
                        rt.error = Some(format!("本机 MCP 服务已停止，{e}"));
                    }
                }
            });
            rt.error = None;
            rt.listener.replace(Listener { stop, task })
        };
        if let Some(old) = previous {
            old.shutdown().await;
        }
        Ok(self.inner.lock().unwrap().view())
    }

    async fn away(&self) -> Result<(), String> {
        let target = self.inner.lock().unwrap().target();
        if let Some(target) = target.filter(|t| t.binding.auto_away_on_lock) {
            target
                .request(&self.client, reqwest::Method::POST, "away")
                .timeout(Duration::from_secs(2))
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

// 即使配置损坏也注册同一种状态，所有命令都返回同一条初始化错误。
pub struct McpService(Result<LocalMcp, String>);

impl McpService {
    fn get(&self) -> Result<&LocalMcp, String> {
        self.0.as_ref().map_err(Clone::clone)
    }

    pub(crate) fn active_binding_snapshot(&self) -> Result<(Account, Uuid, Option<Uuid>), String> {
        let rt = self.get()?.inner.lock().unwrap();
        let account = rt.active.clone().ok_or("当前未登录账号")?;
        let binding = rt.binding().ok_or("当前账号尚未绑定机器通知身份")?;
        Ok((account, binding.machine_id, binding.host_id))
    }

    pub(crate) fn has_valid_binding_for(
        &self,
        server_url: &str,
        account_user_id: &str,
        host_id: &str,
    ) -> bool {
        let Ok(state) = self.get() else {
            return false;
        };
        let norm_server = host_runtime::personal_agent::normalize_server_url(server_url);
        let rt = state.inner.lock().unwrap();
        let Some(active) = rt.active.as_ref() else {
            return false;
        };
        if host_runtime::personal_agent::normalize_server_url(&active.server_url) != norm_server
            || active.user_id.to_string() != account_user_id.trim()
        {
            return false;
        }
        rt.binding().is_some_and(|b| {
            b.enabled
                && b.host_id
                    .map(|id| id.to_string())
                    .as_deref()
                    == Some(host_id.trim())
        })
    }

    pub(crate) fn config_dir(&self) -> Option<PathBuf> {
        self.get().ok().and_then(LocalMcp::config_dir)
    }

    pub(crate) async fn upgrade_outdated_hooks(
        &self,
        harness_ids: Vec<String>,
    ) -> Vec<OutdatedHookRefresh> {
        if harness_ids.is_empty() {
            return Vec::new();
        }
        match self.get() {
            Ok(state) => state.upgrade_outdated_hooks(harness_ids).await,
            Err(err) => harness_ids
                .into_iter()
                .map(|harness| OutdatedHookRefresh {
                    harness,
                    action: "error".into(),
                    status: "error".into(),
                    error: Some(err.clone()),
                })
                .collect(),
        }
    }

    pub(crate) fn set_binding_host_id(
        &self,
        account: &Account,
        machine_id: Uuid,
        host_id: Option<Uuid>,
    ) -> Result<Value, String> {
        let state = self.get()?;
        let (view, cleared_host_id) = {
            let mut rt = state.inner.lock().unwrap();
            rt.check_binding(account, machine_id)?;
            let mut binding = rt.binding().cloned().ok_or(NOT_ENABLED)?;
            let old_host_id = binding.host_id;
            if old_host_id != host_id {
                binding.host_id = host_id;
                rt.update(|cfg| {
                    cfg.bindings.insert(account.key(), binding);
                })?;
                rt.bump_binding_generation();
            }
            let cleared = old_host_id.filter(|&old| host_id != Some(old));
            (rt.view(), cleared)
        };
        if let Some(old_hid) = cleared_host_id {
            state.clear_discovered_for_host(account, old_hid);
        }
        Ok(view)
    }

    pub(crate) fn clear_host_id_for_active(&self, host_id: Option<Uuid>) -> Result<(), String> {
        let Ok(state) = self.get() else {
            return Ok(());
        };
        let cleared = {
            let mut rt = state.inner.lock().unwrap();
            let Some(account) = rt.active.clone() else {
                return Ok(());
            };
            let key = account.key();
            let Some(mut binding) = rt.config.bindings.get(&key).cloned() else {
                return Ok(());
            };
            let old_host_id = binding.host_id;
            let should_clear = match (old_host_id, host_id) {
                (Some(cur), Some(target)) => cur == target,
                (Some(_), None) => true,
                (None, _) => false,
            };
            if should_clear {
                binding.host_id = None;
                rt.update(|cfg| {
                    cfg.bindings.insert(key, binding);
                })?;
                rt.bump_binding_generation();
                old_host_id.map(|hid| (account, hid))
            } else {
                None
            }
        };
        if let Some((account, old_hid)) = cleared {
            state.clear_discovered_for_host(&account, old_hid);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn new_with_host_runtime_for_test(
        path: PathBuf,
        host_runtime: host_runtime::HostRuntime,
        account: Account,
        machine_id: Uuid,
        host_id: Option<Uuid>,
    ) -> Result<Self, String> {
        let provider: HostRuntimeProvider = Arc::new(move || Some(host_runtime.clone()));
        let state = LocalMcp::new_with_provider(path, provider, None)?;
        {
            let mut rt = state.inner.lock().unwrap();
            let key = account.key();
            rt.update(|cfg| {
                cfg.bindings.insert(
                    key,
                    AccountMachineBinding {
                        enabled: true,
                        machine_id,
                        machine_name: "TestPC".into(),
                        machine_token: "ch_harn_test".into(),
                        auto_present_on_focus: true,
                        auto_away_on_lock: true,
                        host_id,
                    },
                );
            })?;
            rt.active = Some(account);
        }
        Ok(Self(Ok(state)))
    }

    #[cfg(test)]
    pub(crate) fn binding_host_id_for_test(&self, account: &Account) -> Option<Uuid> {
        self.get()
            .ok()?
            .inner
            .lock()
            .unwrap()
            .config
            .bindings
            .get(&account.key())
            .and_then(|b| b.host_id)
    }
}

pub(crate) fn clear_account(service: &McpService) -> Result<(), String> {
    let mut rt = service.get()?.inner.lock().unwrap();
    rt.active = None;
    rt.reset_sessions();
    Ok(())
}

pub fn install(app: &AppHandle) {
    let app_handle = app.clone();
    let provider: HostRuntimeProvider = Arc::new(move || {
        app_handle
            .try_state::<crate::acp_host::AcpHostState>()
            .and_then(|acp| acp.runtime_if_initialized())
    });
    let product_version = app.package_info().version.to_string();
    let service = McpService(
        app.path()
            .app_config_dir()
            .map_err(|e| e.to_string())
            .and_then(|dir| {
                LocalMcp::new_with_version(
                    dir.join("local-mcp.json"),
                    provider,
                    None,
                    product_version,
                )
            }),
    );
    match service.get() {
        Ok(state) => {
            let port = state.inner.lock().unwrap().config.port;
            if let Err(e) = tauri::async_runtime::block_on(state.set_port(port)) {
                eprintln!("{e}");
            }
            presence::install(app, state.clone());
        }
        Err(e) => eprintln!("本机 MCP 配置读取失败，{e}"),
    }
    app.manage(service);
}

pub async fn shutdown(app: &AppHandle) {
    presence::stop(app);
    let service = app.state::<McpService>();
    if let Ok(state) = service.get() {
        let _serial = state.port_lock.lock().await;
        let listener = state.inner.lock().unwrap().listener.take();
        if let Some(listener) = listener {
            listener.shutdown().await;
        }
        let _ = state.away().await;
    }
}

#[tauri::command]
pub fn local_mcp_get_state(service: State<'_, McpService>) -> Result<Value, String> {
    Ok(service.get()?.inner.lock().unwrap().view())
}

#[tauri::command]
pub async fn local_mcp_list_hooks(
    service: State<'_, McpService>,
) -> Result<Vec<HarnessHookStatus>, String> {
    service
        .get()?
        .hooks(|config, home| Ok(hooks::list(config, home)))
        .await
}

#[tauri::command]
pub async fn local_mcp_install_hook(
    service: State<'_, McpService>,
    harness: String,
) -> Result<Vec<HarnessHookStatus>, String> {
    service
        .get()?
        .hooks(move |config, home| hooks::change(config, home, &harness, true))
        .await
}

#[tauri::command]
pub async fn local_mcp_uninstall_hook(
    service: State<'_, McpService>,
    harness: String,
) -> Result<Vec<HarnessHookStatus>, String> {
    service
        .get()?
        .hooks(move |config, home| hooks::change(config, home, &harness, false))
        .await
}

fn validate_account_server_url(raw: &str) -> Result<(), String> {
    let url = url::Url::parse(raw).map_err(|_| "服务器地址无效")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("服务器地址无效".into());
    }
    Ok(())
}

pub(crate) async fn set_account_with_acp_sync<F, Fut>(
    service: &McpService,
    account: Account,
    sync_acp: F,
    lookup_paired_host: impl FnOnce(&str, &str) -> Option<Option<Uuid>>,
) -> Result<Value, String>
where
    F: FnOnce(bool, String, String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let url_check = validate_account_server_url(&account.server_url);
    let account_uid = account.user_id.to_string();
    let switch_ticket = service.get().ok().map(LocalMcp::begin_account_switch);
    // 即使本机 MCP 配置损坏，也必须先将已登录身份同步到宿主运行时（或清除旧账号）。
    sync_acp(url_check.is_ok(), account.server_url.clone(), account_uid.clone()).await;

    let state = service.get()?;
    url_check?;
    let ticket = switch_ticket.unwrap_or_else(|| state.begin_account_switch());
    let target = state.commit_account_if_current(ticket, account.clone())?;
    if let Some(target) = target {
        state
            .verify_and_reconcile_whoami(&account, target, || {
                lookup_paired_host(&account.server_url, &account_uid)
            })
            .await?;
    }
    Ok(state.inner.lock().unwrap().view())
}

#[tauri::command]
pub async fn local_mcp_set_account(
    app: AppHandle,
    service: State<'_, McpService>,
    account: Account,
) -> Result<Value, String> {
    let app_for_sync = app.clone();
    set_account_with_acp_sync(
        &service,
        account,
        |url_ok, server_url, account_uid| async move {
            if let Some(acp) = app_for_sync.try_state::<crate::acp_host::AcpHostState>() {
                if url_ok {
                    let _ = acp
                        .set_active_account_verified(
                            &app_for_sync,
                            Some((&server_url, &account_uid)),
                            None,
                        )
                        .await;
                } else {
                    acp.clear_active_account();
                }
            }
        },
        |server_url, account_uid| {
            app.try_state::<crate::acp_host::AcpHostState>()
                .map(|acp| acp.current_paired_host_id(server_url, account_uid))
        },
    )
    .await
}

#[tauri::command]
pub fn local_mcp_clear_account(
    app: AppHandle,
    service: State<'_, McpService>,
) -> Result<(), String> {
    let cleared = clear_account(&service);
    if let Some(acp) = app.try_state::<crate::acp_host::AcpHostState>() {
        acp.clear_active_account();
    }
    cleared
}

#[tauri::command]
pub fn local_mcp_save_binding(
    service: State<'_, McpService>,
    account: Account,
    mut binding: AccountMachineBinding,
) -> Result<Value, String> {
    let state = service.get()?;
    let (view, cleared_old_host) = {
        let mut rt = state.inner.lock().unwrap();
        rt.check_account(&account)?;
        if !binding.machine_token.starts_with("ch_harn_") {
            return Err("机器凭据无效".into());
        }
        let previous_host_id = rt.binding().and_then(|cur| cur.host_id);
        // host_id 归属只能通过服务端配对验证接口写入或由 whoami 同步，防止本地伪造。
        let preserved_host_id = rt
            .binding()
            .filter(|cur| cur.machine_id == binding.machine_id)
            .and_then(|cur| cur.host_id);
        binding.host_id = preserved_host_id;
        rt.update(|cfg| {
            cfg.bindings.insert(account.key(), binding);
        })?;
        rt.reset_sessions();
        let cleared = previous_host_id.filter(|&old| preserved_host_id != Some(old));
        (rt.view(), cleared)
    };
    if let Some(old_hid) = cleared_old_host {
        state.clear_discovered_for_host(&account, old_hid);
    }
    Ok(view)
}

#[derive(Deserialize)]
pub struct Options {
    enabled: Option<bool>,
    machine_name: Option<String>,
    auto_present_on_focus: Option<bool>,
    auto_away_on_lock: Option<bool>,
}

#[tauri::command]
pub fn local_mcp_set_options(
    service: State<'_, McpService>,
    account: Account,
    machine_id: Uuid,
    options: Options,
) -> Result<Value, String> {
    let mut rt = service.get()?.inner.lock().unwrap();
    rt.check_binding(&account, machine_id)?;
    let mut binding = rt.binding().cloned().ok_or(NOT_ENABLED)?;
    if let Some(value) = options.enabled {
        binding.enabled = value;
    }
    if let Some(value) = options.machine_name {
        binding.machine_name = value;
    }
    if let Some(value) = options.auto_present_on_focus {
        binding.auto_present_on_focus = value;
    }
    if let Some(value) = options.auto_away_on_lock {
        binding.auto_away_on_lock = value;
    }
    rt.update(|cfg| {
        cfg.bindings.insert(account.key(), binding);
    })?;
    if options.enabled.is_some() {
        rt.reset_sessions();
    }
    Ok(rt.view())
}

#[tauri::command]
pub async fn local_mcp_set_port(
    service: State<'_, McpService>,
    port: u16,
) -> Result<Value, String> {
    service.get()?.set_port(port).await
}

#[tauri::command]
pub fn local_mcp_remove_binding(
    service: State<'_, McpService>,
    account: Account,
    machine_id: Uuid,
) -> Result<Value, String> {
    let state = service.get()?;
    let (view, removed_host_id) = {
        let mut rt = state.inner.lock().unwrap();
        rt.check_binding(&account, machine_id)?;
        let old_hid = rt.binding().and_then(|b| b.host_id);
        rt.update(|cfg| {
            cfg.bindings.remove(&account.key());
        })?;
        rt.reset_sessions();
        (rt.view(), old_hid)
    };
    if let Some(old_hid) = removed_host_id {
        state.clear_discovered_for_host(&account, old_hid);
    }
    Ok(view)
}

#[tauri::command]
pub async fn local_mcp_trigger_away(service: State<'_, McpService>) -> Result<(), String> {
    service.get()?.away().await
}

#[tauri::command]
pub fn local_mcp_set_tray_presence(app: AppHandle, enabled: bool, present: bool, away: bool) {
    crate::tray::set_presence(&app, enabled, present, away);
}

fn current_antigravity_harness_enabled(rt: &host_runtime::HostRuntime) -> Option<bool> {
    let scope = rt.resolve_personal_agent_scope(None, None).ok()?;
    let settings = rt.get_personal_agent_settings(&scope).ok()?;
    settings
        .harnesses
        .iter()
        .find(|h| h.id == "antigravity")
        .map(|h| h.enabled)
}

#[tauri::command]
pub async fn local_mcp_antigravity_sidecar_status(
    app: AppHandle,
    service: State<'_, McpService>,
    acp: State<'_, crate::acp_host::AcpHostState>,
) -> Result<host_runtime::antigravity::AntigravitySidecarStatus, String> {
    let _guard = match service.get() {
        Ok(state) => Some(state.hooks_lock.clone().lock_owned().await),
        Err(_) => None,
    };
    let rt = acp.bind_app(&app).clone();
    let enabled = current_antigravity_harness_enabled(&rt);
    tokio::task::spawn_blocking(move || rt.antigravity_sidecar_status(None, enabled))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn local_mcp_install_antigravity_sidecar(
    app: AppHandle,
    service: State<'_, McpService>,
    acp: State<'_, crate::acp_host::AcpHostState>,
) -> Result<host_runtime::antigravity::AntigravitySidecarStatus, String> {
    let _guard = match service.get() {
        Ok(state) => Some(state.hooks_lock.clone().lock_owned().await),
        Err(_) => None,
    };
    let rt = acp.bind_app(&app).clone();
    let enabled = current_antigravity_harness_enabled(&rt);
    rt.install_antigravity_sidecar(None, enabled).await
}

#[tauri::command]
pub async fn local_mcp_uninstall_antigravity_sidecar(
    app: AppHandle,
    service: State<'_, McpService>,
    acp: State<'_, crate::acp_host::AcpHostState>,
) -> Result<host_runtime::antigravity::AntigravitySidecarStatus, String> {
    let _guard = match service.get() {
        Ok(state) => Some(state.hooks_lock.clone().lock_owned().await),
        Err(_) => None,
    };
    let rt = acp.bind_app(&app).clone();
    let enabled = current_antigravity_harness_enabled(&rt);
    tokio::task::spawn_blocking(move || rt.uninstall_antigravity_sidecar(None, enabled))
        .await
        .map_err(|e| e.to_string())?
}

fn validate_hook_upgrade_results(results: &[OutdatedHookRefresh]) -> Result<(), String> {
    for item in results {
        if item.status == "error" || item.action == "error" {
            let detail = item
                .error
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Hook 自动更新失败");
            eprintln!(
                "[local_mcp] {} hook upgrade failed (status={}, action={}): {}",
                item.harness, item.status, item.action, detail
            );
            return Err(detail.to_string());
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn local_mcp_set_antigravity_enabled(
    app: AppHandle,
    service: State<'_, McpService>,
    acp: State<'_, crate::acp_host::AcpHostState>,
    enabled: bool,
) -> Result<host_runtime::antigravity::AntigravitySidecarStatus, String> {
    let _guard = match service.get() {
        Ok(state) => Some(state.hooks_lock.clone().lock_owned().await),
        Err(_) => None,
    };
    let rt = acp.bind_app(&app).clone();
    rt.verify_desktop_session_access()?;
    let scope = rt.resolve_personal_agent_scope(None, None)?;
    rt.update_personal_agent_settings(
        &scope,
        host_runtime::personal_agent::PersonalAgentLocalSettingsPatch {
            harnesses: Some(vec![host_runtime::personal_agent::HarnessTogglePatch {
                id: "antigravity".to_string(),
                enabled: Some(enabled),
                ..Default::default()
            }]),
            ..Default::default()
        },
    )?;
    if enabled {
        let _ = rt.ensure_sidecar_bridge().await;
        if let Ok(mcp_state) = service.get() {
            let path = mcp_state.inner.lock().unwrap().path.clone();
            let home_override = mcp_state.home_dir_override.clone();
            let refresh = tokio::task::spawn_blocking(move || {
                let config_dir = path
                    .parent()
                    .ok_or_else(|| "缺少本机 MCP 配置目录".to_string())?;
                let home_dir = home_override
                    .or_else(dirs::home_dir)
                    .ok_or_else(|| "无法获取用户目录".to_string())?;
                Ok::<_, String>(hooks::upgrade_outdated(
                    config_dir,
                    &home_dir,
                    &["antigravity".to_string()],
                ))
            })
            .await
            .map_err(|e| e.to_string())??;
            validate_hook_upgrade_results(&refresh)?;
        }
    }
    tokio::task::spawn_blocking(move || rt.antigravity_sidecar_status(None, Some(enabled)))
        .await
        .map_err(|e| e.to_string())?
}
