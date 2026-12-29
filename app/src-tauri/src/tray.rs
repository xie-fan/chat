// 桌面托盘。关窗口只是隐藏，继续收消息通知；只有菜单「退出」才结束进程。
// Android 不编译本模块。

use std::sync::atomic::{AtomicBool, Ordering};

use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, Window, WindowEvent};

static QUITTING: AtomicBool = AtomicBool::new(false);
static TRAY_HINT_SHOWN: AtomicBool = AtomicBool::new(false);
static BOUND: AtomicBool = AtomicBool::new(false);
static PRESENT: AtomicBool = AtomicBool::new(false);
static AWAY: AtomicBool = AtomicBool::new(true);
#[cfg(target_os = "linux")]
static RAISE_ON_NOTIFICATION_FOCUS: AtomicBool = AtomicBool::new(false);

const TRAY_HINT: &str = "Chat 已最小化到托盘，会继续接收消息";

fn box_err(err: impl std::error::Error + Send + Sync + 'static) -> Box<dyn std::error::Error> {
    Box::new(err)
}

pub fn install(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "linux")]
    {
        use ksni::TrayMethods;
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let tray = LinuxTray(app.clone());
            match tray.spawn().await {
                Ok(handle) => {
                    app.manage(handle);
                }
                Err(_) => {
                    let handle = app.clone();
                    let _ = app.run_on_main_thread(move || {
                        let _ = install_standard(&handle);
                    });
                }
            }
        });
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    install_standard(app)
}

struct PresenceItems(MenuItem<tauri::Wry>, MenuItem<tauri::Wry>);

fn here_label() -> &'static str {
    if PRESENT.load(Ordering::Relaxed) {
        "当前在场：本机"
    } else {
        "切换到本机"
    }
}

fn away_label() -> &'static str {
    if AWAY.load(Ordering::Relaxed) {
        "当前外出（全部接收）"
    } else {
        "切换为外出（全部接收）"
    }
}

pub fn set_presence(app: &AppHandle, enabled: bool, present: bool, away: bool) {
    BOUND.store(enabled, Ordering::Relaxed);
    PRESENT.store(present, Ordering::Relaxed);
    AWAY.store(away, Ordering::Relaxed);
    if let Some(items) = app.try_state::<PresenceItems>() {
        let _ = items.0.set_text(here_label());
        let _ = items.0.set_enabled(enabled && !present);
        let _ = items.1.set_text(away_label());
        let _ = items.1.set_enabled(enabled && !away);
    }
    #[cfg(target_os = "linux")]
    {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            if let Some(tray) = app.try_state::<ksni::Handle<LinuxTray>>() {
                let _ = tray.update(|_| ()).await;
            }
        });
    }
}

fn here(app: &AppHandle) {
    #[cfg(target_os = "windows")]
    if app.state::<crate::native_core::Core>().set_background_presence(true) {
        return;
    }
    let _ = app.emit("harness:presence", "here");
}

fn away(app: &AppHandle) {
    #[cfg(target_os = "windows")]
    if app.state::<crate::native_core::Core>().set_background_presence(false) {
        return;
    }
    let _ = app.emit("harness:presence", "away");
}

fn tray_reveal(app: &AppHandle) {
    #[cfg(target_os = "windows")]
    crate::native_core::window::reveal_from_tray(app);
    #[cfg(not(target_os = "windows"))]
    reveal(app);
    let _ = app.emit("harness:window", "tray");
}

fn install_standard(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let show = MenuItem::with_id(app, "show", "显示窗口", true, None::<&str>).map_err(box_err)?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>).map_err(box_err)?;
    let local = MenuItem::with_id(app, "here", here_label(), false, None::<&str>).map_err(box_err)?;
    let outside = MenuItem::with_id(app, "away", away_label(), false, None::<&str>).map_err(box_err)?;
    let menu = Menu::with_items(app, &[&show, &local, &outside, &quit]).map_err(box_err)?;
    app.manage(PresenceItems(local, outside));
    let mut builder = TrayIconBuilder::with_id("main")
        .tooltip(&app.package_info().name)
        .menu(&menu)
        .show_menu_on_left_click(cfg!(target_os = "linux"))
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => tray_reveal(app),
            "here" => here(app),
            "away" => away(app),
            "quit" => request_quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if click_shows_window(&event) {
                tray_reveal(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    // build 会把图标登记进应用资源表，这里丢掉局部变量不会卸掉托盘。
    builder.build(app).map_err(box_err)?;
    Ok(())
}

fn click_shows_window(event: &TrayIconEvent) -> bool {
    matches!(
        event,
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } | TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        }
    )
}

#[cfg(target_os = "windows")]
pub(crate) use crate::native_core::reveal;

#[cfg(not(target_os = "windows"))]
pub(crate) fn reveal(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let _ = window.show();
    let _ = window.unminimize();
    let _ = window.set_focus();
}

#[cfg(target_os = "linux")]
pub(crate) fn reveal_notification(app: &AppHandle) {
    use gtk::prelude::*;

    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    if let Ok(gtk_window) = window.gtk_window() {
        if !gtk_window.is_mapped() {
            RAISE_ON_NOTIFICATION_FOCUS.store(true, Ordering::Relaxed);
            gtk_window.show_all();
            gtk_window.deiconify();
            gtk::glib::idle_add_local_once(move || {
                if gtk_window.is_mapped() {
                    if gtk_window.is_active() {
                        raise_on_notification_focus(&gtk_window);
                    } else {
                        gtk_window.set_urgency_hint(true);
                        gtk_window.present();
                    }
                }
            });
            return;
        }
    }
    if matches!(window.is_focused(), Ok(false)) {
        let _ = window.request_user_attention(Some(tauri::UserAttentionType::Informational));
    }
    reveal(app);
}

#[cfg(target_os = "linux")]
fn raise_on_notification_focus(window: &gtk::ApplicationWindow) {
    use gtk::prelude::*;

    if let Some(native) = window.window() {
        // KWin can focus a remapped window without raising it.
        if window.is_mapped()
            && window.is_active()
            && RAISE_ON_NOTIFICATION_FOCUS.swap(false, Ordering::Relaxed)
        {
            native.raise();
        }
    }
}

#[cfg(target_os = "linux")]
struct LinuxTray(AppHandle);

#[cfg(target_os = "linux")]
impl LinuxTray {
    fn on_main(&self, action: fn(&AppHandle)) {
        let app = self.0.clone();
        let _ = self.0.run_on_main_thread(move || action(&app));
    }
}

#[cfg(target_os = "linux")]
impl ksni::Tray for LinuxTray {
    fn id(&self) -> String {
        self.0.config().identifier.clone()
    }

    fn title(&self) -> String {
        "Chat".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let Some(icon) = self.0.default_window_icon() else {
            return Vec::new();
        };
        let mut data = icon.rgba().to_vec();
        for pixel in data.as_chunks_mut::<4>().0 {
            pixel.rotate_right(1);
        }
        vec![ksni::Icon {
            width: icon.width() as i32,
            height: icon.height() as i32,
            data,
        }]
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.on_main(tray_reveal);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        vec![
            StandardItem {
                label: "显示窗口".into(),
                activate: Box::new(|tray: &mut Self| tray.on_main(tray_reveal)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: here_label().into(),
                enabled: BOUND.load(Ordering::Relaxed) && !PRESENT.load(Ordering::Relaxed),
                activate: Box::new(|tray: &mut Self| tray.on_main(here)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: away_label().into(),
                enabled: BOUND.load(Ordering::Relaxed) && !AWAY.load(Ordering::Relaxed),
                activate: Box::new(|tray: &mut Self| tray.on_main(away)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "退出".into(),
                activate: Box::new(|tray: &mut Self| tray.on_main(request_quit)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// QUITTING 让随后的 CloseRequested 真正关掉窗口，并先关闭宿主常驻热进程与子代理。
fn request_quit(app: &AppHandle) {
    if !QUITTING.swap(true, Ordering::SeqCst) {
        #[cfg(target_os = "windows")]
        app.state::<crate::native_core::Core>().shutdown();
        tauri::async_runtime::block_on(crate::local_mcp::shutdown(app));
        if let Some(st) = app.try_state::<crate::acp_host::AcpHostState>() {
            st.shutdown_sync();
        }
        app.exit(0);
    }
}

pub fn on_window_event(window: &Window, event: &WindowEvent) {
    if window.label() == "main" {
        if let WindowEvent::Focused(focused) = event {
            let _ = window.emit("harness:window", if *focused { "focus" } else { "blur" });
        }
    }
    #[cfg(target_os = "linux")]
    if window.label() == "main" && matches!(event, WindowEvent::Focused(true)) {
        let _ = window.request_user_attention(None);
        if RAISE_ON_NOTIFICATION_FOCUS.load(Ordering::Relaxed) {
            if let Ok(gtk_window) = window.gtk_window() {
                raise_on_notification_focus(&gtk_window);
            }
        }
    }
    #[cfg(target_os = "windows")]
    if window.label() == "main" && matches!(event, WindowEvent::Destroyed) {
        crate::native_core::window_destroyed(window.app_handle());
    }
    let WindowEvent::CloseRequested { api, .. } = event else {
        return;
    };
    if QUITTING.load(Ordering::SeqCst) {
        return;
    }
    api.prevent_close();
    let _ = window.emit("harness:window", "blur");
    #[cfg(target_os = "linux")]
    RAISE_ON_NOTIFICATION_FOCUS.store(false, Ordering::Relaxed);
    let _ = window.hide();
    #[cfg(target_os = "windows")]
    crate::native_core::hide(window);
    if TRAY_HINT_SHOWN.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = window.app_handle().clone();
    tauri::async_runtime::spawn(async move {
        let title = app.package_info().name.clone();
        let _ = crate::notifications::show_desktop(app, title, TRAY_HINT.into(), None).await;
    });
}
