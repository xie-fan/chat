// 托盘、关窗隐藏、ACP 本地宿主仅桌面
#[cfg(desktop)]
mod acp_host;
#[cfg(desktop)]
mod local_mcp;
#[cfg(target_os = "windows")]
mod native_core;
#[cfg(desktop)]
mod tray;
#[cfg(desktop)]
mod updater;
#[cfg(desktop)]
mod startup;
// MM4：附件直存下载目录（桌面走 reqwest，Android 走 Kotlin MediaStore 插件）
mod download;
// AS2：Android 应用内 APK 安装（缓存 + FileProvider + 系统安装器，与附件下载分离）
#[cfg(any(mobile, test))]
mod apk_installer;
mod notifications;
#[cfg(target_os = "linux")]
mod file_drop;
#[cfg(target_os = "linux")]
mod restore_drop;

#[cfg(desktop)]
pub fn maybe_run_cli() -> bool {
    acp_host::maybe_run_cli()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(target_os = "windows")]
    if std::env::args().any(|arg| arg.to_ascii_lowercase().starts_with("chat://")) {
        use windows::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
        }
    }
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(download::init());
    #[cfg(mobile)]
    let builder = builder.plugin(apk_installer::init());
    #[cfg(target_os = "android")]
    let builder = builder.plugin(notifications::init());
    #[cfg(target_os = "windows")]
    let builder = builder
        .plugin(
            tauri::plugin::Builder::<tauri::Wry>::new("native-core")
                .js_init_script("Object.defineProperty(window,'__CHAT_NATIVE__',{value:true});")
                .build(),
        )
        .manage(notifications::WindowsActivation::default())
        .plugin(tauri_plugin_single_instance::init(|app, args, _| {
            if !notifications::handle_windows_args(app, args) {
                tray::reveal(app);
            }
        }));
    #[cfg(desktop)]
    let builder = builder
        .manage(acp_host::AcpHostState::new())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ));
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_updater::Builder::new().build());
    #[cfg(target_os = "linux")]
    let builder = builder
        .manage(file_drop::DroppedFiles::default())
        .manage(file_drop::DroppedLinks::default())
        .manage(restore_drop::SelectedBackup::default())
        .on_window_event(file_drop::on_window_event);
    #[cfg(desktop)]
    let builder = builder
        .invoke_handler(tauri::generate_handler![
            notifications::notification_permission,
            notifications::show_chat_notification,
            notifications::notification_ready,
            download::download_to_downloads,
            updater::install_update,
            #[cfg(target_os = "linux")]
            file_drop::read_dropped_file,
            #[cfg(target_os = "linux")]
            file_drop::take_dropped_link,
            #[cfg(target_os = "linux")]
            restore_drop::select_dropped_backup,
            #[cfg(target_os = "linux")]
            restore_drop::restore_dropped_backup,
            #[cfg(target_os = "windows")]
            native_core::native_boot,
            #[cfg(target_os = "windows")]
            native_core::native_save_login,
            #[cfg(target_os = "windows")]
            native_core::native_restore,
            #[cfg(target_os = "windows")]
            native_core::native_forget,
            #[cfg(target_os = "windows")]
            native_core::native_attach,
            #[cfg(target_os = "windows")]
            native_core::native_stop,
            #[cfg(target_os = "windows")]
            native_core::native_send,
            #[cfg(target_os = "windows")]
            native_core::native_queue,
            #[cfg(target_os = "windows")]
            native_core::native_hold_batch,
            #[cfg(target_os = "windows")]
            native_core::native_snapshot,
            #[cfg(target_os = "windows")]
            native_core::native_clear_snapshot,
            #[cfg(target_os = "windows")]
            native_core::native_online,
            #[cfg(target_os = "windows")]
            native_core::http::native_request,
            #[cfg(target_os = "windows")]
            native_core::http::native_refresh,
            #[cfg(target_os = "windows")]
            native_core::socket::native_sync,
            #[cfg(target_os = "windows")]
            native_core::socket::native_forget_conversation,
            #[cfg(target_os = "windows")]
            native_core::window::native_park,
            startup::show_startup_window,
            local_mcp::local_mcp_get_state,
            local_mcp::local_mcp_list_hooks,
            local_mcp::local_mcp_install_hook,
            local_mcp::local_mcp_uninstall_hook,
            local_mcp::local_mcp_antigravity_sidecar_status,
            local_mcp::local_mcp_install_antigravity_sidecar,
            local_mcp::local_mcp_uninstall_antigravity_sidecar,
            local_mcp::local_mcp_set_antigravity_enabled,
            local_mcp::local_mcp_set_account,
            local_mcp::local_mcp_clear_account,
            local_mcp::local_mcp_save_binding,
            local_mcp::local_mcp_set_options,
            local_mcp::local_mcp_set_port,
            local_mcp::local_mcp_remove_binding,
            local_mcp::local_mcp_trigger_away,
            local_mcp::local_mcp_set_tray_presence,
            acp_host::acp_host_pair_status,
            acp_host::acp_host_pair_local,
            acp_host::acp_host_unpair_local,
            acp_host::host_set_active_account,
            acp_host::host_get_personal_agent_settings,
            acp_host::host_update_personal_agent_settings,
            acp_host::host_bind_personal_agent_machine,
            acp_host::host_unbind_personal_agent_machine,
            acp_host::acp_host_start_embedded,
            acp_host::acp_host_stop,
            acp_host::acp_host_info,
            acp_host::acp_host_local_policy,
            acp_host::acp_host_set_cloud_control,
            acp_host::host_get_supervisor_config,
            acp_host::host_set_supervisor_config,
            acp_host::host_compare_and_swap_supervisor_config,
            acp_host::host_list_direct_api_models,
            acp_host::host_list_schedules,
            acp_host::host_upsert_schedule,
            acp_host::host_delete_schedule,
            acp_host::host_supervisor_send_local,
            acp_host::host_supervisor_discard_local,
            acp_host::host_stage_local_attachment,
            acp_host::host_read_staged_attachment,
            acp_host::host_cancel_brain_run,
            acp_host::host_list_brain_runs,
            acp_host::host_list_pending_replies
        ])
        .setup(|app| {
            #[cfg(target_os = "windows")]
            native_core::Core::install(app.handle())?;
            local_mcp::install(app.handle());
            tray::install(app.handle())?;
            #[cfg(target_os = "windows")]
            notifications::handle_windows_args(app.handle(), std::env::args().collect());
            #[cfg(target_os = "linux")]
            file_drop::listen_for_link_uris(app.handle())?;
            startup::schedule_fallback(app.handle());
            Ok(())
        })
        .on_window_event(tray::on_window_event);
    #[cfg(mobile)]
    let builder = builder.invoke_handler(tauri::generate_handler![
        #[cfg(target_os = "android")]
        notifications::listen_for_android_notification_open,
        #[cfg(target_os = "android")]
        notifications::android_push_registration,
        notifications::notification_permission,
        notifications::show_chat_notification,
        download::download_to_downloads,
        apk_installer::download_update_apk,
        apk_installer::apk_download_progress,
        apk_installer::check_install_permission,
        apk_installer::open_install_permission_settings,
        apk_installer::install_update_apk
    ]);
    #[cfg(target_os = "windows")]
    builder
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            if let tauri::RunEvent::ExitRequested { code: None, api, .. } = event {
                if native_core::window::keep_alive(app) {
                    api.prevent_exit();
                }
            }
        });
    #[cfg(not(target_os = "windows"))]
    builder
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
