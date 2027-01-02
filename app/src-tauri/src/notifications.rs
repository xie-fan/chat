use tauri::AppHandle;

#[cfg(desktop)]
use tauri::{Emitter, Manager};

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    pub(crate) conv_id: String,
    pub(crate) session: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) message_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) server_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) user_id: Option<String>,
}

#[allow(dead_code)]
pub(crate) fn normalize_server_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut url = url::Url::parse(trimmed).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let path = url.path().trim_end_matches('/').to_string();
    url.set_path(&path);
    Some(url.to_string().trim_end_matches('/').to_string())
}

#[cfg(target_os = "android")]
struct AndroidNotifications(tauri::plugin::PluginHandle<tauri::Wry>);

#[cfg(target_os = "android")]
pub fn init() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    use tauri::Manager;
    tauri::plugin::Builder::new("chat_notifications")
        .setup(|app, api| {
            let handle = api.register_android_plugin("com.chat.app", "ChatNotificationsPlugin")?;
            app.manage(AndroidNotifications(handle));
            Ok(())
        })
        .build()
}

#[tauri::command]
pub async fn notification_permission(
    app: AppHandle,
    request: Option<bool>,
) -> Result<&'static str, String> {
    let request = request.unwrap_or(false);
    #[cfg(target_os = "android")]
    {
        use tauri::Manager;
        let command = if request {
            "requestPermission"
        } else {
            "permission"
        };
        let state: String = app
            .state::<AndroidNotifications>()
            .0
            .run_mobile_plugin_async(command, ())
            .await
            .map_err(|e| e.to_string())?;
        Ok(match state.as_str() {
            "granted" => "granted",
            "denied" => "denied",
            _ => "default",
        })
    }
    #[cfg(target_os = "macos")]
    {
        use mac_usernotifications::{get_notification_settings, AuthorizationStatus};
        let _ = app;
        let settings = get_notification_settings()
            .await
            .map_err(|e| e.to_string())?;
        Ok(match settings.authorization_status {
            AuthorizationStatus::Authorized
            | AuthorizationStatus::Provisional
            | AuthorizationStatus::Ephemeral => "granted",
            AuthorizationStatus::Denied => "denied",
            AuthorizationStatus::NotDetermined if request => {
                if request_mac_auth().await? {
                    "granted"
                } else {
                    "denied"
                }
            }
            AuthorizationStatus::NotDetermined => "default",
            AuthorizationStatus::Unknown => "unavailable",
        })
    }
    #[cfg(target_os = "windows")]
    {
        use windows::UI::Notifications::{NotificationSetting, ToastNotificationManager};
        let _ = request;
        let notifier = ToastNotificationManager::CreateToastNotifierWithId(
            &windows::core::HSTRING::from(windows_app_id(&app)),
        )
        .map_err(|e| e.to_string())?;
        let setting = match notifier.Setting() {
            Ok(setting) => setting,
            Err(error) if error.code() == windows::core::HRESULT(0x80070490u32 as i32) => {
                NotificationSetting::Enabled
            }
            Err(error) => return Err(error.to_string()),
        };
        Ok(if setting == NotificationSetting::Enabled {
            "granted"
        } else {
            "denied"
        })
    }
    #[cfg(target_os = "linux")]
    {
        let _ = (app, request);
        Ok("granted")
    }
    #[cfg(not(any(
        target_os = "android",
        target_os = "macos",
        target_os = "windows",
        target_os = "linux"
    )))]
    {
        let _ = (app, request);
        Ok("unavailable")
    }
}

#[tauri::command]
pub async fn show_chat_notification(
    app: AppHandle,
    title: String,
    body: String,
    target: Option<Target>,
    android_account: Option<String>,
    android_message_id: Option<String>,
) -> Result<bool, String> {
    #[cfg(target_os = "android")]
    {
        use tauri::Manager;
        let conv_id = target.as_ref().map(|t| t.conv_id.clone());
        let msg_id = android_message_id.or_else(|| target.and_then(|t| t.message_id));
        app.state::<AndroidNotifications>()
            .0
            .run_mobile_plugin_async(
                "show",
                serde_json::json!({
                    "title": title, "body": body, "convId": conv_id,
                    "account": android_account,
                    "messageId": msg_id,
                }),
            )
            .await
            .map_err(|e| e.to_string())
    }
    #[cfg(desktop)]
    {
        let _ = (android_account, android_message_id);
        show_desktop(app, title, body, target).await.map(|()| true)
    }
    #[cfg(all(not(desktop), not(target_os = "android")))]
    {
        let _ = (app, title, body, target, android_account, android_message_id);
        Ok(false)
    }
}

#[cfg(target_os = "android")]
#[tauri::command]
pub async fn android_push_registration(
    app: AppHandle,
    account: Option<String>,
    server: Option<String>,
    enabled: bool,
) -> Result<Option<serde_json::Value>, String> {
    use tauri::Manager;
    app.state::<AndroidNotifications>()
        .0
        .run_mobile_plugin_async(
            "androidPushRegistration",
            serde_json::json!({ "account": account, "server": server, "enabled": enabled }),
        )
        .await
        .map_err(|e| e.to_string())
}

#[cfg(target_os = "android")]
#[tauri::command]
pub async fn listen_for_android_notification_open(
    app: AppHandle,
    account: String,
    channel: tauri::ipc::Channel<serde_json::Value>,
) -> Result<(), String> {
    use tauri::Manager;
    app.state::<AndroidNotifications>()
        .0
        .run_mobile_plugin_async(
            "listenForNotificationOpen",
            serde_json::json!({ "account": account, "channel": channel }),
        )
        .await
        .map_err(|e| e.to_string())
}

#[cfg(desktop)]
fn activate(app: &AppHandle, target: Option<Target>) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        #[cfg(target_os = "linux")]
        crate::tray::reveal_notification(&handle);
        #[cfg(not(target_os = "linux"))]
        crate::tray::reveal(&handle);
        if let Some(target) = target {
            if let Some(window) = handle.get_webview_window("main") {
                let _ = window.emit("chat-notification-open", target);
            }
        }
    });
}

#[cfg(target_os = "linux")]
pub async fn show_desktop(
    app: AppHandle,
    title: String,
    body: String,
    target: Option<Target>,
) -> Result<(), String> {
    let notification = notify_rust::Notification::new()
        .appname("Chat")
        .summary(&title)
        .body(&body)
        .action("default", "打开 Chat")
        .show_async()
        .await
        .map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn(async move {
        notification
            .wait_for_action_async(|response| {
                if matches!(response, notify_rust::NotificationResponse::Default) {
                    activate(&app, target);
                }
            })
            .await;
    });
    Ok(())
}

// mac-usernotifications 只申请 Alert|Sound；不申请 Badge 时 Dock 角标不显示。
#[cfg(target_os = "macos")]
async fn request_mac_auth() -> Result<bool, String> {
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_foundation::NSError;
    use objc2_user_notifications::{UNAuthorizationOptions, UNUserNotificationCenter};
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = std::sync::Mutex::new(Some(tx));
    UNUserNotificationCenter::currentNotificationCenter()
        .requestAuthorizationWithOptions_completionHandler(
            UNAuthorizationOptions::Alert
                | UNAuthorizationOptions::Sound
                | UNAuthorizationOptions::Badge,
            &RcBlock::new(move |granted: Bool, _: *mut NSError| {
                if let Some(tx) = tx.lock().ok().and_then(|mut tx| tx.take()) {
                    let _ = tx.send(granted.as_bool());
                }
            }),
        );
    rx.await.map_err(|e| e.to_string())
}

#[cfg(target_os = "macos")]
pub async fn show_desktop(
    app: AppHandle,
    title: String,
    body: String,
    target: Option<Target>,
) -> Result<(), String> {
    let notification = mac_usernotifications::Notification::new()
        .title(title)
        .message(body)
        .timeout(std::time::Duration::from_secs(24 * 60 * 60))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn(async move {
        if let Ok(response) = notification.response().await {
            if response.is_default_action() {
                activate(&app, target);
            }
        }
    });
    Ok(())
}

#[cfg(target_os = "windows")]
fn windows_app_id(app: &AppHandle) -> &str {
    use tauri_winrt_notification::Toast;
    let is_unbundled = tauri::utils::platform::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf))
        .is_some_and(|dir| dir.ends_with("target/debug") || dir.ends_with("target/release"));
    if is_unbundled {
        Toast::POWERSHELL_APP_ID
    } else {
        &app.config().identifier
    }
}

#[cfg(target_os = "windows")]
#[derive(Default)]
pub struct WindowsActivation(std::sync::Mutex<ActivationState>);

#[cfg(target_os = "windows")]
#[derive(Default)]
struct ActivationState {
    ready: bool,
    parked: bool,
    pending: Option<Option<Target>>,
}

#[cfg(target_os = "windows")]
pub(crate) fn window_parked(app: &AppHandle) {
    let activation = app.state::<WindowsActivation>();
    let mut state = activation.0.lock().unwrap();
    state.ready = false;
    state.parked = true;
}

#[cfg(target_os = "windows")]
fn activation_url(target: Option<&Target>) -> String {
    let mut url = url::Url::parse("chat://open").unwrap();
    if let Some(target) = target {
        let mut pairs = url.query_pairs_mut();
        pairs
            .append_pair("conv", &target.conv_id)
            .append_pair("session", &target.session.to_string());
        if let Some(mid) = target
            .message_id
            .as_deref()
            .filter(|s| uuid::Uuid::parse_str(s).is_ok())
        {
            pairs.append_pair("mid", mid);
            if let Some(seq) = target.message_seq.filter(|&seq| seq > 0) {
                pairs.append_pair("seq", &seq.to_string());
            }
        }
        if let (Some(srv), Some(uid)) = (
            target.server_url.as_deref().and_then(normalize_server_url),
            target
                .user_id
                .as_deref()
                .and_then(|s| uuid::Uuid::parse_str(s).ok())
                .map(|u| u.to_string()),
        ) {
            pairs.append_pair("srv", &srv).append_pair("uid", &uid);
        }
    }
    url.into()
}

#[cfg(target_os = "windows")]
fn parse_activation_url(raw: &str) -> Option<Option<Target>> {
    let url = url::Url::parse(raw).ok()?;
    if url.scheme() != "chat" || url.host_str() != Some("open")
        || !matches!(url.path(), "" | "/") || url.port().is_some()
        || !url.username().is_empty() || url.password().is_some() || url.fragment().is_some()
    {
        return None;
    }
    let mut conv = None;
    let mut session = None;
    let mut message_id = None;
    let mut message_seq = None;
    let mut server_url = None;
    let mut user_id = None;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "conv" if conv.is_none() => conv = Some(uuid::Uuid::parse_str(&value).ok()?.to_string()),
            "session" if session.is_none() => session = Some(value.parse::<u64>().ok()?),
            "mid" if message_id.is_none() => message_id = Some(uuid::Uuid::parse_str(&value).ok()?.to_string()),
            "seq" if message_seq.is_none() => {
                let seq = value.parse::<i64>().ok()?;
                if seq <= 0 {
                    return None;
                }
                message_seq = Some(seq);
            }
            "srv" if server_url.is_none() => server_url = Some(normalize_server_url(&value)?),
            "uid" if user_id.is_none() => user_id = Some(uuid::Uuid::parse_str(&value).ok()?.to_string()),
            _ => return None,
        }
    }
    if message_seq.is_some() && message_id.is_none() {
        return None;
    }
    match (conv, session) {
        (None, None) if message_id.is_none() && server_url.is_none() && user_id.is_none() => Some(None),
        (Some(conv_id), Some(session)) if server_url.is_some() == user_id.is_some() => Some(Some(Target {
            conv_id,
            session,
            message_id,
            message_seq,
            server_url,
            user_id,
        })),
        _ => None,
    }
}

#[cfg(target_os = "windows")]
pub fn handle_windows_args(app: &AppHandle, args: Vec<String>) -> bool {
    for arg in args.into_iter().skip(1) {
        if let Some(target) = parse_activation_url(&arg) {
            let state = app.state::<WindowsActivation>();
            let mut state = state.0.lock().unwrap();
            if state.ready {
                drop(state);
                activate(app, target);
            } else {
                state.pending = Some(target);
                drop(state);
                crate::tray::reveal(app);
            }
            return true;
        }
    }
    false
}

#[cfg(target_os = "windows")]
fn resolve_windows_pending(
    pending: Option<Option<Target>>,
    parked: bool,
    session: u64,
    server_url: Option<&str>,
    user_id: Option<&str>,
) -> Option<Option<Target>> {
    let target_opt = pending?;
    if parked {
        return Some(target_opt);
    }
    let Some(mut target) = target_opt else {
        return Some(None);
    };
    let expected_srv = server_url.and_then(normalize_server_url)?;
    let expected_uid = user_id
        .and_then(|s| uuid::Uuid::parse_str(s.trim()).ok())
        .map(|u| u.to_string())?;
    let target_srv = target.server_url.as_deref().and_then(normalize_server_url)?;
    let target_uid = target
        .user_id
        .as_deref()
        .and_then(|s| uuid::Uuid::parse_str(s.trim()).ok())
        .map(|u| u.to_string())?;
    if target_srv == expected_srv && target_uid == expected_uid {
        target.server_url = Some(target_srv);
        target.user_id = Some(target_uid);
        target.session = session;
        Some(Some(target))
    } else {
        None
    }
}

#[cfg(desktop)]
#[tauri::command]
pub fn notification_ready(
    app: AppHandle,
    session: u64,
    server_url: Option<String>,
    user_id: Option<String>,
) {
    #[cfg(target_os = "windows")]
    {
        let state = app.state::<WindowsActivation>();
        let mut state = state.0.lock().unwrap();
        state.ready = true;
        let parked = std::mem::take(&mut state.parked);
        let pending = state.pending.take();
        drop(state);
        if let Some(target) = resolve_windows_pending(
            pending,
            parked,
            session,
            server_url.as_deref(),
            user_id.as_deref(),
        ) {
            activate(&app, target);
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (app, session, server_url, user_id);
}

#[cfg(target_os = "windows")]
pub async fn show_desktop(
    app: AppHandle,
    title: String,
    body: String,
    target: Option<Target>,
) -> Result<(), String> {
    if notification_permission(app.clone(), None).await? != "granted" {
        return Err("Notifications are disabled".into());
    }
    use windows::{core::HSTRING, Data::Xml::Dom::XmlDocument, UI::Notifications::{ToastNotification, ToastNotificationManager}};
    let show = || -> windows::core::Result<()> {
        let xml = XmlDocument::new()?;
        xml.LoadXml(&HSTRING::from("<toast activationType=\"protocol\"><visual><binding template=\"ToastGeneric\"><text/><text/></binding></visual></toast>"))?;
        xml.DocumentElement()?.SetAttribute(&HSTRING::from("launch"), &HSTRING::from(activation_url(target.as_ref())))?;
        let texts = xml.GetElementsByTagName(&HSTRING::from("text"))?;
        texts.Item(0)?.AppendChild(&xml.CreateTextNode(&HSTRING::from(title))?)?;
        texts.Item(1)?.AppendChild(&xml.CreateTextNode(&HSTRING::from(body))?)?;
        let toast = ToastNotification::CreateToastNotification(&xml)?;
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(windows_app_id(&app)))?.Show(&toast)
    };
    show().map_err(|e| e.to_string())
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    #[test]
    fn activation_urls_round_trip() {
        let target = Target {
            conv_id: "6ae4331a-e649-4f6a-95e5-8422dfe4ba80".into(),
            session: 42,
            message_id: None,
            message_seq: None,
            server_url: Some("HTTPS://Chat.Example.COM:443/sub/".into()),
            user_id: Some("11111111-2222-4333-8444-555555555555".into()),
        };
        let url = activation_url(Some(&target));
        assert!(url.starts_with("chat://open?"));
        let parsed = parse_activation_url(&url).unwrap().unwrap();
        assert_eq!(parsed.conv_id, target.conv_id);
        assert_eq!(parsed.session, target.session);
        assert_eq!(parsed.message_id, None);
        assert_eq!(parsed.message_seq, None);
        assert_eq!(parsed.server_url.as_deref(), Some("https://chat.example.com/sub"));
        assert_eq!(
            parsed.user_id.as_deref(),
            Some("11111111-2222-4333-8444-555555555555")
        );

        let unscoped = Target {
            conv_id: "6ae4331a-e649-4f6a-95e5-8422dfe4ba80".into(),
            session: 7,
            message_id: None,
            message_seq: None,
            server_url: None,
            user_id: None,
        };
        let parsed_unscoped = parse_activation_url(&activation_url(Some(&unscoped)))
            .unwrap()
            .unwrap();
        assert_eq!(parsed_unscoped.server_url, None);
        assert_eq!(parsed_unscoped.user_id, None);

        let reminder = Target {
            conv_id: "6ae4331a-e649-4f6a-95e5-8422dfe4ba80".into(),
            session: 42,
            message_id: Some("9f1c2e34-1234-4a56-8b78-90abcdef1234".into()),
            message_seq: Some(19),
            server_url: Some("http://127.0.0.1:28080/".into()),
            user_id: Some("11111111-2222-4333-8444-555555555555".into()),
        };
        let parsed_rem = parse_activation_url(&activation_url(Some(&reminder))).unwrap().unwrap();
        assert_eq!(parsed_rem.conv_id, reminder.conv_id);
        assert_eq!(parsed_rem.session, reminder.session);
        assert_eq!(parsed_rem.message_id, reminder.message_id);
        assert_eq!(parsed_rem.message_seq, reminder.message_seq);
        assert_eq!(parsed_rem.server_url.as_deref(), Some("http://127.0.0.1:28080"));
        assert_eq!(parsed_rem.user_id, reminder.user_id);
        assert_eq!(activation_url(None), "chat://open");
        assert!(matches!(parse_activation_url(&activation_url(None)), Some(None)));
    }

    #[test]
    fn rejects_invalid_activation_urls() {
        let valid_conv = "6ae4331a-e649-4f6a-95e5-8422dfe4ba80";
        let valid_uid = "11111111-2222-4333-8444-555555555555";
        for raw in [
            "",
            "https://open",
            "chat-native://open",
            "chat://other",
            "chat://open/path",
            "chat://open?conv=bad&session=1",
            "chat://open?session=1",
            "chat://open?session=x",
            "chat://open?session=1&session=2",
            "chat://open?extra=1",
            "chat://open#fragment",
            "chat://user@open",
            &format!("chat://open?conv={valid_conv}&session=1&mid=bad"),
            &format!("chat://open?conv={valid_conv}&session=1&seq=5"),
            &format!("chat://open?conv={valid_conv}&session=1&mid=9f1c2e34-1234-4a56-8b78-90abcdef1234&seq=0"),
            // srv/uid pairing symmetry and validation
            &format!("chat://open?srv=https://a.example&uid={valid_uid}"),
            "chat://open?srv=https://a.example",
            &format!("chat://open?uid={valid_uid}"),
            &format!("chat://open?conv={valid_conv}&session=1&srv=https://a.example"),
            &format!("chat://open?conv={valid_conv}&session=1&uid={valid_uid}"),
            &format!("chat://open?conv={valid_conv}&session=1&srv=ftp://a.example&uid={valid_uid}"),
            &format!("chat://open?conv={valid_conv}&session=1&srv=https://user:pass@a.example&uid={valid_uid}"),
            &format!("chat://open?conv={valid_conv}&session=1&srv=https://a.example?q=1&uid={valid_uid}"),
            &format!("chat://open?conv={valid_conv}&session=1&srv=https://a.example%23frag&uid={valid_uid}"),
            &format!("chat://open?conv={valid_conv}&session=1&srv=https://a.example&uid=not-a-uuid"),
            &format!("chat://open?conv={valid_conv}&session=1&srv=https://a.example&srv=https://b.example&uid={valid_uid}"),
            &format!("chat://open?conv={valid_conv}&session=1&srv=https://a.example&uid={valid_uid}&uid={valid_uid}"),
        ] {
            assert!(parse_activation_url(raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn cold_start_pending_requires_matching_account_scope() {
        let uid_a = "11111111-2222-4333-8444-555555555555";
        let uid_b = "22222222-2222-4333-8444-555555555555";
        let make_target = |srv: Option<&str>, uid: Option<&str>| Target {
            conv_id: "6ae4331a-e649-4f6a-95e5-8422dfe4ba80".into(),
            session: 3,
            message_id: None,
            message_seq: None,
            server_url: srv.map(str::to_owned),
            user_id: uid.map(str::to_owned),
        };

        // Matching server + user rebinds session on cold start
        let matched = resolve_windows_pending(
            Some(Some(make_target(Some("https://chat.a.example/"), Some(uid_a)))),
            false,
            9,
            Some("HTTPS://Chat.A.Example:443"),
            Some(&uid_a.to_uppercase()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(matched.session, 9);
        assert_eq!(matched.server_url.as_deref(), Some("https://chat.a.example"));
        assert_eq!(matched.user_id.as_deref(), Some(uid_a));

        // Mismatched user drops cold-start target
        assert!(resolve_windows_pending(
            Some(Some(make_target(Some("https://chat.a.example"), Some(uid_a)))),
            false,
            9,
            Some("https://chat.a.example"),
            Some(uid_b),
        )
        .is_none());

        // Mismatched server drops cold-start target
        assert!(resolve_windows_pending(
            Some(Some(make_target(Some("https://chat.a.example"), Some(uid_a)))),
            false,
            9,
            Some("https://chat.b.example"),
            Some(uid_a),
        )
        .is_none());

        // Unscoped target or missing caller scope drops cold-start target
        assert!(resolve_windows_pending(
            Some(Some(make_target(None, None))),
            false,
            9,
            Some("https://chat.a.example"),
            Some(uid_a),
        )
        .is_none());
        assert!(resolve_windows_pending(
            Some(Some(make_target(Some("https://chat.a.example"), Some(uid_a)))),
            false,
            9,
            None,
            None,
        )
        .is_none());

        // Parked wake keeps original session for frontend session() check
        let parked = resolve_windows_pending(
            Some(Some(make_target(Some("https://chat.a.example"), Some(uid_a)))),
            true,
            9,
            Some("https://chat.b.example"),
            Some(uid_b),
        )
        .unwrap()
        .unwrap();
        assert_eq!(parked.session, 3);
    }
}
