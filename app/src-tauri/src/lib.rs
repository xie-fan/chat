// 托盘、关窗隐藏、ACP 本地宿主仅桌面
#[cfg(desktop)]
mod acp_host;
#[cfg(desktop)]
mod tray;
#[cfg(desktop)]
mod updater;
#[cfg(desktop)]
mod startup;
// MM4：附件直存下载目录（桌面走 reqwest，Android 走 Kotlin MediaStore 插件）
mod download;
// AS2：Android 应用内 APK 安装（缓存 + FileProvider + 系统安装器，与附件下载分离）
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
        .plugin(download::init())
        .plugin(apk_installer::init());
    #[cfg(target_os = "android")]
    let builder = builder.plugin(notifications::init());
    #[cfg(target_os = "windows")]
    let builder = builder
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
            startup::show_startup_window,
            acp_host::acp_host_pair_status,
            acp_host::acp_host_pair_local,
            acp_host::acp_host_unpair_local,
            acp_host::acp_host_start_embedded,
            acp_host::acp_host_stop,
            acp_host::acp_host_info,
            acp_host::acp_host_list_dir,
            acp_host::acp_host_read_file,
            acp_host::acp_host_probe_workspace,
            acp_host::acp_host_git_checkout,
            acp_host::acp_host_probe_agent,
            acp_host::acp_host_confirm_exec,
            acp_host::acp_host_local_policy,
            acp_host::acp_host_set_local_allow_all,
            acp_host::acp_host_set_cloud_control,
            acp_host::host_list_agents,
            acp_host::host_upsert_agent,
            acp_host::host_delete_agent,
            acp_host::host_list_scan_roots,
            acp_host::host_upsert_scan_root,
            acp_host::host_delete_scan_root,
            acp_host::host_list_projects,
            acp_host::host_upsert_project,
            acp_host::host_delete_project,
            acp_host::host_find_projects,
            acp_host::host_list_model_profiles,
            acp_host::host_upsert_model_profile,
            acp_host::host_delete_model_profile,
            acp_host::host_list_identities,
            acp_host::host_upsert_identity,
            acp_host::host_delete_identity,
            acp_host::host_get_supervisor_config,
            acp_host::host_set_supervisor_config,
            acp_host::host_compare_and_swap_supervisor_config,
            acp_host::host_list_direct_api_models,
            acp_host::host_list_schedules,
            acp_host::host_upsert_schedule,
            acp_host::host_delete_schedule,
            acp_host::host_list_permission_rules,
            acp_host::host_delete_permission_rule,
            acp_host::host_supervisor_send_local,
            acp_host::host_supervisor_discard_local,
            acp_host::host_stage_local_attachment,
            acp_host::host_read_staged_attachment,
            acp_host::host_list_subagents,
            acp_host::host_get_subagent_detail,
            acp_host::host_cancel_brain_run,
            acp_host::host_cancel_subagent,
            acp_host::host_followup_subagent,
            acp_host::host_list_brain_runs,
            acp_host::host_list_pending_replies,
            acp_host::host_list_pending_approvals,
            acp_host::host_resolve_approval_local,
            acp_host::host_merge_worktree,
            acp_host::host_cleanup_worktree,
            acp_host::host_list_direct_sessions,
            acp_host::host_create_direct_session,
            acp_host::host_delete_direct_session,
            acp_host::host_get_direct_turns,
            acp_host::host_direct_prompt_start,
            acp_host::host_direct_prompt_cancel,
            acp_host::host_direct_permission_reply
        ])
        .setup(|app| {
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
    builder
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
