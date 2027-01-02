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

    pub async fn pair_with_code(
        client: &Client,
        server_url: &str,
        code: &str,
        host_name: Option<&str>,
    ) -> Result<Self, String> {
        let base = Self::validate_server_url(server_url)?;
        let install_id = crate::install_id();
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
        store.save()?;
        Ok(store)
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
}
