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
use std::sync::atomic::{AtomicBool, Ordering};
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
    Canceled,
}

struct InFlightJob {
    task_id: String,
    native_session_id: String,
    handed_to_sidecar: Arc<AtomicBool>,
    canceled: Arc<AtomicBool>,
    tx: Option<oneshot::Sender<SidecarJobResult>>,
}

struct BridgeState {
    generation: u64,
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
            generation: 0,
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
        let pre_gen = {
            let st = self.state.lock().unwrap();
            if let Some(port) = st.port {
                return Ok(port);
            }
            st.generation
        };

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|e| format!("无法监听 Antigravity Sidecar 本地回环端口：{e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| e.to_string())?
            .port();

        if self.state.lock().unwrap().generation != pre_gen {
            return Err("Antigravity Sidecar 桥接启动期间已停止".into());
        }

        let mut secret_bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut secret_bytes);
        let secret = hex::encode(secret_bytes);

        write_bridge_descriptor(&self.config_path(), port, &secret)?;

        let (stop_tx, mut stop_rx) = watch::channel(false);
        let (my_gen, old_stop_tx) = {
            let mut st = self.state.lock().unwrap();
            if st.generation != pre_gen {
                if st.port.is_none() {
                    let _ = fs::remove_file(self.config_path());
                }
                return Err("Antigravity Sidecar 桥接启动期间已停止".into());
            }
            st.generation = st.generation.wrapping_add(1);
            let my_gen = st.generation;
            st.port = Some(port);
            st.secret = Some(secret.clone());
            let old = self.stop_tx.lock().unwrap().replace(stop_tx);
            (my_gen, old)
        };
        if let Some(old_tx) = old_stop_tx {
            let _ = old_tx.send(true);
        }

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
                                    handle_connection(stream, port, expected_secret, my_gen, st, notify).await;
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
            if st.generation == my_gen {
                st.port = None;
                st.secret = None;
                st.last_seen = None;
                st.last_seen_at = None;
                st.sidecar_version = None;
                st.agentapi_available = false;
                st.agentapi_mode = None;
                st.agentapi_error = None;
                st.pending_queue.clear();
                st.inflight.clear();
            }
        });

        Ok(port)
    }

    pub fn stop(&self) {
        let old_stop_tx = {
            let mut st = self.state.lock().unwrap();
            st.generation = st.generation.wrapping_add(1);
            st.port = None;
            st.secret = None;
            st.last_seen = None;
            st.last_seen_at = None;
            st.sidecar_version = None;
            st.agentapi_available = false;
            st.agentapi_mode = None;
            st.agentapi_error = None;
            st.pending_queue.clear();
            st.inflight.clear();
            let tx = self.stop_tx.lock().unwrap().take();
            let _ = fs::remove_file(self.config_path());
            tx
        };
        if let Some(tx) = old_stop_tx {
            let _ = tx.send(true);
        }
        self.job_notify.notify_waiters();
    }

    /// Cancels a queued Antigravity job if Sidecar has not polled it yet.
    /// Returns `true` when removed pre-handoff, `false` if already handed off, settled, or absent.
    pub fn cancel_pending_job(&self, operation_id: &str) -> bool {
        let removed_entry = {
            let mut st = self.state.lock().unwrap();
            if let Some(entry) = st.inflight.get(operation_id) {
                if entry.handed_to_sidecar.load(Ordering::SeqCst) {
                    return false;
                }
                entry.canceled.store(true, Ordering::SeqCst);
            } else {
                let in_queue = st
                    .pending_queue
                    .iter()
                    .any(|j| j.operation_id == operation_id);
                if !in_queue {
                    return false;
                }
            }
            st.pending_queue.retain(|j| j.operation_id != operation_id);
            st.inflight.remove(operation_id)
        };
        drop(removed_entry);
        true
    }

    /// Reports whether the given operation has been handed off to Sidecar or already settled.
    pub fn is_handed_off(&self, operation_id: &str) -> bool {
        let st = self.state.lock().unwrap();
        st.inflight
            .get(operation_id)
            .is_some_and(|e| e.handed_to_sidecar.load(Ordering::SeqCst))
            || st.settled_results.contains_key(operation_id)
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
        let handed_flag = Arc::new(AtomicBool::new(false));
        let canceled_flag = Arc::new(AtomicBool::new(false));
        let dispatch_gen = {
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
                    handed_to_sidecar: handed_flag.clone(),
                    canceled: canceled_flag.clone(),
                    tx: Some(tx),
                },
            );
            st.pending_queue.push_back(job);
            st.generation
        };
        self.job_notify.notify_one();

        match tokio::time::timeout(DISPATCH_WAIT_TIMEOUT, rx).await {
            Ok(Ok(res)) => Ok(res),
            Ok(Err(_)) | Err(_) => {
                let (handed_off, canceled, bridge_stopped) = {
                    let mut st = self.state.lock().unwrap();
                    if st.generation == dispatch_gen {
                        st.pending_queue.retain(|j| j.operation_id != op_id);
                        st.inflight.remove(&op_id);
                    }
                    (
                        handed_flag.load(Ordering::SeqCst),
                        canceled_flag.load(Ordering::SeqCst),
                        st.port.is_none() || st.generation != dispatch_gen,
                    )
                };
                if handed_off {
                    Err(SidecarDispatchError::TimeoutAfterHandedOff)
                } else if canceled {
                    Err(SidecarDispatchError::Canceled)
                } else if bridge_stopped {
                    Err(SidecarDispatchError::BridgeStopped)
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
    let _ = stream.shutdown().await;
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
    my_gen: u64,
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
            let current = {
                let mut st = state.lock().unwrap();
                if st.generation != my_gen {
                    false
                } else {
                    st.last_seen = Some(Instant::now());
                    st.last_seen_at = Some(Utc::now().to_rfc3339());
                    st.sidecar_version = hb.sidecar_version.map(|s| s.chars().take(32).collect());
                    st.agentapi_available = hb.agentapi_available;
                    st.agentapi_mode = hb.agentapi_mode.map(|s| s.chars().take(64).collect());
                    st.agentapi_error = hb.agentapi_error.map(|s| s.chars().take(64).collect());
                    true
                }
            };
            if !current {
                write_json_response(&mut stream, 409, json!({ "error": "stale bridge generation" })).await;
                return;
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
            let immediate: Result<Option<SidecarJob>, ()> = {
                let mut st = state.lock().unwrap();
                if st.generation != my_gen {
                    Err(())
                } else {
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
                    Ok(pop_next_job(&mut st))
                }
            };
            match immediate {
                Err(()) => {
                    write_json_response(&mut stream, 409, json!({ "error": "stale bridge generation" })).await;
                    return;
                }
                Ok(Some(job)) => {
                    write_json_response(&mut stream, 200, json!({ "ok": true, "job": job })).await;
                    return;
                }
                Ok(None) => {}
            }

            let notified = job_notify.notified();
            let _ = tokio::time::timeout(POLL_WAIT_TIMEOUT, notified).await;
            let job: Result<Option<SidecarJob>, ()> = {
                let mut st = state.lock().unwrap();
                if st.generation != my_gen {
                    Err(())
                } else {
                    st.last_seen = Some(Instant::now());
                    st.last_seen_at = Some(Utc::now().to_rfc3339());
                    Ok(pop_next_job(&mut st))
                }
            };
            match job {
                Err(()) => {
                    write_json_response(&mut stream, 409, json!({ "error": "stale bridge generation" })).await;
                }
                Ok(job) => {
                    write_json_response(&mut stream, 200, json!({ "ok": true, "job": job })).await;
                }
            }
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
                if st.generation != my_gen {
                    Err((409, "stale bridge generation"))
                } else {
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
        if let Some(entry) = st.inflight.get(&job.operation_id) {
            if !entry.handed_to_sidecar.swap(true, Ordering::SeqCst) {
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

    fn make_test_job(op_id: &str) -> SidecarJob {
        SidecarJob {
            job_id: op_id.into(),
            task_id: format!("task-{op_id}"),
            operation_id: op_id.into(),
            kind: "append".into(),
            native_session_id: "conv-test".into(),
            expected_native_project_id: Some("ag-proj-1".into()),
            expected_work_dir: Some("/repo/chat".into()),
            ambiguous_work_dir: false,
            authorized_project_ids: vec!["ag-proj-1".into()],
            instruction: "hello".into(),
            attachments: vec![],
        }
    }

    #[tokio::test]
    async fn fast_restart_fences_stale_listener_and_post_notified_poll() {
        let dir = tempdir().unwrap();
        let bridge = Arc::new(AntigravitySidecarBridge::new(dir.path().to_path_buf()));

        // Start generation 1 and connect Sidecar.
        let port1 = bridge.ensure_started().await.unwrap();
        let desc1: Value =
            serde_json::from_str(&fs::read_to_string(bridge.config_path()).unwrap()).unwrap();
        let secret1 = desc1["secret"].as_str().unwrap().to_string();
        assert_eq!(bridge.state.lock().unwrap().generation, 1);

        let client = crate::http_client_for_url(&format!("http://127.0.0.1:{port1}/sidecar/heartbeat"));
        let hb1 = client
            .post(format!("http://127.0.0.1:{port1}/sidecar/heartbeat"))
            .bearer_auth(&secret1)
            .json(&json!({ "sidecar_id": SIDECAR_ID, "agentapi_available": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(hb1.status().as_u16(), 200);

        // Start a real parked /sidecar/poll on gen 1 (woken by stop()) AND a controlled
        // gen-1 handle_connection parked on its own Notify so we deterministically exercise
        // the post-`notified` second state.lock() AFTER gen 2 is active with queued work.
        let client_poll1 = client.clone();
        let secret1_poll = secret1.clone();
        let real_poll1_fut = tokio::spawn(async move {
            client_poll1
                .post(format!("http://127.0.0.1:{port1}/sidecar/poll"))
                .bearer_auth(&secret1_poll)
                .json(&json!({ "sidecar_id": SIDECAR_ID }))
                .send()
                .await
                .unwrap()
        });

        let stale_notify = Arc::new(Notify::new());
        let test_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let test_port = test_listener.local_addr().unwrap().port();
        let stale_state = bridge.state.clone();
        let stale_notify_srv = stale_notify.clone();
        let secret1_srv = secret1.clone();
        let stale_conn_fut = tokio::spawn(async move {
            let (stream, _) = test_listener.accept().await.unwrap();
            handle_connection(stream, test_port, secret1_srv, 1, stale_state, stale_notify_srv).await;
        });

        let stale_poll_client = crate::http_client_for_url(&format!("http://127.0.0.1:{test_port}/sidecar/poll"));
        let secret1_cli = secret1.clone();
        let stale_poll_resp_fut = tokio::spawn(async move {
            stale_poll_client
                .post(format!("http://127.0.0.1:{test_port}/sidecar/poll"))
                .bearer_auth(&secret1_cli)
                .json(&json!({ "sidecar_id": SIDECAR_ID }))
                .send()
                .await
                .unwrap()
        });

        // Give both poll requests time to enter `notified().await`.
        tokio::time::sleep(Duration::from_millis(60)).await;

        // Fast restart: stop() -> immediately ensure_started() gen 2 (gen 1 listener exit
        // runs asynchronously while gen 2 is already active).
        bridge.stop();
        let port2 = bridge.ensure_started().await.unwrap();
        assert_ne!(port1, port2);
        let desc2: Value =
            serde_json::from_str(&fs::read_to_string(bridge.config_path()).unwrap()).unwrap();
        let secret2 = desc2["secret"].as_str().unwrap().to_string();
        assert_ne!(secret1, secret2);
        assert_eq!(desc2["port"], json!(port2));
        let gen2 = bridge.state.lock().unwrap().generation;
        assert_eq!(gen2, 3);

        // Parked real gen-1 poll must fail with 409.
        let real_poll1_resp = real_poll1_fut.await.unwrap();
        assert_eq!(real_poll1_resp.status().as_u16(), 409);

        // Connect gen 2 Sidecar and dispatch a job into gen 2.
        let hb2 = client
            .post(format!("http://127.0.0.1:{port2}/sidecar/heartbeat"))
            .bearer_auth(&secret2)
            .json(&json!({
                "sidecar_id": SIDECAR_ID,
                "sidecar_version": "2",
                "agentapi_available": true,
                "agentapi_mode": "direct"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(hb2.status().as_u16(), 200);

        let b2 = bridge.clone();
        let dispatch2_fut = tokio::spawn(async move {
            b2.dispatch_job(make_test_job("op-gen2")).await
        });

        for _ in 0..50 {
            if bridge.state.lock().unwrap().inflight.contains_key("op-gen2") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(bridge.state.lock().unwrap().inflight.contains_key("op-gen2"));

        // Now wake the stale gen-1 /sidecar/poll so it hits the post-`notified` second
        // state.lock() while gen 2 has `pending_queue`, `inflight`, and `last_seen`.
        stale_notify.notify_one();
        let stale_poll_resp = stale_poll_resp_fut.await.unwrap();
        assert_eq!(stale_poll_resp.status().as_u16(), 409);
        stale_conn_fut.await.unwrap();

        // Also verify stale gen-1 /sidecar/heartbeat and /sidecar/result return 409
        // without mutating gen-2 state.
        let hb_l_port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let hb_port = hb_l_port.local_addr().unwrap().port();
        let hb_state = bridge.state.clone();
        let hb_notify = bridge.job_notify.clone();
        let s1_hb = secret1.clone();
        tokio::spawn(async move {
            let (stream, _) = hb_l_port.accept().await.unwrap();
            handle_connection(stream, hb_port, s1_hb, 1, hb_state, hb_notify).await;
        });
        let stale_hb = client
            .post(format!("http://127.0.0.1:{hb_port}/sidecar/heartbeat"))
            .bearer_auth(&secret1)
            .json(&json!({ "sidecar_id": SIDECAR_ID, "agentapi_available": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(stale_hb.status().as_u16(), 409);

        let res_l_port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let res_port = res_l_port.local_addr().unwrap().port();
        let res_state = bridge.state.clone();
        let res_notify = bridge.job_notify.clone();
        let s1_res = secret1.clone();
        tokio::spawn(async move {
            let (stream, _) = res_l_port.accept().await.unwrap();
            handle_connection(stream, res_port, s1_res, 1, res_state, res_notify).await;
        });
        let stale_res = client
            .post(format!("http://127.0.0.1:{res_port}/sidecar/result"))
            .bearer_auth(&secret1)
            .json(&json!({
                "job_id": "op-gen2",
                "task_id": "task-op-gen2",
                "operation_id": "op-gen2",
                "native_session_id": "conv-test",
                "status": "dispatched"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(stale_res.status().as_u16(), 409);

        // Let any async gen-1 listener exit settle, then confirm gen 2 is completely intact.
        tokio::time::sleep(Duration::from_millis(40)).await;
        {
            let st = bridge.state.lock().unwrap();
            assert_eq!(st.generation, gen2);
            assert_eq!(st.port, Some(port2));
            assert_eq!(st.secret.as_deref(), Some(secret2.as_str()));
            assert!(st.last_seen.is_some());
            assert!(st.agentapi_available);
            assert_eq!(st.pending_queue.len(), 1);
            assert!(st.inflight.contains_key("op-gen2"));
        }
        assert!(bridge.config_path().exists());

        // Gen 2 Sidecar can still poll and settle `op-gen2`.
        let poll2: Value = client
            .post(format!("http://127.0.0.1:{port2}/sidecar/poll"))
            .bearer_auth(&secret2)
            .json(&json!({ "sidecar_id": SIDECAR_ID }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(poll2["job"]["operation_id"], "op-gen2");

        let r2 = client
            .post(format!("http://127.0.0.1:{port2}/sidecar/result"))
            .bearer_auth(&secret2)
            .json(&json!({
                "job_id": "op-gen2",
                "task_id": "task-op-gen2",
                "operation_id": "op-gen2",
                "native_session_id": "conv-test",
                "status": "dispatched"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status().as_u16(), 200);
        assert!(dispatch2_fut.await.unwrap().is_ok());

        bridge.stop();
    }

    #[tokio::test]
    async fn stop_mid_ensure_started_leaves_bridge_stopped() {
        let dir = tempdir().unwrap();
        let bridge = Arc::new(AntigravitySidecarBridge::new(dir.path().to_path_buf()));

        for _ in 0..10 {
            let b = bridge.clone();
            let start_fut = tokio::spawn(async move { b.ensure_started().await });
            tokio::task::yield_now().await;
            bridge.stop();
            let _ = start_fut.await.unwrap();
            let st = bridge.state.lock().unwrap();
            assert!(st.port.is_none(), "bridge port must remain None after stop()");
            assert!(st.secret.is_none());
            drop(st);
            assert!(!bridge.config_path().exists());
        }
    }

    #[tokio::test]
    async fn cancel_pending_job_and_is_handed_off_distinguish_pre_and_post_poll() {
        let dir = tempdir().unwrap();
        let bridge = Arc::new(AntigravitySidecarBridge::new(dir.path().to_path_buf()));
        let port = bridge.ensure_started().await.unwrap();
        let desc: Value =
            serde_json::from_str(&fs::read_to_string(bridge.config_path()).unwrap()).unwrap();
        let secret = desc["secret"].as_str().unwrap().to_string();

        let client = crate::http_client_for_url(&format!("http://127.0.0.1:{port}/sidecar/heartbeat"));
        let hb = client
            .post(format!("http://127.0.0.1:{port}/sidecar/heartbeat"))
            .bearer_auth(&secret)
            .json(&json!({ "sidecar_id": SIDECAR_ID, "agentapi_available": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(hb.status().as_u16(), 200);

        // 1. Pre-poll job can be canceled via cancel_pending_job while bridge stays active
        // on the same generation, returning SidecarDispatchError::Canceled.
        let gen_before = bridge.state.lock().unwrap().generation;
        let b1 = bridge.clone();
        let fut1 = tokio::spawn(async move { b1.dispatch_job(make_test_job("op-pre-cancel")).await });
        for _ in 0..50 {
            if bridge.state.lock().unwrap().inflight.contains_key("op-pre-cancel") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!bridge.is_handed_off("op-pre-cancel"));
        assert!(bridge.cancel_pending_job("op-pre-cancel"));
        assert!(!bridge.cancel_pending_job("op-pre-cancel"));
        assert!(!bridge.is_handed_off("op-pre-cancel"));
        assert!(matches!(
            fut1.await.unwrap(),
            Err(SidecarDispatchError::Canceled)
        ));
        {
            let st = bridge.state.lock().unwrap();
            assert_eq!(st.generation, gen_before);
            assert_eq!(st.port, Some(port));
        }

        // 2. Post-poll job cannot be canceled; stop() yields TimeoutAfterHandedOff.
        let b2 = bridge.clone();
        let fut2 = tokio::spawn(async move { b2.dispatch_job(make_test_job("op-handed")).await });
        for _ in 0..50 {
            if bridge.state.lock().unwrap().inflight.contains_key("op-handed") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let poll_resp: Value = client
            .post(format!("http://127.0.0.1:{port}/sidecar/poll"))
            .bearer_auth(&secret)
            .json(&json!({ "sidecar_id": SIDECAR_ID }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(poll_resp["job"]["operation_id"], "op-handed");
        assert!(bridge.is_handed_off("op-handed"));
        assert!(!bridge.cancel_pending_job("op-handed"));

        // 3. Another pre-poll job stopped via bridge.stop() yields BridgeStopped,
        // while the already-polled `op-handed` yields TimeoutAfterHandedOff even though
        // stop() cleared `st.inflight`.
        let b3 = bridge.clone();
        let fut3 = tokio::spawn(async move { b3.dispatch_job(make_test_job("op-pre-stop")).await });
        for _ in 0..50 {
            if bridge.state.lock().unwrap().inflight.contains_key("op-pre-stop") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        bridge.stop();

        assert!(matches!(
            fut2.await.unwrap(),
            Err(SidecarDispatchError::TimeoutAfterHandedOff)
        ));
        assert!(matches!(
            fut3.await.unwrap(),
            Err(SidecarDispatchError::BridgeStopped)
        ));
    }

    #[tokio::test]
    async fn worst_case_32k_sidecar_job_and_result_fit_within_512kib_and_oversized_rejected_with_413() {
        let dir = tempdir().unwrap();
        let bridge = Arc::new(AntigravitySidecarBridge::new(dir.path().to_path_buf()));
        let port = bridge.ensure_started().await.unwrap();
        let desc: Value =
            serde_json::from_str(&fs::read_to_string(bridge.config_path()).unwrap()).unwrap();
        let secret = desc["secret"].as_str().unwrap().to_string();

        let client = crate::http_client_for_url(&format!("http://127.0.0.1:{port}/sidecar/heartbeat"));
        let hb = client
            .post(format!("http://127.0.0.1:{port}/sidecar/heartbeat"))
            .bearer_auth(&secret)
            .json(&json!({ "sidecar_id": SIDECAR_ID, "agentapi_available": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(hb.status().as_u16(), 200);

        // 32,000 CJK + JSON-escaped characters (`\"\\\n` + CJK).
        let worst_text: String = "中文\"\\\n".repeat(6_400);
        assert_eq!(worst_text.chars().count(), 32_000);

        let attachments: Vec<super::super::SidecarAttachmentSpec> = (0..20)
            .map(|i| super::super::SidecarAttachmentSpec {
                attachment_id: Uuid::new_v4().to_string(),
                file_name: format!("attachment_{i:02}_screenshot.png"),
                mime: "image/png".into(),
                size: 1_048_576,
                local_path: format!("C:\\Users\\demo\\workspace\\project\\.chat-pa-tmp\\op\\{i:02}_attachment.png"),
            })
            .collect();
        let attachment_paths: Vec<String> = attachments.iter().map(|a| a.local_path.clone()).collect();
        let workspace_paths: Vec<String> = (0..20)
            .map(|i| format!("C:\\Users\\demo\\workspace\\project-sub-{i:02}"))
            .collect();

        let job = SidecarJob {
            job_id: "op-worst-32k".into(),
            task_id: "task-worst-32k".into(),
            operation_id: "op-worst-32k".into(),
            kind: "append".into(),
            native_session_id: "conv-worst-32k".into(),
            expected_native_project_id: Some("ag-proj-worst".into()),
            expected_work_dir: Some("C:\\Users\\demo\\workspace\\project".into()),
            ambiguous_work_dir: false,
            authorized_project_ids: (0..20).map(|i| format!("ag-proj-{i:02}")).collect(),
            instruction: worst_text.clone(),
            attachments,
        };
        let job_bytes = serde_json::to_vec(&job).unwrap();
        assert!(
            job_bytes.len() < MAX_HTTP_BODY_BYTES,
            "worst-case SidecarJob ({} bytes) exceeded 512 KiB",
            job_bytes.len()
        );

        let result = SidecarJobResult {
            job_id: "op-worst-32k".into(),
            task_id: "task-worst-32k".into(),
            operation_id: "op-worst-32k".into(),
            native_session_id: "conv-worst-32k".into(),
            status: "dispatched".into(),
            reason_code: Some("ok_dispatched".into()),
            error: Some("诊断信息：".repeat(200)),
            verified_project_id: Some("ag-proj-worst".into()),
            verified_workspace_paths: workspace_paths,
            delivered_instruction: Some(worst_text.clone()),
            attachment_paths: attachment_paths.clone(),
        };
        let result_bytes = serde_json::to_vec(&result).unwrap();
        assert!(
            result_bytes.len() < MAX_HTTP_BODY_BYTES,
            "worst-case SidecarJobResult ({} bytes) exceeded 512 KiB",
            result_bytes.len()
        );

        let b = bridge.clone();
        let dispatch_fut = tokio::spawn(async move { b.dispatch_job(job).await });

        let poll_resp: Value = client
            .post(format!("http://127.0.0.1:{port}/sidecar/poll"))
            .bearer_auth(&secret)
            .json(&json!({ "sidecar_id": SIDECAR_ID }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(poll_resp["job"]["instruction"], worst_text);

        let post_ok = client
            .post(format!("http://127.0.0.1:{port}/sidecar/result"))
            .bearer_auth(&secret)
            .header("Content-Type", "application/json")
            .body(result_bytes)
            .send()
            .await
            .unwrap();
        assert_eq!(post_ok.status().as_u16(), 200);

        let delivered = dispatch_fut.await.unwrap().unwrap();
        assert_eq!(delivered.delivered_instruction.as_deref(), Some(worst_text.as_str()));
        assert_eq!(delivered.attachment_paths, attachment_paths);

        // Over-limit body (> MAX_HTTP_BODY_BYTES) must be rejected with 413 Payload Too Large.
        let mut raw_stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();
        let over_len = MAX_HTTP_BODY_BYTES + 1;
        let raw_req = format!(
            "POST /sidecar/result HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {secret}\r\nContent-Type: application/json\r\nContent-Length: {over_len}\r\nConnection: close\r\n\r\n"
        );
        raw_stream.write_all(raw_req.as_bytes()).await.unwrap();
        let mut resp_buf = Vec::new();
        raw_stream.read_to_end(&mut resp_buf).await.unwrap();
        let resp_str = String::from_utf8_lossy(&resp_buf);
        assert!(
            resp_str.starts_with("HTTP/1.1 413 "),
            "expected HTTP 413 response, got: {resp_str}"
        );

        bridge.stop();
    }
}
