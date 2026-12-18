//! Unified slim Host Runtime daemon (shared by Tauri desktop embedded host and headless `chat-host` CLI).
//!
//! Runs ONLY the built-in `DirectApiDriver` host agent with 6 native local tools.
//! All legacy external CLI/ACP/Pi/subagent/worktree orchestration has been removed.

use crate::auth::{HostAuthStore, HostCallbacks};
use crate::dirs;
use crate::store::{
    CachedMessage, GrantEntry, HostStore, LocalPolicy, PendingReply, ProcessedMessage,
    QuotedMessagePreview, Schedule, StagedAttachment, SupervisorLocalConfig,
};
use crate::supervisor_engine::{EngineBridge, SupervisorEngine, WakeupRequest};
use crate::{host_data_dir, http_client};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message as WsMessage;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnOutcome {
    Stop,
    Reconnect { was_ready: bool },
}

fn is_fatal_ws_close_code(code: u16) -> bool {
    matches!(code, 4001..=4004)
}

pub fn redact_remote_supervisor_config(cfg: &SupervisorLocalConfig, version: u64) -> Value {
    json!({
        "driver_kind": "builtin_api",
        "model": cfg.model,
        "thinking_level": cfg.thinking_level,
        "profile_md": cfg.profile_md,
        "allow_local_tools": cfg.allow_local_tools,
        "max_blocked_tool_calls": cfg.max_blocked_tool_calls,
        "api_base_url": cfg.api_base_url,
        "has_api_key": !cfg.api_key.trim().is_empty(),
        "api_timeout_secs": cfg.api_timeout_secs,
        "api_max_steps": cfg.api_max_steps,
        "config_version": version,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PairStatus {
    pub paired: bool,
    pub online: bool,
    pub server_url: Option<String>,
    pub host_id: Option<String>,
    pub host_name: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HostRuntimeOptions {
    pub server_url: Option<String>,
    pub host_name: Option<String>,
    pub grace: Duration,
}

impl Default for HostRuntimeOptions {
    fn default() -> Self {
        Self {
            server_url: None,
            host_name: None,
            grace: Duration::from_secs(5),
        }
    }
}

#[derive(Clone)]
pub struct HostRuntime {
    pub data_dir: PathBuf,
    pub store: Arc<HostStore>,
    pub engine: Arc<SupervisorEngine>,
    _options: Arc<HostRuntimeOptions>,
    auth: Arc<Mutex<Option<HostAuthStore>>>,
    status: Arc<Mutex<PairStatus>>,
    callbacks: Arc<Mutex<Option<Arc<dyn HostCallbacks>>>>,
    conn_stop: Arc<Mutex<Option<watch::Sender<bool>>>>,
    conn_done: Arc<Mutex<Option<tokio::sync::watch::Receiver<bool>>>>,
    bg_started: Arc<Mutex<Option<watch::Sender<bool>>>>,
}

impl HostRuntime {
    pub fn new() -> Self {
        Self::with_options(HostRuntimeOptions::default())
    }

    pub fn with_options(options: HostRuntimeOptions) -> Self {
        Self::with_data_dir(host_data_dir(), options).expect("failed to open host runtime store")
    }

    pub fn with_data_dir(data_dir: PathBuf, options: HostRuntimeOptions) -> Result<Self, String> {
        let store = Arc::new(HostStore::open(&data_dir)?);
        let engine = SupervisorEngine::new(store.clone());
        let auth_path = data_dir.join("host-auth.json");
        let auth_loaded = HostAuthStore::load_from(&auth_path);
        let mut st = PairStatus::default();
        if let Some(ref a) = auth_loaded {
            st.paired = a.paired();
            st.server_url = Some(a.server_url.clone());
            st.host_id = a.host_id.clone();
            st.host_name = a.host_name.clone();
            if let Some(ref hid) = a.host_id {
                engine.set_host_id(hid.clone());
            }
        }
        Ok(Self {
            data_dir,
            store,
            engine,
            _options: Arc::new(options),
            auth: Arc::new(Mutex::new(auth_loaded)),
            status: Arc::new(Mutex::new(st)),
            callbacks: Arc::new(Mutex::new(None)),
            conn_stop: Arc::new(Mutex::new(None)),
            conn_done: Arc::new(Mutex::new(None)),
            bg_started: Arc::new(Mutex::new(None)),
        })
    }

    fn auth_file_path(&self) -> PathBuf {
        self.data_dir.join("host-auth.json")
    }

    pub fn ensure_background_loop(&self) {
        let mut guard = self.bg_started.lock().unwrap();
        if guard.is_some() {
            return;
        }
        let (tx, rx) = watch::channel(false);
        self.engine.spawn_background_loop(rx);
        *guard = Some(tx);
    }

    pub fn set_callbacks(&self, callbacks: Arc<dyn HostCallbacks>) {
        *self.callbacks.lock().unwrap() = Some(callbacks.clone());
        self.engine.set_callbacks(Some(callbacks));
    }

    pub fn callbacks(&self) -> Option<Arc<dyn HostCallbacks>> {
        self.callbacks.lock().unwrap().clone()
    }

    pub fn status(&self) -> PairStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn pair_status(&self) -> PairStatus {
        self.status()
    }

    pub fn local_policy(&self) -> LocalPolicy {
        self.store.local_policy().unwrap_or_default()
    }

    pub fn set_cloud_control(&self, enabled: bool) -> Result<LocalPolicy, String> {
        let mut p = self.local_policy();
        p.cloud_control_enabled = enabled;
        self.store.set_local_policy(&p)?;
        if !enabled {
            self.stop_ws_only();
        } else if self.status().paired {
            let _ = self.start_embedded();
        }
        Ok(p)
    }

    pub fn set_auth(&self, auth: HostAuthStore) {
        if let Some(ref hid) = auth.host_id {
            self.engine.set_host_id(hid.clone());
        }
        {
            let mut st = self.status.lock().unwrap();
            st.paired = auth.paired();
            st.server_url = Some(auth.server_url.clone());
            st.host_id = auth.host_id.clone();
            st.host_name = auth.host_name.clone();
            st.last_error = None;
        }
        *self.auth.lock().unwrap() = Some(auth);
    }

    pub async fn pair(
        &self,
        server_url: &str,
        code: &str,
        host_name: Option<&str>,
    ) -> Result<PairStatus, String> {
        let auth = HostAuthStore::pair_with_code(&http_client(), server_url, code, host_name).await?;
        let _ = auth.save_to(self.auth_file_path());
        self.set_auth(auth);
        Ok(self.status())
    }

    pub fn pair_local(
        &self,
        server_url: &str,
        host_id: &str,
        host_token: &str,
        host_name: Option<&str>,
    ) -> Result<PairStatus, String> {
        let _ = HostAuthStore::validate_server_url(server_url)?;
        let auth = HostAuthStore {
            server_url: server_url.trim_end_matches('/').into(),
            host_id: Some(host_id.trim().into()),
            host_token: Some(host_token.trim().into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: host_name
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        };
        auth.save_to(self.auth_file_path())?;
        self.set_auth(auth);
        let _ = self.start_embedded();
        Ok(self.status())
    }

    pub fn unpair(&self) -> Result<(), String> {
        self.stop_ws_only();
        HostAuthStore::clear_at(self.auth_file_path())?;
        *self.auth.lock().unwrap() = None;
        *self.status.lock().unwrap() = PairStatus::default();
        self.engine.set_host_id("");
        Ok(())
    }

    pub fn start_embedded(&self) -> Result<(), String> {
        self.ensure_background_loop();
        if !self.local_policy().cloud_control_enabled {
            return Ok(());
        }
        let has_auth = self.auth.lock().unwrap().is_some();
        if !has_auth {
            return Err("宿主机尚未配对".into());
        }
        self.stop_ws_only();
        let (stop_tx, stop_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(false);
        *self.conn_stop.lock().unwrap() = Some(stop_tx);
        *self.conn_done.lock().unwrap() = Some(done_rx);

        let rt = self.clone();
        tokio::spawn(async move {
            rt.connection_loop(stop_rx).await;
            let _ = done_tx.send(true);
        });
        Ok(())
    }

    pub fn stop_ws_only(&self) {
        if let Some(tx) = self.conn_stop.lock().unwrap().take() {
            let _ = tx.send(true);
        }
        self.status.lock().unwrap().online = false;
    }

    pub fn stop(&self, keep_paired: bool) {
        self.stop_ws_only();
        if !keep_paired {
            let _ = self.unpair();
        }
    }

    pub async fn wait_for_connection_exit(&self) {
        let rx = self.conn_done.lock().unwrap().clone();
        if let Some(mut rx) = rx {
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        }
    }

    pub async fn shutdown_all(&self) {
        self.stop_ws_only();
        if let Some(tx) = self.bg_started.lock().unwrap().take() {
            let _ = tx.send(true);
        }
        self.engine.shutdown().await;
    }

    pub fn stage_local_attachment(
        &self,
        file_name: &str,
        mime: Option<&str>,
        bytes: &[u8],
    ) -> Result<StagedAttachment, String> {
        crate::media::stage_bytes(&self.data_dir, file_name, mime, bytes)
    }

    pub fn read_staged_attachment(&self, local_path: &str) -> Result<Vec<u8>, String> {
        crate::media::read_staged_file(&self.data_dir, local_path)
    }

    pub fn send_local_supervisor_message(
        &self,
        conversation_id: &str,
        client_msg_id: &str,
        sender_id: &str,
        sender_name: &str,
        content: &str,
        reply_to_id: Option<String>,
        reply_to_preview: Option<QuotedMessagePreview>,
        attachments: Vec<StagedAttachment>,
    ) -> Result<String, String> {
        if self.engine.remote_supervisor_disabled() {
            return Err("该机器内置主管已停用".into());
        }
        if let Some(role) = self.store.grant_role(sender_id)? {
            if !matches!(role.as_str(), "owner" | "operator") {
                return Err("当前账号无本机操作权限".into());
            }
        }
        let dedupe_key = format!("client:{conversation_id}:{client_msg_id}");
        let inserted = self.store.record_processed_message(&ProcessedMessage {
            dedupe_key,
            conversation_id: conversation_id.to_string(),
            client_msg_id: client_msg_id.to_string(),
            server_msg_id: None,
            server_seq: None,
            created_at: Utc::now().to_rfc3339(),
        })?;
        if !inserted {
            return Ok(String::new());
        }

        let role = self
            .store
            .grant_role(sender_id)?
            .unwrap_or_else(|| "owner".into());
        let run_id = self.engine.trigger_wakeup(WakeupRequest {
            conversation_id: conversation_id.to_string(),
            conv_type: "dm".into(),
            trigger_kind: "chat_message".into(),
            source_client_msg_id: client_msg_id.to_string(),
            source_server_msg_id: None,
            requester_user_id: sender_id.to_string(),
            requester_name: sender_name.to_string(),
            requester_host_role: Some(role),
            content: content.to_string(),
            reply_to_id,
            reply_to_preview,
            attachments,
        });
        Ok(run_id)
    }

    pub fn discard_local_supervisor_message(&self, client_msg_id: &str) -> Result<(), String> {
        let count = self.store.mark_replies_local_only(client_msg_id)?;
        if count > 0 {
            self.engine.emit_local(json!({
                "type": "supervisor_replies_local_only",
                "source_client_msg_id": client_msg_id,
                "count": count,
            }));
        }
        Ok(())
    }

    pub fn apply_supervisor_config_sync(&self, sup_val: &Value) {
        self.engine.set_remote_supervisor_meta(Some(sup_val.clone()));
    }

    async fn handle_inbox_message(&self, v: &Value, out_tx: &mpsc::Sender<Value>) {
        let Some(conv_id) = v["conversation_id"].as_str() else {
            return;
        };
        let Some(msg_id) = v["message_id"].as_str() else {
            return;
        };
        let seq = v["seq"].as_i64().unwrap_or(0);
        let client_msg_id = v["client_msg_id"].as_str().unwrap_or("");
        let sender_id = v["sender_id"].as_str().unwrap_or("");
        let sender_name = v["sender_name"]
            .as_str()
            .or_else(|| v["sender_username"].as_str())
            .unwrap_or("用户");
        let content = v["content"].as_str().unwrap_or("");
        let conv_type = v["conv_type"].as_str().unwrap_or("dm");
        let sender_role = v["sender_host_role"].as_str().map(str::to_owned);
        let reply_to_id = v["reply_to_id"].as_str().map(str::to_owned);
        let created_at = v["created_at"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| Utc::now().to_rfc3339());

        let _ = self.store.cache_message(&CachedMessage {
            conversation_id: conv_id.into(),
            message_id: msg_id.into(),
            seq,
            sender_id: sender_id.into(),
            sender_name: sender_name.into(),
            content: content.into(),
            created_at: created_at.clone(),
        });

        // Echo-driven dedupe: if already processed locally via Tauri IPC, bind server_msg_id & flush replies.
        if !client_msg_id.is_empty() {
            let client_key = format!("client:{conv_id}:{client_msg_id}");
            if self.store.has_processed_message(&client_key).unwrap_or(false) {
                if let Ok(ready) =
                    self.store
                        .bind_echo_server_message(conv_id, client_msg_id, msg_id, seq)
                {
                    self.engine.emit_local(json!({
                        "type": "message_id_bound",
                        "conversation_id": conv_id,
                        "client_msg_id": client_msg_id,
                        "server_msg_id": msg_id,
                        "server_seq": seq,
                    }));
                    for reply in ready {
                        self.emit_reply_status(&reply, &reply.status, None, reply.error_text.as_deref());
                        let rt = self.clone();
                        tokio::spawn(async move {
                            rt.sync_pending_reply(reply).await;
                        });
                    }
                }
                let _ = out_tx
                    .send(json!({
                        "type": "supervisor_inbox_ack",
                        "conversation_id": conv_id,
                        "seq": seq,
                    }))
                    .await;
                return;
            }
        }

        let server_key = format!("server:{conv_id}:{msg_id}");
        let inserted = self
            .store
            .record_processed_message(&ProcessedMessage {
                dedupe_key: server_key,
                conversation_id: conv_id.into(),
                client_msg_id: client_msg_id.into(),
                server_msg_id: Some(msg_id.into()),
                server_seq: Some(seq),
                created_at,
            })
            .unwrap_or(false);

        let _ = out_tx
            .send(json!({
                "type": "supervisor_inbox_ack",
                "conversation_id": conv_id,
                "seq": seq,
            }))
            .await;

        if !inserted || self.engine.remote_supervisor_disabled() {
            return;
        }

        self.engine.trigger_wakeup(WakeupRequest {
            conversation_id: conv_id.into(),
            conv_type: conv_type.into(),
            trigger_kind: "chat_message".into(),
            source_client_msg_id: client_msg_id.into(),
            source_server_msg_id: Some(msg_id.into()),
            requester_user_id: sender_id.into(),
            requester_name: sender_name.into(),
            requester_host_role: sender_role,
            content: content.into(),
            reply_to_id,
            reply_to_preview: None,
            attachments: vec![],
        });
    }

    pub async fn flush_ready_replies(&self) {
        let ready = self
            .store
            .list_pending_replies_by_status(Some("ready"))
            .unwrap_or_default();
        for r in ready {
            if !self.status().online {
                return;
            }
            self.sync_pending_reply(r).await;
        }
    }

    fn emit_reply_status(
        &self,
        reply: &PendingReply,
        status: &str,
        server_msg_id: Option<&str>,
        error_text: Option<&str>,
    ) {
        self.engine.emit_local(json!({
            "type": "reply_status_updated",
            "id": reply.id,
            "conversation_id": reply.conversation_id,
            "reply_client_msg_id": reply.reply_client_msg_id,
            "status": status,
            "server_msg_id": server_msg_id,
            "error_text": error_text,
        }));
    }

    pub async fn sync_pending_reply(&self, reply: PendingReply) {
        let Some(auth) = self.auth.lock().unwrap().clone() else {
            return;
        };
        let Some(token) = auth.host_token.clone() else {
            return;
        };
        let base = auth.server_url.trim_end_matches('/');

        let mut uploaded_att_id: Option<String> = None;
        if let Some(ref local_path) = reply.attachment_path {
            if let Ok(bytes) = std::fs::read(local_path) {
                let fname = reply
                    .attachment_name
                    .clone()
                    .unwrap_or_else(|| "attachment".into());
                let mime = reply
                    .attachment_mime
                    .clone()
                    .unwrap_or_else(|| "application/octet-stream".into());
                let part = reqwest::multipart::Part::bytes(bytes)
                    .file_name(fname)
                    .mime_str(&mime)
                    .unwrap_or_else(|_| reqwest::multipart::Part::bytes(vec![]));
                let form = reqwest::multipart::Form::new()
                    .text("conversation_id", reply.conversation_id.clone())
                    .part("file", part);
                if let Ok(resp) = http_client()
                    .post(format!("{base}/v1/host-runtime/files"))
                    .bearer_auth(&token)
                    .multipart(form)
                    .send()
                    .await
                {
                    if resp.status().is_success() {
                        if let Ok(val) = resp.json::<Value>().await {
                            uploaded_att_id = val["id"].as_str().map(str::to_owned);
                        }
                    }
                }
            }
        }

        let mut body = json!({
            "conversation_id": reply.conversation_id,
            "content": reply.content,
            "client_msg_id": reply.reply_client_msg_id,
        });
        if let Some(ref rto) = reply.reply_to_server_msg_id {
            body["reply_to_id"] = json!(rto);
        }
        if let Some(ref att) = uploaded_att_id {
            body["attachment_id"] = json!(att);
        }

        match http_client()
            .post(format!("{base}/v1/host-runtime/messages"))
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                let server_msg_id = resp
                    .json::<Value>()
                    .await
                    .ok()
                    .and_then(|v| v["id"].as_str().map(str::to_owned));
                let _ = self
                    .store
                    .update_pending_reply_status(&reply.id, "synced", None, false);
                self.emit_reply_status(&reply, "synced", server_msg_id.as_deref(), None);
            }
            Ok(resp) if resp.status().as_u16() == 403 || resp.status().as_u16() == 404 => {
                let err = format!("服务端拒绝发信 ({})", resp.status());
                let _ = self.store.update_pending_reply_status(
                    &reply.id,
                    "local_only",
                    Some(&err),
                    true,
                );
                self.emit_reply_status(&reply, "local_only", None, Some(&err));
            }
            Ok(resp) => {
                let err = format!("补传失败 ({})", resp.status());
                let _ = self
                    .store
                    .update_pending_reply_status(&reply.id, "ready", Some(&err), true);
                self.emit_reply_status(&reply, "ready", None, Some(&err));
            }
            Err(e) => {
                let err = format!("网络异常：{e}");
                let _ = self
                    .store
                    .update_pending_reply_status(&reply.id, "ready", Some(&err), true);
                self.emit_reply_status(&reply, "ready", None, Some(&err));
            }
        }
    }

    async fn connection_loop(&self, mut stop_rx: watch::Receiver<bool>) {
        let mut backoff = Duration::from_secs(1);
        loop {
            if *stop_rx.borrow() || !self.local_policy().cloud_control_enabled {
                break;
            }
            let Some(mut auth) = self.auth.lock().unwrap().clone() else {
                break;
            };
            let cb = self.callbacks();
            let ws_url = match acquire_ws_url(&mut auth, cb.as_deref()).await {
                Ok(url) => url,
                Err(err) => {
                    let msg = format!("获取连接凭证失败：{err}");
                    self.status.lock().unwrap().last_error = Some(msg);
                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {}
                        res = stop_rx.changed() => {
                            if res.is_err() || *stop_rx.borrow() { break; }
                        }
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(20));
                    continue;
                }
            };
            *self.auth.lock().unwrap() = Some(auth.clone());
            let outcome = self.run_connection(&auth, &ws_url, &mut stop_rx).await;
            self.status.lock().unwrap().online = false;
            self.engine.set_bridge(EngineBridge::default());
            if let Some(cb) = self.callbacks() {
                cb.on_status(false, auth.host_id.clone());
            }
            match outcome {
                ConnOutcome::Stop => break,
                ConnOutcome::Reconnect { was_ready } => {
                    if !self.local_policy().cloud_control_enabled {
                        break;
                    }
                    if was_ready {
                        backoff = Duration::from_secs(1);
                    }
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() { break; }
                }
            }
            backoff = (backoff * 2).min(Duration::from_secs(20));
        }
    }

    async fn run_connection(
        &self,
        auth: &HostAuthStore,
        ws_url: &str,
        stop_rx: &mut watch::Receiver<bool>,
    ) -> ConnOutcome {
        let (socket, _) = match tokio_tungstenite::connect_async(ws_url).await {
            Ok(pair) => pair,
            Err(err) => {
                self.status.lock().unwrap().last_error = Some(format!("WebSocket 连接失败：{err}"));
                return ConnOutcome::Reconnect { was_ready: false };
            }
        };
        let (mut sink, mut stream) = socket.split();
        let hello = auth.host_hello(dirs::roots(), None);
        if let Err(err) = sink.send(WsMessage::Text(hello.to_string().into())).await {
            self.status.lock().unwrap().last_error = Some(format!("发送 host_hello 失败：{err}"));
            return ConnOutcome::Reconnect { was_ready: false };
        }
        let (out_tx, mut out_rx) = mpsc::channel::<Value>(256);
        let mut was_ready = false;
        loop {
            tokio::select! {
                biased;
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        let _ = sink.send(WsMessage::Close(None)).await;
                        return ConnOutcome::Stop;
                    }
                }
                Some(value) = out_rx.recv() => {
                    if let Err(err) = sink.send(WsMessage::Text(value.to_string().into())).await {
                        self.status.lock().unwrap().last_error = Some(format!("WebSocket 发送失败：{err}"));
                        return ConnOutcome::Reconnect { was_ready };
                    }
                }
                frame = stream.next() => match frame {
                    Some(Ok(WsMessage::Ping(data))) => {
                        if sink.send(WsMessage::Pong(data)).await.is_err() {
                            return ConnOutcome::Reconnect { was_ready };
                        }
                    }
                    Some(Ok(WsMessage::Text(text))) => {
                        if self.handle_frame(&text, auth, &out_tx).await {
                            let _ = sink.send(WsMessage::Close(None)).await;
                            return ConnOutcome::Stop;
                        }
                        if !was_ready && self.status.lock().unwrap().online {
                            was_ready = true;
                        }
                    }
                    Some(Ok(WsMessage::Close(frame))) => {
                        let code_u16 = frame.as_ref().map(|f| u16::from(f.code));
                        if code_u16.is_some_and(is_fatal_ws_close_code) {
                            self.status.lock().unwrap().last_error = Some("宿主连接被服务端拒绝，请重新配对".into());
                            return ConnOutcome::Stop;
                        }
                        return ConnOutcome::Reconnect { was_ready };
                    }
                    Some(Err(_)) | None => {
                        return ConnOutcome::Reconnect { was_ready };
                    }
                    _ => {}
                }
            }
        }
    }

    fn install_online_bridge(&self, auth: &HostAuthStore, out_tx: &mpsc::Sender<Value>) {
        let tx_act = out_tx.clone();
        let rt_reply = self.clone();
        let base_url = auth.server_url.trim_end_matches('/').to_string();
        let host_token = auth.host_token.clone();

        self.engine.set_bridge(EngineBridge {
            on_remote_activity: Some(Arc::new(move |ev| {
                let _ = tx_act.try_send(ev);
            })),
            on_sync_reply: Some(Arc::new(move |reply| {
                let rt = rt_reply.clone();
                Box::pin(async move {
                    rt.sync_pending_reply(reply).await;
                })
            })),
            fetch_recent: Some(Arc::new(move |conv_id, limit| {
                let base = base_url.clone();
                let tok = host_token.clone();
                Box::pin(async move {
                    let tok = tok?;
                    let resp = http_client()
                        .get(format!(
                            "{base}/v1/host-runtime/conversations/{conv_id}/recent?limit={limit}"
                        ))
                        .bearer_auth(tok)
                        .timeout(Duration::from_secs(5))
                        .send()
                        .await
                        .ok()?;
                    if !resp.status().is_success() {
                        return None;
                    }
                    resp.json::<Vec<Value>>().await.ok()
                })
            })),
        });
    }

    async fn handle_frame(
        &self,
        text: &str,
        auth: &HostAuthStore,
        out_tx: &mpsc::Sender<Value>,
    ) -> bool {
        let Ok(v) = serde_json::from_str::<Value>(text) else {
            return false;
        };
        let kind = v["type"].as_str().unwrap_or("");
        match kind {
            "host_ready" => {
                let hid = v["host_id"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| auth.host_id.clone());
                if let Some(ref h) = hid {
                    self.engine.set_host_id(h.clone());
                }
                {
                    let mut st = self.status.lock().unwrap();
                    st.online = true;
                    st.host_id = hid.clone();
                    st.last_error = None;
                }
                self.install_online_bridge(auth, out_tx);
                if let Some(cb) = self.callbacks() {
                    cb.on_status(true, hid);
                }
                let rt = self.clone();
                tokio::spawn(async move {
                    rt.flush_ready_replies().await;
                });
            }
            "host_grants_sync" => {
                let ver = v["grants_version"].as_i64().unwrap_or(1);
                let entries: Vec<GrantEntry> = v["grants"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| {
                                Some(GrantEntry {
                                    user_id: x["user_id"].as_str()?.to_string(),
                                    role: x["role"].as_str()?.to_string(),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let _ = self.store.sync_grants(ver, &entries);
            }
            "supervisor_config_sync" => {
                if let Some(sup) = v.get("supervisor") {
                    self.apply_supervisor_config_sync(sup);
                } else {
                    self.apply_supervisor_config_sync(&v);
                }
            }
            "supervisor_inbox_msg" => {
                self.handle_inbox_message(&v, out_tx).await;
            }
            "rpc_req" => {
                let req_id = v["req_id"].as_str().unwrap_or("").to_string();
                let method = v["method"].as_str().unwrap_or("").to_string();
                let params = v.get("params").cloned().unwrap_or_else(|| json!({}));
                let rt = self.clone();
                let tx = out_tx.clone();
                tokio::spawn(async move {
                    let resp = match rt.handle_rpc(&method, params).await {
                        Ok(data) => json!({
                            "type": "rpc_res",
                            "req_id": req_id,
                            "ok": true,
                            "data": data,
                        }),
                        Err(err) => json!({
                            "type": "rpc_res",
                            "req_id": req_id,
                            "ok": false,
                            "error": err,
                        }),
                    };
                    let _ = tx.send(resp).await;
                });
            }
            "host_revoked" | "kicked" => {
                self.status.lock().unwrap().last_error = Some("宿主授权已被撤销".into());
                return true;
            }
            _ => {}
        }
        false
    }

    pub async fn handle_rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        match method {
            "host_status" => Ok(json!({
                "status": self.status(),
                "host_id": self.engine.host_id(),
                "os": crate::host_os_label(),
                "protocol_version": 3,
            })),
            "brain_history" => {
                let conv = params["conversation_id"].as_str();
                let limit = params["limit"].as_u64().unwrap_or(20).clamp(1, 100) as usize;
                let runs = self.store.list_brain_runs(conv, limit)?;
                let mut detailed = Vec::with_capacity(runs.len());
                for run in runs {
                    let events = self.store.list_brain_events(&run.id, 200)?;
                    let mut val = serde_json::to_value(&run).unwrap_or_else(|_| json!({}));
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("events".into(), json!(events));
                    }
                    detailed.push(val);
                }
                Ok(json!({ "runs": detailed }))
            }
            "brain_cancel" => {
                let run_id = params["run_id"].as_str();
                let conv_id = params["conversation_id"].as_str();
                let reason = params["reason"].as_str();
                self.engine.cancel_brain_run(run_id, conv_id, reason)
            }
            "supervisor_summary" => {
                let cfg = self.store.config().unwrap_or_default();
                let schedules: Vec<Value> = self
                    .store
                    .list_schedules(None)?
                    .into_iter()
                    .map(|s| {
                        json!({
                            "id": s.id,
                            "name": s.name,
                            "schedule_kind": s.schedule_kind,
                            "cron_expr": s.cron_expr,
                            "interval_secs": s.interval_secs,
                            "enabled": s.enabled,
                            "next_run_at": s.next_run_at,
                            "run_count": s.run_count,
                        })
                    })
                    .collect();
                Ok(json!({
                    "schedules": schedules,
                    "supervisor_model": cfg.model,
                    "supervisor_thinking_level": cfg.thinking_level,
                    "allow_local_tools": cfg.allow_local_tools,
                }))
            }
            "host_get_supervisor_config" => {
                let cfg = self.store.config()?;
                let ver = self.store.supervisor_config_version();
                Ok(redact_remote_supervisor_config(&cfg, ver))
            }
            "host_list_direct_api_models" => {
                let cfg = self.store.config()?;
                let res = crate::llm_provider::list_direct_api_models(&cfg).await?;
                Ok(serde_json::to_value(res).unwrap_or_else(|_| json!({ "models": [] })))
            }
            "host_set_supervisor_config" => {
                if !self.local_policy().cloud_control_enabled {
                    return Err("宿主机已关闭云端控制".into());
                }
                let expected_version = params
                    .get("expected_version")
                    .and_then(Value::as_u64)
                    .or_else(|| {
                        params
                            .get("config")
                            .and_then(|c| c.get("expected_version"))
                            .and_then(Value::as_u64)
                    })
                    .or_else(|| {
                        params
                            .get("patch")
                            .and_then(|c| c.get("expected_version"))
                            .and_then(Value::as_u64)
                    });
                let raw = params
                    .get("patch")
                    .or_else(|| params.get("config"))
                    .cloned()
                    .unwrap_or(params);
                let obj = raw
                    .as_object()
                    .ok_or_else(|| "主管本地配置参数必须为 JSON 对象".to_string())?;
                let (saved, next_ver) = self.store.set_config_checked(expected_version, |cfg| {
                    cfg.driver_kind = "builtin_api".into();
                    if let Some(v) = obj.get("model").and_then(Value::as_str) {
                        cfg.model = v.to_string();
                    }
                    if let Some(v) = obj.get("thinking_level").and_then(Value::as_str) {
                        cfg.thinking_level = v.to_string();
                    }
                    if let Some(v) = obj.get("profile_md").and_then(Value::as_str) {
                        cfg.profile_md = v.to_string();
                    }
                    if let Some(v) = obj.get("allow_local_tools").and_then(Value::as_bool) {
                        cfg.allow_local_tools = v;
                    }
                    if let Some(v) = obj.get("max_blocked_tool_calls").and_then(Value::as_u64) {
                        cfg.max_blocked_tool_calls = v.clamp(1, 50) as u32;
                    }
                    if let Some(v) = obj.get("api_base_url").and_then(Value::as_str) {
                        let s = v.trim();
                        if !s.is_empty() && !s.starts_with("http://") && !s.starts_with("https://")
                        {
                            return Err("api_base_url 必须以 http:// 或 https:// 开头".into());
                        }
                        cfg.api_base_url = s.to_string();
                    }
                    if let Some(v) = obj.get("api_timeout_secs") {
                        cfg.api_timeout_secs = match v {
                            Value::Null => None,
                            _ => Some(
                                v.as_u64()
                                    .ok_or_else(|| "api_timeout_secs 必须为正整数".to_string())?
                                    .clamp(10, 600),
                            ),
                        };
                    }
                    if let Some(v) = obj.get("api_max_steps") {
                        cfg.api_max_steps = match v {
                            Value::Null => None,
                            _ => Some(
                                v.as_u64()
                                    .ok_or_else(|| "api_max_steps 必须为正整数".to_string())?
                                    .clamp(1, 64) as u32,
                            ),
                        };
                    }
                    Ok(())
                })?;
                Ok(redact_remote_supervisor_config(&saved, next_ver))
            }
            "host_list_schedules" => {
                let schedules = self.store.list_schedules(None)?;
                Ok(json!({ "schedules": schedules }))
            }
            "host_upsert_schedule" => {
                if !self.local_policy().cloud_control_enabled {
                    return Err("宿主机已关闭云端控制".into());
                }
                let raw = params.get("schedule").cloned().unwrap_or(params);
                let mut sched: Schedule =
                    serde_json::from_value(raw).map_err(|e| format!("定时任务参数无效：{e}"))?;
                crate::guardrails::validate_schedule_bounds(&self.store, &mut sched)
                    .map_err(|(_, v)| v["error"].as_str().unwrap_or("参数校验失败").to_string())?;
                let saved = self.store.upsert_schedule(sched)?;
                Ok(json!({ "schedule": saved }))
            }
            "host_delete_schedule" => {
                if !self.local_policy().cloud_control_enabled {
                    return Err("宿主机已关闭云端控制".into());
                }
                let id = params["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 schedule id")?;
                let deleted = self.store.delete_schedule(id)?;
                Ok(json!({ "deleted": deleted }))
            }
            other => Err(format!("不支持的宿主 RPC 方法：{other}")),
        }
    }
}

async fn acquire_ws_url(
    auth: &mut HostAuthStore,
    callbacks: Option<&dyn HostCallbacks>,
) -> Result<String, String> {
    let client = http_client();
    let (ticket, _hid) = auth.acquire_ticket(&client, callbacks).await?;
    let mut url = HostAuthStore::validate_server_url(&auth.server_url)?;
    let ws_scheme = match url.scheme() {
        "https" | "wss" => "wss",
        _ => "ws",
    };
    let _ = url.set_scheme(ws_scheme);
    let prefix = url.path().trim_end_matches('/');
    url.set_path(&format!("{prefix}/v1/ws"));
    url.set_query(Some(&format!("ticket={ticket}&role=host")));
    Ok(url.to_string())
}

struct CliLogCallbacks;
impl HostCallbacks for CliLogCallbacks {
    fn on_status(&self, online: bool, host_id: Option<String>) {
        println!(
            "[chat-host] 状态={} host_id={}",
            if online { "在线" } else { "离线" },
            host_id.as_deref().unwrap_or("-")
        );
    }
    fn on_local_event(&self, _event: Value) {}
}

const CLI_USAGE: &str = "\
chat-host — 无头宿主机内置 Agent 运行时

用法:
  chat-host [--server <URL>] [--pair <CODE>] [--token <HOST_TOKEN>] [--name <HOST_NAME>] [--no-run]

说明:
  仅运行内置直连模型 API 驱动（builtin_api）与 6 项原生本机工具。
  环境变量: CHAT_SUPERVISOR_API_BASE_URL / CHAT_SUPERVISOR_API_KEY / CHAT_SUPERVISOR_API_MODEL
";

pub fn run_cli() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut server: Option<String> = None;
    let mut pair: Option<String> = None;
    let mut token: Option<String> = None;
    let mut name: Option<String> = None;
    let mut no_run = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("{CLI_USAGE}");
                return;
            }
            "--acp-host" => {}
            "--no-run" => no_run = true,
            "--server" if i + 1 < args.len() => {
                i += 1;
                server = Some(args[i].clone());
            }
            "--pair" if i + 1 < args.len() => {
                i += 1;
                pair = Some(args[i].clone());
            }
            "--token" if i + 1 < args.len() => {
                i += 1;
                token = Some(args[i].clone());
            }
            "--name" if i + 1 < args.len() => {
                i += 1;
                name = Some(args[i].clone());
            }
            other => {
                eprintln!("未知参数：{other}\n\n{CLI_USAGE}");
                std::process::exit(1);
            }
        }
        i += 1;
    }

    let runtime = HostRuntime::with_options(HostRuntimeOptions {
        server_url: server.clone(),
        host_name: name.clone(),
        grace: Duration::from_secs(5),
    });
    runtime.set_callbacks(Arc::new(CliLogCallbacks));

    let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    else {
        eprintln!("无法初始化 Tokio 运行时");
        std::process::exit(1);
    };

    let exit_code = rt.block_on(async move {
        if let (Some(server_url), Some(code)) = (server.as_deref(), pair.as_deref()) {
            match runtime.pair(server_url, code, name.as_deref()).await {
                Ok(st) => println!(
                    "[chat-host] 配对成功：host_id={} server={server_url}",
                    st.host_id.as_deref().unwrap_or("-")
                ),
                Err(e) => {
                    eprintln!("配对失败：{e}");
                    return 1;
                }
            }
            if no_run {
                return 0;
            }
        } else if let (Some(server_url), Some(tok)) = (server.as_deref(), token.as_deref()) {
            let store = HostAuthStore {
                server_url: server_url.trim_end_matches('/').into(),
                host_id: None,
                host_token: Some(tok.into()),
                access_token: String::new(),
                refresh_token: None,
                host_name: name.clone(),
            };
            if let Err(e) = store.save() {
                eprintln!("保存宿主凭据失败：{e}");
                return 1;
            }
            runtime.set_auth(store);
            if no_run {
                return 0;
            }
        }
        if let Err(e) = runtime.start_embedded() {
            eprintln!("启动宿主失败：{e}");
            return 1;
        }
        runtime.wait_for_connection_exit().await;
        0
    });
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor_engine::{DriverTurnInput, DriverTurnOutput, SupervisorDriver};
    use futures_util::future::BoxFuture;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;

    struct CountingDriver(Arc<AtomicUsize>);
    impl SupervisorDriver for CountingDriver {
        fn execute_turn(
            &self,
            _input: DriverTurnInput,
            _event_sink: mpsc::Sender<Value>,
            _cancel: watch::Receiver<bool>,
        ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
            let c = self.0.clone();
            Box::pin(async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok(DriverTurnOutput {
                    final_text: "local-done".into(),
                    resumed: false,
                    model: "m".into(),
                    thinking_requested: String::new(),
                    thinking_actual: String::new(),
                    blocked_tools: vec![],
                    cancelled: false,
                })
            })
        }
        fn invalidate_session(&self, _: &str) -> BoxFuture<'static, ()> {
            Box::pin(async {})
        }
        fn shutdown(&self) -> BoxFuture<'static, ()> {
            Box::pin(async {})
        }
    }

    #[tokio::test]
    async fn rpc_config_redacts_api_key_and_enforces_cas() {
        let dir = tempdir().unwrap();
        let rt = HostRuntime::with_data_dir(dir.path().to_path_buf(), Default::default()).unwrap();
        let mut cfg = rt.store.config().unwrap();
        cfg.api_key = "sk-secret-key".into();
        rt.store.set_config(cfg).unwrap();

        let view = rt
            .handle_rpc("host_get_supervisor_config", json!({}))
            .await
            .unwrap();
        assert_eq!(view["driver_kind"], "builtin_api");
        assert_eq!(view["has_api_key"], true);
        assert!(view.get("api_key").is_none());

        let updated = rt
            .handle_rpc(
                "host_set_supervisor_config",
                json!({
                    "expected_version": 1,
                    "patch": { "model": "gpt-5.4", "allow_local_tools": false }
                }),
            )
            .await
            .unwrap();
        assert_eq!(updated["model"], "gpt-5.4");
        assert_eq!(updated["allow_local_tools"], false);
        assert_eq!(updated["config_version"], 2);

        let err = rt
            .handle_rpc(
                "host_set_supervisor_config",
                json!({ "expected_version": 1, "patch": { "model": "stale" } }),
            )
            .await
            .unwrap_err();
        assert!(err.contains("冲突"));
    }

    #[tokio::test]
    async fn local_send_dedupes_on_server_echo() {
        let dir = tempdir().unwrap();
        let rt = HostRuntime::with_data_dir(dir.path().to_path_buf(), Default::default()).unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        rt.engine
            .set_custom_driver(Arc::new(CountingDriver(count.clone())));

        let run_id = rt
            .send_local_supervisor_message("c1", "cid-1", "u1", "Alice", "hello", None, None, vec![])
            .unwrap();
        assert!(!run_id.is_empty());
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(count.load(Ordering::SeqCst), 1);

        let (tx, mut rx) = mpsc::channel(16);
        rt.handle_inbox_message(
            &json!({
                "conversation_id": "c1",
                "message_id": "smsg-1",
                "seq": 10,
                "client_msg_id": "cid-1",
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "hello",
            }),
            &tx,
        )
        .await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
        let ack = rx.recv().await.unwrap();
        assert_eq!(ack["type"], "supervisor_inbox_ack");
        assert_eq!(ack["seq"], 10);
    }

    #[tokio::test]
    async fn local_events_match_desktop_host_bridge_contract() {
        struct RecordingCallbacks(Arc<Mutex<Vec<Value>>>);
        impl HostCallbacks for RecordingCallbacks {
            fn on_status(&self, _online: bool, _host_id: Option<String>) {}
            fn on_local_event(&self, event: Value) {
                self.0.lock().unwrap().push(event);
            }
        }

        let dir = tempdir().unwrap();
        let rt = HostRuntime::with_data_dir(dir.path().to_path_buf(), Default::default()).unwrap();
        let local_events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let remote_events = Arc::new(Mutex::new(Vec::<Value>::new()));
        rt.set_callbacks(Arc::new(RecordingCallbacks(local_events.clone())));
        let remote_clone = remote_events.clone();
        rt.engine.set_bridge(EngineBridge {
            on_remote_activity: Some(Arc::new(move |ev| {
                remote_clone.lock().unwrap().push(ev);
            })),
            ..Default::default()
        });
        let count = Arc::new(AtomicUsize::new(0));
        rt.engine
            .set_custom_driver(Arc::new(CountingDriver(count.clone())));

        let run_id = rt
            .send_local_supervisor_message("c1", "cid-ev-1", "u1", "Alice", "hello", None, None, vec![])
            .unwrap();
        assert!(!run_id.is_empty());
        tokio::time::sleep(Duration::from_millis(80)).await;

        let (tx, _rx) = mpsc::channel(16);
        rt.handle_inbox_message(
            &json!({
                "conversation_id": "c1",
                "message_id": "smsg-ev-1",
                "seq": 42,
                "client_msg_id": "cid-ev-1",
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "hello",
            }),
            &tx,
        )
        .await;

        let local = local_events.lock().unwrap().clone();
        let remote = remote_events.lock().unwrap().clone();

        assert!(
            local.iter().any(|e| e["type"] == "supervisor_step" && e["conversation_id"] == "c1"),
            "desktop local event must emit type=supervisor_step; got: {local:?}"
        );
        assert!(
            remote.iter().any(|e| e["type"] == "supervisor_activity" && e["conversation_id"] == "c1"),
            "remote bridge event must keep type=supervisor_activity; got: {remote:?}"
        );
        assert!(
            local.iter().any(|e| {
                e["type"] == "supervisor_local_reply"
                    && e["conversation_id"] == "c1"
                    && e["content"] == "local-done"
                    && e.get("reply_client_msg_id").and_then(Value::as_str).is_some()
            }),
            "supervisor_local_reply must flatten PendingReply fields at top level; got: {local:?}"
        );
        assert!(
            local.iter().any(|e| {
                e["type"] == "message_id_bound"
                    && e["conversation_id"] == "c1"
                    && e["client_msg_id"] == "cid-ev-1"
                    && e["server_msg_id"] == "smsg-ev-1"
                    && e["server_seq"] == 42
            }),
            "message_id_bound must include server_seq; got: {local:?}"
        );
        assert!(
            local.iter().any(|e| {
                e["type"] == "reply_status_updated"
                    && e["conversation_id"] == "c1"
                    && e["status"] == "ready"
            }),
            "echo binding must emit reply_status_updated; got: {local:?}"
        );
    }
}
