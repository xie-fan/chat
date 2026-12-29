use super::Core;
use serde_json::Value;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindowBuilder, Window};

// 快速切回保持原 UI，较长时间停在托盘时才卸载。仅原生端可以发起一次有效的卸载请求。
const IDLE: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct Lifecycle {
    pub(super) resume: Option<Value>,
    epoch: u64,
    hidden: bool,
    destroying: bool,
    creating: bool,
    wake_after_destroy: bool,
    geometry: Option<(tauri::PhysicalPosition<i32>, tauri::PhysicalSize<u32>, bool)>,
}

pub fn hide(window: &Window) {
    let app = window.app_handle().clone();
    let _ = window.emit("native:hidden", true);
    let epoch = {
        let core = app.state::<Core>();
        let mut life = core.window.lock().unwrap();
        life.hidden = true;
        life.epoch += 1;
        life.epoch
    };
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(IDLE).await;
            {
                let core = app.state::<Core>();
                let life = core.window.lock().unwrap();
                if life.epoch != epoch || !life.hidden || life.destroying {
                    break;
                }
            }
            if app.get_webview_window("main").is_none() {
                break;
            }
            // 正在录音、上传、编辑等场景由前端延后本轮卸载。
            let _ = app.emit_to("main", "native:prepare-sleep", epoch);
        }
    });
}

#[tauri::command]
pub async fn native_park(
    app: AppHandle,
    core: State<'_, Core>,
    epoch: u64,
    id: Option<String>,
    resume: Value,
    notify: bool,
    preview: bool,
) -> Result<(), String> {
    let Some(window) = app.get_webview_window("main") else {
        return Ok(());
    };
    if window.is_visible().unwrap_or(true) {
        return Ok(());
    }
    let geometry = window
        .outer_position()
        .ok()
        .zip(window.inner_size().ok())
        .map(|(position, size)| (position, size, window.is_maximized().unwrap_or_default()));
    {
        let mut life = core.window.lock().unwrap();
        if life.epoch != epoch || !life.hidden || life.destroying || life.creating {
            return Ok(());
        }
        let active = core.active.lock().unwrap();
        if let Some(s) = active.as_ref() {
            let mut view = s.view.lock().unwrap();
            if Some(view.id.as_str()) != id.as_deref() || s.stopped() {
                return Ok(());
            }
            view.notify = notify;
            view.preview = preview;
            view.channel = None;
        } else if id.is_some() {
            return Ok(());
        }
        life.geometry = geometry;
        life.resume = Some(resume);
        life.destroying = true;
        life.epoch += 1;
    }
    crate::notifications::window_parked(&app);
    if let Err(err) = window.destroy() {
        core.window.lock().unwrap().destroying = false;
        // 无法卸载时重新装载界面，恢复事件通道。
        let _ = window.reload();
        return Err(err.to_string());
    }
    Ok(())
}

pub fn window_destroyed(app: &AppHandle) {
    let core = app.state::<Core>();
    let mut life = core.window.lock().unwrap();
    life.destroying = false;
    if std::mem::take(&mut life.wake_after_destroy) {
        drop(life);
        reveal(app);
    }
}

pub fn reveal_from_tray(app: &AppHandle) {
    let core = app.state::<Core>();
    let mut life = core.window.lock().unwrap();
    if let Some(resume) = life.resume.as_mut() {
        resume["fromTray"] = Value::Bool(true);
    }
    drop(life);
    reveal(app);
}

pub fn reveal(app: &AppHandle) {
    let core = app.state::<Core>();
    let mut life = core.window.lock().unwrap();
    life.epoch += 1;
    life.hidden = false;
    if life.destroying {
        life.wake_after_destroy = true;
        return;
    }
    if life.creating {
        return;
    }
    if let Some(window) = app.get_webview_window("main") {
        drop(life);
        let _ = window.emit("native:hidden", false);
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        return;
    }
    life.creating = true;
    let geometry = life.geometry.take();
    drop(life);
    // WebView2 初始化需要主线程泵消息，不能在托盘/单实例回调里同步 build。
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let result = WebviewWindowBuilder::from_config(&app, &app.config().app.windows[0])
            .and_then(|builder| builder.build());
        let core = app.state::<Core>();
        let hidden = {
            let mut life = core.window.lock().unwrap();
            life.creating = false;
            life.hidden
        };
        match result {
            Ok(window) => {
                if let Some((position, size, maximized)) = geometry {
                    if maximized {
                        let _ = window.maximize();
                    } else if position.x > -30000 && position.y > -30000 {
                        let _ = window.set_size(size);
                        let _ = window.set_position(position);
                        if window.current_monitor().ok().flatten().is_none() {
                            let _ = window.center();
                        }
                    }
                }
                if !hidden {
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            }
            Err(e) => eprintln!("恢复 Chat Native 失败 {e}"),
        }
    });
}

pub fn keep_alive(app: &AppHandle) -> bool {
    let core = app.state::<Core>();
    let state = core.window.lock().unwrap();
    state.hidden || state.creating || state.destroying || state.resume.is_some()
}
