pub mod acp_client;
pub mod adapters;
pub mod command;
pub mod daemon;
pub mod dirs;
pub mod permission;
pub mod pi_rpc_client;
pub mod stream_buf;

pub mod auth;
pub mod context_store;
pub mod cron;
pub mod direct_api_driver;
pub mod guardrails;
pub mod job_object;
pub mod llm_provider;
pub mod loopback_proxy;
pub mod mcp_bridge;
pub mod media;
pub mod run_survival;
pub mod security;
pub mod store;
pub mod supervisor_engine;
pub mod tools;
pub mod turn_reducer;
pub mod worktree;

use std::path::PathBuf;
use std::sync::OnceLock;
use uuid::Uuid;

pub use acp_client::{AgentConfig, AttachmentPayload, PendingPerms, ProbedModels, PromptStartMsg};
pub use auth::{HostAuthStore, HostCallbacks, HostId, PairResult};
pub use chrono;
pub use daemon::{HostRuntime, HostRuntimeOptions, PairStatus};
pub use mcp_bridge::maybe_run_mcp_bridge;
pub use mcp_bridge::SUPERVISOR_TOOL_NAMES;

pub(crate) fn ensure_rustls_provider() {
    static PROVIDER: OnceLock<()> = OnceLock::new();
    PROVIDER.get_or_init(|| {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

pub(crate) fn http_client() -> reqwest::Client {
    http_client_with_timeout(std::time::Duration::from_secs(30))
}

pub(crate) fn http_client_with_timeout(timeout: std::time::Duration) -> reqwest::Client {
    ensure_rustls_provider();
    reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

pub fn host_data_dir() -> PathBuf {
    let dir = std::env::var("CHAT_HOST_DATA_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let base = ::dirs::data_local_dir().unwrap_or_else(std::env::temp_dir);
            base.join("chat-acp-host")
        });
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    dir
}

pub fn install_id() -> Uuid {
    let file = host_data_dir().join("install-id");
    if let Ok(raw) = std::fs::read_to_string(&file) {
        if let Ok(id) = Uuid::parse_str(raw.trim()) {
            return id;
        }
    }
    let id = Uuid::new_v4();
    let _ = std::fs::write(&file, id.to_string());
    id
}

pub fn default_host_name() -> String {
    for var in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(value) = std::env::var(var) {
            if !value.trim().is_empty() {
                return value.trim().chars().take(60).collect();
            }
        }
    }
    if cfg!(windows) {
        "Win-Desktop".into()
    } else if cfg!(target_os = "macos") {
        "Mac-Desktop".into()
    } else {
        "Linux-Host".into()
    }
}

pub fn host_os_label() -> String {
    format!("{} · {}", std::env::consts::OS, std::env::consts::ARCH)
}

pub fn maybe_run_acp_host_cli() -> bool {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|arg| arg == "--acp-host") {
        daemon::run_cli();
        return true;
    }
    false
}

pub fn run_headless_cli() {
    daemon::run_cli();
}

pub struct AcpHostRuntime;

impl AcpHostRuntime {
    pub fn new() -> Self {
        Self
    }
}

impl Default for AcpHostRuntime {
    fn default() -> Self {
        Self::new()
    }
}
