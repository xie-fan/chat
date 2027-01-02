use futures_util::future::BoxFuture;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use url::Url;

pub type HostId = String;

pub trait HostCallbacks: Send + Sync + 'static {
    fn on_status(&self, online: bool, host_id: Option<String>);
    fn on_local_event(&self, event: Value);
    fn request_legacy_ticket(&self) -> BoxFuture<'static, Result<String, String>> {
        Box::pin(async { Err("legacy ticket flow removed".into()) })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostAuthStore {
    pub server_url: String,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub host_token: Option<String>,
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub host_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_user_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairResult {
    pub host_id: Option<String>,
    pub host_token: Option<String>,
    pub access_token: String,
    pub refresh_token: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HostAuth {
    pub store: HostAuthStore,
    pub path: PathBuf,
}

impl HostAuthStore {
    pub fn path() -> PathBuf {
        crate::host_data_dir().join("host-auth.json")
    }

    pub fn load() -> Option<Self> {
        Self::load_from(Self::path())
    }

    pub fn load_from(path: impl AsRef<Path>) -> Option<Self> {
        let bytes = std::fs::read(path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_to(Self::path())
    }

    pub fn save_to(&self, path: impl AsRef<Path>) -> Result<(), String> {
        use std::io::Write;

        let path = path.as_ref();
        let parent = resolve_save_parent(path);
        std::fs::create_dir_all(parent).map_err(|e| format!("创建凭据目录失败：{e}"))?;
        set_private_mode(parent, 0o700);

        let data = serde_json::to_vec_pretty(self).map_err(|e| format!("序列化凭据失败：{e}"))?;
        let base_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .unwrap_or("host-auth.json");
        let tmp_name = format!(
            ".{base_name}.tmp.{}.{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        );
        let tmp_path = parent.join(tmp_name);

        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp_path)
            .map_err(|e| format!("创建临时凭据文件失败：{e}"))?;

        let write_res = (|| -> std::io::Result<()> {
            file.write_all(&data)?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("写入凭据失败：{e}"));
        }

        if let Err(e) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("替换凭据文件失败：{e}"));
        }
        set_private_mode(path, 0o600);
        Ok(())
    }

    pub fn clear() -> Result<(), String> {
        Self::clear_at(Self::path())
    }

    pub fn clear_at(path: impl AsRef<Path>) -> Result<(), String> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("删除凭据失败：{e}")),
        }
    }

    pub fn paired(&self) -> bool {
        self.host_id.is_some() && self.host_token.is_some()
    }

    pub fn validate_server_url(server_url: &str) -> Result<Url, String> {
        let url = Url::parse(server_url.trim()).map_err(|e| format!("无效服务器地址：{e}"))?;
        let host = url
            .host_str()
            .ok_or_else(|| "服务器地址缺少主机".to_string())?;
        let loopback = matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]");
        match url.scheme() {
            "https" | "wss" => Ok(url),
            "http" | "ws" if loopback => Ok(url),
            "http" | "ws" => Err("非本地服务器必须使用 HTTPS/WSS".into()),
            scheme => Err(format!("不支持的服务器协议：{scheme}")),
        }
    }

    pub async fn acquire_ticket(
        &mut self,
        client: &Client,
        callbacks: Option<&dyn HostCallbacks>,
    ) -> Result<(String, Option<String>), String> {
        let base = Self::validate_server_url(&self.server_url)?;
        if let Some(token) = self.host_token.clone() {
            let url = endpoint(&base, "/v1/acp/hosts/ws-ticket");
            let resp = client
                .post(url)
                .bearer_auth(token)
                .send()
                .await
                .map_err(req_err)?;
            if !resp.status().is_success() {
                return Err(format!("host ws-ticket 返回状态 {}", resp.status()));
            }
            let value: Value = resp.json().await.map_err(req_err)?;
            let ticket = value["ticket"]
                .as_str()
                .ok_or_else(|| "响应缺少 ticket".to_string())?
                .to_string();
            let host_id = value["host_id"]
                .as_str()
                .map(str::to_string)
                .or_else(|| self.host_id.clone());
            if self.host_id.is_none() {
                self.host_id = host_id.clone();
            }
            return Ok((ticket, host_id));
        }
        if let Some(refresh) = self.refresh_token.clone() {
            let access = self.access_token.clone();
            match legacy_ticket(client, &base, &access).await {
                Ok(ticket) => return Ok((ticket, self.host_id.clone())),
                Err(error) if error == "AUTH_EXPIRED" => {
                    let refresh_url = endpoint(&base, "/v1/auth/refresh");
                    let resp = client
                        .post(refresh_url)
                        .json(&json!({"refresh_token": refresh}))
                        .send()
                        .await
                        .map_err(req_err)?;
                    if !resp.status().is_success() {
                        return Err(format!("刷新凭据返回状态 {}", resp.status()));
                    }
                    let value: Value = resp.json().await.map_err(req_err)?;
                    self.access_token = value["access_token"]
                        .as_str()
                        .ok_or_else(|| "刷新响应缺少 access_token".to_string())?
                        .to_string();
                    self.refresh_token = value["refresh_token"]
                        .as_str()
                        .map(str::to_string)
                        .or(Some(refresh));
                    let _ = self.save();
                    let ticket = legacy_ticket(client, &base, &self.access_token).await?;
                    return Ok((ticket, self.host_id.clone()));
                }
                Err(error) => return Err(error),
            }
        }
        if let Some(callbacks) = callbacks {
            return callbacks
                .request_legacy_ticket()
                .await
                .map(|ticket| (ticket, self.host_id.clone()));
        }
        Err("没有可用的 host token、refresh token 或旧版取票回调".into())
    }

    pub async fn pair_with_code_in(
        client: &Client,
        data_dir: &Path,
        server_url: &str,
        code: &str,
        host_name: Option<&str>,
    ) -> Result<Self, String> {
        let base = Self::validate_server_url(server_url)?;
        let install_id = crate::install_id_in(data_dir);
        let resp = client
            .post(endpoint(&base, "/v1/acp/hosts/pair"))
            .json(&json!({
                "code": code,
                "host_name": host_name,
                "install_id": install_id,
                "os": crate::host_os_label(),
                "roots": [],
            }))
            .send()
            .await
            .map_err(req_err)?;
        if !resp.status().is_success() {
            let status = resp.status();
            let detail = resp
                .json::<Value>()
                .await
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_string));
            return Err(match detail {
                Some(msg) if !msg.is_empty() => format!("宿主配对返回状态 {status}：{msg}"),
                _ => format!("宿主配对返回状态 {status}"),
            });
        }
        let value: Value = resp.json().await.map_err(req_err)?;
        let access = value["access_token"]
            .as_str()
            .ok_or_else(|| "配对响应缺少 access_token".to_string())?
            .to_string();
        let store = Self {
            server_url: server_url.trim_end_matches('/').to_string(),
            host_id: value["host_id"].as_str().map(str::to_string),
            host_token: value["host_token"].as_str().map(str::to_string),
            access_token: access,
            refresh_token: value["refresh_token"].as_str().map(str::to_string),
            host_name: host_name.map(str::to_string),
            account_user_id: None,
        };
        store.save_to(data_dir.join("host-auth.json"))?;
        Ok(store)
    }

    pub async fn pair_with_code(
        client: &Client,
        server_url: &str,
        code: &str,
        host_name: Option<&str>,
    ) -> Result<Self, String> {
        Self::pair_with_code_in(client, &crate::host_data_dir(), server_url, code, host_name).await
    }

    pub fn host_hello(&self, roots: Vec<String>, ip: Option<String>) -> Value {
        self.host_hello_with_install_id(crate::install_id(), roots, ip)
    }

    pub fn host_hello_with_install_id(
        &self,
        install_id: uuid::Uuid,
        roots: Vec<String>,
        ip: Option<String>,
    ) -> Value {
        let mut hello = json!({
            "type": "host_hello",
            "install_id": install_id,
            "name": self.host_name.clone().unwrap_or_else(crate::default_host_name),
            "os": crate::host_os_label(),
            "ip": ip,
            "roots": roots,
            "run_ids": true,
            "capabilities": ["host_first_v1", "builtin_api_only", "personal_agent_v1"],
        });
        if let Some(host_id) = &self.host_id {
            hello["host_id"] = json!(host_id);
        }
        hello
    }
}

pub async fn pair_with_code(
    server_url: &str,
    code: &str,
    host_name: Option<&str>,
) -> Result<HostAuthStore, String> {
    let client = crate::http_client_for_url(server_url);
    HostAuthStore::pair_with_code(&client, server_url, code, host_name).await
}

pub async fn pair_with_code_at_dir(
    data_dir: &Path,
    server_url: &str,
    code: &str,
    host_name: Option<&str>,
) -> Result<HostAuthStore, String> {
    let client = crate::http_client_for_url(server_url);
    HostAuthStore::pair_with_code_in(&client, data_dir, server_url, code, host_name).await
}

fn endpoint(base: &Url, suffix: &str) -> String {
    let mut url = base.clone();
    let prefix = url.path().trim_end_matches('/');
    url.set_path(&format!("{prefix}/{}", suffix.trim_start_matches('/')));
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

async fn legacy_ticket(client: &Client, base: &Url, access: &str) -> Result<String, String> {
    let resp = client
        .get(endpoint(base, "/v1/ws/ticket"))
        .bearer_auth(access)
        .send()
        .await
        .map_err(req_err)?;
    if resp.status() == StatusCode::UNAUTHORIZED {
        return Err("AUTH_EXPIRED".into());
    }
    if !resp.status().is_success() {
        return Err(format!("ws-ticket 返回状态 {}", resp.status()));
    }
    let value: Value = resp.json().await.map_err(req_err)?;
    value["ticket"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "响应缺少 ticket".into())
}

fn req_err(error: reqwest::Error) -> String {
    format!("网络请求失败：{error}")
}

fn resolve_save_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn set_private_mode(_path: &Path, _mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(_path, std::fs::Permissions::from_mode(_mode));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn roundtrip_and_legacy_deserialize() {
        let path = std::env::temp_dir().join(format!("host-auth-{}.json", Uuid::new_v4()));
        let store = HostAuthStore {
            server_url: "https://chat.example".into(),
            host_id: Some("h".into()),
            host_token: Some("t".into()),
            access_token: "a".into(),
            refresh_token: Some("r".into()),
            host_name: Some("n".into()),
            account_user_id: None,
        };
        store.save_to(&path).unwrap();
        assert_eq!(HostAuthStore::load_from(&path), Some(store));
        std::fs::write(
            &path,
            r#"{"server_url":"http://localhost:3000","access_token":"a","refresh_token":"r"}"#,
        )
        .unwrap();
        let legacy = HostAuthStore::load_from(&path).unwrap();
        assert_eq!(legacy.host_id, None);
        assert_eq!(legacy.host_token, None);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn rejects_non_loopback_plain_http() {
        assert!(HostAuthStore::validate_server_url("http://example.com").is_err());
        assert!(HostAuthStore::validate_server_url("http://localhost:3000").is_ok());
    }

    #[test]
    fn l14_save_to_atomic_overwrite_parent_resolution_and_private_mode() {
        assert_eq!(resolve_save_parent(Path::new("host-auth.json")), Path::new("."));
        assert_eq!(
            resolve_save_parent(Path::new("sub/host-auth.json")),
            Path::new("sub")
        );

        let dir = tempfile::tempdir().unwrap();
        let nested_dir = dir.path().join("creds");
        let path = nested_dir.join("host-auth.json");
        let store1 = HostAuthStore {
            server_url: "https://chat.example".into(),
            host_id: Some("h1".into()),
            host_token: Some("t1".into()),
            access_token: "a1".into(),
            refresh_token: None,
            host_name: Some("n1".into()),
            account_user_id: Some("u1".into()),
        };
        store1.save_to(&path).unwrap();
        assert_eq!(HostAuthStore::load_from(&path), Some(store1));

        let store2 = HostAuthStore {
            server_url: "https://chat.example".into(),
            host_id: Some("h2".into()),
            host_token: Some("t2".into()),
            access_token: "a2".into(),
            refresh_token: Some("r2".into()),
            host_name: Some("n2".into()),
            account_user_id: Some("u2".into()),
        };
        store2.save_to(&path).unwrap();
        assert_eq!(HostAuthStore::load_from(&path), Some(store2));

        let entries: Vec<_> = std::fs::read_dir(&nested_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["host-auth.json".to_string()]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            let dir_mode = std::fs::metadata(&nested_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
        }
    }

    #[tokio::test]
    async fn m28_pair_with_code_in_uses_custom_data_dir_install_id_and_auth_path() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let custom_dir = tempfile::tempdir().unwrap();
        let other_dir = tempfile::tempdir().unwrap();
        let captured_body = Arc::new(Mutex::new(None::<Value>));
        let captured_srv = captured_body.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let captured = captured_srv.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    loop {
                        let n = stream.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(hdr_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let hdrs = String::from_utf8_lossy(&buf[..hdr_end]);
                            let content_len: usize = hdrs
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            if buf.len() >= hdr_end + 4 + content_len {
                                break;
                            }
                        }
                    }
                    let req = String::from_utf8_lossy(&buf);
                    let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("{}");
                    if req.starts_with("POST /v1/acp/hosts/pair ") {
                        *captured.lock().unwrap() = serde_json::from_str::<Value>(body_str).ok();
                    }
                    let resp_body = json!({
                        "host_id": "host-m28-auth",
                        "host_token": "chost_m28_auth",
                        "access_token": "acc-m28",
                        "refresh_token": "ref-m28",
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let expected_install = crate::install_id_in(custom_dir.path());
        let other_install = crate::install_id_in(other_dir.path());
        assert_ne!(expected_install, other_install);

        let store = pair_with_code_at_dir(custom_dir.path(), &base, "CODE-M28", Some("CustomName"))
            .await
            .unwrap();
        assert_eq!(store.host_id.as_deref(), Some("host-m28-auth"));
        assert_eq!(store.host_token.as_deref(), Some("chost_m28_auth"));

        let sent = captured_body.lock().unwrap().clone().unwrap();
        assert_eq!(sent["code"], "CODE-M28");
        assert_eq!(sent["host_name"], "CustomName");
        assert_eq!(sent["install_id"], expected_install.to_string());
        assert_ne!(sent["install_id"], other_install.to_string());

        let saved_path = custom_dir.path().join("host-auth.json");
        assert!(saved_path.exists());
        assert_eq!(HostAuthStore::load_from(&saved_path), Some(store));

        srv.abort();
    }

    #[tokio::test]
    async fn h24_acquire_ticket_prefers_host_token_independently_of_user_tokens() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let ws_ticket_hits = Arc::new(AtomicUsize::new(0));
        let legacy_hits = Arc::new(AtomicUsize::new(0));
        let ws_hits_srv = ws_ticket_hits.clone();
        let legacy_hits_srv = legacy_hits.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let ws_hits = ws_hits_srv.clone();
                let legacy_hits = legacy_hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let req_lower = req.to_ascii_lowercase();
                    if req.starts_with("POST /v1/acp/hosts/ws-ticket ") {
                        ws_hits.fetch_add(1, Ordering::SeqCst);
                        let ok = req_lower.contains("authorization: bearer chost_standalone_h24");
                        let (status, body) = if ok {
                            (
                                "200 OK",
                                json!({ "ticket": "ticket-h24", "host_id": "host-h24" })
                                    .to_string(),
                            )
                        } else {
                            ("401 Unauthorized", r#"{"error":"bad_host_token"}"#.to_string())
                        };
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else {
                        legacy_hits.fetch_add(1, Ordering::SeqCst);
                        let body = r#"{"error":"unexpected_legacy_call"}"#;
                        let resp = format!(
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let client = crate::http_client_for_url(&base);

        // Case 1: empty access_token & None refresh_token (standalone token mode)
        let mut store_empty = HostAuthStore {
            server_url: base.clone(),
            host_id: None,
            host_token: Some("chost_standalone_h24".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("Standalone".into()),
            account_user_id: None,
        };
        let (ticket1, hid1) = store_empty.acquire_ticket(&client, None).await.unwrap();
        assert_eq!(ticket1, "ticket-h24");
        assert_eq!(hid1.as_deref(), Some("host-h24"));
        assert_eq!(store_empty.host_id.as_deref(), Some("host-h24"));

        // Case 2: stale/revoked user access_token & refresh_token (post owner password change)
        let mut store_stale_user = HostAuthStore {
            server_url: base.clone(),
            host_id: Some("host-h24".into()),
            host_token: Some("chost_standalone_h24".into()),
            access_token: "revoked-user-jwt-after-password-change".into(),
            refresh_token: Some("revoked-user-refresh-after-password-change".into()),
            host_name: Some("Standalone".into()),
            account_user_id: Some("user-1".into()),
        };
        let (ticket2, hid2) = store_stale_user.acquire_ticket(&client, None).await.unwrap();
        assert_eq!(ticket2, "ticket-h24");
        assert_eq!(hid2.as_deref(), Some("host-h24"));
        assert_eq!(ws_ticket_hits.load(Ordering::SeqCst), 2);
        assert_eq!(legacy_hits.load(Ordering::SeqCst), 0);

        srv.abort();
    }
}
