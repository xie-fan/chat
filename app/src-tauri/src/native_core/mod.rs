//! Windows 中的长连接与登录会话由宿主持有。重建 WebView 时只替换事件通道。
mod cache;
pub mod http;
mod outbox;
pub mod socket;
mod store;
pub mod window;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use store::Store;
use tauri::{ipc::Channel, AppHandle, Manager, State};
use tokio::sync::{mpsc, watch, Notify};
use uuid::Uuid;
pub use window::{hide, reveal, window_destroyed};

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    server: String,
    user_id: String,
}

impl Account {
    fn key(&self) -> String {
        format!("{}|{}", self.server, self.user_id)
    }

    fn validate(&self) -> Result<(), String> {
        let url = url::Url::parse(&self.server).map_err(|_| "服务器地址无效")?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host().is_none()
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || Uuid::parse_str(&self.user_id).is_err()
        {
            return Err("服务器或账号无效".into());
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Credentials {
    access: String,
    refresh: String,
    user: Value,
}

#[derive(Default)]
struct View {
    id: String,
    generation: u64,
    channel: Option<Channel<Value>>,
    connected: bool,
    online: HashSet<String>,
    watermarks: HashMap<String, i64>,
    syncing: HashMap<String, socket::SyncJob>,
    held_batches: HashSet<String>,
    notify: bool,
    preview: bool,
    machine: Option<String>,
    // 后台会话期间的通知与过期补提醒去重（切号/退出随 Session 重建自动清空）。
    shown_reminders: HashSet<String>,
    resolved_reminders: HashSet<String>,
    // 仅在托盘有消息到达的一小段时间内持有，合并写入后释放。
    dirty_snapshot: Option<Value>,
}

impl View {
    fn emit(&self, event: Value) {
        if let Some(channel) = &self.channel {
            let _ = channel.send(event);
        }
    }
}

struct Session {
    app: AppHandle,
    store: Arc<Store>,
    client: reqwest::Client,
    account: Account,
    login: String,
    auth: tokio::sync::Mutex<Credentials>,
    view: Mutex<View>,
    stop: watch::Sender<bool>,
    send: mpsc::Sender<Value>,
    queued: Notify,
    reconnect: Notify,
    sync: tokio::sync::Semaphore,
}

impl Session {
    fn close(&self) {
        self.stop.send_replace(true);
        let mut view = self.view.lock().unwrap();
        self.flush_background(&mut view);
        view.channel = None;
    }

    fn stopped(&self) -> bool {
        *self.stop.borrow()
    }

    fn revoke(&self, reason: &str) {
        let mut view = self.view.lock().unwrap();
        if self.stopped() {
            return;
        }
        self.stop.send_replace(true);
        view.connected = false;
        view.dirty_snapshot = None;
        if let Err(err) = self.store.revoke(&self.account, &self.login, reason) {
            eprintln!("清理会话失败 {err}")
        }
        view.emit(json!({"event":"frame","frame":{"type":"force_logout","reason":reason}}));
        drop(view);
        if let Some(service) = self.app.try_state::<crate::local_mcp::McpService>() {
            let _ = crate::local_mcp::clear_account(&service);
        }
        if let Some(acp) = self.app.try_state::<crate::acp_host::AcpHostState>() {
            acp.clear_active_account();
        }
        crate::tray::set_presence(&self.app, false, false, true);
    }
}

pub struct Core {
    active: Mutex<Option<Arc<Session>>>,
    store: Arc<Store>,
    client: reqwest::Client,
    window: Mutex<window::Lifecycle>,
}

impl Core {
    pub fn install(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
        let dir = app.path().app_local_data_dir()?;
        std::fs::create_dir_all(&dir)?;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        app.manage(Core {
            active: Mutex::default(),
            store: Arc::new(Store::open(&dir.join("client.sqlite3"))?),
            client,
            window: Mutex::default(),
        });
        Ok(())
    }

    fn current(&self, id: &str) -> Result<Arc<Session>, String> {
        let active = self.active.lock().unwrap();
        let session = active.as_ref().ok_or("尚未登录")?;
        if session.stopped() || session.view.lock().unwrap().id != id {
            return Err("登录会话已切换".into());
        }
        Ok(session.clone())
    }

    // 托盘菜单在没有前端监听器时仍可切换在场状态。
    pub fn set_background_presence(&self, here: bool) -> bool {
        let Some(session) = self.active.lock().unwrap().clone() else {
            return false;
        };
        let machine = {
            let view = session.view.lock().unwrap();
            if session.stopped() || view.channel.is_some() {
                return false;
            }
            let Some(machine) = view.machine.clone() else {
                return false;
            };
            machine
        };
        tauri::async_runtime::spawn(async move {
            let payload = json!({"token_id":here.then_some(&machine)});
            if let Ok(presence) = session
                .json_request(
                    reqwest::Method::PUT,
                    "/harness/presence",
                    Some(payload.to_string()),
                )
                .await
            {
                if !session.stopped() {
                    let present = &presence["present_token_id"];
                    crate::tray::set_presence(
                        &session.app,
                        true,
                        *present == machine,
                        present.is_null(),
                    );
                }
            }
        });
        true
    }

    pub fn shutdown(&self) {
        if let Some(session) = self.active.lock().unwrap().take() {
            session.close()
        }
    }

    pub(crate) async fn access_token_for(&self, server_url: &str, user_id: &str) -> Option<String> {
        let norm = host_runtime::personal_agent::normalize_server_url(server_url);
        let session = {
            let active = self.active.lock().unwrap();
            active
                .as_ref()
                .filter(|s| {
                    !s.stopped()
                        && host_runtime::personal_agent::normalize_server_url(&s.account.server)
                            == norm
                        && s.account.user_id == user_id
                })
                .cloned()
        }?;
        let access = session.auth.lock().await.access.clone();
        (!access.trim().is_empty()).then_some(access)
    }
}

#[tauri::command]
pub async fn native_boot(core: State<'_, Core>) -> Result<Value, String> {
    let resume = core.window.lock().unwrap().resume.take();
    // 页面整页刷新或手动换服务器时，旧 WebView 可能来不及发送 stop。
    if resume.is_none() {
        core.shutdown();
    }
    Ok(resume.unwrap_or(Value::Null))
}

// WebView 仅保存登录标识和用户资料。真实 refresh token 只在登录响应中经过一次 IPC。
#[tauri::command]
pub async fn native_save_login(
    core: State<'_, Core>,
    account: Account,
    credentials: Credentials,
) -> Result<String, String> {
    account.validate()?;
    if credentials.user["id"] != account.user_id
        || credentials.refresh.is_empty()
        || credentials.access.is_empty()
    {
        return Err("本机账号无效".into());
    }
    let login = format!("native:{}", Uuid::new_v4());
    let mut active = core.active.lock().unwrap();
    core.store.save_login(&account, &login, &credentials)?;
    if active.as_ref().is_some_and(|s| s.account == account) {
        if let Some(previous) = active.take() {
            previous.close();
        }
    }
    Ok(login)
}

#[tauri::command]
pub async fn native_restore(
    core: State<'_, Core>,
    account: Account,
    login: String,
) -> Result<Value, String> {
    account.validate()?;
    let active = core.active.lock().unwrap();
    if let Some(session) = active
        .as_ref()
        .filter(|s| s.account == account && s.login == login)
    {
        session.flush_background(&mut session.view.lock().unwrap());
    }
    core.store.restore(&account, &login)
}

#[tauri::command]
pub async fn native_forget(
    core: State<'_, Core>,
    account: Account,
    login: String,
    logout: bool,
) -> Result<(), String> {
    account.validate()?;
    let mut active = core.active.lock().unwrap();
    if active
        .as_ref()
        .is_some_and(|s| s.account == account && s.login == login)
    {
        if let Some(session) = active.take() {
            session.close();
        }
    }
    let saved = if logout {
        core.store.credentials(&account, &login).ok().flatten()
    } else {
        None
    };
    core.store.clear(&account, &login)?;
    if let Some(credentials) = saved {
        let client = core.client.clone();
        tauri::async_runtime::spawn(async move {
            let _ = client
                .post(format!("{}/v1/auth/logout", account.server))
                .json(&json!({"refresh_token":credentials.refresh}))
                .timeout(Duration::from_secs(10))
                .send()
                .await;
        });
    }
    Ok(())
}

#[tauri::command]
pub async fn native_attach(
    app: AppHandle,
    core: State<'_, Core>,
    account: Account,
    login: String,
    id: String,
    generation: u64,
    events: Channel<Value>,
) -> Result<(), String> {
    account.validate()?;
    if !login.starts_with("native:") {
        return Err("本机账号无效".into());
    }
    let mut active = core.active.lock().unwrap();
    let mut start = None;
    if !active
        .as_ref()
        .is_some_and(|s| s.account == account && s.login == login && !s.stopped())
    {
        if let Some(previous) = active.take() {
            previous.close()
        }
        let Some(auth) = core.store.credentials(&account, &login)? else {
            let frame = json!({"type":"force_logout", "reason":"session_revoked"});
            events
                .send(json!({"event":"frame", "frame":frame}))
                .map_err(|e| e.to_string())?;
            return Ok(());
        };
        let (send, rx) = mpsc::channel(256);
        let (stop, stop_rx) = watch::channel(false);
        let s = Arc::new(Session {
            app,
            store: core.store.clone(),
            client: core.client.clone(),
            account,
            login,
            auth: tokio::sync::Mutex::new(auth),
            view: Mutex::default(),
            send,
            stop,
            queued: Notify::new(),
            reconnect: Notify::new(),
            sync: tokio::sync::Semaphore::new(3),
        });
        start = Some((s, rx, stop_rx));
    }
    let session = match start.as_ref() {
        Some((session, _, _)) => session.clone(),
        None => active.as_ref().unwrap().clone(),
    };
    let auth = session.auth.try_lock().ok();
    let mut view = session.view.lock().unwrap();
    let items = session.store.pending(&session.account)?;
    session.flush_background(&mut view);
    view.id = id;
    view.generation = generation;
    view.channel = Some(events);
    if let Some(auth) = auth {
        view.emit(json!({"event":"access","access":auth.access}));
    }
    view.emit(json!({"event":"outbox","items":items}));
    if view.connected {
        view.emit(json!({"event":"open"}));
        view.emit(json!({"event":"frame","frame":{"type":"presence_init","online":view.online}}));
    }
    if let Some((s, rx, mut stop)) = start {
        *active = Some(s.clone());
        tauri::async_runtime::spawn(async move {
            tokio::select! {
                biased;
                _ = stop.changed() => {},
                _ = socket::run(s, rx) => {},
            }
        });
    }
    Ok(())
}

#[tauri::command]
pub async fn native_stop(core: State<'_, Core>, id: String) -> Result<(), String> {
    let mut active = core.active.lock().unwrap();
    if active
        .as_ref()
        .is_some_and(|s| s.view.lock().unwrap().id == id)
    {
        if let Some(session) = active.take() {
            session.close()
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn native_send(core: State<'_, Core>, id: String, frame: Value) -> Result<(), String> {
    let s = core.current(&id)?;
    if !frame.is_object() || frame["type"] == "send_message" {
        return Err("消息须经发送队列提交".into());
    }
    s.send
        .send(frame)
        .await
        .map_err(|_| "连接已关闭".to_string())
}

#[tauri::command]
pub async fn native_queue(
    core: State<'_, Core>,
    id: String,
    client_id: String,
    item: Option<Value>,
) -> Result<(), String> {
    let s = core.current(&id)?;
    let view = s.view.lock().unwrap();
    if s.stopped() || view.id != id {
        return Err("会话已切换".into());
    }
    if let Some(item) = item {
        if item["clientMsgId"] != client_id
            || item["optimistic"]["sender_id"] != s.account.user_id
            || !item["convId"].is_string()
        {
            return Err("待发消息与账号不符".into());
        }
        s.store.save_item(&s.account, &client_id, &item)?;
    } else {
        s.store.remove_item(&s.account, &client_id)?;
    }
    s.queued.notify_one();
    Ok(())
}

#[tauri::command]
pub async fn native_hold_batch(
    core: State<'_, Core>,
    id: String,
    batch_id: String,
    hold: bool,
) -> Result<(), String> {
    let s = core.current(&id)?;
    let mut view = s.view.lock().unwrap();
    if s.stopped() || view.id != id {
        return Err("会话已切换".into());
    }
    if hold {
        view.held_batches.insert(batch_id);
    } else if view.held_batches.remove(&batch_id) {
        drop(view);
        s.queued.notify_one();
    }
    Ok(())
}

#[tauri::command]
pub async fn native_snapshot(
    core: State<'_, Core>,
    id: String,
    snapshot: String,
) -> Result<(), String> {
    let s = core.current(&id)?;
    let view = s.view.lock().unwrap();
    if s.stopped() || view.id != id || view.channel.is_none() {
        return Err("界面已关闭".into());
    }
    s.store.save_snapshot(&s.account, &s.login, &snapshot)
}

#[tauri::command]
pub async fn native_online(core: State<'_, Core>, id: String) -> Result<(), String> {
    let s = core.current(&id)?;
    if !s.view.lock().unwrap().connected {
        s.reconnect.notify_one()
    }
    Ok(())
}
