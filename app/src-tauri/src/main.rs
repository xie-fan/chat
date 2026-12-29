#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    #[cfg(target_os = "windows")]
    if let Some(dir) = dirs::data_local_dir() {
        // 实验版的机器身份、配对、待发回复与正式版隔离。
        std::env::set_var("CHAT_HOST_DATA_DIR", dir.join("com.chat.native").join("host"));
    }
    #[cfg(desktop)]
    if chat_app_lib::maybe_run_cli() {
        return;
    }
    chat_app_lib::run();
}
