//! 桌面回环服务。机器凭据留在本机配置里，只有当前登录账号能接收请求。
mod hooks;
mod http;
mod presence;
#[cfg(test)]
mod tests;

use hooks::HarnessHookStatus;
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
                    port: if cfg!(windows) { 17421 } else { 17420 },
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
    server_url: String,
    user_id: Uuid,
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
    listener: Option<Listener>,
    error: Option<String>,
    sessions: VecDeque<(String, String)>,
    recent_mcp_done: VecDeque<(String, String, Instant)>,
}

impl Runtime {
    fn reset_sessions(&mut self) {
        self.generation += 1;
        self.sessions.clear();
        self.recent_mcp_done.clear();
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
        }));
        json!({
            "account": self.active, "binding": binding, "port": self.config.port, "local_secret": self.config.local_secret,
            "config_path": self.path, "hostname": hostname(), "running": self.listener.is_some(), "error": self.error,
        })
    }

    fn target(&self) -> Option<Target> {
        let binding = self.binding()?.clone();
        if !binding.enabled {
            return None;
        }
        Some(Target {
            generation: self.generation,
            server: self
                .active
                .as_ref()?
                .server_url
                .trim_end_matches('/')
                .into(),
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
struct Target {
    generation: u64,
    server: String,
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

#[derive(Clone)]
pub struct LocalMcp {
    inner: Arc<Mutex<Runtime>>,
    port_lock: Arc<tokio::sync::Mutex<()>>,
    hooks_lock: Arc<tokio::sync::Mutex<()>>,
    client: reqwest::Client,
}

impl LocalMcp {
    fn new(path: PathBuf) -> Result<Self, String> {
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
                listener: None,
                error: None,
                sessions: VecDeque::new(),
                recent_mcp_done: VecDeque::new(),
            })),
            port_lock: Default::default(),
            hooks_lock: Default::default(),
            client,
        })
    }

    async fn hooks(
        &self,
        action: impl FnOnce(&Path, &Path) -> Result<Vec<HarnessHookStatus>, String> + Send + 'static,
    ) -> Result<Vec<HarnessHookStatus>, String> {
        let path = self.inner.lock().unwrap().path.clone();
        let guard = self.hooks_lock.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let config_dir = path.parent().ok_or("缺少本机 MCP 配置目录")?;
            let home_dir = dirs::home_dir().ok_or("无法获取用户目录")?;
            action(config_dir, &home_dir)
        })
        .await
        .map_err(|e| e.to_string())?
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
}

pub fn install(app: &AppHandle) {
    let service = McpService(
        app.path()
            .app_config_dir()
            .map_err(|e| e.to_string())
            .and_then(|dir| LocalMcp::new(dir.join("local-mcp.json"))),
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

#[tauri::command]
pub async fn local_mcp_set_account(
    service: State<'_, McpService>,
    account: Account,
) -> Result<Value, String> {
    let state = service.get()?;
    let target = {
        let mut rt = state.inner.lock().unwrap();
        rt.active = None;
        rt.reset_sessions();
        let url = url::Url::parse(&account.server_url).map_err(|_| "服务器地址无效")?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host().is_none()
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err("服务器地址无效".into());
        }
        rt.active = Some(account.clone());
        rt.target()
    };
    if let Some(target) = target {
        let response = target
            .request(&state.client, reqwest::Method::GET, "whoami")
            .timeout(Duration::from_secs(4))
            .send()
            .await;
        // 网络故障保留本地绑定。只有明确失效或机器不匹配时才移除。
        let invalid = match response {
            Ok(r) if r.status().as_u16() == 401 => true,
            Ok(r) if r.status().is_success() => r
                .json::<Value>()
                .await
                .is_ok_and(|v| v["machine_id"] != json!(target.binding.machine_id)),
            _ => false,
        };
        let mut rt = state.inner.lock().unwrap();
        if target.generation != rt.generation {
            return Err("本机绑定已变更".into());
        }
        if invalid {
            rt.update(|cfg| {
                cfg.bindings.remove(&account.key());
            })?;
            rt.reset_sessions();
        }
    }
    Ok(state.inner.lock().unwrap().view())
}

#[tauri::command]
pub fn local_mcp_clear_account(service: State<'_, McpService>) -> Result<(), String> {
    let mut rt = service.get()?.inner.lock().unwrap();
    rt.active = None;
    rt.reset_sessions();
    Ok(())
}

#[tauri::command]
pub fn local_mcp_save_binding(
    service: State<'_, McpService>,
    account: Account,
    binding: AccountMachineBinding,
) -> Result<Value, String> {
    let mut rt = service.get()?.inner.lock().unwrap();
    rt.check_account(&account)?;
    if !binding.machine_token.starts_with("ch_harn_") {
        return Err("机器凭据无效".into());
    }
    rt.update(|cfg| {
        cfg.bindings.insert(account.key(), binding);
    })?;
    rt.reset_sessions();
    Ok(rt.view())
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
    let mut rt = service.get()?.inner.lock().unwrap();
    rt.check_binding(&account, machine_id)?;
    rt.update(|cfg| {
        cfg.bindings.remove(&account.key());
    })?;
    rt.reset_sessions();
    Ok(rt.view())
}

#[tauri::command]
pub async fn local_mcp_trigger_away(service: State<'_, McpService>) -> Result<(), String> {
    service.get()?.away().await
}

#[tauri::command]
pub fn local_mcp_set_tray_presence(app: AppHandle, enabled: bool, present: bool, away: bool) {
    crate::tray::set_presence(&app, enabled, present, away);
}
