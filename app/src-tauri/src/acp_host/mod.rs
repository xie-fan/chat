//! 桌面端薄 Tauri IPC 壳层（ADR-003 Host-First）。
//!
//! 所有核心逻辑统一复用 `crates/host-runtime`（零重复代码），本文件仅负责：
//! - 持有 `HostRuntime` 单例与 `exec_confirm` 交互确认通道
//! - 将 `HostCallbacks` 事件统一通过 `"host:event"` 转发给前端 `app/src/hostBridge.ts`
//! - 暴露 `hostBridge.ts` 声明的全部 Tauri IPC 命令（运行触发命令禁止接收裸 `cmd`/`env`）
//! - 修改 Agent `cmd`/`env` 或子代理 `custom_mcp_servers` 时强制调用 `security::confirm_config_change`

use host_runtime::chrono::Utc;
use futures_util::future::BoxFuture;
use host_runtime::auth::{ExecConfirmRequest, HostCallbacks};
use host_runtime::command;
use host_runtime::daemon::{probe_agent_full, HostRuntime, HostRuntimeOptions, PairStatus};
use host_runtime::dirs;
use host_runtime::llm_provider::DirectApiModelsResult;
use host_runtime::security::{self, ProjectCandidate};
use base64::Engine as _;
use host_runtime::store::{
    CustomMcpServer, DirectSession, DirectTurn, IdentityProfileBinding, LocalAgent, LocalPolicy,
    ModelProfile, PendingReply, PermissionRule, Project, QuotedMessagePreview, ScanRoot, Schedule,
    StagedAttachment, SubagentIdentity, SubagentRun, SupervisorConfigCasResult, SupervisorLocalConfig,
};
use host_runtime::supervisor_engine::approval_to_view;
use host_runtime::worktree;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use tauri::{AppHandle, Emitter, State};
use tokio::sync::oneshot;
use uuid::Uuid;

pub fn maybe_run_cli() -> bool {
    if host_runtime::maybe_run_mcp_bridge() {
        return true;
    }
    host_runtime::maybe_run_acp_host_cli()
}

#[derive(Serialize)]
pub struct LocalPolicyView {
    pub allow_all_local: bool,
    pub cloud_control_enabled: bool,
    pub approved_count: usize,
}

impl LocalPolicyView {
    fn from_rt(rt: &HostRuntime, p: LocalPolicy) -> Self {
        Self {
            allow_all_local: p.allow_all_local,
            cloud_control_enabled: p.cloud_control_enabled,
            approved_count: rt.approved_fingerprint_count(),
        }
    }
}

struct TauriHostCallbacks {
    app: AppHandle,
    pending_confirms: Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>,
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

    fn confirm_exec(&self, req: ExecConfirmRequest) -> BoxFuture<'static, bool> {
        let (tx, rx) = oneshot::channel();
        self.pending_confirms
            .lock()
            .unwrap()
            .insert(req.req_id.clone(), tx);
        let _ = self.app.emit(
            "host:event",
            json!({
                "type": "exec_confirm_request",
                "req_id": req.req_id,
                "session_id": req.session_id,
                "cwd": req.cwd,
                "command": req.command,
                "env": req.env,
            }),
        );
        Box::pin(async move { rx.await.unwrap_or(false) })
    }

    fn request_legacy_ticket(&self) -> BoxFuture<'static, Result<String, String>> {
        Box::pin(async { Err("legacy ticket flow removed in v0.12.0".into()) })
    }
}

pub struct AcpHostState {
    runtime: OnceLock<HostRuntime>,
    pending_confirms: Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>,
    callbacks_installed: Mutex<bool>,
}

impl AcpHostState {
    pub fn new() -> Self {
        Self {
            runtime: OnceLock::new(),
            pending_confirms: Default::default(),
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
            rt.set_callbacks(Arc::new(TauriHostCallbacks {
                app: app.clone(),
                pending_confirms: self.pending_confirms.clone(),
            }));
            *installed = true;
        }
        rt.ensure_background_loop();
        rt
    }

    /// 异步命令（如自更新重启前）清理所有热进程与子代理进程树，避免在 Tokio worker 内嵌套 `block_on`。
    pub async fn shutdown_async(&self) {
        if let Some(rt) = self.runtime.get() {
            let rt = rt.clone();
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                rt.shutdown_all(),
            )
            .await;
        }
    }

    /// 退出前清理所有热进程与子代理进程树（同步阻塞短等待，仅用于托盘等非 async 线程）。
    pub fn shutdown_sync(&self) {
        if let Some(rt) = self.runtime.get() {
            let rt = rt.clone();
            tauri::async_runtime::block_on(async move {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    rt.shutdown_all(),
                )
                .await;
            });
        }
    }
}

// ---- Pairing & lifecycle ----

#[tauri::command]
pub async fn acp_host_pair_status(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<PairStatus, String> {
    Ok(state.bind_app(&app).pair_status())
}

#[tauri::command]
pub async fn acp_host_pair_local(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    server_url: String,
    host_id: String,
    host_token: String,
    access_token: String,
    host_name: String,
) -> Result<PairStatus, String> {
    state
        .bind_app(&app)
        .pair_local(&server_url, &host_id, &host_token, &access_token, &host_name)
}

#[tauri::command]
pub async fn acp_host_unpair_local(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<PairStatus, String> {
    let rt = state.bind_app(&app);
    rt.unpair()?;
    Ok(rt.pair_status())
}

#[tauri::command]
pub async fn acp_host_start_embedded(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<PairStatus, String> {
    let rt = state.bind_app(&app);
    let _ = rt.start_embedded();
    Ok(rt.pair_status())
}

#[tauri::command]
pub async fn acp_host_stop(
    state: State<'_, AcpHostState>,
    keep_paired: Option<bool>,
) -> Result<(), String> {
    if let Some(rt) = state.runtime.get() {
        rt.stop(keep_paired.unwrap_or(true));
    }
    Ok(())
}

#[tauri::command]
pub async fn acp_host_info(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<Value, String> {
    let st = state.bind_app(&app).status();
    Ok(json!({
        "host_id": st.host_id,
        "install_id": host_runtime::install_id().to_string(),
        "name": st.host_name.unwrap_or_else(host_runtime::default_host_name),
        "os": host_runtime::host_os_label(),
        "roots": dirs::roots(),
    }))
}

#[tauri::command]
pub async fn acp_host_local_policy(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<LocalPolicyView, String> {
    let rt = state.bind_app(&app);
    Ok(LocalPolicyView::from_rt(rt, rt.local_policy()))
}

#[tauri::command]
pub async fn acp_host_set_local_allow_all(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    enabled: bool,
) -> Result<LocalPolicyView, String> {
    let rt = state.bind_app(&app);
    let p = rt.set_local_allow_all(enabled)?;
    Ok(LocalPolicyView::from_rt(rt, p))
}

#[tauri::command]
pub async fn acp_host_set_cloud_control(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    enabled: bool,
) -> Result<LocalPolicyView, String> {
    let rt = state.bind_app(&app);
    let p = rt.set_cloud_control(enabled)?;
    Ok(LocalPolicyView::from_rt(rt, p))
}

#[tauri::command]
pub async fn acp_host_confirm_exec(
    state: State<'_, AcpHostState>,
    req_id: String,
    allow: bool,
) -> Result<(), String> {
    if let Some(tx) = state.pending_confirms.lock().unwrap().remove(&req_id) {
        let _ = tx.send(allow);
    }
    Ok(())
}

// ---- Filesystem & probe ----

#[tauri::command]
pub async fn acp_host_list_dir(path: String) -> Result<Value, String> {
    dirs::list_dir(&path)
}

#[tauri::command]
pub async fn acp_host_read_file(path: String, cwd: Option<String>) -> Result<Value, String> {
    dirs::read_file(&path, cwd.as_deref(), &[])
}

#[tauri::command]
pub async fn acp_host_probe_workspace(cwd: String) -> Result<Value, String> {
    command::probe_workspace(&cwd).await
}

#[tauri::command]
pub async fn acp_host_git_checkout(cwd: String, branch: String) -> Result<Value, String> {
    command::git_checkout(&cwd, &branch).await
}

#[tauri::command]
pub async fn acp_host_probe_agent(
    preset: String,
    cmd: String,
    env: Option<HashMap<String, String>>,
) -> Result<Value, String> {
    probe_agent_full(&preset, &cmd, &env.unwrap_or_default()).await
}

// ---- Local SQLite config ----

#[tauri::command]
pub async fn host_list_agents(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<Vec<LocalAgent>, String> {
    state.bind_app(&app).store.list_agents()
}

#[derive(Deserialize)]
pub struct UpsertAgentInput {
    #[serde(default)]
    pub id: Option<String>,
    pub preset: String,
    pub name: String,
    pub cmd: String,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub model_options: Vec<String>,
    #[serde(default)]
    pub default_thinking: Option<String>,
    #[serde(default)]
    pub thinking_options: Option<Vec<String>>,
    #[serde(default)]
    pub model_thinking_options: Option<BTreeMap<String, Vec<String>>>,
    #[serde(default)]
    pub thinking_probed: Option<bool>,
    #[serde(default)]
    pub supports_mcp: Option<bool>,
    #[serde(default)]
    pub supports_supervisor: Option<bool>,
}

#[tauri::command]
pub async fn host_upsert_agent(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    agent: UpsertAgentInput,
) -> Result<LocalAgent, String> {
    let rt = state.bind_app(&app);
    let cmd = agent.cmd.trim().to_string();
    let name = agent.name.trim().to_string();
    if name.is_empty() || cmd.is_empty() {
        return Err("Agent 名称与启动命令不能为空".into());
    }
    if security::has_unsafe_probe_env(&agent.env) {
        return Err("环境变量包含不安全键（PATH/LD_*/NODE_OPTIONS 等）".into());
    }
    let id = agent
        .id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let existing = rt.store.get_agent(&id)?;
    let needs_confirm = match &existing {
        Some(prev) => prev.cmd != cmd || prev.env != agent.env,
        None => !agent.env.is_empty() || !security::is_default_preset_cmd(&agent.preset, &cmd),
    };
    if needs_confirm {
        let cb = rt.callbacks();
        security::confirm_config_change(
            &rt.store,
            cb.as_deref(),
            &format!("Agent: {name}"),
            &cmd,
            &agent.env,
        )
        .await?;
    } else {
        let _ = security::record_trusted_agent_config(&rt.store, &cmd, &agent.env);
    }
    let now = Utc::now().to_rfc3339();
    let is_pi = agent.preset.eq_ignore_ascii_case("pi");
    let cmd_changed = existing.as_ref().is_some_and(|e| e.cmd != cmd);
    let default_thinking = match agent.default_thinking {
        Some(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        None if !cmd_changed => existing.as_ref().and_then(|e| e.default_thinking.clone()),
        None => None,
    };
    let has_explicit_thinking =
        agent.thinking_options.is_some() || agent.model_thinking_options.is_some();
    let thinking_options = match agent.thinking_options {
        Some(list) => {
            let mut out = Vec::new();
            for s in list.iter().map(|v| v.trim()).filter(|s| !s.is_empty()) {
                if !out.iter().any(|x| x == s) {
                    out.push(s.to_string());
                }
            }
            out
        }
        None if !cmd_changed => existing
            .as_ref()
            .map(|e| e.thinking_options.clone())
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let model_thinking_options = match agent.model_thinking_options {
        Some(map) => map
            .into_iter()
            .filter_map(|(k, vals)| {
                let mk = k.trim();
                if mk.is_empty() {
                    return None;
                }
                let mut clean = Vec::new();
                for s in vals.iter().map(|v| v.trim()).filter(|s| !s.is_empty()) {
                    if !clean.iter().any(|x| x == s) {
                        clean.push(s.to_string());
                    }
                }
                Some((mk.to_string(), clean))
            })
            .collect(),
        None if !cmd_changed => existing
            .as_ref()
            .map(|e| e.model_thinking_options.clone())
            .unwrap_or_default(),
        None => BTreeMap::new(),
    };
    let thinking_probed = match agent.thinking_probed {
        Some(v) => v,
        None if has_explicit_thinking => true,
        None if !cmd_changed => existing.as_ref().map(|e| e.thinking_probed).unwrap_or(false),
        None => false,
    };
    let rec = LocalAgent {
        id,
        preset: agent.preset.trim().to_string(),
        name,
        cmd,
        env: agent.env,
        default_model: agent.default_model,
        model_options: agent.model_options,
        default_thinking,
        thinking_options,
        model_thinking_options,
        thinking_probed,
        supports_mcp: agent.supports_mcp.unwrap_or(!is_pi),
        supports_supervisor: agent.supports_supervisor.unwrap_or(!is_pi),
        created_at: existing
            .map(|e| e.created_at)
            .unwrap_or_else(|| now.clone()),
        updated_at: now,
    };
    rt.store.upsert_agent(&rec)?;
    Ok(rec)
}

#[tauri::command]
pub async fn host_delete_agent(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    id: String,
) -> Result<(), String> {
    state.bind_app(&app).store.delete_agent(&id)
}

#[tauri::command]
pub async fn host_list_scan_roots(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<Vec<ScanRoot>, String> {
    state.bind_app(&app).store.list_scan_roots()
}

#[derive(Deserialize)]
pub struct UpsertScanRootInput {
    #[serde(default)]
    pub id: Option<String>,
    pub path: String,
    #[serde(default)]
    pub label: Option<String>,
}

#[tauri::command]
pub async fn host_upsert_scan_root(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    root: UpsertScanRootInput,
) -> Result<ScanRoot, String> {
    let rt = state.bind_app(&app);
    let expanded = dirs::expand_tilde(root.path.trim());
    if dirs::is_sensitive_path(&expanded) {
        return Err("不能将敏感系统目录设为扫描根目录".into());
    }
    if !expanded.is_dir() {
        return Err(format!("目录不存在：{}", expanded.display()));
    }
    let clean = dirs::clean_path_str(&expanded);
    let label = root
        .label
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            expanded
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&clean)
                .to_string()
        });
    let rec = ScanRoot {
        id: root
            .id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| Uuid::new_v4().to_string()),
        path: clean,
        label,
        created_at: Utc::now().to_rfc3339(),
    };
    rt.store.upsert_scan_root(&rec)?;
    Ok(rec)
}

#[tauri::command]
pub async fn host_delete_scan_root(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    id: String,
) -> Result<(), String> {
    state.bind_app(&app).store.delete_scan_root(&id)
}

#[tauri::command]
pub async fn host_list_projects(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<Vec<Project>, String> {
    state.bind_app(&app).store.list_projects()
}

#[derive(Deserialize)]
pub struct UpsertProjectInput {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub is_favorite: Option<bool>,
}

#[tauri::command]
pub async fn host_upsert_project(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    project: UpsertProjectInput,
) -> Result<Project, String> {
    let rt = state.bind_app(&app);
    let name = project.name.trim().to_string();
    if name.is_empty() {
        return Err("项目名称不能为空".into());
    }
    let expanded = dirs::expand_tilde(project.path.trim());
    if dirs::is_sensitive_path(&expanded) {
        return Err("禁止登记敏感目录为项目".into());
    }
    if !expanded.is_dir() {
        return Err(format!("项目目录不存在：{}", expanded.display()));
    }
    let id = project
        .id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let existing = rt.store.get_project(&id)?;
    let now = Utc::now().to_rfc3339();
    let rec = Project {
        id,
        name,
        path: dirs::clean_path_str(&expanded),
        description: project.description.unwrap_or_default().trim().to_string(),
        is_favorite: project.is_favorite.unwrap_or(true),
        created_at: existing
            .map(|e| e.created_at)
            .unwrap_or_else(|| now.clone()),
        updated_at: now,
    };
    rt.store.upsert_project(&rec)?;
    Ok(rec)
}

#[tauri::command]
pub async fn host_delete_project(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    id: String,
) -> Result<(), String> {
    state.bind_app(&app).store.delete_project(&id)
}

#[tauri::command]
pub async fn host_find_projects(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    query: String,
    allow_scan_roots: Option<bool>,
) -> Result<Vec<ProjectCandidate>, String> {
    security::find_projects(&state.bind_app(&app).store, &query, allow_scan_roots.unwrap_or(true))
}

#[tauri::command]
pub async fn host_list_model_profiles(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<Vec<ModelProfile>, String> {
    state.bind_app(&app).store.list_model_profiles()
}

#[derive(Deserialize)]
pub struct UpsertModelProfileInput {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub agent_id: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub thinking_level: String,
}

#[tauri::command]
pub async fn host_upsert_model_profile(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    profile: UpsertModelProfileInput,
) -> Result<ModelProfile, String> {
    let rt = state.bind_app(&app);
    let id = profile
        .id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("prof-{}", Uuid::new_v4()));
    let existing = rt.store.get_model_profile(&id)?;
    let now = Utc::now().to_rfc3339();
    let rec = ModelProfile {
        id: id.clone(),
        name: profile.name.trim().to_string(),
        description: profile.description.trim().to_string(),
        agent_id: profile.agent_id.trim().to_string(),
        model: profile.model.trim().to_string(),
        thinking_level: profile.thinking_level.trim().to_string(),
        created_at: existing
            .map(|e| e.created_at)
            .unwrap_or_else(|| now.clone()),
        updated_at: now,
    };
    rt.store.upsert_model_profile(&rec)?;
    Ok(rt.store.get_model_profile(&id)?.unwrap_or(rec))
}

#[tauri::command]
pub async fn host_delete_model_profile(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    id: String,
) -> Result<(), String> {
    state.bind_app(&app).store.delete_model_profile(&id)
}

#[tauri::command]
pub async fn host_list_identities(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<Vec<SubagentIdentity>, String> {
    state.bind_app(&app).store.list_identities()
}

#[derive(Deserialize)]
pub struct UpsertIdentityInput {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub thinking_level: String,
    #[serde(default)]
    pub profiles: Vec<IdentityProfileBinding>,
    #[serde(default)]
    pub permission_policy: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub use_worktree: bool,
    #[serde(default)]
    pub system_prompt: String,
    #[serde(default)]
    pub builtin_tools: Vec<String>,
    #[serde(default)]
    pub custom_mcp_servers: Vec<CustomMcpServer>,
}

#[tauri::command]
pub async fn host_upsert_identity(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    identity: UpsertIdentityInput,
) -> Result<SubagentIdentity, String> {
    let rt = state.bind_app(&app);
    let name = identity.name.trim().to_string();
    if name.is_empty() {
        return Err("子代理身份名称不能为空".into());
    }
    let id = identity
        .id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let existing = rt.store.get_identity(&id)?;
    let mcp_changed = match &existing {
        Some(prev) => {
            serde_json::to_string(&prev.custom_mcp_servers).unwrap_or_default()
                != serde_json::to_string(&identity.custom_mcp_servers).unwrap_or_default()
        }
        None => !identity.custom_mcp_servers.is_empty(),
    };
    if mcp_changed && !identity.custom_mcp_servers.is_empty() {
        for s in &identity.custom_mcp_servers {
            if security::has_unsafe_probe_env(&s.env) {
                return Err(format!("MCP {} 环境变量包含危险键", s.name));
            }
        }
        let summary = identity
            .custom_mcp_servers
            .iter()
            .map(|s| {
                if let Some(cmd) = &s.command {
                    format!("{}: {} {}", s.name, cmd, s.args.join(" "))
                } else {
                    format!("{}: {}", s.name, s.url.as_deref().unwrap_or(""))
                }
            })
            .collect::<Vec<_>>()
            .join("; ");
        let cb = rt.callbacks();
        security::confirm_config_change(
            &rt.store,
            cb.as_deref(),
            &format!("Identity MCP: {name}"),
            &summary,
            &HashMap::new(),
        )
        .await?;
    }
    let now = Utc::now().to_rfc3339();
    let id_clone = id.clone();
    let rec = SubagentIdentity {
        id,
        name,
        description: identity.description.trim().to_string(),
        agent_id: identity.agent_id.filter(|s| !s.trim().is_empty()),
        model: identity.model.trim().to_string(),
        thinking_level: identity.thinking_level.trim().to_string(),
        profiles: identity.profiles,
        permission_policy: if matches!(
            identity.permission_policy.as_str(),
            "ask" | "auto_read" | "allow_all"
        ) {
            identity.permission_policy
        } else {
            "auto_read".into()
        },
        mode: if identity.mode == "write" {
            "write".into()
        } else {
            "read".into()
        },
        use_worktree: identity.use_worktree,
        system_prompt: identity.system_prompt,
        builtin_tools: identity.builtin_tools,
        custom_mcp_servers: identity.custom_mcp_servers,
        created_at: existing
            .map(|e| e.created_at)
            .unwrap_or_else(|| now.clone()),
        updated_at: now,
    };
    rt.store.upsert_identity(&rec)?;
    Ok(rt.store.get_identity(&id_clone)?.unwrap_or(rec))
}

#[tauri::command]
pub async fn host_delete_identity(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    id: String,
) -> Result<(), String> {
    state.bind_app(&app).store.delete_identity(&id)
}

#[tauri::command]
pub async fn host_get_supervisor_config(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<SupervisorLocalConfig, String> {
    state.bind_app(&app).store.config()
}

fn validate_and_normalize_supervisor_config(
    config: &mut SupervisorLocalConfig,
) -> Result<(), String> {
    if !matches!(config.driver_kind.as_str(), "acp_cli" | "builtin_api") {
        return Err("仅支持 acp_cli / builtin_api 驱动".into());
    }
    config.api_timeout_secs = config.api_timeout_secs.map(|s| s.clamp(10, 600));
    config.api_max_steps = config.api_max_steps.map(|s| s.clamp(1, 64));
    if config.driver_kind == "builtin_api" && !config.api_base_url.trim().is_empty() {
        let base = config.api_base_url.trim();
        if !base.starts_with("http://") && !base.starts_with("https://") {
            return Err("模型 API Base URL 必须以 http:// 或 https:// 开头".into());
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn host_set_supervisor_config(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    mut config: SupervisorLocalConfig,
) -> Result<SupervisorLocalConfig, String> {
    let rt = state.bind_app(&app);
    validate_and_normalize_supervisor_config(&mut config)?;
    rt.store.set_config(&config)?;
    rt.store.config()
}

#[tauri::command]
pub async fn host_compare_and_swap_supervisor_config(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    expected_version: u64,
    mut config: SupervisorLocalConfig,
) -> Result<SupervisorConfigCasResult, String> {
    let rt = state.bind_app(&app);
    validate_and_normalize_supervisor_config(&mut config)?;
    rt.store.compare_and_swap_config(expected_version, &config)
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
    if let Some(key) = api_key {
        cfg.api_key = key;
    }
    host_runtime::llm_provider::list_direct_api_models(&cfg).await
}

#[tauri::command]
pub async fn host_list_schedules(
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
pub struct UpsertScheduleInput {
    #[serde(default)]
    pub id: Option<String>,
    pub conversation_id: String,
    pub name: String,
    pub schedule_kind: String,
    #[serde(default)]
    pub interval_secs: Option<i64>,
    #[serde(default)]
    pub cron_expr: Option<String>,
    pub prompt: String,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub max_runs: Option<i64>,
    #[serde(default)]
    pub next_run_at: Option<String>,
}

#[tauri::command]
pub async fn host_upsert_schedule(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    schedule: UpsertScheduleInput,
) -> Result<Schedule, String> {
    let rt = state.bind_app(&app);
    let now = Utc::now();
    let (interval_secs, cron_expr, next_run_at) =
        host_runtime::guardrails::normalize_desktop_schedule(
            schedule.schedule_kind.as_str(),
            schedule.interval_secs,
            schedule.cron_expr.as_deref(),
            schedule.next_run_at.as_deref(),
            now,
        )?;
    let now_iso = now.to_rfc3339();
    let rec = Schedule {
        id: schedule
            .id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| Uuid::new_v4().to_string()),
        conversation_id: schedule.conversation_id,
        name: schedule.name.trim().to_string(),
        schedule_kind: schedule.schedule_kind,
        interval_secs,
        cron_expr,
        prompt: schedule.prompt.trim().to_string(),
        enabled: schedule.enabled.unwrap_or(true),
        max_runs: schedule.max_runs,
        run_count: 0,
        next_run_at,
        last_run_at: None,
        expires_at: None,
        created_at: now_iso.clone(),
        updated_at: now_iso,
    };
    rt.store.upsert_schedule(&rec)?;
    Ok(rec)
}

#[tauri::command]
pub async fn host_delete_schedule(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    id: String,
) -> Result<(), String> {
    state.bind_app(&app).store.delete_schedule(&id)
}

#[tauri::command]
pub async fn host_list_permission_rules(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<Vec<PermissionRule>, String> {
    state.bind_app(&app).store.list_permission_rules()
}

#[tauri::command]
pub async fn host_delete_permission_rule(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    id: String,
) -> Result<(), String> {
    state.bind_app(&app).store.delete_permission_rule(&id)
}

// ---- Local supervisor execution & subagents (ZERO raw cmd/env params!) ----

#[tauri::command]
pub async fn host_supervisor_send_local(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    conversation_id: String,
    client_msg_id: String,
    content: String,
    sender_user_id: String,
    sender_name: String,
    reply_to_id: Option<String>,
    attachment: Option<StagedAttachment>,
    reply_to_preview: Option<QuotedMessagePreview>,
    ai_context: Option<Value>,
) -> Result<Value, String> {
    let parsed_ctx = host_runtime::tools::AiContext::from_json_opt(ai_context.as_ref());
    let brain_run_id = state
        .bind_app(&app)
        .send_local_supervisor_message_with_context(
            &conversation_id,
            &client_msg_id,
            &content,
            &sender_user_id,
            &sender_name,
            reply_to_id,
            attachment,
            reply_to_preview,
            parsed_ctx,
        )?;
    Ok(json!({ "brain_run_id": brain_run_id }))
}

#[tauri::command]
pub async fn host_stage_local_attachment(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    file_name: String,
    mime: String,
    data_base64: String,
) -> Result<StagedAttachment, String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data_base64.trim())
        .map_err(|e| format!("附件 base64 解码失败：{e}"))?;
    state
        .bind_app(&app)
        .stage_local_attachment(&file_name, &mime, &bytes)
}

#[tauri::command]
pub async fn host_read_staged_attachment(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    local_path: String,
) -> Result<String, String> {
    let bytes = state.bind_app(&app).read_staged_attachment(&local_path)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

#[tauri::command]
pub async fn host_supervisor_discard_local(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    client_msg_id: String,
) -> Result<(), String> {
    state
        .bind_app(&app)
        .discard_local_supervisor_message(&client_msg_id)
}

#[tauri::command]
pub async fn host_list_subagents(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    conversation_id: Option<String>,
    limit: Option<usize>,
) -> Result<Vec<SubagentRun>, String> {
    state
        .bind_app(&app)
        .store
        .list_subagent_runs(conversation_id.as_deref(), limit.unwrap_or(80).clamp(1, 200))
}

#[tauri::command]
pub async fn host_get_subagent_detail(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    run_id: String,
) -> Result<Value, String> {
    let rt = state.bind_app(&app);
    let run = rt
        .store
        .get_subagent_run(&run_id)?
        .ok_or_else(|| format!("未找到子代理：{run_id}"))?;
    let turns = rt.store.list_subagent_turns(&run_id, None, 500)?;
    Ok(json!({ "run": run, "turns": turns }))
}

#[tauri::command]
pub async fn host_cancel_brain_run(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    run_id: Option<String>,
    conversation_id: Option<String>,
    cancel_subagents: Option<bool>,
    reason: Option<String>,
) -> Result<Value, String> {
    state.bind_app(&app).engine.cancel_brain_run(
        run_id.as_deref(),
        conversation_id.as_deref(),
        cancel_subagents.unwrap_or(false),
        reason.as_deref(),
    )
}

#[tauri::command]
pub async fn host_cancel_subagent(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    run_id: String,
    reason: Option<String>,
) -> Result<(), String> {
    state
        .bind_app(&app)
        .engine
        .cancel_subagent(&run_id, reason.as_deref())
}

#[tauri::command]
pub async fn host_followup_subagent(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    run_id: String,
    prompt: String,
) -> Result<(), String> {
    state
        .bind_app(&app)
        .engine
        .followup_subagent(&run_id, prompt.trim(), None, None, None)
        .await?;
    Ok(())
}

#[tauri::command]
pub async fn host_list_brain_runs(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    conversation_id: Option<String>,
    limit: Option<usize>,
) -> Result<Vec<Value>, String> {
    let rt = state.bind_app(&app);
    let runs = rt
        .store
        .list_brain_runs(conversation_id.as_deref(), limit.unwrap_or(40).clamp(1, 100))?;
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
pub async fn host_list_pending_replies(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    conversation_id: Option<String>,
) -> Result<Vec<PendingReply>, String> {
    let mut rows = state
        .bind_app(&app)
        .store
        .list_pending_replies(conversation_id.as_deref(), None)?;
    rows.retain(|r| r.status != "synced");
    Ok(rows)
}

#[tauri::command]
pub async fn host_list_pending_approvals(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    conversation_id: Option<String>,
) -> Result<Vec<Value>, String> {
    let rt = state.bind_app(&app);
    let hid = rt.engine.host_id();
    let bot = rt.engine.supervisor_bot_id();
    let rows = rt
        .store
        .list_approvals(conversation_id.as_deref(), true)?;
    Ok(rows
        .iter()
        .map(|a| approval_to_view(a, &hid, bot.as_deref()))
        .collect())
}

#[tauri::command]
pub async fn host_resolve_approval_local(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    approval_id: String,
    decision: String,
    decided_by_name: Option<String>,
) -> Result<Value, String> {
    state
        .bind_app(&app)
        .resolve_approval_local(&approval_id, &decision, decided_by_name)
        .await
}

#[tauri::command]
pub async fn host_merge_worktree(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    run_id: String,
) -> Result<Value, String> {
    let run = state
        .bind_app(&app)
        .store
        .get_subagent_run(&run_id)?
        .ok_or_else(|| "未找到子代理运行记录".to_string())?;
    if matches!(
        run.status.as_str(),
        "pending" | "queued" | "running" | "waiting_approval"
    ) {
        return Ok(json!({ "ok": false, "message": "子代理仍在运行中，请等待结束或取消后再合回" }));
    }
    let branch = run
        .worktree_branch
        .as_deref()
        .ok_or_else(|| "该子代理未使用 worktree 分支".to_string())?;
    match worktree::merge_worktree_checked(
        Path::new(&run.cwd),
        run.worktree_path.as_deref().map(Path::new),
        branch,
    ) {
        Ok(msg) => Ok(json!({ "ok": true, "message": if msg.trim().is_empty() { format!("已合并分支 {branch}") } else { msg } })),
        Err(err) => Ok(json!({ "ok": false, "message": err })),
    }
}

#[tauri::command]
pub async fn host_cleanup_worktree(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    run_id: String,
) -> Result<(), String> {
    let rt = state.bind_app(&app);
    let mut run = rt
        .store
        .get_subagent_run(&run_id)?
        .ok_or_else(|| "未找到子代理运行记录".to_string())?;
    if matches!(
        run.status.as_str(),
        "pending" | "queued" | "running" | "waiting_approval"
    ) {
        return Err("子代理仍在运行中，禁止清理其 worktree".into());
    }
    if let Some(wt) = run.worktree_path.take() {
        worktree::remove_worktree(Path::new(&run.cwd), Path::new(&wt))?;
        run.updated_at = Utc::now().to_rfc3339();
        let _ = rt.store.upsert_subagent_run(&run);
    }
    Ok(())
}

// ---- Desktop-only direct Agent tab ----

#[tauri::command]
pub async fn host_list_direct_sessions(
    app: AppHandle,
    state: State<'_, AcpHostState>,
) -> Result<Vec<DirectSession>, String> {
    state.bind_app(&app).store.list_direct_sessions()
}

#[tauri::command]
pub async fn host_create_direct_session(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    agent_id: String,
    cwd: String,
    title: Option<String>,
    model: Option<String>,
    thinking_level: Option<String>,
    permission_policy: Option<String>,
) -> Result<DirectSession, String> {
    let rt = state.bind_app(&app);
    let agent = rt
        .store
        .get_agent(&agent_id)?
        .ok_or_else(|| format!("未找到本地 Agent：{agent_id}"))?;
    let expanded = dirs::expand_tilde(cwd.trim());
    if !expanded.is_dir() {
        return Err(format!("工作目录不存在：{}", expanded.display()));
    }
    let clean = dirs::clean_path_str(&expanded);
    let now = Utc::now().to_rfc3339();
    let sess = DirectSession {
        id: Uuid::new_v4().to_string(),
        agent_id: agent.id,
        cwd: clean,
        title: title
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                expanded
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("新会话")
                    .to_string()
            }),
        selected_model: model
            .filter(|s| !s.trim().is_empty())
            .or(agent.default_model)
            .unwrap_or_default(),
        thinking_level: thinking_level.unwrap_or_default(),
        permission_policy: permission_policy
            .filter(|p| matches!(p.as_str(), "ask" | "auto_read" | "allow_all"))
            .unwrap_or_else(|| "auto_read".into()),
        acp_session_key: None,
        running: false,
        diff: Value::Array(Vec::new()),
        created_at: now.clone(),
        updated_at: now,
    };
    rt.store.upsert_direct_session(&sess)?;
    Ok(sess)
}

#[tauri::command]
pub async fn host_delete_direct_session(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    session_id: String,
) -> Result<(), String> {
    let rt = state.bind_app(&app);
    rt.engine.cancel_direct_prompt(&session_id);
    rt.store.delete_direct_session(&session_id)
}

#[tauri::command]
pub async fn host_get_direct_turns(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    session_id: String,
) -> Result<Vec<DirectTurn>, String> {
    state.bind_app(&app).store.list_direct_turns(&session_id)
}

#[tauri::command]
pub async fn host_direct_prompt_start(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    session_id: String,
    text: String,
    model: Option<String>,
    thinking_level: Option<String>,
    permission_policy: Option<String>,
) -> Result<DirectTurn, String> {
    state.bind_app(&app).engine.start_direct_prompt(
        &session_id,
        &text,
        model,
        thinking_level,
        permission_policy,
    )
}

#[tauri::command]
pub async fn host_direct_prompt_cancel(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    session_id: String,
) -> Result<(), String> {
    state
        .bind_app(&app)
        .engine
        .cancel_direct_prompt(&session_id);
    Ok(())
}

#[tauri::command]
pub async fn host_direct_permission_reply(
    app: AppHandle,
    state: State<'_, AcpHostState>,
    req_id: String,
    option_id: String,
) -> Result<(), String> {
    state
        .bind_app(&app)
        .engine
        .reply_direct_permission(&req_id, &option_id);
    Ok(())
}
