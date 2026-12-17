//! Lightweight CLI + stdio MCP bridge for external AI Harnesses talking to Chat.
//!
//! Zero SQLite or WebSocket daemon bloat: authenticates with a named Harness access token
//! (`ch_harn_...`) and speaks directly to `/v1/harness/ext/*`, supporting local file uploads
//! and chunked arbitrary-duration waits that never trip reverse-proxy 60s timeouts.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const SERVER_WAIT_CHUNK_SECS: u64 = 45;
const HTTP_TIMEOUT_SECS: u64 = 65;

fn ensure_rustls() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct BridgeConfig {
    pub url: String,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
}

impl BridgeConfig {
    pub fn default_path() -> PathBuf {
        if let Ok(custom) = std::env::var("CHAT_BRIDGE_CONFIG") {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
        base.join("chat-bridge").join("config.json")
    }

    pub fn load_from(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&raw).ok()
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败：{e}"))?;
        }
        let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, body).map_err(|e| format!("写入配置失败：{e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    /// Resolve configuration with precedence: explicit override > env vars > config file.
    pub fn resolve(
        url_override: Option<&str>,
        token_override: Option<&str>,
        harness_override: Option<&str>,
        config_path: Option<&Path>,
    ) -> Result<Self, String> {
        let file_cfg = config_path
            .and_then(Self::load_from)
            .or_else(|| Self::load_from(&Self::default_path()))
            .unwrap_or_default();

        let url = url_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                std::env::var("CHAT_URL")
                    .or_else(|_| std::env::var("CHAT_SERVER"))
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                let u = file_cfg.url.trim();
                (!u.is_empty()).then(|| u.to_string())
            })
            .ok_or_else(|| {
                "缺少服务器地址：请设置 CHAT_URL，传入 --url，或先运行 `chat-bridge init`".to_string()
            })?;

        let token = token_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                std::env::var("CHAT_HARNESS_TOKEN")
                    .or_else(|_| std::env::var("CHAT_TOKEN"))
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                let t = file_cfg.token.trim();
                (!t.is_empty()).then(|| t.to_string())
            })
            .ok_or_else(|| {
                "缺少 Harness 令牌：请设置 CHAT_HARNESS_TOKEN，传入 --token，或先运行 `chat-bridge init`"
                    .to_string()
            })?;

        let harness = harness_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                std::env::var("CHAT_HARNESS")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .or(file_cfg.harness);

        Ok(Self {
            url: url.trim_end_matches('/').to_string(),
            token,
            harness,
        })
    }
}

#[derive(Clone)]
pub struct BridgeClient {
    base_url: String,
    token: String,
    default_harness: Option<String>,
    http: reqwest::Client,
}

impl BridgeClient {
    pub fn new(cfg: BridgeConfig) -> Result<Self, String> {
        ensure_rustls();
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
            .build()
            .map_err(|e| format!("初始化 HTTP 客户端失败：{e}"))?;
        Ok(Self {
            base_url: cfg.url.trim_end_matches('/').to_string(),
            token: cfg.token,
            default_harness: cfg.harness,
            http,
        })
    }

    pub fn default_harness(&self) -> Option<&str> {
        self.default_harness.as_deref()
    }

    pub async fn create_session(
        &self,
        project: &str,
        name: &str,
        harness: Option<&str>,
        session_key: Option<&str>,
        initial_message: Option<&str>,
    ) -> Result<Value, String> {
        let mut body = json!({
            "project": project,
            "name": name,
        });
        let eff_harness = harness
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(self.default_harness.as_deref());
        if let Some(h) = eff_harness {
            body["harness"] = json!(h);
        }
        if let Some(k) = session_key.map(str::trim).filter(|s| !s.is_empty()) {
            body["session_key"] = json!(k);
        }
        if let Some(m) = initial_message.map(str::trim).filter(|s| !s.is_empty()) {
            body["initial_message"] = json!(m);
        }
        let resp = self
            .http
            .post(format!("{}/v1/harness/ext/sessions", self.base_url))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("请求创建会话失败：{e}"))?;
        parse_json_response(resp).await
    }

    pub async fn upload_file(&self, session_id: &str, file_path: &Path) -> Result<Value, String> {
        let bytes = std::fs::read(file_path)
            .map_err(|e| format!("读取本地文件 {} 失败：{e}", file_path.display()))?;
        let fname = file_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("attachment")
            .to_string();
        let mime = guess_mime(file_path);
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name(fname)
            .mime_str(&mime)
            .map_err(|e| format!("构造文件上传 MIME 失败：{e}"))?;
        let form = reqwest::multipart::Form::new()
            .text("session_id", session_id.to_string())
            .part("file", part);
        let resp = self
            .http
            .post(format!("{}/v1/harness/ext/files", self.base_url))
            .bearer_auth(&self.token)
            .multipart(form)
            .send()
            .await
            .map_err(|e| format!("上传附件失败：{e}"))?;
        parse_json_response(resp).await
    }

    pub async fn send_message(
        &self,
        session_id: &str,
        content: &str,
        file_path: Option<&Path>,
        status: Option<&str>,
        name: Option<&str>,
    ) -> Result<Value, String> {
        let attachment_id = if let Some(fp) = file_path {
            let uploaded = self.upload_file(session_id, fp).await?;
            uploaded["id"].as_str().map(str::to_owned)
        } else {
            None
        };
        let mut body = json!({ "content": content });
        if let Some(aid) = attachment_id {
            body["attachment_id"] = json!(aid);
        }
        if let Some(st) = status.map(str::trim).filter(|s| !s.is_empty()) {
            body["status"] = json!(st);
        }
        if let Some(n) = name.map(str::trim).filter(|s| !s.is_empty()) {
            body["name"] = json!(n);
        }
        let resp = self
            .http
            .post(format!(
                "{}/v1/harness/ext/sessions/{session_id}/messages",
                self.base_url
            ))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("发送消息失败：{e}"))?;
        parse_json_response(resp).await
    }

    /// Wait for user replies with automatic chunked long-polling so total wait time can be
    /// arbitrarily long (or infinite when `timeout_secs == 0 && !poll_only`) without hitting
    /// reverse proxy 60s HTTP read timeouts.
    pub async fn wait_replies(
        &self,
        session_id: &str,
        timeout_secs: u64,
        poll_only: bool,
        mark_waiting: bool,
    ) -> Result<Value, String> {
        if poll_only {
            return self.wait_once(session_id, 0, false).await;
        }
        let infinite = timeout_secs == 0;
        let deadline = if infinite {
            None
        } else {
            Some(Instant::now() + Duration::from_secs(timeout_secs))
        };
        let mut first = true;
        loop {
            let chunk = match deadline {
                None => SERVER_WAIT_CHUNK_SECS,
                Some(dl) => {
                    let rem = dl.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Ok(json!({
                            "status": "timeout",
                            "session_id": session_id,
                            "messages": [],
                        }));
                    }
                    rem.as_secs().max(1).min(SERVER_WAIT_CHUNK_SECS)
                }
            };
            let res = self
                .wait_once(session_id, chunk, mark_waiting && first)
                .await?;
            first = false;
            if res["status"].as_str() == Some("messages")
                && !res["messages"]
                    .as_array()
                    .map(|a| a.is_empty())
                    .unwrap_or(true)
            {
                return Ok(res);
            }
            if let Some(dl) = deadline {
                if Instant::now() >= dl {
                    return Ok(res);
                }
            }
        }
    }

    async fn wait_once(
        &self,
        session_id: &str,
        timeout_secs: u64,
        mark_waiting: bool,
    ) -> Result<Value, String> {
        let resp = self
            .http
            .get(format!(
                "{}/v1/harness/ext/sessions/{session_id}/wait?timeout={timeout_secs}&mark_waiting={mark_waiting}",
                self.base_url
            ))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| format!("等待回复请求失败：{e}"))?;
        parse_json_response(resp).await
    }
}

async fn parse_json_response(resp: reqwest::Response) -> Result<Value, String> {
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    let parsed: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text }));
    if !status.is_success() {
        let msg = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or(text.trim());
        return Err(format!("服务端返回 {status}: {msg}"));
    }
    Ok(parsed)
}

fn guess_mime(path: &Path) -> String {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "txt" | "log" => "text/plain; charset=utf-8",
        "md" => "text/markdown; charset=utf-8",
        "json" => "application/json",
        "csv" => "text/csv",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
    .to_string()
}

// =========================================================================
// Local Stdio MCP Server (`chat-bridge mcp`)
// =========================================================================

pub fn mcp_tool_definitions() -> Value {
    json!([
        {
            "name": "chat_create_session",
            "description": "在 Chat 任务页创建独立对话并返回 session_id（同机多任务互不干扰；传 session_key 可在重启时幂等复用）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "必填：项目名称" },
                    "name": { "type": "string", "description": "必填：对话/任务名称" },
                    "harness": { "type": "string", "description": "可选：Harness 名称（省略时自动识别客户端名）" },
                    "session_key": { "type": "string", "description": "可选：幂等复用键" },
                    "initial_message": { "type": "string", "description": "可选：首条开场/进度消息" }
                },
                "required": ["project", "name"],
                "additionalProperties": false
            }
        },
        {
            "name": "chat_send",
            "description": "向指定会话发消息（支持传本机 file_path 上传附件、更新任务状态 running/waiting/done、或传 wait_timeout_secs 一步提问并等回复）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "必填：会话 UUID" },
                    "content": { "type": "string", "description": "消息正文（支持 Markdown）" },
                    "file_path": { "type": "string", "description": "可选：要随消息上传的本机文件路径" },
                    "status": { "type": "string", "enum": ["running", "waiting", "done"] },
                    "name": { "type": "string", "description": "可选：更新对话标题" },
                    "wait_timeout_secs": { "type": "integer", "description": "可选：发完后顺便等待用户回复的秒数（支持分段长等，最大 3600 秒）" }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "chat_wait",
            "description": "等待或非阻塞查收用户在该会话的新回复（独立游标不漏消息不串台，超时正常返回 status=timeout）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "必填：会话 UUID" },
                    "timeout_secs": { "type": "integer", "description": "等待秒数（0=非阻塞立即查收；>0 分段长轮询，默认 120，最大 3600）" },
                    "mark_waiting": { "type": "boolean", "description": "等待期间是否自动标记为「等待回复」，默认 true" }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        }
    ])
}

pub async fn handle_mcp_request(
    client: &BridgeClient,
    request: &Value,
    detected_client_name: &mut Option<String>,
) -> Option<Value> {
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let id = request.get("id").cloned();
    if method.starts_with("notifications/") || id.is_none() {
        return None;
    }
    let id = id.unwrap_or(Value::Null);

    let result = match method {
        "initialize" => {
            if let Some(cname) = request
                .pointer("/params/clientInfo/name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                *detected_client_name = Some(cname.to_string());
            }
            Ok(json!({
                "protocolVersion": "2025-03-26",
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": {
                    "name": "chat-bridge",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": mcp_tool_definitions() })),
        "tools/call" => {
            let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
            match call_mcp_tool(client, params, detected_client_name.as_deref()).await {
                Ok(structured) => Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&structured).unwrap_or_default(),
                    }],
                    "structuredContent": structured,
                    "isError": false,
                })),
                Err(err) => Ok(json!({
                    "content": [{ "type": "text", "text": err }],
                    "isError": true,
                })),
            }
        }
        _ => Err(format!("未知 MCP 方法：{method}")),
    };

    Some(match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
        Err(msg) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": msg }
        }),
    })
}

async fn call_mcp_tool(
    client: &BridgeClient,
    params: Value,
    detected_client_name: Option<&str>,
) -> Result<Value, String> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "缺少工具名 name".to_string())?;
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    match name {
        "chat_create_session" => {
            let project = args
                .get("project")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "缺少必填参数 project".to_string())?;
            let session_name = args
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "缺少必填参数 name".to_string())?;
            let harness = args
                .get("harness")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(client.default_harness())
                .or(detected_client_name);
            client
                .create_session(
                    project,
                    session_name,
                    harness,
                    args.get("session_key").and_then(Value::as_str),
                    args.get("initial_message").and_then(Value::as_str),
                )
                .await
        }
        "chat_send" => {
            let sid = args
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "缺少必填参数 session_id".to_string())?;
            let content = args.get("content").and_then(Value::as_str).unwrap_or("");
            let file_path = args
                .get("file_path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            let mut res = client
                .send_message(
                    sid,
                    content,
                    file_path.as_deref(),
                    args.get("status").and_then(Value::as_str),
                    args.get("name").and_then(Value::as_str),
                )
                .await?;
            if let Some(wait_secs) = args.get("wait_timeout_secs").and_then(Value::as_u64) {
                if wait_secs > 0 {
                    let wait_res = client
                        .wait_replies(sid, wait_secs.min(3600), false, true)
                        .await?;
                    if let Some(obj) = res.as_object_mut() {
                        obj.insert("wait".into(), wait_res);
                    }
                }
            }
            Ok(res)
        }
        "chat_wait" => {
            let sid = args
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "缺少必填参数 session_id".to_string())?;
            let timeout_secs = args
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(120)
                .min(3600);
            let mark_waiting = args
                .get("mark_waiting")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            client
                .wait_replies(sid, timeout_secs, timeout_secs == 0, mark_waiting)
                .await
        }
        other => Err(format!("未知工具：{other}")),
    }
}

pub async fn run_stdio_mcp(client: BridgeClient) {
    let stdin = io::stdin();
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    let mut detected_client_name: Option<String> = None;

    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(resp) = handle_mcp_request(&client, &req, &mut detected_client_name).await {
            if serde_json::to_writer(&mut stdout, &resp).is_ok() {
                let _ = stdout.write_all(b"\n");
                let _ = stdout.flush();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_server() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let log_cl = log.clone();
        let wait_calls = Arc::new(AtomicUsize::new(0));

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let log_i = log_cl.clone();
                let wc = wait_calls.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first_line = req.lines().next().unwrap_or("").to_string();
                    log_i.lock().unwrap().push(first_line.clone());

                    let (status, body) = if first_line.starts_with("POST /v1/harness/ext/sessions ")
                    {
                        (
                            "201 Created",
                            json!({
                                "session_id": "11111111-1111-1111-1111-111111111111",
                                "machine": "gpu-box",
                                "harness": "claude-code",
                                "project": "chat",
                                "name": "test-task",
                                "status": "running",
                                "reused": false
                            })
                            .to_string(),
                        )
                    } else if first_line.starts_with("POST /v1/harness/ext/files ") {
                        (
                            "200 OK",
                            json!({
                                "id": "22222222-2222-2222-2222-222222222222",
                                "file_name": "report.log",
                                "mime": "text/plain; charset=utf-8",
                                "size": 5
                            })
                            .to_string(),
                        )
                    } else if first_line.contains("/messages ") {
                        (
                            "200 OK",
                            json!({
                                "session_id": "11111111-1111-1111-1111-111111111111",
                                "status": "running",
                                "message": { "id": "33333333-3333-3333-3333-333333333333", "seq": 1, "sender": "harness", "content": "hi" }
                            })
                            .to_string(),
                        )
                    } else if first_line.contains("/wait?") {
                        let attempt = wc.fetch_add(1, Ordering::SeqCst);
                        if attempt == 0 {
                            (
                                "200 OK",
                                json!({ "status": "timeout", "session_id": "11111111-1111-1111-1111-111111111111", "messages": [] })
                                    .to_string(),
                            )
                        } else {
                            (
                                "200 OK",
                                json!({
                                    "status": "messages",
                                    "session_id": "11111111-1111-1111-1111-111111111111",
                                    "messages": [{ "id": "44444444-4444-4444-4444-444444444444", "seq": 2, "sender": "user", "content": "批准执行" }]
                                })
                                .to_string(),
                            )
                        }
                    } else {
                        ("404 Not Found", r#"{"error":"not found"}"#.into())
                    };

                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), log)
    }

    #[test]
    fn config_save_load_roundtrip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cfg.json");
        let cfg = BridgeConfig {
            url: "https://chat.example.com".into(),
            token: "ch_harn_abc".into(),
            harness: Some("Claude Code".into()),
        };
        cfg.save_to(&path).unwrap();
        let loaded = BridgeConfig::load_from(&path).unwrap();
        assert_eq!(loaded, cfg);
    }

    #[tokio::test]
    async fn stdio_mcp_auto_detects_client_uploads_file_and_loops_chunked_wait() {
        let (base, log) = spawn_mock_server().await;
        let client = BridgeClient::new(BridgeConfig {
            url: base,
            token: "ch_harn_test".into(),
            harness: None,
        })
        .unwrap();

        let mut detected = None;
        let init_resp = handle_mcp_request(
            &client,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "clientInfo": { "name": "claude-code", "version": "1.0" } }
            }),
            &mut detected,
        )
        .await
        .unwrap();
        assert_eq!(detected.as_deref(), Some("claude-code"));
        assert_eq!(init_resp["result"]["serverInfo"]["name"], "chat-bridge");

        let list_resp = handle_mcp_request(
            &client,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            &mut detected,
        )
        .await
        .unwrap();
        assert_eq!(list_resp["result"]["tools"].as_array().unwrap().len(), 3);

        let create_resp = handle_mcp_request(
            &client,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "chat_create_session",
                    "arguments": { "project": "chat", "name": "test-task" }
                }
            }),
            &mut detected,
        )
        .await
        .unwrap();
        assert_eq!(create_resp["result"]["isError"], false);
        let sid = create_resp["result"]["structuredContent"]["session_id"]
            .as_str()
            .unwrap();

        let dir = tempdir().unwrap();
        let fpath = dir.path().join("report.log");
        std::fs::write(&fpath, "hello").unwrap();

        let send_resp = handle_mcp_request(
            &client,
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "chat_send",
                    "arguments": {
                        "session_id": sid,
                        "content": "附上日志",
                        "file_path": fpath.to_string_lossy()
                    }
                }
            }),
            &mut detected,
        )
        .await
        .unwrap();
        assert_eq!(send_resp["result"]["isError"], false);

        // Wait loops past initial mock timeout to receive second-attempt reply!
        let wait_resp = handle_mcp_request(
            &client,
            &json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "chat_wait",
                    "arguments": { "session_id": sid, "timeout_secs": 10 }
                }
            }),
            &mut detected,
        )
        .await
        .unwrap();
        assert_eq!(wait_resp["result"]["isError"], false);
        assert_eq!(
            wait_resp["result"]["structuredContent"]["messages"][0]["content"],
            "批准执行"
        );
        assert!(log
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.starts_with("POST /v1/harness/ext/files ")));
    }
}
