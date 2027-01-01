//! Strict loopback-only HTTP/1.1 IPC bridge between `HostRuntime` and the controlled
//! Antigravity Desktop Sidecar (`chat-sidecar.mjs`).
//!
//! Security properties:
//! - Binds strictly to `127.0.0.1:0` (never listens externally).
//! - Uses an independent 256-bit random Bearer secret saved with `0600` permissions in
//!   `<data_dir>/antigravity-sidecar-bridge.json` (never shared with `host_token` or `local-mcp.json`).
//! - Validates exact `Host: 127.0.0.1:<port>` / `localhost:<port>`, rejects non-loopback `Origin`,
//!   and compares Bearer secrets in constant time.
//! - Dispatches ONLY registered, authorized `operation_id` jobs, validates 1:1 `(job_id, task_id,
//!   operation_id, native_session_id)` binding on results, and guarantees at-most-once delivery.

use super::{
    SidecarJob, SidecarJobResult, SidecarRuntimeSnapshot, SIDECAR_BRIDGE_FILE,
    SIDECAR_BRIDGE_PROTOCOL, SIDECAR_ID,
};
use chrono::Utc;
use rand::RngCore;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::Write;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch, Notify};
use uuid::Uuid;

const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 512 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const HEARTBEAT_FRESHNESS: Duration = Duration::from_secs(35);
const DISPATCH_WAIT_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug, Clone)]
pub enum SidecarDispatchError {
    NotConnected,
    AgentApiUnavailable { code: String, message: String },
    AlreadyDispatched,
    TimeoutAfterHandedOff,
    BridgeStopped,
}

struct InFlightJob {
    task_id: String,
    native_session_id: String,
    handed_to_sidecar: bool,
    tx: Option<oneshot::Sender<SidecarJobResult>>,
}

struct BridgeState {
    port: Option<u16>,
    secret: Option<String>,
    last_seen: Option<Instant>,
    last_seen_at: Option<String>,
    sidecar_version: Option<String>,
    agentapi_available: bool,
    agentapi_mode: Option<String>,
    agentapi_error: Option<String>,
    pending_queue: VecDeque<SidecarJob>,
    inflight: HashMap<String, InFlightJob>,
    settled_results: HashMap<String, SidecarJobResult>,
}

impl Default for BridgeState {
    fn default() -> Self {
        Self {
            port: None,
            secret: None,
            last_seen: None,
            last_seen_at: None,
            sidecar_version: None,
            agentapi_available: false,
            agentapi_mode: None,
            agentapi_error: None,
            pending_queue: VecDeque::new(),
            inflight: HashMap::new(),
            settled_results: HashMap::new(),
        }
    }
}

pub struct AntigravitySidecarBridge {
    data_dir: PathBuf,
    state: Arc<Mutex<BridgeState>>,
    job_notify: Arc<Notify>,
    stop_tx: Mutex<Option<watch::Sender<bool>>>,
    start_lock: tokio::sync::Mutex<()>,
}

impl AntigravitySidecarBridge {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            state: Arc::new(Mutex::new(BridgeState::default())),
            job_notify: Arc::new(Notify::new()),
            stop_tx: Mutex::new(None),
            start_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn config_path(&self) -> PathBuf {
        self.data_dir.join(SIDECAR_BRIDGE_FILE)
    }

    pub async fn ensure_started(&self) -> Result<u16, String> {
        let _guard = self.start_lock.lock().await;
        if let Some(port) = self.state.lock().unwrap().port {
            return Ok(port);
        }

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|e| format!("无法监听 Antigravity Sidecar 本地回环端口：{e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| e.to_string())?
            .port();

        let mut secret_bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut secret_bytes);
        let secret = hex::encode(secret_bytes);

        write_bridge_descriptor(&self.config_path(), port, &secret)?;

        {
            let mut st = self.state.lock().unwrap();
            st.port = Some(port);
            st.secret = Some(secret.clone());
        }

        let (stop_tx, mut stop_rx) = watch::channel(false);
        *self.stop_tx.lock().unwrap() = Some(stop_tx);

        let state = self.state.clone();
        let job_notify = self.job_notify.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, addr)) => {
                                if !addr.ip().is_loopback() {
                                    continue;
                                }
                                let st = state.clone();
                                let notify = job_notify.clone();
                                let expected_secret = secret.clone();
                                tokio::spawn(async move {
                                    handle_connection(stream, port, expected_secret, st, notify).await;
                                });
                            }
                            Err(_) => {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                        }
                    }
                }
            }
            let mut st = state.lock().unwrap();
            st.port = None;
            st.secret = None;
            st.pending_queue.clear();
            st.inflight.clear();
        });

        Ok(port)
    }

    pub fn stop(&self) {
        if let Some(tx) = self.stop_tx.lock().unwrap().take() {
            let _ = tx.send(true);
        }
        {
            let mut st = self.state.lock().unwrap();
            st.port = None;
            st.secret = None;
            st.last_seen = None;
            st.pending_queue.clear();
            st.inflight.clear();
        }
        let _ = fs::remove_file(self.config_path());
    }

    pub fn runtime_snapshot(&self) -> SidecarRuntimeSnapshot {
        let st = self.state.lock().unwrap();
        let bridge_running = st.port.is_some();
        let connected = bridge_running
            && st
                .last_seen
                .is_some_and(|at| at.elapsed() <= HEARTBEAT_FRESHNESS);
        let agentapi_available = connected && st.agentapi_available;
        SidecarRuntimeSnapshot {
            bridge_running,
            connected,
            last_seen_at: st.last_seen_at.clone(),
            sidecar_version: st.sidecar_version.clone(),
            agentapi_available,
            agentapi_mode: connected.then(|| st.agentapi_mode.clone()).flatten(),
            agentapi_error: connected.then(|| st.agentapi_error.clone()).flatten(),
            supports_continue: agentapi_available,
            supports_create_in_existing_project: false,
        }
    }

    /// Dispatches a single registered Antigravity operation to the connected Sidecar at most once.
    pub async fn dispatch_job(&self, job: SidecarJob) -> Result<SidecarJobResult, SidecarDispatchError> {
        let op_id = job.operation_id.clone();
        let (tx, rx) = oneshot::channel();
        {
            let mut st = self.state.lock().unwrap();
            if st.port.is_none() {
                return Err(SidecarDispatchError::BridgeStopped);
            }
            let connected = st
                .last_seen
                .is_some_and(|at| at.elapsed() <= HEARTBEAT_FRESHNESS);
            if !connected {
                return Err(SidecarDispatchError::NotConnected);
            }
            if !st.agentapi_available {
                let code = st
                    .agentapi_error
                    .clone()
                    .unwrap_or_else(|| "agentapi_unavailable".to_string());
                let message = if code == "agentapi_wrapper_untrusted" {
                    "Antigravity agentapi.bat 包装校验未通过，已拒绝通过 cmd.exe 执行，任务尚未启动".to_string()
                } else {
                    "Antigravity Sidecar 环境中未检测到可用的 agentapi，任务尚未启动".to_string()
                };
                return Err(SidecarDispatchError::AgentApiUnavailable { code, message });
            }
            if let Some(prev) = st.settled_results.get(&op_id).cloned() {
                return Ok(prev);
            }
            if st.inflight.contains_key(&op_id) {
                return Err(SidecarDispatchError::AlreadyDispatched);
            }
            st.inflight.insert(
                op_id.clone(),
                InFlightJob {
                    task_id: job.task_id.clone(),
                    native_session_id: job.native_session_id.clone(),
                    handed_to_sidecar: false,
                    tx: Some(tx),
                },
            );
            st.pending_queue.push_back(job);
        }
        self.job_notify.notify_one();

        match tokio::time::timeout(DISPATCH_WAIT_TIMEOUT, rx).await {
            Ok(Ok(res)) => Ok(res),
            Ok(Err(_)) | Err(_) => {
                let handed_off = {
                    let mut st = self.state.lock().unwrap();
                    st.pending_queue.retain(|j| j.operation_id != op_id);
                    let entry = st.inflight.remove(&op_id);
                    entry.is_some_and(|e| e.handed_to_sidecar)
                };
                if handed_off {
                    Err(SidecarDispatchError::TimeoutAfterHandedOff)
                } else {
                    Err(SidecarDispatchError::NotConnected)
                }
            }
        }
    }
}

fn write_bridge_descriptor(path: &Path, port: u16, secret: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "缺少宿主数据目录".to_string())?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    crate::media::restrict_dir_owner(parent);

    let payload = json!({
        "protocol": SIDECAR_BRIDGE_PROTOCOL,
        "port": port,
        "secret": secret,
        "pid": std::process::id(),
    });
    let encoded = serde_json::to_vec_pretty(&payload).map_err(|e| e.to_string())?;
    let tmp = parent.join(format!(".bridge-tmp-{}", Uuid::new_v4().simple()));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)?;
        crate::media::restrict_file_owner(&tmp);
        f.write_all(&encoded)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("写入 Sidecar 桥接配置失败：{e}"));
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("保存 Sidecar 桥接配置失败：{e}"));
    }
    crate::media::restrict_file_owner(path);
    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(Deserialize)]
struct HeartbeatPayload {
    sidecar_id: String,
    #[serde(default)]
    sidecar_version: Option<String>,
    #[serde(default)]
    agentapi_available: bool,
    #[serde(default)]
    agentapi_mode: Option<String>,
    #[serde(default)]
    agentapi_error: Option<String>,
}

#[derive(Deserialize)]
struct PollPayload {
    sidecar_id: String,
    #[serde(default)]
    sidecar_version: Option<String>,
    #[serde(default)]
    agentapi_available: Option<bool>,
    #[serde(default)]
    agentapi_mode: Option<String>,
    #[serde(default)]
    agentapi_error: Option<String>,
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

async fn read_http_request(stream: &mut TcpStream) -> Result<ParsedHttpRequest, u16> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = tokio::time::timeout(READ_TIMEOUT, stream.read(&mut tmp))
            .await
            .map_err(|_| 408u16)?
            .map_err(|_| 400u16)?;
        if n == 0 {
            return Err(400);
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_crlf_crlf(&buf) {
            break pos;
        }
        if buf.len() > MAX_HTTP_HEADER_BYTES {
            return Err(431);
        }
    };

    let head_str = std::str::from_utf8(&buf[..header_end]).map_err(|_| 400u16)?;
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next().ok_or(400u16)?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().ok_or(400u16)?.to_string();
    let raw_target = parts.next().ok_or(400u16)?;
    let path = raw_target.split('?').next().unwrap_or("").to_string();
    let _version = parts.next().ok_or(400u16)?;

    let mut headers = Vec::new();
    let mut content_length: usize = 0;
    let mut seen_cl = false;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            return Err(400);
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().to_string();
        if key == "transfer-encoding" {
            return Err(400);
        }
        if key == "content-length" {
            if seen_cl {
                return Err(400);
            }
            seen_cl = true;
            content_length = val.parse::<usize>().map_err(|_| 400u16)?;
            if content_length > MAX_HTTP_BODY_BYTES {
                return Err(413);
            }
        }
        headers.push((key, val));
    }

    let body_start = header_end + 4;
    let mut body = Vec::with_capacity(content_length);
    if buf.len() > body_start {
        body.extend_from_slice(&buf[body_start..]);
    }
    while body.len() < content_length {
        let need = (content_length - body.len()).min(tmp.len());
        let n = tokio::time::timeout(READ_TIMEOUT, stream.read(&mut tmp[..need]))
            .await
            .map_err(|_| 408u16)?
            .map_err(|_| 400u16)?;
        if n == 0 {
            return Err(400);
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);

    Ok(ParsedHttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn find_crlf_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn write_json_response(stream: &mut TcpStream, status: u16, body: Value) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        _ => "Error",
    };
    let encoded = serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        encoded.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(&encoded).await;
    let _ = stream.flush().await;
}

fn check_request_auth(req: &ParsedHttpRequest, port: u16, expected_secret: &str) -> Result<(), (u16, &'static str)> {
    let hosts: Vec<&str> = req
        .headers
        .iter()
        .filter(|(k, _)| k == "host")
        .map(|(_, v)| v.as_str())
        .collect();
    if hosts.len() != 1
        || (hosts[0] != format!("127.0.0.1:{port}")
            && !hosts[0].eq_ignore_ascii_case(&format!("localhost:{port}")))
    {
        return Err((403, "loopback host required"));
    }
    if req.headers.iter().any(|(k, _)| k == "origin") {
        return Err((403, "browser origin rejected"));
    }
    let auths: Vec<&str> = req
        .headers
        .iter()
        .filter(|(k, _)| k == "authorization")
        .map(|(_, v)| v.as_str())
        .collect();
    if auths.len() != 1 {
        return Err((401, "missing bearer secret"));
    }
    let Some(token) = auths[0].strip_prefix("Bearer ") else {
        return Err((401, "invalid auth scheme"));
    };
    if !constant_time_eq(token.as_bytes(), expected_secret.as_bytes()) {
        return Err((401, "invalid sidecar secret"));
    }
    Ok(())
}

async fn handle_connection(
    mut stream: TcpStream,
    port: u16,
    expected_secret: String,
    state: Arc<Mutex<BridgeState>>,
    job_notify: Arc<Notify>,
) {
    let req = match read_http_request(&mut stream).await {
        Ok(r) => r,
        Err(status) => {
            write_json_response(&mut stream, status, json!({ "error": "invalid request" })).await;
            return;
        }
    };
    if let Err((status, msg)) = check_request_auth(&req, port, &expected_secret) {
        write_json_response(&mut stream, status, json!({ "error": msg })).await;
        return;
    }
    if req.method != "POST" {
        write_json_response(&mut stream, 405, json!({ "error": "method not allowed" })).await;
        return;
    }

    match req.path.as_str() {
        "/sidecar/heartbeat" => {
            let Ok(hb) = serde_json::from_slice::<HeartbeatPayload>(&req.body) else {
                write_json_response(&mut stream, 400, json!({ "error": "invalid heartbeat json" })).await;
                return;
            };
            if hb.sidecar_id != SIDECAR_ID {
                write_json_response(&mut stream, 403, json!({ "error": "unknown sidecar_id" })).await;
                return;
            }
            {
                let mut st = state.lock().unwrap();
                st.last_seen = Some(Instant::now());
                st.last_seen_at = Some(Utc::now().to_rfc3339());
                st.sidecar_version = hb.sidecar_version.map(|s| s.chars().take(32).collect());
                st.agentapi_available = hb.agentapi_available;
                st.agentapi_mode = hb.agentapi_mode.map(|s| s.chars().take(64).collect());
                st.agentapi_error = hb.agentapi_error.map(|s| s.chars().take(64).collect());
            }
            write_json_response(&mut stream, 200, json!({ "ok": true })).await;
        }
        "/sidecar/poll" => {
            let Ok(poll) = serde_json::from_slice::<PollPayload>(&req.body) else {
                write_json_response(&mut stream, 400, json!({ "error": "invalid poll json" })).await;
                return;
            };
            if poll.sidecar_id != SIDECAR_ID {
                write_json_response(&mut stream, 403, json!({ "error": "unknown sidecar_id" })).await;
                return;
            }
            let immediate = {
                let mut st = state.lock().unwrap();
                st.last_seen = Some(Instant::now());
                st.last_seen_at = Some(Utc::now().to_rfc3339());
                if let Some(v) = poll.sidecar_version {
                    st.sidecar_version = Some(v.chars().take(32).collect());
                }
                if let Some(avail) = poll.agentapi_available {
                    st.agentapi_available = avail;
                }
                if poll.agentapi_mode.is_some() {
                    st.agentapi_mode = poll.agentapi_mode.map(|s| s.chars().take(64).collect());
                }
                if poll.agentapi_error.is_some() || poll.agentapi_available == Some(true) {
                    st.agentapi_error = poll.agentapi_error.map(|s| s.chars().take(64).collect());
                }
                pop_next_job(&mut st)
            };
            if let Some(job) = immediate {
                write_json_response(&mut stream, 200, json!({ "ok": true, "job": job })).await;
                return;
            }

            let notified = job_notify.notified();
            let _ = tokio::time::timeout(POLL_WAIT_TIMEOUT, notified).await;
            let job = {
                let mut st = state.lock().unwrap();
                st.last_seen = Some(Instant::now());
                st.last_seen_at = Some(Utc::now().to_rfc3339());
                pop_next_job(&mut st)
            };
            write_json_response(&mut stream, 200, json!({ "ok": true, "job": job })).await;
        }
        "/sidecar/result" => {
            let Ok(res) = serde_json::from_slice::<SidecarJobResult>(&req.body) else {
                write_json_response(&mut stream, 400, json!({ "error": "invalid result json" })).await;
                return;
            };
            if res.job_id != res.operation_id {
                write_json_response(&mut stream, 400, json!({ "error": "job_id mismatch" })).await;
                return;
            }
            let outcome = {
                let mut st = state.lock().unwrap();
                st.last_seen = Some(Instant::now());
                st.last_seen_at = Some(Utc::now().to_rfc3339());
                if let Some(prev) = st.settled_results.get(&res.operation_id) {
                    if prev.task_id == res.task_id
                        && prev.native_session_id == res.native_session_id
                        && prev.status == res.status
                    {
                        Ok(true)
                    } else {
                        Err((409, "conflicting duplicate result"))
                    }
                } else if let Some(entry) = st.inflight.remove(&res.operation_id) {
                    if entry.task_id != res.task_id
                        || entry.native_session_id != res.native_session_id
                    {
                        st.inflight.insert(res.operation_id.clone(), entry);
                        Err((409, "result binding mismatch"))
                    } else {
                        if st.settled_results.len() >= 256 {
                            if let Some(old_k) = st.settled_results.keys().next().cloned() {
                                st.settled_results.remove(&old_k);
                            }
                        }
                        st.settled_results.insert(res.operation_id.clone(), res.clone());
                        if let Some(tx) = entry.tx {
                            let _ = tx.send(res);
                        }
                        Ok(false)
                    }
                } else {
                    Err((404, "unknown operation_id"))
                }
            };
            match outcome {
                Ok(replayed) => {
                    write_json_response(&mut stream, 200, json!({ "ok": true, "replayed": replayed })).await;
                }
                Err((status, msg)) => {
                    write_json_response(&mut stream, status, json!({ "error": msg })).await;
                }
            }
        }
        _ => {
            write_json_response(&mut stream, 404, json!({ "error": "not found" })).await;
        }
    }
}

fn pop_next_job(st: &mut BridgeState) -> Option<SidecarJob> {
    while let Some(job) = st.pending_queue.pop_front() {
        if let Some(entry) = st.inflight.get_mut(&job.operation_id) {
            if !entry.handed_to_sidecar {
                entry.handed_to_sidecar = true;
                return Some(job);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn bridge_enforces_loopback_host_secret_and_one_to_one_binding() {
        let dir = tempdir().unwrap();
        let bridge = Arc::new(AntigravitySidecarBridge::new(dir.path().to_path_buf()));
        let port = bridge.ensure_started().await.unwrap();
        let desc: Value =
            serde_json::from_str(&fs::read_to_string(bridge.config_path()).unwrap()).unwrap();
        let secret = desc["secret"].as_str().unwrap().to_string();
        assert_eq!(desc["port"], json!(port));

        let url = format!("http://127.0.0.1:{port}/sidecar/heartbeat");
        let client = crate::http_client_for_url(&url);

        // Wrong secret rejected (401); foreign Host/Origin rejected (403).
        let r_unauth = client
            .post(&url)
            .bearer_auth("wrong-secret")
            .json(&json!({ "sidecar_id": SIDECAR_ID, "agentapi_available": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_unauth.status().as_u16(), 401);

        let r_origin = client
            .post(&url)
            .bearer_auth(&secret)
            .header("Origin", "https://evil.example")
            .json(&json!({ "sidecar_id": SIDECAR_ID, "agentapi_available": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_origin.status().as_u16(), 403);

        // Valid heartbeat marks sidecar connected and agentapi available.
        let r_ok = client
            .post(&url)
            .bearer_auth(&secret)
            .json(&json!({
                "sidecar_id": SIDECAR_ID,
                "sidecar_version": "1",
                "agentapi_available": true,
                "agentapi_mode": "windows_bat_direct_exe"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_ok.status().as_u16(), 200);
        let snap = bridge.runtime_snapshot();
        assert!(snap.connected && snap.agentapi_available);

        // Unknown operation result rejected (404).
        let r_unknown = client
            .post(format!("http://127.0.0.1:{port}/sidecar/result"))
            .bearer_auth(&secret)
            .json(&json!({
                "job_id": "op-missing",
                "task_id": "t-1",
                "operation_id": "op-missing",
                "native_session_id": "conv-a",
                "status": "dispatched"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_unknown.status().as_u16(), 404);

        // Dispatch job, reject mismatched session binding, then accept exact match idempotently.
        let b2 = bridge.clone();
        let dispatch_fut = tokio::spawn(async move {
            b2.dispatch_job(SidecarJob {
                job_id: "op-1".into(),
                task_id: "task-1".into(),
                operation_id: "op-1".into(),
                kind: "append".into(),
                native_session_id: "conv-a".into(),
                expected_native_project_id: Some("ag-proj-1".into()),
                expected_work_dir: Some("/repo/chat".into()),
                ambiguous_work_dir: false,
                authorized_project_ids: vec!["ag-proj-1".into()],
                instruction: "  - keep indent\nline2  ".into(),
                attachments: vec![],
            })
            .await
        });

        let poll_resp: Value = client
            .post(format!("http://127.0.0.1:{port}/sidecar/poll"))
            .bearer_auth(&secret)
            .json(&json!({ "sidecar_id": SIDECAR_ID, "agentapi_available": true }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(poll_resp["job"]["operation_id"], "op-1");
        assert_eq!(poll_resp["job"]["instruction"], "  - keep indent\nline2  ");

        // Mismatched native_session_id -> 409 conflict.
        let r_bad_bind = client
            .post(format!("http://127.0.0.1:{port}/sidecar/result"))
            .bearer_auth(&secret)
            .json(&json!({
                "job_id": "op-1",
                "task_id": "task-1",
                "operation_id": "op-1",
                "native_session_id": "conv-WRONG",
                "status": "dispatched"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_bad_bind.status().as_u16(), 409);

        let good_res = json!({
            "job_id": "op-1",
            "task_id": "task-1",
            "operation_id": "op-1",
            "native_session_id": "conv-a",
            "status": "dispatched",
            "delivered_instruction": "  - keep indent\nline2  "
        });
        let r1 = client
            .post(format!("http://127.0.0.1:{port}/sidecar/result"))
            .bearer_auth(&secret)
            .json(&good_res)
            .send()
            .await
            .unwrap();
        assert_eq!(r1.status().as_u16(), 200);
        // Replaying the same result is idempotent (replayed=true).
        let r2: Value = client
            .post(format!("http://127.0.0.1:{port}/sidecar/result"))
            .bearer_auth(&secret)
            .json(&good_res)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(r2["replayed"], true);

        let delivered = dispatch_fut.await.unwrap().unwrap();
        assert_eq!(delivered.status, "dispatched");
        assert_eq!(
            delivered.delivered_instruction.as_deref(),
            Some("  - keep indent\nline2  ")
        );

        bridge.stop();
        assert!(!bridge.config_path().exists());
    }
}
