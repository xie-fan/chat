pub mod antigravity;
pub mod auth;
pub mod context_store;
pub mod cron;
pub mod daemon;
pub mod direct_api_driver;
pub mod dirs;
pub mod guardrails;
pub mod job_object;
pub mod llm_provider;
pub mod media;
pub mod pa_attachments;
pub mod pa_discovery;
pub mod pa_executor;
pub mod personal_agent;
pub mod store;
pub mod supervisor_engine;
pub mod tools;

use std::path::PathBuf;
use std::sync::OnceLock;
use uuid::Uuid;

pub use auth::{HostAuthStore, HostCallbacks, HostId, PairResult};
pub use chrono;
pub use daemon::{HostRuntime, HostRuntimeOptions, PairStatus};
pub use tools::BUILTIN_TOOL_NAMES;

pub(crate) fn ensure_rustls_provider() {
    static PROVIDER: OnceLock<()> = OnceLock::new();
    PROVIDER.get_or_init(|| {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

pub(crate) fn is_loopback_url(raw: &str) -> bool {
    url::Url::parse(raw.trim())
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| matches!(h, "localhost" | "127.0.0.1" | "::1" | "[::1]"))
        })
        .unwrap_or(false)
}

pub(crate) fn http_client_for_url(raw: &str) -> reqwest::Client {
    ensure_rustls_provider();
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30));
    if is_loopback_url(raw) {
        builder = builder.no_proxy();
    }
    builder.build().unwrap_or_else(|_| reqwest::Client::new())
}

pub(crate) fn http_client_for_artifact_transfer(
    raw: &str,
    timeout: std::time::Duration,
) -> reqwest::Client {
    ensure_rustls_provider();
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(timeout);
    if is_loopback_url(raw) {
        builder = builder.no_proxy();
    }
    builder.build().unwrap_or_else(|_| reqwest::Client::new())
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

pub fn install_id_in(dir: &std::path::Path) -> Uuid {
    let _ = std::fs::create_dir_all(dir);
    let file = dir.join("install-id");
    if let Ok(raw) = std::fs::read_to_string(&file) {
        if let Ok(id) = Uuid::parse_str(raw.trim()) {
            return id;
        }
    }
    let id = Uuid::new_v4();
    let _ = std::fs::write(&file, id.to_string());
    id
}

pub fn install_id() -> Uuid {
    install_id_in(&host_data_dir())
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn artifact_transfer_client_enforces_custom_timeout_and_no_redirect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf).await;
                    let req = String::from_utf8_lossy(&buf);
                    if req.contains("/redirect") {
                        let _ = s
                            .write_all(
                                b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/evil\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    } else {
                        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                        let _ = s
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                            .await;
                    }
                });
            }
        });

        let fast_client =
            http_client_for_artifact_transfer(&base, std::time::Duration::from_millis(120));
        let err = fast_client
            .get(format!("{base}/slow"))
            .send()
            .await
            .unwrap_err();
        assert!(err.is_timeout(), "expected timeout error, got {err}");

        let redirect_resp = fast_client
            .get(format!("{base}/redirect"))
            .send()
            .await
            .unwrap();
        assert_eq!(redirect_resp.status().as_u16(), 302);

        // Longer transfer client succeeds on the same slow endpoint.
        let patient_client =
            http_client_for_artifact_transfer(&base, std::time::Duration::from_secs(2));
        let ok_resp = patient_client
            .get(format!("{base}/slow"))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_resp.status().as_u16(), 200);

        srv.abort();
    }
}
