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

impl Drop for Credentials {
    fn drop(&mut self) {
        // SAFETY: Overwriting `access` and `refresh` with zero bytes keeps UTF-8 valid.
        unsafe {
            store::zeroize_string(&mut self.access);
            store::zeroize_string(&mut self.refresh);
        }
    }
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

fn restore_checked(store: &Store, account: &Account, login: &str) -> Result<Value, String> {
    let restored = store.restore(account, login)?;
    if restored.is_object() && restored["revoked"].is_null() {
        match store.credentials_checked(account, login) {
            Ok(Some(_)) => {}
            Ok(None) | Err(store::CredentialsLoadError::Corrupted(_)) => {
                return store.restore(account, login);
            }
            Err(store::CredentialsLoadError::Storage(err)) => return Err(err),
        }
    }
    Ok(restored)
}

#[tauri::command]
pub async fn native_restore(
    core: State<'_, Core>,
    account: Account,
    login: String,
) -> Result<Value, String> {
    account.validate()?;
    {
        let active = core.active.lock().unwrap();
        if let Some(session) = active
            .as_ref()
            .filter(|s| s.account == account && s.login == login)
        {
            session.flush_background(&mut session.view.lock().unwrap());
        }
    }
    restore_checked(&core.store, &account, &login)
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

fn load_attach_credentials(
    store: &Store,
    account: &Account,
    login: &str,
) -> Result<Result<Credentials, Value>, String> {
    match store.credentials_checked(account, login) {
        Ok(Some(auth)) => Ok(Ok(auth)),
        Ok(None) | Err(store::CredentialsLoadError::Corrupted(_)) => Ok(Err(json!({
            "event": "frame",
            "frame": {"type": "force_logout", "reason": "session_revoked"}
        }))),
        Err(store::CredentialsLoadError::Storage(err)) => Err(err),
    }
}

fn woken_force_logout_event(
    stopped: bool,
    store: &Store,
    account: &Account,
    login: &str,
) -> Result<Option<Value>, String> {
    let restored = store.restore(account, login)?;
    let revoked = if restored.is_null() {
        Some("session_revoked")
    } else {
        restored["revoked"].as_str()
    };
    if stopped || revoked.is_some() {
        let reason = revoked.unwrap_or("session_revoked");
        return Ok(Some(json!({
            "event": "frame",
            "frame": {"type": "force_logout", "reason": reason}
        })));
    }
    Ok(None)
}

fn clear_orphaned_holds(view: &mut View) -> bool {
    let had_held = !view.held_batches.is_empty();
    view.held_batches.clear();
    had_held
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
    let session = {
        let mut active = core.active.lock().unwrap();
        if active
            .as_ref()
            .is_some_and(|s| s.account == account && s.login == login && !s.stopped())
        {
            active.as_ref().unwrap().clone()
        } else {
            if let Some(previous) = active.take() {
                previous.close()
            }
            let auth = match load_attach_credentials(&core.store, &account, &login)? {
                Ok(auth) => auth,
                Err(force_logout) => {
                    events.send(force_logout).map_err(|e| e.to_string())?;
                    return Ok(());
                }
            };
            let (send, rx) = mpsc::channel(256);
            let (stop, mut stop_rx) = watch::channel(false);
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
            *active = Some(s.clone());
            let spawned = s.clone();
            tauri::async_runtime::spawn(async move {
                tokio::select! {
                    biased;
                    _ = stop_rx.changed() => {},
                    _ = socket::run(spawned, rx) => {},
                }
            });
            s
        }
    };
    let access = session.auth.lock().await.access.clone();
    if let Some(force_logout) = woken_force_logout_event(
        session.stopped(),
        &session.store,
        &session.account,
        &session.login,
    )? {
        events.send(force_logout).map_err(|e| e.to_string())?;
        return Ok(());
    }
    let items = session.store.pending(&session.account)?;
    let had_held = {
        let mut view = session.view.lock().unwrap();
        if session.stopped() {
            drop(view);
            let force_logout = woken_force_logout_event(
                true,
                &session.store,
                &session.account,
                &session.login,
            )?
            .unwrap();
            events.send(force_logout).map_err(|e| e.to_string())?;
            return Ok(());
        }
        let had_held = clear_orphaned_holds(&mut view);
        session.flush_background(&mut view);
        view.id = id;
        view.generation = generation;
        view.channel = Some(events);
        view.emit(json!({"event":"access","access":access}));
        view.emit(json!({"event":"outbox","items":items}));
        if view.connected {
            view.emit(json!({"event":"open"}));
            view.emit(json!({"event":"frame","frame":{"type":"presence_init","online":view.online}}));
        }
        had_held
    };
    if had_held {
        session.queued.notify_one();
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

fn clear_view_and_store_snapshot(
    view: &mut View,
    store: &Store,
    account: &Account,
    login: &str,
) -> Result<(), String> {
    view.dirty_snapshot = None;
    store.clear_snapshot(account, login)
}

#[tauri::command]
pub async fn native_clear_snapshot(core: State<'_, Core>, id: String) -> Result<(), String> {
    let s = core.current(&id)?;
    let mut view = s.view.lock().unwrap();
    clear_view_and_store_snapshot(&mut view, &s.store, &s.account, &s.login)
}

#[tauri::command]
pub async fn native_online(core: State<'_, Core>, id: String) -> Result<(), String> {
    let s = core.current(&id)?;
    if !s.view.lock().unwrap().connected {
        s.reconnect.notify_one()
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn clear_orphaned_holds_empties_stale_batches_and_reports_whether_any_existed() {
        let mut view = View::default();
        assert!(!clear_orphaned_holds(&mut view));
        view.held_batches.insert("batch-1".into());
        view.held_batches.insert("batch-2".into());
        assert!(clear_orphaned_holds(&mut view));
        assert!(view.held_batches.is_empty());
        assert!(!clear_orphaned_holds(&mut view));
    }

    #[test]
    fn restore_checked_and_attach_credentials_surface_corrupted_rows() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let account = Account {
            server: "https://chat.invalid".into(),
            user_id: "00000000-0000-0000-0000-000000000001".into(),
        };
        let auth = Credentials {
            access: "a1".into(),
            refresh: "r1".into(),
            user: json!({"id": account.user_id}),
        };
        store.save_login(&account, "native:1", &auth).unwrap();
        assert_eq!(
            restore_checked(&store, &account, "native:1").unwrap()["revoked"],
            Value::Null
        );

        // 模拟被篡改的凭据；native_restore 应立即标为 credentials_corrupted
        store.corrupt_credentials_for_test(&account, "native:1");
        let restored = restore_checked(&store, &account, "native:1").unwrap();
        assert_eq!(restored["revoked"], "credentials_corrupted");

        // 模拟 native_attach 遇到未提前检查的损坏凭据，应返回 force_logout 而不是循环重试
        store.save_login(&account, "native:2", &auth).unwrap();
        store.corrupt_credentials_for_test(&account, "native:2");
        let event = load_attach_credentials(&store, &account, "native:2")
            .unwrap()
            .err()
            .expect("corrupted row must yield force_logout");
        assert_eq!(event["frame"]["type"], "force_logout");
        assert_eq!(event["frame"]["reason"], "session_revoked");
        assert_eq!(
            store.restore(&account, "native:2").unwrap()["revoked"],
            "credentials_corrupted"
        );
    }

    #[tokio::test]
    async fn woken_attach_awaits_concurrent_refresh_and_propagates_revocation() {
        let store = Arc::new(Store::open(Path::new(":memory:")).unwrap());
        let account = Account {
            server: "https://chat.invalid".into(),
            user_id: "00000000-0000-0000-0000-000000000002".into(),
        };
        let auth = Credentials {
            access: "old-access".into(),
            refresh: "old-refresh".into(),
            user: json!({"id": account.user_id}),
        };
        store.save_login(&account, "native:2", &auth).unwrap();

        let mutex = Arc::new(tokio::sync::Mutex::new(auth));
        let guard = mutex.lock().await;
        let waiter_mutex = mutex.clone();
        let waiter = tokio::spawn(async move { waiter_mutex.lock().await.access.clone() });
        tokio::task::yield_now().await;

        // 模拟并发 refresh 成功轮换 access 后释放锁
        {
            let mut g = guard;
            g.access = "new-access".into();
        }
        assert_eq!(waiter.await.unwrap(), "new-access");
        assert!(woken_force_logout_event(false, &store, &account, "native:2")
            .unwrap()
            .is_none());

        // 模拟并发 refresh 将会话吊销（stop = true + store.revoke）
        store.revoke(&account, "native:2", "disabled").unwrap();
        let event = woken_force_logout_event(true, &store, &account, "native:2")
            .unwrap()
            .expect("revoked session must yield force_logout");
        assert_eq!(event["frame"]["type"], "force_logout");
        assert_eq!(event["frame"]["reason"], "disabled");
    }

    #[test]
    fn clear_view_and_store_snapshot_resets_dirty_and_persisted_snapshot() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let account = Account {
            server: "https://chat.invalid".into(),
            user_id: "00000000-0000-0000-0000-000000000003".into(),
        };
        let auth = Credentials {
            access: "a3".into(),
            refresh: "r3".into(),
            user: json!({"id": account.user_id}),
        };
        store.save_login(&account, "native:3", &auth).unwrap();
        store
            .save_snapshot(&account, "native:3", r#"{"messages":{"c1":[{"id":"m1"}]}}"#)
            .unwrap();
        store
            .save_item(&account, "pending-1", &json!({"clientMsgId": "pending-1"}))
            .unwrap();
        let mut view = View {
            dirty_snapshot: Some(json!({"stale": true})),
            ..View::default()
        };

        clear_view_and_store_snapshot(&mut view, &store, &account, "native:3").unwrap();
        assert!(view.dirty_snapshot.is_none());
        assert!(store.snapshot(&account).is_none());
        assert_eq!(store.pending(&account).unwrap().len(), 1);
    }
}
