//! 只监听明确的锁屏和睡眠事件，解锁和系统输入均不代表用户在本机。
use super::LocalMcp;
use tauri::AppHandle;
#[cfg(not(target_os = "macos"))]
use tauri::Manager;

fn report(state: &LocalMcp) {
    let state = state.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = state.away().await {
            eprintln!("本机离开上报失败，{e}");
        }
    });
}

pub(super) use platform::{install, is_remote_session, stop};

/// Windows WTS 会话切换事件中可确定代表「不再物理坐在本机前」的信号：
/// 锁屏、本地控制台断开、RDP 远控接入/断开、会话注销。
/// 解锁/控制台接入不自动视为在场；不猜测 RustDesk 等第三方远控进程。
#[cfg(any(target_os = "windows", test))]
fn windows_wts_code_means_away(code: u32) -> bool {
    const WTS_CONSOLE_DISCONNECT_CODE: u32 = 0x2;
    const WTS_REMOTE_CONNECT_CODE: u32 = 0x3;
    const WTS_REMOTE_DISCONNECT_CODE: u32 = 0x4;
    const WTS_SESSION_LOGOFF_CODE: u32 = 0x6;
    const WTS_SESSION_LOCK_CODE: u32 = 0x7;
    matches!(
        code,
        WTS_CONSOLE_DISCONNECT_CODE
            | WTS_REMOTE_CONNECT_CODE
            | WTS_REMOTE_DISCONNECT_CODE
            | WTS_SESSION_LOGOFF_CODE
            | WTS_SESSION_LOCK_CODE
    )
}

#[test]
fn windows_wts_away_codes_cover_lock_logoff_and_deterministic_rdp_transitions() {
    for away_code in [0x2, 0x3, 0x4, 0x6, 0x7] {
        assert!(windows_wts_code_means_away(away_code));
    }
    for non_away in [0x1, 0x5, 0x8, 0x9] {
        assert!(!windows_wts_code_means_away(non_away));
    }
}

// dbus-monitor 每条信号的首个参数紧跟在头部之后，只消费这一行。
#[cfg(any(target_os = "linux", test))]
fn dbus_away(waiting_for_bool: &mut bool, line: &str) -> bool {
    let argument = std::mem::take(waiting_for_bool);
    if line.starts_with("signal ") {
        *waiting_for_bool =
            line.ends_with("member=ActiveChanged") || line.ends_with("member=PrepareForSleep");
    }
    argument && line.trim() == "boolean true"
}

#[test]
fn dbus_only_consumes_first_signal_argument() {
    let mut pending = false;
    for member in ["ActiveChanged", "PrepareForSleep"] {
        let signal = format!("signal path=/; member={member}");
        for line in [
            " boolean false",
            "method return",
            "signal member=Other",
            "string junk",
        ] {
            assert!(!dbus_away(&mut pending, &signal));
            assert!(!dbus_away(&mut pending, line));
            assert!(!dbus_away(&mut pending, " boolean true"));
        }
        assert!(!dbus_away(&mut pending, &signal));
        assert!(dbus_away(&mut pending, " boolean true"));
        assert!(!dbus_away(&mut pending, " boolean true"));
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::*;
    use std::ptr::null_mut;
    use std::sync::{Mutex, OnceLock};
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::{LibraryLoader::GetModuleHandleW, Power::*, RemoteDesktop::*},
        UI::WindowsAndMessaging::*,
    };

    static STATE: OnceLock<LocalMcp> = OnceLock::new();
    struct Watcher {
        window: isize,
        thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    }

    pub fn is_remote_session() -> bool {
        unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 }
    }

    unsafe extern "system" fn on_message(
        hwnd: HWND,
        msg: u32,
        code: WPARAM,
        data: LPARAM,
    ) -> LRESULT {
        if (msg == WM_WTSSESSION_CHANGE && windows_wts_code_means_away(code as u32))
            || (msg == WM_POWERBROADCAST && code == PBT_APMSUSPEND as usize)
        {
            if let Some(state) = STATE.get() {
                report(state);
            }
            return 1;
        }
        DefWindowProcW(hwnd, msg, code, data)
    }

    pub fn install(app: &AppHandle, state: LocalMcp) {
        let _ = STATE.set(state);
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("chat-lock".into())
            .spawn(move || unsafe {
                let class = windows_sys::w!("ChatLockWatcher");
                let instance = GetModuleHandleW(null_mut());
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(on_message),
                    lpszClassName: class,
                    hInstance: instance,
                    ..Default::default()
                };
                if RegisterClassW(&wc) == 0 {
                    return;
                }
                let hwnd = CreateWindowExW(
                    0,
                    class,
                    class,
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    null_mut(),
                    instance,
                    null_mut(),
                );
                if hwnd.is_null() {
                    UnregisterClassW(class, instance);
                    return;
                }
                let registered = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) != 0;
                // 消息窗口不接收普通广播，显式订阅电源事件。
                let power = RegisterSuspendResumeNotification(hwnd, DEVICE_NOTIFY_WINDOW_HANDLE);
                if !registered || power == 0 {
                    eprintln!("部分锁屏或睡眠通知不可用");
                }
                if tx.send(hwnd as isize).is_ok() {
                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                        if msg.message == WM_CLOSE {
                            break;
                        }
                        DispatchMessageW(&msg);
                    }
                }
                if registered {
                    WTSUnRegisterSessionNotification(hwnd);
                }
                if power != 0 {
                    UnregisterSuspendResumeNotification(power);
                }
                DestroyWindow(hwnd);
                UnregisterClassW(class, instance);
            });
        if let Ok(thread) = thread {
            if let Ok(window) = rx.recv_timeout(std::time::Duration::from_secs(1)) {
                app.manage(Watcher {
                    window,
                    thread: Mutex::new(Some(thread)),
                });
                return;
            }
        }
        eprintln!("锁屏监听不可用，使用手动切换和断线宽限期");
    }

    pub fn stop(app: &AppHandle) {
        if let Some(watcher) = app.try_state::<Watcher>() {
            if unsafe { PostMessageW(watcher.window as HWND, WM_CLOSE, 0, 0) } != 0 {
                if let Some(thread) = watcher.thread.lock().unwrap().take() {
                    let _ = thread.join();
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};

    pub fn is_remote_session() -> bool {
        false
    }

    struct Watchers(Vec<tauri::async_runtime::JoinHandle<()>>);

    async fn watch(state: LocalMcp, bus: &str, rules: &[&str]) -> std::io::Result<()> {
        let mut child = tokio::process::Command::new("dbus-monitor")
            .arg(bus)
            .args(rules)
            .kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut waiting_for_bool = false;
        while let Some(line) = lines.next_line().await? {
            if dbus_away(&mut waiting_for_bool, &line) {
                report(&state);
            }
        }
        child.wait().await?;
        Ok(())
    }

    pub fn install(app: &AppHandle, state: LocalMcp) {
        let mut tasks = Vec::new();
        for (bus, rules) in [
            ("--session", vec![
                "type='signal',interface='org.freedesktop.ScreenSaver',member='ActiveChanged'",
                "type='signal',interface='org.gnome.ScreenSaver',member='ActiveChanged'",
            ]),
            ("--system", vec!["type='signal',sender='org.freedesktop.login1',interface='org.freedesktop.login1.Manager',member='PrepareForSleep'"]),
        ] {
            let state = state.clone();
            tasks.push(tauri::async_runtime::spawn(async move {
                let result = watch(state, bus, &rules).await;
                eprintln!("D-Bus {bus} 监听结束，使用手动切换和断线宽限期。{result:?}");
            }));
        }
        app.manage(Watchers(tasks));
    }

    pub fn stop(app: &AppHandle) {
        if let Some(watchers) = app.try_state::<Watchers>() {
            for task in &watchers.0 {
                task.abort();
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{report, AppHandle, LocalMcp};
    use block2::RcBlock;
    use objc2::{class, msg_send, rc::Retained, runtime::AnyObject};
    use objc2_foundation::NSString;
    use std::cell::RefCell;
    use std::ptr::null_mut;

    pub fn is_remote_session() -> bool {
        false
    }

    struct Observer {
        center: Retained<AnyObject>,
        token: Retained<AnyObject>,
    }

    impl Drop for Observer {
        fn drop(&mut self) {
            unsafe {
                let _: () = msg_send![&*self.center, removeObserver: &*self.token];
            }
        }
    }

    thread_local! {
        static OBSERVERS: RefCell<Vec<Observer>> = const { RefCell::new(Vec::new()) };
    }

    pub fn install(_app: &AppHandle, state: LocalMcp) {
        // 两个通知中心分别持有观察者，安装与移除都在主线程执行。
        unsafe {
            let distributed: Retained<AnyObject> =
                msg_send![class!(NSDistributedNotificationCenter), defaultCenter];
            let workspace: Retained<AnyObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
            let sleep: Retained<AnyObject> = msg_send![&*workspace, notificationCenter];
            for (center, name) in [
                (distributed, "com.apple.screenIsLocked"),
                (sleep, "NSWorkspaceWillSleepNotification"),
            ] {
                let state = state.clone();
                let block = RcBlock::new(move |_: *mut AnyObject| report(&state));
                let nil = null_mut::<AnyObject>();
                let name = NSString::from_str(name);
                let token: Retained<AnyObject> = msg_send![&*center, addObserverForName: &*name, object: nil, queue: nil, usingBlock: &*block];
                OBSERVERS.with(|items| items.borrow_mut().push(Observer { center, token }));
            }
        }
    }

    pub fn stop(_app: &AppHandle) {
        OBSERVERS.with(|items| items.borrow_mut().clear());
    }

    #[test]
    fn unregister_after_autorelease_pool_drains() {
        use objc2::rc::autoreleasepool;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let count = Arc::new(AtomicUsize::new(0));
        let calls = count.clone();
        let observer = autoreleasepool(|_| unsafe {
            let center: Retained<AnyObject> = msg_send![class!(NSNotificationCenter), new];
            let block = RcBlock::new(move |_: *mut AnyObject| {
                calls.fetch_add(1, Ordering::Relaxed);
            });
            let name = NSString::from_str("testLock");
            let nil = null_mut::<AnyObject>();
            let token: Retained<AnyObject> = msg_send![&*center, addObserverForName: &*name, object: nil, queue: nil, usingBlock: &*block];
            Observer { center, token }
        });
        let center = observer.center.clone();
        let post = || unsafe {
            let name = NSString::from_str("testLock");
            let _: () =
                msg_send![&*center, postNotificationName: &*name, object: null_mut::<AnyObject>()];
        };
        post();
        drop(observer);
        post();
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }
}
