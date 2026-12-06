//! 统一宿主运行时守护进程（ADR-003 Host-First，桌面端 Tauri 与无头 `chat-host` 共用）。

use crate::acp_client;
use crate::adapters;
use crate::auth::{HostAuthStore, HostCallbacks};
use crate::command;
use crate::dirs;
use crate::job_object::{PidRegistry, ProcessJobGuard};
use crate::security::{self, ExecGateOptions};
use crate::store::{
    ApprovalRequest, CachedMessage, GrantEntry, HostStore, LocalPolicy, PendingReply,
    ProcessedMessage,
};
use crate::supervisor_engine::{approval_to_view, EngineBridge, SupervisorEngine, WakeupRequest};
use crate::{host_data_dir, http_client};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message as WsMessage;
#[cfg(test)]
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct PairStatus {
    pub paired: bool,
    pub host_id: Option<String>,
    pub server_url: Option<String>,
    pub host_name: Option<String>,
    pub online: bool,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HostRuntimeOptions {
    pub server_url: Option<String>,
    pub host_name: Option<String>,
    pub trust_agents: bool,
    pub allow_cwds: Vec<PathBuf>,
    pub grace: Duration,
}

impl Default for HostRuntimeOptions {
    fn default() -> Self {
        Self {
            server_url: None,
            host_name: None,
            trust_agents: false,
            allow_cwds: Vec::new(),
            grace: Duration::from_secs(90),
        }
    }
}

#[derive(Clone)]
pub struct HostRuntime {
    pub store: Arc<HostStore>,
    pub engine: Arc<SupervisorEngine>,
    data_dir: PathBuf,
    _job: Option<Arc<ProcessJobGuard>>,
    _pids: Option<Arc<Mutex<PidRegistry>>>,
    auth: Arc<Mutex<Option<HostAuthStore>>>,
    callbacks: Arc<Mutex<Option<Arc<dyn HostCallbacks>>>>,
    status: Arc<Mutex<PairStatus>>,
    stop: Arc<Mutex<Option<watch::Sender<bool>>>>,
    task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    bg_stop: Arc<Mutex<Option<watch::Sender<bool>>>>,
    grants_awaiting_sync: Arc<std::sync::atomic::AtomicBool>,
    options: HostRuntimeOptions,
}

impl Default for HostRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl HostRuntime {
    pub fn new() -> Self {
        Self::with_options(HostRuntimeOptions::default())
    }

    pub fn with_options(options: HostRuntimeOptions) -> Self {
        Self::with_data_dir(host_data_dir(), options).expect("failed to open host runtime SQLite store")
    }

    pub fn with_data_dir(data_dir: PathBuf, options: HostRuntimeOptions) -> Result<Self, String> {
        let _ = std::fs::create_dir_all(&data_dir);
        let store = Arc::new(HostStore::open(&data_dir)?);
        let job = ProcessJobGuard::new().ok().map(Arc::new);
        let pids = PidRegistry::open(&data_dir).ok().map(|r| Arc::new(Mutex::new(r)));
        if let (Some(j), Some(p)) = (job.clone(), pids.clone()) {
            acp_client::install_process_tracker(j, p);
        }
        let _ = store.recover_stale_runs(&Utc::now().to_rfc3339());
        let engine = SupervisorEngine::new(store.clone());
        engine.set_exec_gate(ExecGateOptions {
            trust_agents: options.trust_agents,
            allow_cwds: options.allow_cwds.clone(),
        });
        let auth_path = data_dir.join("host-auth.json");
        let auth = HostAuthStore::load_from(&auth_path);
        if let Some(hid) = auth.as_ref().and_then(|a| a.host_id.clone()) {
            engine.set_host_id(hid);
        }
        let status = auth
            .as_ref()
            .map(|s| PairStatus {
                paired: s.paired(),
                host_id: s.host_id.clone(),
                server_url: Some(s.server_url.clone()),
                host_name: s.host_name.clone(),
                online: false,
                last_error: None,
            })
            .unwrap_or_default();
        Ok(Self {
            store,
            engine,
            data_dir,
            _job: job,
            _pids: pids,
            auth: Arc::new(Mutex::new(auth)),
            callbacks: Arc::new(Mutex::new(None)),
            status: Arc::new(Mutex::new(status)),
            stop: Arc::new(Mutex::new(None)),
            task: Arc::new(Mutex::new(None)),
            bg_stop: Arc::new(Mutex::new(None)),
            grants_awaiting_sync: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            options,
        })
    }

    fn auth_path(&self) -> PathBuf {
        self.data_dir.join("host-auth.json")
    }

    pub fn ensure_background_loop(&self) {
        let mut g = self.bg_stop.lock().unwrap();
        if g.is_some() {
            return;
        }
        let (tx, rx) = watch::channel(false);
        *g = Some(tx);
        self.engine.spawn_background_loop(rx);
    }

    pub fn set_callbacks(&self, callbacks: Arc<dyn HostCallbacks>) {
        *self.callbacks.lock().unwrap() = Some(callbacks.clone());
        self.engine.set_callbacks(Some(callbacks));
    }

    pub fn callbacks(&self) -> Option<Arc<dyn HostCallbacks>> {
        self.callbacks.lock().unwrap().clone()
    }

    pub fn options(&self) -> &HostRuntimeOptions {
        &self.options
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

    pub fn set_local_allow_all(&self, enabled: bool) -> Result<LocalPolicy, String> {
        let mut p = self.local_policy();
        p.allow_all_local = enabled;
        self.store.set_local_policy(&p)?;
        Ok(p)
    }

    /// 切换云端远程控制；关闭时**立即中止/关闭**内置宿主 WS 连接（修复旧版回归）。
    pub fn set_cloud_control(&self, enabled: bool) -> Result<LocalPolicy, String> {
        let mut p = self.local_policy();
        p.cloud_control_enabled = enabled;
        self.store.set_local_policy(&p)?;
        if !enabled {
            self.stop_ws_only();
        } else if self.auth.lock().unwrap().as_ref().is_some_and(HostAuthStore::paired) {
            let _ = self.start_embedded();
        }
        Ok(p)
    }

    pub fn approved_fingerprint_count(&self) -> usize {
        self.store
            .list_kv_prefix("trust_fingerprints:")
            .map(|v| v.len())
            .unwrap_or(0)
    }

    pub async fn pair(
        &self,
        server_url: &str,
        code: &str,
        host_name: Option<&str>,
    ) -> Result<PairStatus, String> {
        let store =
            HostAuthStore::pair_with_code(&http_client(), server_url, code, host_name).await?;
        store.save_to(self.auth_path())?;
        let _ = self.store.clear_grants_cache();
        self.grants_awaiting_sync
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.set_auth(store);
        Ok(self.status())
    }

    pub async fn pair_with_code(
        &self,
        server_url: &str,
        code: &str,
        host_name: Option<&str>,
    ) -> Result<PairStatus, String> {
        self.pair(server_url, code, host_name).await
    }

    pub fn pair_local(
        &self,
        server_url: &str,
        host_id: &str,
        host_token: &str,
        access_token: &str,
        host_name: &str,
    ) -> Result<PairStatus, String> {
        let auth = HostAuthStore {
            server_url: server_url.trim_end_matches('/').to_owned(),
            host_id: Some(host_id.to_owned()),
            host_token: Some(host_token.to_owned()),
            access_token: access_token.to_owned(),
            refresh_token: None,
            host_name: Some(host_name.to_owned()),
        };
        auth.save_to(self.auth_path())?;
        self.stop_ws_only();
        let _ = self.store.clear_grants_cache();
        self.grants_awaiting_sync
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.set_auth(auth);
        if self.local_policy().cloud_control_enabled {
            self.start_embedded()?;
        }
        Ok(self.status())
    }

    pub fn unpair(&self) -> Result<(), String> {
        self.stop_ws_only();
        HostAuthStore::clear_at(self.auth_path())?;
        let _ = self.store.clear_grants_cache();
        self.grants_awaiting_sync
            .store(true, std::sync::atomic::Ordering::SeqCst);
        *self.auth.lock().unwrap() = None;
        *self.status.lock().unwrap() = PairStatus::default();
        self.engine.set_bridge(EngineBridge::default());
        Ok(())
    }

    pub fn start_embedded(&self) -> Result<(), String> {
        self.ensure_background_loop();
        if !self.local_policy().cloud_control_enabled {
            return Ok(());
        }
        self.start(false)
    }

    pub fn start_legacy(&self) -> Result<(), String> {
        self.ensure_background_loop();
        if !self.local_policy().cloud_control_enabled {
            return Ok(());
        }
        self.start(true)
    }

    pub fn stop_ws_only(&self) {
        if let Some(tx) = self.stop.lock().unwrap().take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.task.lock().unwrap().take() {
            task.abort();
        }
        let host_id = {
            let mut st = self.status.lock().unwrap();
            st.online = false;
            st.host_id.clone()
        };
        self.engine.set_bridge(EngineBridge::default());
        if let Some(cb) = self.callbacks() {
            cb.on_status(false, host_id);
        }
    }

    pub fn stop(&self, keep_paired: bool) {
        self.stop_ws_only();
        if !keep_paired {
            let _ = HostAuthStore::clear_at(self.auth_path());
            *self.auth.lock().unwrap() = None;
            *self.status.lock().unwrap() = PairStatus::default();
        }
    }

    /// 退出桌面应用/安装更新时干净关闭所有常驻热进程与子代理进程树。
    pub async fn shutdown_all(&self) {
        self.stop_ws_only();
        if let Some(tx) = self.bg_stop.lock().unwrap().take() {
            let _ = tx.send(true);
        }
        self.engine.shutdown().await;
    }

    fn set_auth(&self, auth: HostAuthStore) {
        if let Some(hid) = auth.host_id.clone() {
            self.engine.set_host_id(hid);
        }
        *self.status.lock().unwrap() = PairStatus {
            paired: auth.paired(),
            host_id: auth.host_id.clone(),
            server_url: Some(auth.server_url.clone()),
            host_name: auth.host_name.clone(),
            online: false,
            last_error: None,
        };
        *self.auth.lock().unwrap() = Some(auth);
    }

    fn start(&self, legacy: bool) -> Result<(), String> {
        if self.task.lock().unwrap().is_some() {
            return Ok(());
        }
        let auth = self.auth.lock().unwrap().clone();
        if !legacy && auth.is_none() {
            return Err("宿主尚未配对".into());
        }
        let (stop_tx, stop_rx) = watch::channel(false);
        *self.stop.lock().unwrap() = Some(stop_tx);
        let rt = self.clone();
        let task = tokio::spawn(async move {
            rt.connection_loop(stop_rx, legacy).await;
        });
        *self.task.lock().unwrap() = Some(task);
        Ok(())
    }

    // ---- 桌面端 0ms RTT 本机直连 DM（回声驱动去重） ----

    pub fn send_local_supervisor_message(
        &self,
        conversation_id: &str,
        client_msg_id: &str,
        content: &str,
        sender_user_id: &str,
        sender_name: &str,
        reply_to_id: Option<String>,
    ) -> Result<String, String> {
        self.ensure_background_loop();
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return Err("消息内容不能为空".into());
        }
        if client_msg_id.trim().is_empty() {
            return Err("缺少 client_msg_id".into());
        }
        if self.engine.remote_supervisor_disabled() {
            return Err("该机器主管已被停用".into());
        }
        // 本地团队租约校验（ADR §6.1 仅允许 owner/operator；本机首次未同步时默认 owner）
        let grants = self.store.list_grants().unwrap_or_default();
        let role = if grants.is_empty() {
            "owner".to_string()
        } else {
            let r = self
                .store
                .check_local_lease(sender_user_id, Utc::now().timestamp())
                .map_err(|_| "当前账号的本地主机授权租约缺失或已过期，请联网刷新".to_string())?;
            if !matches!(r.as_str(), "owner" | "operator") {
                return Err("当前账号仅有只读权限（viewer），无权直连触发主管".into());
            }
            r
        };
        if let Some(meta) = self.engine.remote_supervisor_meta() {
            let policy = meta["trigger_policy"].as_str().unwrap_or("owner_only");
            let allowed_ids: Vec<&str> = meta["allowed_sender_ids"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let permitted = match policy {
                "owner_only" => role == "owner",
                "allowlist" => role == "owner" || allowed_ids.contains(&sender_user_id),
                _ => true,
            };
            if !permitted {
                return Err("当前账号不在该主管的触发策略允许范围内".into());
            }
        }
        // 若 WS 回声先于桌面 IPC 到达（dedupe_key = server:{id}），同样视为已处理，避免双重唤醒。
        if self
            .store
            .get_processed_by_client_id(client_msg_id)?
            .is_some()
        {
            return Err("该消息已提交本机主管处理".into());
        }
        let now = Utc::now().to_rfc3339();
        let inserted = self.store.record_processed_message(&ProcessedMessage {
            dedupe_key: format!("client:{client_msg_id}"),
            conversation_id: conversation_id.to_string(),
            client_msg_id: Some(client_msg_id.to_string()),
            server_msg_id: None,
            server_seq: None,
            created_at: now.clone(),
        })?;
        if !inserted {
            return Err("该消息已提交本机主管处理".into());
        }
        let _ = self.store.record_cached_message(&CachedMessage {
            id: client_msg_id.to_string(),
            conversation_id: conversation_id.to_string(),
            seq: Utc::now().timestamp_millis(),
            sender_id: sender_user_id.to_string(),
            sender_name: sender_name.to_string(),
            content: trimmed.to_string(),
            created_at: now,
        });
        let brain_run_id = self.engine.trigger_wakeup(WakeupRequest {
            conversation_id: conversation_id.to_string(),
            conv_type: "dm".into(),
            trigger_kind: "chat_message".into(),
            source_client_msg_id: client_msg_id.to_string(),
            source_server_msg_id: None,
            requester_user_id: sender_user_id.to_string(),
            requester_name: sender_name.to_string(),
            requester_host_role: Some(role),
            content: trimmed.to_string(),
            reply_to_id,
            extra_subagent_refs: Vec::new(),
        });
        Ok(brain_run_id)
    }

    pub fn discard_local_supervisor_message(&self, client_msg_id: &str) -> Result<(), String> {
        let updated = self
            .store
            .mark_replies_local_only_for_source(client_msg_id, "源消息已取消发送，仅保留本机")?;
        for r in updated {
            self.emit_reply_status(&r);
        }
        Ok(())
    }

    /// 本地审批操作：若已同步到服务端则先走服务端条件更新仲裁（先到先得，落败 409）。
    pub async fn resolve_approval_local(
        &self,
        approval_id: &str,
        decision: &str,
        decided_by_name: Option<String>,
    ) -> Result<Value, String> {
        if !matches!(
            decision,
            "allow_once" | "allow_always" | "reject_once" | "reject_always"
        ) {
            return Err("无效审批选项".into());
        }
        let appr = self
            .store
            .get_approval(approval_id)?
            .or(self.store.get_approval_by_server_id(approval_id)?)
            .ok_or_else(|| "未找到该审批请求".to_string())?;
        if appr.status != "pending" {
            return Err("already_resolved: 该审批已处理".into());
        }

        let online_auth = {
            let st = self.status.lock().unwrap();
            if st.online {
                self.auth.lock().unwrap().clone()
            } else {
                None
            }
        };
        if let (Some(auth), Some(srv_id)) = (online_auth, appr.server_approval_id.clone()) {
            if let Some(tok) = auth.host_token.as_deref() {
                let url = format!(
                    "{}/v1/host-runtime/approvals/{srv_id}/resolve",
                    auth.server_url.trim_end_matches('/')
                );
                let resp = http_client()
                    .post(&url)
                    .bearer_auth(tok)
                    .json(&json!({
                        "decision": decision,
                        "decided_by_name": decided_by_name,
                    }))
                    .send()
                    .await;
                if let Ok(r) = resp {
                    if r.status() == reqwest::StatusCode::CONFLICT {
                        let body: Value = r.json().await.unwrap_or_default();
                        let win_status = body["approval"]["status"]
                            .as_str()
                            .unwrap_or("cancelled");
                        let win_by = body["approval"]["decided_by_name"].as_str();
                        let _ = self
                            .engine
                            .apply_approval_decision(&appr.id, win_status, win_by);
                        return Err("already_resolved: 该审批已被其他成员抢先处理".into());
                    }
                }
            }
        }

        let resolved = self
            .engine
            .apply_approval_decision(&appr.id, decision, decided_by_name.as_deref())?
            .ok_or_else(|| "already_resolved: 该审批已处理".to_string())?;
        Ok(approval_to_view(
            &resolved,
            &self.engine.host_id(),
            self.engine.supervisor_bot_id().as_deref(),
        ))
    }

    /// 处理一条服务端投递的 `supervisor_inbox_msg`（独立公开方法，便于单测验证回声去重！）。
    /// 返回 `(should_ack_seq, was_echo_hit)`。
    pub async fn handle_inbox_message(&self, v: &Value) -> (Option<(String, i64)>, bool) {
        let conv_id = match v["conversation_id"].as_str() {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => return (None, false),
        };
        let msg_id = match v["message_id"].as_str() {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => return (None, false),
        };
        let seq = v["seq"].as_i64().unwrap_or(0);
        let client_msg_id = v["client_msg_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        // 1. 回声命中：桌面端已零延迟本机执行 -> 仅绑定 server_msg_id 并放行 pending_replies，绝不二次唤醒！
        if let Some(ref cmid) = client_msg_id {
            if let Ok(Some(_)) = self.store.get_processed_by_client_id(cmid) {
                let _ = self.store.bind_processed_server_id(cmid, &msg_id, seq);
                self.engine.emit_local(json!({
                    "type": "message_id_bound",
                    "conversation_id": conv_id,
                    "client_msg_id": cmid,
                    "server_msg_id": msg_id,
                    "server_seq": seq,
                }));
                // 同步绑定活跃子代理的 source_server_msg_id，便于完成后准确引用
                if let Ok(runs) = self.store.list_active_subagent_runs(Some(&conv_id)) {
                    for mut r in runs {
                        if r.source_client_msg_id.as_deref() == Some(cmid.as_str())
                            && r.source_server_msg_id.is_none()
                        {
                            r.source_server_msg_id = Some(msg_id.clone());
                            let _ = self.store.upsert_subagent_run(&r);
                        }
                    }
                }
                if let Ok(ready) = self.store.mark_replies_ready_for_source(cmid, &msg_id) {
                    for reply in ready {
                        self.emit_reply_status(&reply);
                        self.sync_pending_reply(reply).await;
                    }
                }
                return (Some((conv_id, seq)), true);
            }
        }

        // 2. 服务端 ID 幂等去重
        if let Ok(Some(_)) = self.store.get_processed_by_server_id(&msg_id) {
            return (Some((conv_id, seq)), false);
        }

        // 3. 全新远程消息（来自 Web / 手机 / 群聊其他成员）
        let now = Utc::now().to_rfc3339();
        let _ = self.store.record_processed_message(&ProcessedMessage {
            dedupe_key: format!("server:{msg_id}"),
            conversation_id: conv_id.clone(),
            client_msg_id: client_msg_id.clone(),
            server_msg_id: Some(msg_id.clone()),
            server_seq: Some(seq),
            created_at: now.clone(),
        });
        let content = v["content"].as_str().unwrap_or("").to_string();
        let sender_id = v["sender_id"].as_str().unwrap_or("").to_string();
        let sender_name = v["sender_name"]
            .as_str()
            .or_else(|| v["sender_username"].as_str())
            .unwrap_or("用户")
            .to_string();
        let _ = self.store.record_cached_message(&CachedMessage {
            id: msg_id.clone(),
            conversation_id: conv_id.clone(),
            seq,
            sender_id: sender_id.clone(),
            sender_name: sender_name.clone(),
            content: content.clone(),
            created_at: v["created_at"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or(now),
        });

        self.engine.trigger_wakeup(WakeupRequest {
            conversation_id: conv_id.clone(),
            conv_type: v["conv_type"].as_str().unwrap_or("dm").to_string(),
            trigger_kind: "chat_message".into(),
            source_client_msg_id: client_msg_id.unwrap_or_default(),
            source_server_msg_id: Some(msg_id),
            requester_user_id: sender_id,
            requester_name: sender_name,
            requester_host_role: v["sender_host_role"].as_str().map(str::to_owned),
            content,
            reply_to_id: v["reply_to_id"].as_str().map(str::to_owned),
            extra_subagent_refs: Vec::new(),
        });
        (Some((conv_id, seq)), false)
    }

    fn emit_reply_status(&self, r: &PendingReply) {
        self.engine.emit_local(json!({
            "type": "reply_status_updated",
            "id": r.id,
            "conversation_id": r.conversation_id,
            "reply_client_msg_id": r.reply_client_msg_id,
            "status": r.status,
            "server_msg_id": r.server_msg_id,
            "error_text": r.error_text,
        }));
    }

    pub async fn flush_ready_replies(&self) {
        let ready = self
            .store
            .list_pending_replies(None, Some("ready"))
            .unwrap_or_default();
        for reply in ready {
            self.sync_pending_reply(reply).await;
        }
    }

    pub async fn sync_pending_reply(&self, reply: PendingReply) {
        let Some(auth) = self.auth.lock().unwrap().clone() else {
            return;
        };
        let Some(token) = auth.host_token.as_deref() else {
            return;
        };
        let url = format!(
            "{}/v1/host-runtime/messages",
            auth.server_url.trim_end_matches('/')
        );
        let mut payload = json!({
            "conversation_id": reply.conversation_id,
            "content": reply.content,
            "client_msg_id": reply.reply_client_msg_id,
        });
        if let Some(ref rt) = reply.reply_to_server_msg_id {
            payload["reply_to_id"] = json!(rt);
        }
        if reply.subagent_refs.is_array()
            && !reply.subagent_refs.as_array().unwrap().is_empty()
        {
            payload["subagent_refs"] = reply.subagent_refs.clone();
        }
        match http_client()
            .post(&url)
            .bearer_auth(token)
            .json(&payload)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                let body: Value = resp.json().await.unwrap_or_default();
                let srv_id = body["id"].as_str();
                if let Ok(Some(u)) = self.store.update_pending_reply_status(
                    &reply.id,
                    "synced",
                    srv_id,
                    None,
                    true,
                ) {
                    self.emit_reply_status(&u);
                }
            }
            Ok(resp)
                if matches!(
                    resp.status(),
                    reqwest::StatusCode::FORBIDDEN
                        | reqwest::StatusCode::NOT_FOUND
                        | reqwest::StatusCode::BAD_REQUEST
                ) =>
            {
                let code = resp.status();
                let msg = resp.text().await.unwrap_or_default();
                let err = format!("同步被拒绝 ({code})：{msg}");
                if let Ok(Some(u)) = self.store.update_pending_reply_status(
                    &reply.id,
                    "local_only",
                    None,
                    Some(&err),
                    true,
                ) {
                    self.emit_reply_status(&u);
                }
            }
            Ok(resp) => {
                let err = format!("暂未同步 ({})", resp.status());
                let _ = self.store.update_pending_reply_status(
                    &reply.id,
                    "ready",
                    None,
                    Some(&err),
                    true,
                );
            }
            Err(e) => {
                let err = format!("网络错误：{e}");
                let _ = self.store.update_pending_reply_status(
                    &reply.id,
                    "ready",
                    None,
                    Some(&err),
                    true,
                );
            }
        }
    }

    pub async fn sync_approval_to_server(&self, mut appr: ApprovalRequest) {
        if appr.server_approval_id.is_some() {
            return;
        }
        let Some(auth) = self.auth.lock().unwrap().clone() else {
            return;
        };
        let Some(token) = auth.host_token.as_deref() else {
            return;
        };
        let url = format!(
            "{}/v1/host-runtime/approvals",
            auth.server_url.trim_end_matches('/')
        );
        let resp = http_client()
            .post(&url)
            .bearer_auth(token)
            .json(&json!({
                "id": appr.id,
                "conversation_id": appr.conversation_id,
                "subagent_run_id": appr.subagent_run_id.clone().unwrap_or_default(),
                "identity_name": appr.identity_name,
                "project_name": appr.project_name,
                "tool_kind": appr.tool_kind,
                "tool_title": appr.tool_title,
                "command_preview": appr.command_preview,
                "expires_at": appr.expires_at,
                "client_msg_id": format!("appr-{}", appr.id),
            }))
            .send()
            .await;
        if let Ok(r) = resp {
            if r.status().is_success() {
                if let Ok(body) = r.json::<Value>().await {
                    if let Some(sid) = body["approval"]["id"].as_str() {
                        appr.server_approval_id = Some(sid.to_string());
                        let _ = self.store.upsert_approval(&appr);
                    }
                }
            }
        }
    }

    async fn flush_unsynced_approvals(&self) {
        let pending = self.store.list_approvals(None, true).unwrap_or_default();
        for a in pending {
            if a.server_approval_id.is_none() {
                self.sync_approval_to_server(a).await;
            }
        }
    }

    async fn connection_loop(&self, mut stop_rx: watch::Receiver<bool>, legacy: bool) {
        let mut backoff = Duration::from_secs(1);
        loop {
            if *stop_rx.borrow() || !self.local_policy().cloud_control_enabled {
                break;
            }
            let Some(mut auth) = self.auth.lock().unwrap().clone() else {
                if !legacy {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                }
                continue;
            };
            let cb = self.callbacks();
            let ws_url = match ticket_and_ws(&mut auth, cb.as_deref()).await {
                Ok(url) => url,
                Err(err) => {
                    let msg = format!("获取连接凭证失败：{err}");
                    eprintln!("[chat-host] {msg}");
                    self.status.lock().unwrap().last_error = Some(msg);
                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {}
                        res = stop_rx.changed() => {
                            if res.is_err() || *stop_rx.borrow() {
                                break;
                            }
                        }
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(20));
                    continue;
                }
            };
            *self.auth.lock().unwrap() = Some(auth.clone());
            backoff = Duration::from_secs(1);
            let ended = self.run_connection(&auth, &ws_url, &mut stop_rx).await;
            self.status.lock().unwrap().online = false;
            self.engine.set_bridge(EngineBridge::default());
            if let Some(cb) = self.callbacks() {
                cb.on_status(false, auth.host_id.clone());
            }
            if ended || !self.local_policy().cloud_control_enabled {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        break;
                    }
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
    ) -> bool {
        let (socket, _) = match tokio_tungstenite::connect_async(ws_url).await {
            Ok(pair) => pair,
            Err(err) => {
                let msg = format!("WebSocket 连接失败：{err}");
                eprintln!("[chat-host] {msg}");
                self.status.lock().unwrap().last_error = Some(msg);
                return false;
            }
        };
        let (mut sink, mut stream) = socket.split();
        let roots = if self.options.allow_cwds.is_empty() {
            dirs::roots()
        } else {
            self.options
                .allow_cwds
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect()
        };
        let hello = auth.host_hello(roots, None);
        if let Err(err) = sink.send(WsMessage::Text(hello.to_string().into())).await {
            let msg = format!("发送 host_hello 失败：{err}");
            eprintln!("[chat-host] {msg}");
            self.status.lock().unwrap().last_error = Some(msg);
            return false;
        }
        let (out_tx, mut out_rx) = mpsc::channel::<Value>(256);
        loop {
            tokio::select! {
                biased;
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        let _ = sink.send(WsMessage::Close(None)).await;
                        return true;
                    }
                }
                Some(value) = out_rx.recv() => {
                    if let Err(err) = sink.send(WsMessage::Text(value.to_string().into())).await {
                        let msg = format!("WebSocket 发送失败：{err}");
                        eprintln!("[chat-host] {msg}");
                        self.status.lock().unwrap().last_error = Some(msg);
                        return false;
                    }
                }
                frame = stream.next() => match frame {
                    Some(Ok(WsMessage::Ping(data))) => {
                        if sink.send(WsMessage::Pong(data)).await.is_err() {
                            return false;
                        }
                    }
                    Some(Ok(WsMessage::Text(text))) => {
                        if self.handle_frame(&text, auth, &out_tx).await {
                            let _ = sink.send(WsMessage::Close(None)).await;
                            return true;
                        }
                    }
                    Some(Ok(WsMessage::Close(frame))) => {
                        let detail = match frame {
                            Some(ref f) if !f.reason.is_empty() => {
                                format!("服务端关闭连接 ({})：{}", f.code, f.reason)
                            }
                            Some(ref f) => format!("服务端关闭连接 ({})", f.code),
                            None => "服务端关闭连接（未返回原因）".to_string(),
                        };
                        eprintln!("[chat-host] {detail}");
                        self.status.lock().unwrap().last_error = Some(detail);
                        return false;
                    }
                    Some(Err(err)) => {
                        let msg = format!("WebSocket 读取失败：{err}");
                        eprintln!("[chat-host] {msg}");
                        self.status.lock().unwrap().last_error = Some(msg);
                        return false;
                    }
                    None => {
                        let msg = "WebSocket 连接意外断开".to_string();
                        eprintln!("[chat-host] {msg}");
                        self.status.lock().unwrap().last_error = Some(msg);
                        return false;
                    }
                    _ => {}
                }
            }
        }
    }

    fn install_online_bridge(&self, auth: &HostAuthStore, out_tx: &mpsc::Sender<Value>) {
        let tx_act = out_tx.clone();
        let tx_stream = out_tx.clone();
        let rt_reply = self.clone();
        let rt_appr = self.clone();
        let base_url = auth.server_url.trim_end_matches('/').to_string();
        let host_token = auth.host_token.clone();
        let base_del = base_url.clone();
        let tok_del = host_token.clone();

        self.engine.set_bridge(EngineBridge {
            on_remote_activity: Some(Arc::new(move |ev| {
                let _ = tx_act.try_send(ev);
            })),
            on_remote_stream: Some(Arc::new(move |run_id, seq, event| {
                let _ = tx_stream.try_send(json!({
                    "type": "subagent_stream",
                    "run_id": run_id,
                    "seq": seq,
                    "event": event,
                }));
            })),
            on_sync_reply: Some(Arc::new(move |reply| {
                let rt = rt_reply.clone();
                Box::pin(async move {
                    rt.sync_pending_reply(reply).await;
                })
            })),
            on_sync_approval: Some(Arc::new(move |appr| {
                let rt = rt_appr.clone();
                Box::pin(async move {
                    rt.sync_approval_to_server(appr).await;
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
            delegate_supervisor: Some(Arc::new({
                let base_del2 = base_del.clone();
                let tok_del2 = tok_del.clone();
                move |ctx, mut args| {
                    let base = base_del2.clone();
                    let tok = tok_del2.clone();
                    Box::pin(async move {
                        let tok = tok.ok_or_else(|| "缺少 host_token，无法跨机委派".to_string())?;
                        if let Some(obj) = args.as_object_mut() {
                            obj.entry("conversation_id")
                                .or_insert_with(|| json!(ctx.conversation_id));
                            // 绝不上报 requester_user_id：服务端严格由源主机主管 owner 推导授权主体。
                            obj.remove("requester_user_id");
                            if obj.get("goal").is_none() {
                                if let Some(p) = obj.get("prompt").cloned() {
                                    obj.insert("goal".into(), p);
                                }
                            }
                        }
                        let resp = http_client()
                            .post(format!("{base}/v1/host-runtime/delegations"))
                            .bearer_auth(tok)
                            .json(&args)
                            .send()
                            .await
                            .map_err(|e| format!("委派请求失败：{e}"))?;
                        let status = resp.status();
                        let body: Value = resp.json().await.unwrap_or_default();
                        if !status.is_success() {
                            return Err(format!("委派被拒绝 ({status})：{body}"));
                        }
                        Ok(body)
                    })
                }
            })),
            on_delegation_done: Some(Arc::new(move |del_id, state, summary, err| {
                let base = base_del.clone();
                let tok = tok_del.clone();
                Box::pin(async move {
                    let Some(tok) = tok else { return };
                    let _ = http_client()
                        .post(format!("{base}/v1/host-runtime/delegations/{del_id}/complete"))
                        .bearer_auth(tok)
                        .json(&json!({
                            "state": state,
                            "result_summary": summary,
                            "error_text": err,
                        }))
                        .send()
                        .await;
                })
            })),
        });
    }

    async fn handle_frame(
        &self,
        raw: &str,
        auth: &HostAuthStore,
        out: &mpsc::Sender<Value>,
    ) -> bool {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return false;
        };
        match v["type"].as_str() {
            Some("host_ready") => {
                let hid = v["host_id"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| auth.host_id.clone());
                {
                    let mut st = self.status.lock().unwrap();
                    st.online = true;
                    st.last_error = None;
                    if hid.is_some() {
                        st.host_id = hid.clone();
                    }
                }
                if let Some(ref h) = hid {
                    self.engine.set_host_id(h.clone());
                }
                self.grants_awaiting_sync
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                self.install_online_bridge(auth, out);
                if let Some(cb) = self.callbacks() {
                    cb.on_status(true, hid);
                }
                let rt = self.clone();
                tokio::spawn(async move {
                    rt.flush_ready_replies().await;
                    rt.flush_unsynced_approvals().await;
                });
            }
            Some("force_logout") | Some("host_superseded") => return true,
            Some("host_grants_sync") => {
                let version = v["grants_version"].as_i64().unwrap_or(1);
                let ttl = v["ttl_secs"].as_i64().unwrap_or(86_400);
                let grants: Vec<GrantEntry> = v["grants"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|g| {
                                Some(GrantEntry {
                                    user_id: g["user_id"].as_str()?.to_string(),
                                    role: g["role"].as_str()?.to_string(),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let hid = auth
                    .host_id
                    .as_deref()
                    .or_else(|| v["host_id"].as_str());
                let authoritative = self
                    .grants_awaiting_sync
                    .swap(false, std::sync::atomic::Ordering::SeqCst);
                let _ = self.store.replace_grants_for_host(
                    hid,
                    &grants,
                    version,
                    ttl,
                    authoritative,
                );
            }
            Some("supervisor_config_sync") => {
                let bot_id = v["supervisor"]["bot_user_id"].as_str().map(str::to_owned);
                self.engine.set_supervisor_bot_id(bot_id);
                let _ = self
                    .store
                    .put_kv("remote_supervisor_meta", &v["supervisor"].to_string());
            }
            Some("supervisor_inbox_msg") => {
                let (ack, _echo) = self.handle_inbox_message(&v).await;
                if let Some((conv_id, seq)) = ack {
                    let _ = out
                        .send(json!({
                            "type": "supervisor_inbox_ack",
                            "conversation_id": conv_id,
                            "seq": seq,
                        }))
                        .await;
                }
            }
            Some("rpc_call") => {
                let req_id = v["req_id"].as_str().unwrap_or("").to_string();
                let method = v["method"].as_str().unwrap_or("").to_string();
                let params = v["params"].clone();
                let rt = self.clone();
                let out_tx = out.clone();
                tokio::spawn(async move {
                    let res = rt.handle_rpc(&method, params).await;
                    let frame = match res {
                        Ok(data) => json!({ "type": "rpc_result", "req_id": req_id, "ok": true, "data": data }),
                        Err(err) => json!({ "type": "rpc_result", "req_id": req_id, "ok": false, "error": err }),
                    };
                    let _ = out_tx.send(frame).await;
                });
            }
            Some("subagent_subscribe") => {
                if let Some(run_id) = v["run_id"].as_str() {
                    let after = v["after_seq"].as_i64();
                    if let Ok(turns) = self.store.list_subagent_turns(run_id, after, 200) {
                        for t in turns {
                            let _ = out.try_send(json!({
                                "type": "subagent_stream",
                                "run_id": run_id,
                                "seq": t.seq,
                                "event": { "kind": "turn", "turn": t },
                            }));
                        }
                    }
                    self.engine.subscribe_remote_stream(run_id);
                }
            }
            Some("subagent_unsubscribe") => {
                if let Some(run_id) = v["run_id"].as_str() {
                    self.engine.unsubscribe_remote_stream(run_id);
                }
            }
            Some("approval_resolved") => {
                if let (Some(aid), Some(st)) =
                    (v["approval_id"].as_str(), v["status"].as_str())
                {
                    let by = v["decided_by_name"].as_str();
                    let _ = self.engine.apply_approval_decision(aid, st, by);
                }
            }
            Some("delegation_dispatch") => {
                let d = &v["delegation"];
                let del_id = d["id"].as_str().unwrap_or("");
                let conv = d["conversation_id"]
                    .as_str()
                    .unwrap_or("delegation")
                    .to_string();
                let goal = d["goal"].as_str().unwrap_or("");
                let title = d["title"].as_str().unwrap_or("跨机委派");
                self.engine.trigger_wakeup(WakeupRequest {
                    conversation_id: conv,
                    conv_type: "delegation".into(),
                    trigger_kind: "delegation".into(),
                    source_client_msg_id: del_id.to_string(),
                    source_server_msg_id: None,
                    requester_user_id: d["source_supervisor_id"]
                        .as_str()
                        .unwrap_or("delegation")
                        .into(),
                    requester_name: "远程主管".into(),
                    requester_host_role: Some("operator".into()),
                    content: format!("委派 ID: {del_id}\n标题: {title}\n目标: {goal}"),
                    reply_to_id: None,
                    extra_subagent_refs: Vec::new(),
                });
            }
            Some("delegation_cancel") => {
                let del_id = v["delegation_id"]
                    .as_str()
                    .or_else(|| v["delegation"]["id"].as_str())
                    .or_else(|| v["id"].as_str())
                    .unwrap_or("");
                if !del_id.is_empty() {
                    self.engine.cancel_delegation(del_id);
                }
            }
            Some("delegation_result") => {
                let d = &v["delegation"];
                if let Some(conv) = d["conversation_id"].as_str() {
                    let state = d["state"].as_str().unwrap_or("completed");
                    let summary = d["result_summary"]
                        .as_str()
                        .or_else(|| d["error_text"].as_str())
                        .unwrap_or("");
                    self.engine.trigger_wakeup(WakeupRequest {
                        conversation_id: conv.to_string(),
                        conv_type: "dm".into(),
                        trigger_kind: "subagent_done".into(),
                        source_client_msg_id: String::new(),
                        source_server_msg_id: None,
                        requester_user_id: "delegation".into(),
                        requester_name: "远程主管".into(),
                        requester_host_role: Some("owner".into()),
                        content: format!(
                            "跨机委派「{}」({}) 结果：{state}\n{summary}",
                            d["title"].as_str().unwrap_or(""),
                            d["id"].as_str().unwrap_or("")
                        ),
                        reply_to_id: None,
                        extra_subagent_refs: Vec::new(),
                    });
                }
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
                "active_subagents": self.store.list_active_subagent_runs(None)?.len(),
                "protocol_version": 2,
            })),
            "subagent_list" => {
                let conv = params["conversation_id"].as_str();
                let limit = params["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
                let runs = self.store.list_subagent_runs(conv, limit)?;
                Ok(json!({ "runs": runs }))
            }
            "subagent_detail" => {
                let run_id = params["run_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 run_id")?;
                let run = self
                    .store
                    .get_subagent_run(run_id)?
                    .ok_or_else(|| format!("未找到子代理：{run_id}"))?;
                let turns = self.store.list_subagent_turns(run_id, None, 500)?;
                Ok(json!({ "run": run, "turns": turns }))
            }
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
            "supervisor_summary" => {
                // 仅返回脱敏后的只读摘要：绝不暴露 cmd / env / MCP 凭证或宿主机绝对路径。
                let identities: Vec<Value> = self
                    .store
                    .list_identities()?
                    .into_iter()
                    .map(|it| {
                        json!({
                            "id": it.id,
                            "name": it.name,
                            "description": it.description,
                            "model": it.model,
                            "thinking_level": it.thinking_level,
                            "mode": it.mode,
                            "permission_policy": it.permission_policy,
                            "use_worktree": it.use_worktree,
                            "mcp_count": it.custom_mcp_servers.len(),
                        })
                    })
                    .collect();
                let projects: Vec<Value> = self
                    .store
                    .list_projects()?
                    .into_iter()
                    .map(|p| {
                        json!({
                            "id": p.id,
                            "name": p.name,
                            "description": p.description,
                            "is_favorite": p.is_favorite,
                        })
                    })
                    .collect();
                let scan_roots_count = self.store.list_scan_roots()?.len();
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
                let permission_rules: Vec<Value> = self
                    .store
                    .list_permission_rules()?
                    .into_iter()
                    .map(|r| {
                        json!({
                            "id": r.id,
                            "identity_id": r.identity_id,
                            "normalized_cmd": r.normalized_cmd,
                            "decision": r.decision,
                        })
                    })
                    .collect();
                let agent_count = self.store.list_agents()?.len();
                Ok(json!({
                    "identities": identities,
                    "projects": projects,
                    "scan_roots_count": scan_roots_count,
                    "schedules": schedules,
                    "permission_rules": permission_rules,
                    "agent_count": agent_count,
                }))
            }
            "subagent_cancel" => {
                let run_id = params["run_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 run_id")?;
                let reason = params["reason"].as_str();
                self.engine.cancel_subagent(run_id, reason)?;
                Ok(json!({ "ok": true }))
            }
            "subagent_followup" => {
                let run_id = params["run_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 run_id")?;
                let prompt = params["prompt"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or("缺少 prompt")?;
                let model = params["model"].as_str().map(str::to_owned);
                let thinking = params["thinking_level"].as_str().map(str::to_owned);
                self.engine
                    .followup_subagent(run_id, prompt, model, thinking, None)
                    .await
            }
            "list_dir" => dirs::list_dir(params["path"].as_str().unwrap_or("")),
            "read_file" => dirs::read_file(
                params["path"].as_str().unwrap_or(""),
                params["cwd"].as_str(),
                &self.options.allow_cwds,
            ),
            "probe_workspace" => {
                command::probe_workspace(params["cwd"].as_str().unwrap_or("")).await
            }
            "git_checkout" => {
                command::git_checkout(
                    params["cwd"].as_str().unwrap_or(""),
                    params["branch"].as_str().unwrap_or(""),
                )
                .await
            }
            "probe_agent" => {
                if let Some(aid) = params["agent_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let agent = self
                        .store
                        .get_agent(aid)?
                        .ok_or_else(|| format!("未找到本地 Agent：{aid}"))?;
                    probe_agent_full(&agent.preset, &agent.cmd, &agent.env).await
                } else {
                    let preset = params["preset"].as_str().unwrap_or("");
                    let cmd = params["cmd"].as_str().unwrap_or("");
                    let env: HashMap<String, String> = params["env"]
                        .as_object()
                        .map(|m| {
                            m.iter()
                                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                                .collect()
                        })
                        .unwrap_or_default();
                    if !self.options.trust_agents
                        && !security::is_agent_config_trusted(&self.store, preset, cmd, &env)
                    {
                        return Err("远端 probe_agent 仅允许探测已登记或受信任的本地 Agent".into());
                    }
                    probe_agent_full(preset, cmd, &env).await
                }
            }
            "ensure_agent" => {
                let prog = params["cmd"]
                    .as_str()
                    .or_else(|| params["program"].as_str())
                    .unwrap_or("");
                let Some(spec) = adapters::lookup_npm_adapter(prog) else {
                    return Err("不在内置 npm adapter 白名单中".into());
                };
                let (_tx, mut rx) = watch::channel(false);
                let path =
                    adapters::ensure_npm_adapter(spec, &self.data_dir, Some(&mut rx)).await?;
                Ok(json!({ "installed": true, "path": path.to_string_lossy() }))
            }
            other => Err(format!("不支持的 RPC 方法：{other}")),
        }
    }

    pub async fn authorize_legacy_prompt(
        &self,
        msg: &mut crate::PromptStartMsg,
    ) -> Result<(), String> {
        let policy = self.local_policy();
        security::apply_permission_policy(msg, policy.allow_all_local);
        let gate = ExecGateOptions {
            trust_agents: self.options.trust_agents,
            allow_cwds: self.options.allow_cwds.clone(),
        };
        let cb = self.callbacks();
        security::authorize_prompt_exec(&self.store, msg, &gate, cb.as_deref()).await
    }
}

pub async fn probe_agent_full(
    preset: &str,
    cmd: &str,
    env: &HashMap<String, String>,
) -> Result<Value, String> {
    if security::has_unsafe_probe_env(env) {
        return Err("探测环境变量包含危险键（PATH/LD_*/NODE_OPTIONS 等），已拒绝".into());
    }
    let basic = command::probe_agent(cmd);
    let installed = basic["ok"]
        .as_bool()
        .or_else(|| basic["installed"].as_bool())
        .unwrap_or(false);
    let installable = basic["installable"].as_bool().unwrap_or(false);
    let package = basic["package"].as_str();
    let err_msg = basic["error"]
        .as_str()
        .or_else(|| basic["reason"].as_str());
    if !installed {
        return Ok(json!({
            "ok": false,
            "installed": false,
            "installable": installable,
            "package": package,
            "default_model": null,
            "models": [],
            "model_options": [],
            "error": err_msg,
        }));
    }
    let dir = acp_client::probe_scratch_dir();
    match acp_client::probe_models(preset, cmd, env, dir.to_str(), Duration::from_secs(20)).await {
        Ok(probed) => Ok(json!({
            "ok": true,
            "installed": true,
            "installable": installable,
            "package": package,
            "default_model": probed.default_model,
            "models": probed.model_options,
            "model_options": probed.model_options,
            "error": null,
        })),
        Err(err) => Ok(json!({
            "ok": true,
            "installed": true,
            "installable": installable,
            "package": package,
            "default_model": null,
            "models": [],
            "model_options": [],
            "error": err,
        })),
    }
}

async fn ticket_and_ws(
    store: &mut HostAuthStore,
    callbacks: Option<&dyn HostCallbacks>,
) -> Result<String, String> {
    let base = HostAuthStore::validate_server_url(&store.server_url)?;
    let client = http_client();
    let ticket = if let Some(token) = store.host_token.clone() {
        let ticket_resp = client
            .post(format!(
                "{}/v1/acp/hosts/ws-ticket",
                store.server_url.trim_end_matches('/')
            ))
            .bearer_auth(&token)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !ticket_resp.status().is_success() {
            return Err(format!("host ws-ticket 返回 {}", ticket_resp.status()));
        }
        let body: Value = ticket_resp.json().await.map_err(|e| e.to_string())?;
        if let Some(host_id) = body["host_id"].as_str() {
            store.host_id = Some(host_id.to_string());
        }
        body["ticket"]
            .as_str()
            .ok_or("响应缺少 ticket")?
            .to_string()
    } else {
        store.acquire_ticket(&client, callbacks).await?.0
    };
    let mut ws = base;
    ws.set_scheme(if ws.scheme() == "https" { "wss" } else { "ws" })
        .map_err(|_| "无法转换 websocket 地址".to_string())?;
    ws.set_path("/v1/ws");
    ws.set_query(Some(&format!("ticket={ticket}&role=host")));
    Ok(ws.to_string())
}

pub fn run_cli() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("chat-host --server <URL> [--pair <CODE>|--token <TOKEN>] [--name <NAME>] [--trust-agents] [--allow-cwd <PATH>] [--grace-secs <N>]");
        return;
    }
    let value = |name: &str| {
        args.windows(2)
            .find(|pair| pair[0] == name)
            .map(|pair| pair[1].clone())
    };
    let server = value("--server");
    let name = value("--name");
    let pair = value("--pair");
    let token = value("--token");
    let options = HostRuntimeOptions {
        server_url: server.clone(),
        host_name: name.clone(),
        trust_agents: args.iter().any(|arg| arg == "--trust-agents"),
        allow_cwds: args
            .windows(2)
            .filter(|pair| pair[0] == "--allow-cwd")
            .map(|pair| PathBuf::from(&pair[1]))
            .collect(),
        grace: Duration::from_secs(
            value("--grace-secs")
                .and_then(|s| s.parse().ok())
                .unwrap_or(90),
        ),
    };
    let runtime = HostRuntime::with_options(options);
    let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    else {
        eprintln!("无法创建 host runtime");
        return;
    };
    rt.block_on(async move {
        if let (Some(server_url), Some(code)) = (server.as_deref(), pair.as_deref()) {
            if let Err(error) = runtime.pair(server_url, code, name.as_deref()).await {
                eprintln!("配对失败：{error}");
                return;
            }
        }
        if let (Some(server_url), Some(host_token)) = (server.as_deref(), token.as_deref()) {
            let store = HostAuthStore {
                server_url: server_url.trim_end_matches('/').into(),
                host_id: None,
                host_token: Some(host_token.into()),
                access_token: String::new(),
                refresh_token: None,
                host_name: name.clone(),
            };
            if let Err(error) = store.save() {
                eprintln!("保存宿主凭据失败：{error}");
                return;
            }
            runtime.set_auth(store);
        }
        if let Err(error) = runtime.start_embedded() {
            eprintln!("启动宿主失败：{error}");
            return;
        }
        std::future::pending::<()>().await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor_engine::{DriverTurnInput, DriverTurnOutput, SupervisorDriver};
    use futures_util::future::BoxFuture;
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    fn temp_rt(tag: &str, trust_agents: bool) -> (PathBuf, HostRuntime) {
        let dir = std::env::temp_dir().join(format!("chat-daemon-test-{tag}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = HostRuntime::with_data_dir(
            dir.clone(),
            HostRuntimeOptions {
                trust_agents,
                ..Default::default()
            },
        )
        .unwrap();
        (dir, rt)
    }

    #[tokio::test]
    async fn echo_driven_sync_binds_id_and_avoids_double_wakeup() {
        let (dir, rt) = temp_rt("echo", false);
        let calls = Arc::new(AtomicUsize::new(0));
        rt.engine
            .set_custom_driver(Arc::new(CountingDriver(calls.clone())));
        rt.store
            .upsert_agent(&crate::store::LocalAgent {
                id: "ag1".into(),
                preset: "custom".into(),
                name: "Test".into(),
                cmd: "echo".into(),
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            })
            .unwrap();
        let mut cfg = crate::store::SupervisorLocalConfig::default();
        cfg.agent_id = Some("ag1".into());
        rt.store.set_config(&cfg).unwrap();
        // 先验证未确认的 custom Agent 会被运行时指纹门禁拦截，确认后放行（P1 #10）
        assert!(!security::is_agent_config_trusted(
            &rt.store,
            "custom",
            "echo",
            &HashMap::new()
        ));
        security::record_trusted_agent_config(&rt.store, "echo", &HashMap::new()).unwrap();

        rt.send_local_supervisor_message("conv-1", "cm-echo-1", "hi", "u1", "Alice", None)
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            rt.store
                .list_pending_replies(Some("conv-1"), Some("waiting_echo"))
                .unwrap()
                .len(),
            1
        );

        // Server echoes back the exact client_msg_id -> binds server_msg_id, promotes to ready, NO 2nd wakeup!
        let (ack, is_echo) = rt
            .handle_inbox_message(&json!({
                "conversation_id": "conv-1",
                "message_id": "srv-msg-1",
                "seq": 42,
                "client_msg_id": "cm-echo-1",
                "sender_id": "u1",
                "sender_name": "Alice",
                "content": "hi",
            }))
            .await;
        assert!(is_echo);
        assert_eq!(ack, Some(("conv-1".into(), 42)));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1, "must NOT double-wakeup on echo");
        let ready = rt
            .store
            .list_pending_replies(Some("conv-1"), Some("ready"))
            .unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].reply_to_server_msg_id.as_deref(), Some("srv-msg-1"));

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn security_parity_cloud_control_and_untrusted_headless() {
        let (dir, rt) = temp_rt("sec", false);
        let p = rt.set_cloud_control(false).unwrap();
        assert!(!p.cloud_control_enabled);
        assert!(rt.task.lock().unwrap().is_none());

        // Unsafe probe env blocked
        let mut bad_env = HashMap::new();
        bad_env.insert("NODE_OPTIONS".into(), "--require evil.js".into());
        assert!(probe_agent_full("codex", "codex-acp", &bad_env).await.is_err());

        // Remote allow_all downgraded when allow_all_local=false + --trust-agents=false rejects
        let mut msg = crate::PromptStartMsg {
            session_id: "s1".into(),
            run_id: None,
            acp_session_key: None,
            cwd: dir.to_string_lossy().into_owned(),
            agent: crate::AgentConfig {
                id: None,
                preset: "codex".into(),
                cmd: "codex-acp".into(),
                env: HashMap::new(),
            },
            model: String::new(),
            thinking_level: String::new(),
            permission_policy: "allow_all".into(),
            text: "hi".into(),
            files: vec![],
            attachments: vec![],
            supervisor_mode: false,
            isolate_default_customizations: false,
            wakeup_id: None,
            wakeup_token: None,
            server_http_url: None,
            worker_progress_token: None,
            use_worktree: false,
            task_id: None,
            base_branch: None,
            mcp_servers: vec![],
            allowed_mcp_prefix: None,
            system_prompt: None,
        };
        let err = rt.authorize_legacy_prompt(&mut msg).await.unwrap_err();
        assert_eq!(msg.permission_policy, "auto_read");
        assert!(err.contains("--trust-agents"));

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn review_regressions_echo_race_disabled_lease_grants_and_brain_rowid() {
        let (dir, rt) = temp_rt("rev", false);

        // 1. P1 #2: echo arrives BEFORE reply insertion -> directly promoted to `ready` with reply_to
        let now = Utc::now().to_rfc3339();
        rt.store
            .record_processed_message(&ProcessedMessage {
                dedupe_key: "client:cm-early".into(),
                conversation_id: "c1".into(),
                client_msg_id: Some("cm-early".into()),
                server_msg_id: Some("srv-early".into()),
                server_seq: Some(7),
                created_at: now.clone(),
            })
            .unwrap();
        let mut pr = PendingReply {
            id: "r-early".into(),
            conversation_id: "c1".into(),
            source_client_msg_id: "cm-early".into(),
            reply_to_server_msg_id: None,
            server_msg_id: None,
            reply_client_msg_id: "rc-early".into(),
            content: "hello".into(),
            subagent_refs: Value::Null,
            status: "waiting_echo".into(),
            error_text: None,
            attempts: 0,
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        rt.store
            .insert_pending_reply_with_echo_check(&mut pr)
            .unwrap();
        assert_eq!(pr.status, "ready");
        assert_eq!(pr.reply_to_server_msg_id.as_deref(), Some("srv-early"));

        // 2. P2 #20: echo beats local IPC -> send_local_supervisor_message rejects duplicate client_msg_id
        rt.store
            .record_processed_message(&ProcessedMessage {
                dedupe_key: "server:srv-race".into(),
                conversation_id: "c1".into(),
                client_msg_id: Some("cm-race".into()),
                server_msg_id: Some("srv-race".into()),
                server_seq: Some(8),
                created_at: now.clone(),
            })
            .unwrap();
        assert!(rt
            .send_local_supervisor_message("c1", "cm-race", "dup", "u-owner", "Owner", None)
            .is_err());

        // 3. P1 #5: viewer lease rejected; disabled supervisor blocks local send & cron
        rt.store
            .replace_grants_for_host(
                Some("h1"),
                &[
                    GrantEntry { user_id: "u-owner".into(), role: "owner".into() },
                    GrantEntry { user_id: "u-view".into(), role: "viewer".into() },
                ],
                9,
                3600,
                true,
            )
            .unwrap();
        assert!(rt
            .send_local_supervisor_message("c1", "cm-view", "hi", "u-view", "Viewer", None)
            .is_err());
        rt.store
            .put_kv(
                "remote_supervisor_meta",
                &json!({ "disabled": true, "trigger_policy": "owner_only" }).to_string(),
            )
            .unwrap();
        assert!(rt
            .send_local_supervisor_message("c1", "cm-dis", "hi", "u-owner", "Owner", None)
            .is_err());
        assert_eq!(rt.engine.tick_due_schedules(), 0);

        // 4. P1 #16: authoritative sync accepts regressed version after backup restore
        rt.store
            .replace_grants_for_host(
                Some("h1"),
                &[GrantEntry { user_id: "u-new".into(), role: "operator".into() }],
                1,
                3600,
                false,
            )
            .unwrap();
        assert_eq!(rt.store.list_grants().unwrap().len(), 2, "non-authoritative regression dropped");
        rt.store
            .replace_grants_for_host(
                Some("h1"),
                &[GrantEntry { user_id: "u-new".into(), role: "operator".into() }],
                1,
                3600,
                true,
            )
            .unwrap();
        let after = rt.store.list_grants().unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].user_id, "u-new");

        // 5. P2 #21: append_brain_event returns real incrementing rowid
        let e1 = rt.store.append_brain_event("br1", "c1", "step", &json!({"label":"a"})).unwrap();
        let e2 = rt.store.append_brain_event("br1", "c1", "step", &json!({"label":"b"})).unwrap();
        assert!(e2.id > e1.id);
        assert_eq!((e1.seq, e2.seq), (1, 2));

        // 6. P1 #3: non-viewer blocked from get/read_subagent_output/read_subagent_diff
        rt.store
            .upsert_subagent_run(&crate::store::SubagentRun {
                id: "run-secret".into(),
                conversation_id: "c1".into(),
                summary: Some("secret diff".into()),
                ..Default::default()
            })
            .unwrap();
        let tools = rt.engine.tools();
        let no_grant_ctx = crate::tools::ToolCallContext {
            brain_run_id: "b1".into(),
            conversation_id: "c1".into(),
            conv_type: "group".into(),
            source_client_msg_id: String::new(),
            source_server_msg_id: None,
            requester_user_id: "stranger".into(),
            requester_host_role: None,
            trigger_kind: "chat_message".into(),
            host_id: "h1".into(),
        };
        assert_eq!(tools.read_only.get_subagent(&no_grant_ctx, &json!({"run_id":"run-secret"})).0, 403);
        assert_eq!(tools.read_only.read_subagent_output(&no_grant_ctx, &json!({"run_id":"run-secret"})).0, 403);
        assert_eq!(tools.read_only.read_subagent_diff(&no_grant_ctx, &json!({"run_id":"run-secret"})).0, 403);
        let other_conv_ctx = crate::tools::ToolCallContext {
            conversation_id: "c-other".into(),
            requester_host_role: Some("viewer".into()),
            ..no_grant_ctx
        };
        assert_eq!(tools.read_only.get_subagent(&other_conv_ctx, &json!({"run_id":"run-secret"})).0, 404);
        assert_eq!(tools.read_only.read_subagent_output(&other_conv_ctx, &json!({"run_id":"run-secret"})).0, 404);
        assert_eq!(tools.read_only.read_subagent_diff(&other_conv_ctx, &json!({"run_id":"run-secret"})).0, 404);

        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
