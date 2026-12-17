//! Slim Tauri desktop IPC layer for the embedded Built-in Host Agent (`crates/host-runtime`).

use base64::Engine as _;
use host_runtime::auth::HostCallbacks;
use host_runtime::chrono::Utc;
use host_runtime::daemon::{HostRuntime, HostRuntimeOptions, PairStatus};
use host_runtime::llm_provider::DirectApiModelsResult;
use host_runtime::store::{
    LocalPolicy, PendingReply, QuotedMessagePreview, Schedule, StagedAttachment,
    SupervisorConfigCasResult, SupervisorLocalConfig,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, OnceLock};
use tauri::{AppHandle, Emitter, State};
use uuid::Uuid;

pub fn maybe_run_cli() -> bool {
    host_runtime::maybe_run_acp_host_cli()
}

#[derive(Serialize)]
pub struct LocalPolicyView {
    pub allow_all_local: bool,
    pub cloud_control_enabled: bool,
    pub approved_count: usize,
}

impl LocalPolicyView {
    fn from_policy(p: LocalPolicy) -> Self {
        Self {
            allow_all_local: p.allow_all_local,
            cloud_control_enabled: p.cloud_control_enabled,
            approved_count: 0,
        }
    }
}

struct TauriHostCallbacks {
    app: AppHandle,
}

impl HostCallbacks for TauriHostCallbacks {
    fn on_status(&self, online: bool, host_id: Option<String>) {
        let _ = self.app.emit(
            "host:event",
            json!({
                "type": "host_status",
                "online": online,
                "host_id": host_id,
            }),
        );
    }

    fn on_local_event(&self, event: Value) {
        let _ = self.app.emit("host:event", event);
    }
}

pub struct AcpHostState {
    runtime: OnceLock<HostRuntime>,
    callbacks_installed: Mutex<bool>,
}

impl AcpHostState {
    pub fn new() -> Self {
        Self {
            runtime: OnceLock::new(),
            callbacks_installed: Mutex::new(false),
        }
    }

    fn rt(&self) -> &HostRuntime {
        self.runtime
            .get_or_init(|| HostRuntime::with_options(HostRuntimeOptions::default()))
    }

    pub fn bind_app(&self, app: &AppHandle) -> &HostRuntime {
        let rt = self.rt();
        let mut installed = self.callbacks_installed.lock().unwrap();
        if !*installed {
            rt.set_callbacks(Arc::new(TauriHostCallbacks { app: app.clone() }));
            *installed = true;
        }
        rt.ensure_background_loop();
        rt
    }

    pub async fn shutdown_async(&self) {
        if let Some(rt) = self.runtime.get() {
            let rt = rt.clone();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(3), rt.shutdown_all()).await;
        }
    }

    pub fn shutdown_sync(&self) {
        if let Some(rt) = self.runtime.get() {
            let rt = rt.clone();
            tauri::async_runtime::block_on(async move {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(3), rt.shutdown_all())
                    .await;
            });
        }
    }
}

#[tauri::command]
pub fn acp_host_pair_status(app: AppHandle, state: State<'_, AcpHostState>) -> PairStatus {
    state.bind_app(&app).pair_status()
}

#[tauri::command]
pub fn acp_host_pair_local(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    server_url: String,
    host_id: String,
    host_token: String,
    host_name: Option<String>,
) -> Result<PairStatus, String> {
    state
        .bind_app(&app)
        .pair_local(&server_url, &host_id, &host_token, host_name.as_deref())
}

#[tauri::command]
pub fn acp_host_unpair_local(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<(), String> {
    state.bind_app(&app).unpair()
}

#[tauri::command]
pub fn acp_host_start_embedded(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<PairStatus, String> {
    let rt = state.bind_app(&app);
    rt.start_embedded()?;
    Ok(rt.pair_status())
}

#[tauri::command]
pub fn acp_host_stop(app: AppHandle, state: State<'_, AcpHostState>, keep_paired: Option<bool>) {
    state.bind_app(&app).stop(keep_paired.unwrap_or(true));
}

#[tauri::command]
pub fn acp_host_info() -> Value {
    json!({
        "install_id": host_runtime::install_id().to_string(),
        "default_name": host_runtime::default_host_name(),
        "os": host_runtime::host_os_label(),
        "data_dir": host_runtime::host_data_dir().to_string_lossy(),
    })
}

#[tauri::command]
pub fn acp_host_local_policy(app: AppHandle, state: State<'_, AcpHostState>) -> LocalPolicyView {
    LocalPolicyView::from_policy(state.bind_app(&app).local_policy())
}

#[tauri::command]
pub fn acp_host_set_cloud_control(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    enabled: bool,
) -> Result<LocalPolicyView, String> {
    let p = state.bind_app(&app).set_cloud_control(enabled)?;
    Ok(LocalPolicyView::from_policy(p))
}

#[tauri::command]
pub fn host_get_supervisor_config(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<SupervisorLocalConfig, String> {
    state.bind_app(&app).store.config()
}

#[tauri::command]
pub fn host_set_supervisor_config(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    config: SupervisorLocalConfig,
) -> Result<SupervisorLocalConfig, String> {
    state.bind_app(&app).store.set_config(config)
}

#[tauri::command]
pub fn host_compare_and_swap_supervisor_config(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    expected_version: Option<u64>,
    config: SupervisorLocalConfig,
) -> Result<SupervisorConfigCasResult, String> {
    state
        .bind_app(&app)
        .store
        .compare_and_swap_config(expected_version, config)
}

#[tauri::command]
pub async fn host_list_direct_api_models(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    api_base_url: Option<String>,
    api_key: Option<String>,
) -> Result<DirectApiModelsResult, String> {
    let mut cfg = state.bind_app(&app).store.config()?;
    if let Some(url) = api_base_url {
        cfg.api_base_url = url;
    }
    if let Some(key) = api_key.filter(|k| !k.trim().is_empty()) {
        cfg.api_key = key;
    }
    host_runtime::llm_provider::list_direct_api_models(&cfg).await
}

#[tauri::command]
pub fn host_list_schedules(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    conversation_id: Option<String>,
) -> Result<Vec<Schedule>, String> {
    state
        .bind_app(&app)
        .store
        .list_schedules(conversation_id.as_deref())
}

#[derive(Deserialize)]
pub struct UpsertSchedulePayload {
    pub id: Option<String>,
    pub conversation_id: String,
    pub name: String,
    pub schedule_kind: String,
    pub interval_secs: Option<i64>,
    pub cron_expr: Option<String>,
    pub prompt: String,
    pub enabled: Option<bool>,
    pub max_runs: Option<i64>,
    pub next_run_at: Option<String>,
    pub expires_at: Option<String>,
}

#[tauri::command]
pub fn host_upsert_schedule(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    payload: UpsertSchedulePayload,
) -> Result<Schedule, String> {
    let rt = state.bind_app(&app);
    let now = Utc::now();
    let next_run = payload.next_run_at.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| {
        if payload.schedule_kind == "cron" {
            payload
                .cron_expr
                .as_deref()
                .and_then(|e| host_runtime::cron::CronExpr::parse(e).ok())
                .and_then(|c| c.next_after(now))
                .map(|dt| dt.to_rfc3339())
                .unwrap_or_else(|| (now + host_runtime::chrono::Duration::minutes(5)).to_rfc3339())
        } else {
            let secs = payload.interval_secs.unwrap_or(3600).max(60);
            (now + host_runtime::chrono::Duration::seconds(secs)).to_rfc3339()
        }
    });
    let mut sched = Schedule {
        id: payload
            .id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| Uuid::new_v4().to_string()),
        conversation_id: payload.conversation_id,
        name: payload.name,
        schedule_kind: payload.schedule_kind,
        interval_secs: payload.interval_secs,
        cron_expr: payload.cron_expr,
        prompt: payload.prompt,
        enabled: payload.enabled.unwrap_or(true),
        max_runs: payload.max_runs,
        run_count: 0,
        next_run_at: next_run,
        last_run_at: None,
        expires_at: payload.expires_at,
        created_at: now.to_rfc3339(),
        updated_at: now.to_rfc3339(),
    };
    host_runtime::guardrails::validate_schedule_bounds(&rt.store, &mut sched)
        .map_err(|(_, v)| v["error"].as_str().unwrap_or("定时任务参数无效").to_string())?;
    rt.store.upsert_schedule(sched)
}

#[tauri::command]
pub fn host_delete_schedule(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    id: String,
) -> Result<bool, String> {
    state.bind_app(&app).store.delete_schedule(&id)
}

#[tauri::command]
pub fn host_supervisor_send_local(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    conversation_id: String,
    client_msg_id: String,
    sender_id: String,
    sender_name: String,
    content: String,
    reply_to_id: Option<String>,
    reply_to_preview: Option<QuotedMessagePreview>,
    attachments: Option<Vec<StagedAttachment>>,
) -> Result<String, String> {
    state.bind_app(&app).send_local_supervisor_message(
        &conversation_id,
        &client_msg_id,
        &sender_id,
        &sender_name,
        &content,
        reply_to_id,
        reply_to_preview,
        attachments.unwrap_or_default(),
    )
}

#[tauri::command]
pub fn host_supervisor_discard_local(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    client_msg_id: String,
) -> Result<(), String> {
    state
        .bind_app(&app)
        .discard_local_supervisor_message(&client_msg_id)
}

#[tauri::command]
pub fn host_stage_local_attachment(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    file_name: String,
    mime: Option<String>,
    bytes_base64: String,
) -> Result<StagedAttachment, String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(bytes_base64.trim())
        .map_err(|e| format!("base64 解码失败：{e}"))?;
    state
        .bind_app(&app)
        .stage_local_attachment(&file_name, mime.as_deref(), &bytes)
}

#[tauri::command]
pub fn host_read_staged_attachment(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    local_path: String,
) -> Result<String, String> {
    let bytes = state
        .bind_app(&app)
        .read_staged_attachment(&local_path)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

#[tauri::command]
pub fn host_cancel_brain_run(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    run_id: Option<String>,
    conversation_id: Option<String>,
    reason: Option<String>,
) -> Result<Value, String> {
    state.bind_app(&app).engine.cancel_brain_run(
        run_id.as_deref(),
        conversation_id.as_deref(),
        reason.as_deref(),
    )
}

#[tauri::command]
pub fn host_list_brain_runs(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    conversation_id: Option<String>,
    limit: Option<usize>,
) -> Result<Vec<Value>, String> {
    let rt = state.bind_app(&app);
    let runs = rt
        .store
        .list_brain_runs(conversation_id.as_deref(), limit.unwrap_or(20).clamp(1, 100))?;
    let mut out = Vec::with_capacity(runs.len());
    for run in runs {
        let events = rt.store.list_brain_events(&run.id, 200)?;
        let mut val = serde_json::to_value(&run).unwrap_or_else(|_| json!({}));
        if let Some(obj) = val.as_object_mut() {
            obj.insert("events".into(), json!(events));
        }
        out.push(val);
    }
    Ok(out)
}

#[tauri::command]
pub fn host_list_pending_replies(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    conversation_id: Option<String>,
) -> Result<Vec<PendingReply>, String> {
    state
        .bind_app(&app)
        .store
        .list_pending_replies_for_conversation(conversation_id.as_deref())
}
