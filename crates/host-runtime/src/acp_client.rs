use super::adapters;
use super::command;
use super::dirs::expand_tilde;
use super::job_object::{PidRegistry, ProcessJobGuard};
use super::mcp_bridge::BlockedToolTracker;
use super::permission::{self, PermissionCache};
use super::pi_rpc_client;
use super::stream_buf::StreamCoalescer;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use uuid::Uuid;

struct ProcessTracker {
    job: Option<Arc<ProcessJobGuard>>,
    pids: Option<Arc<Mutex<PidRegistry>>>,
}

static PROCESS_TRACKER: OnceLock<Mutex<ProcessTracker>> = OnceLock::new();

fn tracker() -> &'static Mutex<ProcessTracker> {
    PROCESS_TRACKER.get_or_init(|| {
        Mutex::new(ProcessTracker {
            job: ProcessJobGuard::new().ok().map(Arc::new),
            pids: None,
        })
    })
}

/// 由 `HostRuntime` 在启动时注入统一的 Windows Job Object 与 `PidRegistry`。
pub fn install_process_tracker(
    job: Arc<ProcessJobGuard>,
    pids: Arc<Mutex<PidRegistry>>,
) {
    if let Ok(mut g) = tracker().lock() {
        g.job = Some(job);
        g.pids = Some(pids);
    }
}

pub fn track_child_pid(pid: Option<u32>) {
    let Some(pid) = pid else { return };
    if let Ok(g) = tracker().lock() {
        if let Some(ref job) = g.job {
            let _ = job.assign_pid(pid);
        }
        if let Some(ref reg) = g.pids {
            if let Ok(mut r) = reg.lock() {
                let _ = r.register(pid);
            }
        }
    }
}

pub fn untrack_child_pid(pid: Option<u32>) {
    let Some(pid) = pid else { return };
    if let Ok(g) = tracker().lock() {
        if let Some(ref reg) = g.pids {
            if let Ok(mut r) = reg.lock() {
                let _ = r.unregister(pid);
            }
        }
    }
}

pub type PendingPerms = Arc<Mutex<HashMap<String, oneshot::Sender<String>>>>;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProbedModels {
    pub default_model: Option<String>,
    pub model_options: Vec<String>,
    #[serde(default)]
    pub default_thinking: Option<String>,
    #[serde(default)]
    pub thinking_options: Vec<String>,
    #[serde(default)]
    pub model_thinking_options: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AttachmentPayload {
    pub file_name: String,
    pub mime: String,
    pub data_base64: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AgentConfig {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub preset: String,
    pub cmd: String,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PromptStartMsg {
    pub session_id: String,
    #[serde(default)]
    pub run_id: Option<Uuid>,
    pub acp_session_key: Option<String>,
    pub cwd: String,
    pub agent: AgentConfig,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub thinking_level: String,
    #[serde(default)]
    pub permission_policy: String,
    pub text: String,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub attachments: Vec<AttachmentPayload>,
    #[serde(default)]
    pub supervisor_mode: bool,
    #[serde(default)]
    pub isolate_default_customizations: bool,
    #[serde(default)]
    pub wakeup_id: Option<String>,
    #[serde(default)]
    pub wakeup_token: Option<String>,
    #[serde(default)]
    pub server_http_url: Option<String>,
    #[serde(default)]
    pub worker_progress_token: Option<String>,
    #[serde(default)]
    pub use_worktree: bool,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub base_branch: Option<String>,
    #[serde(default)]
    pub mcp_servers: Vec<Value>,
    #[serde(default)]
    pub allowed_mcp_prefix: Option<String>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    /// 子代理读写模式（`"read"` | `"write"`），用于协议级下发 ACP `mode` 与只读写操作拦截。
    #[serde(default)]
    pub subagent_mode: Option<String>,
}

struct ManagedTerminal {
    command: String,
    output: Arc<Mutex<String>>,
    exit_rx: watch::Receiver<Option<i32>>,
    kill_tx: Option<oneshot::Sender<()>>,
    done_tx: watch::Sender<bool>,
}

struct Driver<W> {
    session_id: String,
    cwd: PathBuf,
    policy: String,
    writer: W,
    rx: mpsc::UnboundedReceiver<Option<Value>>,
    outbound_tx: mpsc::UnboundedSender<Value>,
    outbound_rx: mpsc::UnboundedReceiver<Value>,
    next_id: u64,
    suppress_chunks: bool,
    startup_text: Option<String>,
    stream: StreamCoalescer,
    plan_run_key: String,
    tool_starts: HashMap<String, Instant>,
    tool_titles: HashMap<String, String>,
    tool_terminals: Arc<Mutex<HashMap<String, String>>>,
    last_activity: (String, String),
    sink: mpsc::Sender<Value>,
    pending_perms: PendingPerms,
    perm_cache: Arc<Mutex<PermissionCache>>,
    cancel: watch::Receiver<bool>,
    terminals: HashMap<String, ManagedTerminal>,
    supervisor_mode: bool,
    read_only_subagent: bool,
    allowed_mcp_prefix: String,
    allowed_global_mcp_prefixes: Vec<String>,
    blocked_guard: BlockedToolTracker,
    turn_text: String,
    policy_violation: Option<String>,
    latest_config_options: Option<Value>,
}

pub async fn run_prompt_task(
    mut msg: PromptStartMsg,
    sink: mpsc::Sender<Value>,
    pending_perms: PendingPerms,
    perm_cache: Arc<Mutex<PermissionCache>>,
    cancel: watch::Receiver<bool>,
) {
    let turn_started = Instant::now();
    let mut dir = if msg.supervisor_mode {
        let path = super::host_data_dir().join("supervisor-empty");
        let _ = std::fs::create_dir_all(&path);
        path
    } else {
        expand_tilde(&msg.cwd)
    };
    if msg.use_worktree && !msg.supervisor_mode {
        if let (Some(task_id), Some(repo_cwd)) = (msg.task_id.as_deref(), Some(dir.as_path())) {
            match super::worktree::ensure_worktree(repo_cwd, task_id, msg.base_branch.as_deref()) {
                Ok(info) => {
                    dir = info.path;
                    msg.cwd = dir.to_string_lossy().into_owned();
                }
                Err(error) => {
                    emit_done(
                        &sink,
                        &msg,
                        None,
                        &dir,
                        Some(error),
                        json!([]),
                        turn_started,
                    )
                    .await;
                    return;
                }
            }
        }
    }
    if !dir.is_dir() {
        emit_done(
            &sink,
            &msg,
            None,
            &dir,
            Some(format!("工作目录不存在：{}", dir.display())),
            json!([]),
            turn_started,
        )
        .await;
        return;
    }

    let (prog, args) = match command::split_cmdline(&msg.agent.cmd) {
        Ok(x) => x,
        Err(e) => {
            emit_done(&sink, &msg, None, &dir, Some(e), json!([]), turn_started).await;
            return;
        }
    };

    let is_pi = pi_rpc_client::is_pi_rpc_invocation(&msg.agent.preset, &prog, &args);
    let (mut launch_args, gate_token) = if is_pi {
        match pi_rpc_client::prepare_launch_args(&args, &msg, &super::host_data_dir()) {
            Ok(x) => x,
            Err(err_msg) => {
                emit_done(
                    &sink,
                    &msg,
                    None,
                    &dir,
                    Some(err_msg),
                    json!([]),
                    turn_started,
                )
                .await;
                return;
            }
        }
    } else {
        (args.clone(), None)
    };

    if msg.supervisor_mode
        && msg.isolate_default_customizations
        && (msg.agent.preset.eq_ignore_ascii_case("antigravity")
            || (prog.eq_ignore_ascii_case("agy")
                && args.iter().any(|arg| arg.eq_ignore_ascii_case("acp"))))
        && !launch_args
            .iter()
            .any(|arg| arg == "--include-default-customizations=false")
    {
        launch_args.push("--include-default-customizations=false".to_string());
    }
    let mut cmd = match prepare_agent_command(&msg, &prog, &launch_args, &sink, &cancel).await {
        Ok(c) => c,
        Err(err_msg) => {
            emit_done(
                &sink,
                &msg,
                None,
                &dir,
                Some(err_msg),
                json!([]),
                turn_started,
            )
            .await;
            return;
        }
    };
    cmd.current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command::configure_child_group(&mut cmd);
    for (k, v) in &msg.agent.env {
        cmd.env(k, v);
    }
    if let Some(ref tok) = gate_token {
        cmd.env("CHAT_PI_GATE_TOKEN", tok);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            emit_done(
                &sink,
                &msg,
                None,
                &dir,
                Some(format!("启动 Agent 进程失败：{e}")),
                json!([]),
                turn_started,
            )
            .await;
            return;
        }
    };

    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr_tail = Arc::new(Mutex::new(String::new()));
    if let Some(mut se) = child.stderr.take() {
        let tail = stderr_tail.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut buf = [0u8; 1024];
            loop {
                match se.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut g = tail.lock().unwrap();
                        if g.len() < 2048 {
                            g.push_str(&String::from_utf8_lossy(&buf[..n]));
                        }
                    }
                }
            }
        });
    }

    let child_pid = child.id();
    track_child_pid(child_pid);
    let upload_dir = session_upload_dir(&msg);
    let res = {
        let drive_fut = async {
            if is_pi {
                pi_rpc_client::drive_stdio(
                    stdout,
                    stdin,
                    &msg,
                    &dir,
                    sink.clone(),
                    pending_perms,
                    perm_cache,
                    cancel,
                    gate_token.as_deref(),
                )
                .await
            } else {
                drive_stdio(
                    stdout,
                    stdin,
                    &msg,
                    &dir,
                    sink.clone(),
                    pending_perms,
                    perm_cache,
                    cancel,
                )
                .await
            }
        };
        tokio::pin!(drive_fut);
        tokio::select! {
            r = &mut drive_fut => r,
            exit_res = child.wait() => {
                match tokio::time::timeout(Duration::from_secs(2), &mut drive_fut).await {
                    Ok(r) => r,
                    Err(_) => {
                        let code_desc = match exit_res {
                            Ok(st) => st
                                .code()
                                .map(|c| format!("exit {c}"))
                                .unwrap_or_else(|| "信号终止".to_string()),
                            Err(e) => format!("{e}"),
                        };
                        Err(format!("Agent 进程已提前退出（{code_desc}）"))
                    }
                }
            }
        }
    };

    if is_pi {
        let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
    }
    command::kill_child_tree(&mut child).await;
    if child.id().is_none() {
        if let Some(pid) = child_pid {
            command::kill_pid_tree(pid).await;
        }
    }
    untrack_child_pid(child_pid);
    if let Some(udir) = upload_dir {
        let _ = std::fs::remove_dir_all(udir);
    }
    match res {
        Ok(acp_key) => {
            let diffs = command::collect_git_diffs(&dir).await;
            if diffs.as_array().is_some_and(|a| !a.is_empty()) {
                let _ = sink
                    .send(json!({
                        "type": "session_update",
                        "session_id": msg.session_id,
                        "kind": "diffs",
                        "diffs": diffs,
                    }))
                    .await;
            }
            emit_done(
                &sink,
                &msg,
                acp_key.as_deref(),
                &dir,
                None,
                diffs,
                turn_started,
            )
            .await;
        }
        Err(e) => {
            let extra = stderr_tail.lock().unwrap().trim().to_string();
            let err_msg = if extra.is_empty() {
                e
            } else {
                format!("{e} ({})", extra.chars().take(240).collect::<String>())
            };
            emit_done(
                &sink,
                &msg,
                None,
                &dir,
                Some(err_msg),
                json!([]),
                turn_started,
            )
            .await;
        }
    }
}

pub(super) async fn ask_user_permission_via_sink(
    sink: &mpsc::Sender<Value>,
    pending_perms: &PendingPerms,
    cancel: &watch::Receiver<bool>,
    session_id: &str,
    cwd: &Path,
    policy: &str,
    tool_kind: &str,
    cmd: &str,
    reason: &str,
) -> String {
    if policy == "allow_all" {
        return "allow_once".to_string();
    }
    let req_id = Uuid::new_v4().to_string();
    let (tx, mut rx) = oneshot::channel::<String>();
    pending_perms.lock().unwrap().insert(req_id.clone(), tx);

    let _ = sink
        .send(json!({
            "type": "session_update",
            "session_id": session_id,
            "kind": "permission_request",
            "req_id": req_id,
            "tool_kind": tool_kind,
            "command": cmd,
            "cwd": cwd.to_string_lossy(),
            "reason": reason,
        }))
        .await;

    let mut cancel_rx = cancel.clone();
    loop {
        if *cancel_rx.borrow() {
            pending_perms.lock().unwrap().remove(&req_id);
            return "reject_once".to_string();
        }
        tokio::select! {
            biased;
            res = cancel_rx.changed() => {
                if res.is_err() || *cancel_rx.borrow() {
                    pending_perms.lock().unwrap().remove(&req_id);
                    return "reject_once".to_string();
                }
            }
            res = &mut rx => {
                pending_perms.lock().unwrap().remove(&req_id);
                return res.unwrap_or_else(|_| "reject_once".to_string());
            }
        }
    }
}

async fn emit_install_plan(
    sink: &mpsc::Sender<Value>,
    session_id: &str,
    run_key: &str,
    label: &str,
    state: &str,
) {
    let _ = sink
        .send(json!({
            "type": "session_update",
            "session_id": session_id,
            "kind": "plan",
            "run_key": run_key,
            "steps": [{ "label": label, "state": state }],
        }))
        .await;
}

async fn emit_agent_status(sink: &mpsc::Sender<Value>, agent_id: Option<&str>, status: &str) {
    let Some(aid) = agent_id.filter(|s| !s.is_empty()) else {
        return;
    };
    let _ = sink
        .send(json!({
            "type": "agent_status",
            "agent_id": aid,
            "status": status,
        }))
        .await;
}

pub(super) async fn emit_agent_models(
    sink: &mpsc::Sender<Value>,
    agent_id: Option<&str>,
    session_id: Option<&str>,
    models: &ProbedModels,
) {
    if models.model_options.is_empty() {
        return;
    }
    let Some(aid) = agent_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let _ = sink
        .send(json!({
            "type": "agent_models",
            "agent_id": aid,
            "session_id": session_id.filter(|s| !s.is_empty()),
            "default_model": models.default_model,
            "model_options": models.model_options,
            "default_thinking": models.default_thinking,
            "thinking_options": models.thinking_options,
            "model_thinking_options": models.model_thinking_options,
        }))
        .await;
}

fn is_thinking_config_option(o: &Value) -> bool {
    o["category"].as_str() == Some("thought_level")
        || matches!(
            o["id"].as_str(),
            Some("reasoning_effort" | "thinking_level" | "thought_level" | "effort")
        )
}

pub fn extract_acp_thinking_options(config_opts: &Value) -> (bool, Option<String>, Vec<String>) {
    let Some(opt) = config_opts
        .as_array()
        .and_then(|arr| arr.iter().find(|o| is_thinking_config_option(o)))
    else {
        return (false, None, Vec::new());
    };
    let mut options = collect_config_option_values(&opt["options"]);
    let cur = opt["currentValue"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(ref c) = cur {
        if !options.iter().any(|x| x == c) {
            options.insert(0, c.clone());
        }
    }
    let default_thinking = cur.or_else(|| options.first().cloned());
    (true, default_thinking, options)
}

pub fn extract_acp_model_catalog(session_res: &Value) -> ProbedModels {
    let (has_thought_cfg, default_thinking, thinking_options) =
        extract_acp_thinking_options(&session_res["configOptions"]);

    if let Some(arr) = session_res["configOptions"].as_array() {
        if let Some(opt) = arr
            .iter()
            .find(|o| o["category"].as_str() == Some("model") || o["id"].as_str() == Some("model"))
        {
            let mut options = collect_config_option_values(&opt["options"]);
            let cur = opt["currentValue"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if let Some(ref c) = cur {
                if !options.iter().any(|x| x == c) {
                    options.insert(0, c.clone());
                }
            }
            if !options.is_empty() {
                let default_model = cur.or_else(|| options.first().cloned());
                let mut model_thinking_options = BTreeMap::new();
                if has_thought_cfg || !thinking_options.is_empty() {
                    if let Some(ref m) = default_model {
                        model_thinking_options.insert(m.clone(), thinking_options.clone());
                    }
                }
                return ProbedModels {
                    default_model,
                    model_options: options,
                    default_thinking,
                    thinking_options,
                    model_thinking_options,
                };
            }
        }
    }

    let mut legacy_opts = Vec::new();
    if let Some(arr) = session_res
        .pointer("/models/availableModels")
        .and_then(Value::as_array)
    {
        for item in arr {
            if let Some(m) = item["modelId"]
                .as_str()
                .or_else(|| item["id"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !legacy_opts.iter().any(|x| x == m) {
                    legacy_opts.push(m.to_string());
                }
            }
        }
    }
    let cur = session_res
        .pointer("/models/currentModelId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(ref c) = cur {
        if !legacy_opts.iter().any(|x| x == c) {
            legacy_opts.insert(0, c.clone());
        }
    }
    let default_model = if legacy_opts.is_empty() {
        None
    } else {
        cur.or_else(|| legacy_opts.first().cloned())
    };
    let mut model_thinking_options = BTreeMap::new();
    if has_thought_cfg || !thinking_options.is_empty() {
        if let Some(ref m) = default_model {
            model_thinking_options.insert(m.clone(), thinking_options.clone());
        }
    }
    ProbedModels {
        default_model,
        model_options: legacy_opts,
        default_thinking,
        thinking_options,
        model_thinking_options,
    }
}

fn collect_config_option_values(raw: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(arr) = raw.as_array() else {
        return out;
    };
    for item in arr {
        if let Some(v) = item["value"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !out.iter().any(|x| x == v) {
                out.push(v.to_string());
            }
        } else if let Some(sub) = item["options"].as_array() {
            for sub_item in sub {
                if let Some(v) = sub_item["value"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if !out.iter().any(|x| x == v) {
                        out.push(v.to_string());
                    }
                }
            }
        }
    }
    out
}

fn collect_config_option_pairs(raw: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(arr) = raw.as_array() else {
        return out;
    };
    for item in arr {
        if let Some(v) = item["value"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let name = item["name"].as_str().unwrap_or("").trim().to_string();
            out.push((v.to_string(), name));
        } else if let Some(sub) = item["options"].as_array() {
            for sub_item in sub {
                if let Some(v) = sub_item["value"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let name = sub_item["name"].as_str().unwrap_or("").trim().to_string();
                    out.push((v.to_string(), name));
                }
            }
        }
    }
    out
}

pub fn probe_scratch_dir() -> PathBuf {
    let dir = super::host_data_dir().join("probe-cwd");
    let _ = std::fs::create_dir_all(&dir);
    restrict_dir_owner(&dir);
    dir
}

pub async fn probe_models(
    preset: &str,
    cmd_str: &str,
    env: &HashMap<String, String>,
    cwd: Option<&str>,
    timeout: Duration,
) -> Result<ProbedModels, String> {
    let (prog, args) = command::split_cmdline(cmd_str)?;
    let path_env = command::effective_path_env();
    let pathext = command::default_pathext_env();
    let data_dir = super::host_data_dir();
    let Some(bin_path) = adapters::resolve_agent_program_in(&data_dir, &prog, &path_env, &pathext)
    else {
        return Err(format!("未检测到可执行文件：{prog}"));
    };

    let is_pi = pi_rpc_client::is_pi_rpc_invocation(preset, &prog, &args);
    let launch_args = if is_pi {
        pi_rpc_client::prepare_probe_args(&args)
    } else {
        args
    };

    let probe_dir = cwd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(expand_tilde)
        .filter(|p| p.is_dir() && !super::dirs::is_sensitive_path(p))
        .unwrap_or_else(probe_scratch_dir);

    let mut cmd = command::prepare_resolved(&bin_path, &launch_args, &path_env);
    cmd.current_dir(&probe_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command::configure_child_group(&mut cmd);
    for (k, v) in env {
        cmd.env(k, v);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 Agent 探测进程失败：{e}"))?;
    let probe_pid = child.id();
    track_child_pid(probe_pid);
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();

    let res = tokio::time::timeout(timeout, async {
        if is_pi {
            pi_rpc_client::probe_stdio(stdout, stdin).await
        } else {
            probe_acp_stdio(stdout, stdin, &probe_dir).await
        }
    })
    .await;

    command::kill_child_tree(&mut child).await;
    untrack_child_pid(probe_pid);
    match res {
        Ok(inner) => inner,
        Err(_) => Err("探测 Agent 模型列表超时".into()),
    }
}

pub(crate) async fn probe_acp_stdio<R, W>(
    reader: R,
    writer: W,
    dir: &Path,
) -> Result<ProbedModels, String>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send,
{
    let (tx, rx) = mpsc::unbounded_channel::<Option<Value>>();
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&line) {
                        if tx.send(Some(v)).is_err() {
                            return;
                        }
                    }
                }
                _ => {
                    let _ = tx.send(None);
                    return;
                }
            }
        }
    });

    let (dummy_sink, _dummy_rx) = mpsc::channel::<Value>(4);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (outbound_tx, outbound_rx) = mpsc::unbounded_channel::<Value>();
    let mut drv = Driver {
        session_id: String::new(),
        cwd: dir.to_path_buf(),
        policy: "ask".to_string(),
        writer,
        rx,
        outbound_tx,
        outbound_rx,
        next_id: 1,
        suppress_chunks: true,
        startup_text: None,
        stream: StreamCoalescer::new(),
        plan_run_key: String::new(),
        tool_starts: HashMap::new(),
        tool_titles: HashMap::new(),
        tool_terminals: Arc::new(Mutex::new(HashMap::new())),
        last_activity: (String::new(), String::new()),
        sink: dummy_sink,
        pending_perms: Arc::new(Mutex::new(HashMap::new())),
        perm_cache: Arc::new(Mutex::new(PermissionCache::default())),
        cancel: cancel_rx,
        terminals: HashMap::new(),
        supervisor_mode: false,
        read_only_subagent: false,
        allowed_mcp_prefix: "chat-supervisor".to_string(),
        allowed_global_mcp_prefixes: Vec::new(),
        blocked_guard: BlockedToolTracker::new(5),
        turn_text: String::new(),
        policy_violation: None,
        latest_config_options: None,
    };

    let init = drv
        .call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": { "readTextFile": true, "writeTextFile": true },
                    "terminal": true
                }
            }),
        )
        .await?;
    let caps = init
        .get("agentCapabilities")
        .cloned()
        .unwrap_or(Value::Null);
    let new_res = drv
        .call("session/new", json!({ "cwd": dir, "mcpServers": [] }))
        .await?;
    let mut catalog = extract_acp_model_catalog(&new_res);

    if let Some(sid) = new_res["sessionId"].as_str().filter(|s| !s.is_empty()) {
        // 若 Agent 在 session/new 中暴露了 thought_level 配置项，逐模型探测各自的真实思考档位。
        let model_cfg_id = new_res["configOptions"]
            .as_array()
            .and_then(|arr| {
                arr.iter().find(|o| {
                    o["category"].as_str() == Some("model") || o["id"].as_str() == Some("model")
                })
            })
            .and_then(|o| o["id"].as_str())
            .map(str::to_string);
        let has_thought_cfg = new_res["configOptions"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(is_thinking_config_option));

        if has_thought_cfg {
            if let Some(ref cfg_id) = model_cfg_id {
                let probe_start = Instant::now();
                let mut consecutive_errors = 0usize;
                for m in catalog.model_options.iter().take(24) {
                    if catalog.default_model.as_deref() == Some(m.as_str()) {
                        continue;
                    }
                    if probe_start.elapsed() >= Duration::from_secs(6) {
                        break;
                    }
                    drv.latest_config_options = None;
                    let set_res = tokio::time::timeout(
                        Duration::from_millis(1200),
                        drv.call(
                            "session/set_config_option",
                            json!({
                                "sessionId": sid,
                                "configId": cfg_id,
                                "value": m,
                            }),
                        ),
                    )
                    .await;
                    match set_res {
                        Ok(Ok(val)) => {
                            consecutive_errors = 0;
                            let opts_val = val
                                .get("configOptions")
                                .filter(|v| v.is_array())
                                .cloned()
                                .or_else(|| drv.latest_config_options.take());
                            if let Some(ref opts_arr) = opts_val {
                                let (_has_t, _def_t, t_opts) =
                                    extract_acp_thinking_options(opts_arr);
                                catalog
                                    .model_thinking_options
                                    .insert(m.clone(), t_opts);
                            }
                        }
                        _ => {
                            consecutive_errors += 1;
                            if consecutive_errors >= 2 {
                                break;
                            }
                        }
                    }
                }
            }
        }

        let cleanup_method = if caps
            .pointer("/sessionCapabilities/delete")
            .is_some_and(|v| !v.is_null() && *v != json!(false))
        {
            Some("session/delete")
        } else if caps
            .pointer("/sessionCapabilities/close")
            .is_some_and(|v| !v.is_null() && *v != json!(false))
        {
            Some("session/close")
        } else {
            None
        };
        if let Some(m) = cleanup_method {
            let _ = tokio::time::timeout(
                Duration::from_millis(500),
                drv.call(m, json!({ "sessionId": sid })),
            )
            .await;
        }
    }

    Ok(catalog)
}

async fn prepare_agent_command(
    msg: &PromptStartMsg,
    prog: &str,
    args: &[String],
    sink: &mpsc::Sender<Value>,
    cancel: &watch::Receiver<bool>,
) -> Result<tokio::process::Command, String> {
    let path_env = command::effective_path_env();
    let pathext = command::default_pathext_env();
    let data_dir = super::host_data_dir();

    if let Some(bin_path) = adapters::resolve_agent_program_in(&data_dir, prog, &path_env, &pathext)
    {
        return Ok(command::prepare_resolved(&bin_path, args, &path_env));
    }

    let Some(spec) = adapters::lookup_npm_adapter(prog) else {
        return Ok(command::prepare(prog, args));
    };

    let install_key = format!("install-{}", Uuid::new_v4());
    emit_install_plan(
        sink,
        &msg.session_id,
        &install_key,
        &format!(
            "未检测到本地 {}，正在通过 npm 自动安装 {}…",
            spec.bin, spec.package
        ),
        "active",
    )
    .await;
    let _ = sink
        .send(json!({
            "type": "session_update",
            "session_id": msg.session_id,
            "kind": "rpc_log",
            "entry": {
                "dir": "sys",
                "method": "adapter/install",
                "summary": format!("npm install {}", spec.package),
            },
        }))
        .await;
    emit_agent_status(sink, msg.agent.id.as_deref(), "installing").await;

    let mut install_cancel = cancel.clone();
    match adapters::ensure_npm_adapter(spec, &data_dir, Some(&mut install_cancel)).await {
        Ok(bin_path) => {
            emit_install_plan(
                sink,
                &msg.session_id,
                &install_key,
                &format!("已通过 npm 自动安装 {}", spec.package),
                "done",
            )
            .await;
            emit_agent_status(sink, msg.agent.id.as_deref(), "online").await;
            Ok(command::prepare_resolved(&bin_path, args, &path_env))
        }
        Err(err_msg) => {
            emit_install_plan(
                sink,
                &msg.session_id,
                &install_key,
                &format!("自动安装 {} 失败", spec.package),
                "pending",
            )
            .await;
            emit_agent_status(sink, msg.agent.id.as_deref(), "standby").await;
            Err(err_msg)
        }
    }
}

async fn emit_done(
    sink: &mpsc::Sender<Value>,
    msg: &PromptStartMsg,
    acp_session_key: Option<&str>,
    dir: &Path,
    error: Option<String>,
    diffs: Value,
    started: Instant,
) {
    let (branch, branches) = if dir.is_dir() {
        command::git_info(dir).await
    } else {
        (String::new(), Vec::new())
    };
    let _ = sink
        .send(json!({
            "type": "session_update",
            "session_id": msg.session_id,
            "kind": "prompt_done",
            "acp_session_key": acp_session_key,
            "branch": branch,
            "branches": branches,
            "error": error,
            "diffs": diffs,
            "handover_facts": handover_facts(dir, acp_session_key, msg, started),
        }))
        .await;
}

fn handover_facts(
    dir: &Path,
    session_key: Option<&str>,
    msg: &PromptStartMsg,
    started: Instant,
) -> Value {
    let branch = std::process::Command::new("git")
        .args(["-C", &dir.to_string_lossy(), "branch", "--show-current"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let commit = std::process::Command::new("git")
        .args(["-C", &dir.to_string_lossy(), "rev-parse", "HEAD"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    json!({"branch":branch,"commit":commit,"changed_files":[],"diffstat":[],"commands":[],"duration_ms":started.elapsed().as_millis() as u64,"resume_state":if session_key.is_some(){"resumed"}else{"new"},"worktree_path":dir,"worktree_branch":if msg.use_worktree {branch.clone()} else {String::new()}})
}

pub(crate) async fn drive_stdio<R, W>(
    reader: R,
    writer: W,
    msg: &PromptStartMsg,
    dir: &Path,
    sink: mpsc::Sender<Value>,
    pending_perms: PendingPerms,
    perm_cache: Arc<Mutex<PermissionCache>>,
    cancel: watch::Receiver<bool>,
) -> Result<Option<String>, String>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send,
{
    let (tx, rx) = mpsc::unbounded_channel::<Option<Value>>();
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&line) {
                        if tx.send(Some(v)).is_err() {
                            return;
                        }
                    }
                }
                _ => {
                    let _ = tx.send(None);
                    return;
                }
            }
        }
    });

    let (outbound_tx, outbound_rx) = mpsc::unbounded_channel::<Value>();
    let mut drv = Driver {
        session_id: msg.session_id.clone(),
        cwd: dir.to_path_buf(),
        policy: if msg.permission_policy.is_empty() {
            "auto_read".to_string()
        } else {
            msg.permission_policy.clone()
        },
        writer,
        rx,
        outbound_tx,
        outbound_rx,
        next_id: 1,
        suppress_chunks: true,
        startup_text: None,
        stream: StreamCoalescer::new(),
        plan_run_key: Uuid::new_v4().to_string(),
        tool_starts: HashMap::new(),
        tool_titles: HashMap::new(),
        tool_terminals: Arc::new(Mutex::new(HashMap::new())),
        last_activity: (String::new(), String::new()),
        sink,
        pending_perms,
        perm_cache,
        cancel,
        terminals: HashMap::new(),
        supervisor_mode: msg.supervisor_mode,
        read_only_subagent: permission::is_read_only_subagent_mode(
            msg.supervisor_mode,
            msg.subagent_mode.as_deref(),
        ),
        allowed_mcp_prefix: msg
            .allowed_mcp_prefix
            .clone()
            .unwrap_or_else(|| "chat-supervisor".into()),
        allowed_global_mcp_prefixes: Vec::new(),
        blocked_guard: BlockedToolTracker::new(5),
        turn_text: String::new(),
        policy_violation: None,
        latest_config_options: None,
    };

    let init = drv
        .call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": { "readTextFile": !msg.supervisor_mode, "writeTextFile": !msg.supervisor_mode },
                    "terminal": !msg.supervisor_mode
                }
            }),
        )
        .await?;
    drv.log_rpc("out", "initialize", "ACP v1 handshake").await;

    let caps = init
        .get("agentCapabilities")
        .cloned()
        .unwrap_or(Value::Null);
    let image_ok = caps
        .pointer("/promptCapabilities/image")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut resumed: Option<(String, Value)> = None;

    if !msg.supervisor_mode {
        if let Some(prev) = msg.acp_session_key.as_deref().filter(|s| !s.is_empty()) {
            let resume_params =
                json!({ "sessionId": prev, "cwd": dir, "mcpServers": msg.mcp_servers.clone() });
            if caps
                .pointer("/sessionCapabilities/resume")
                .is_some_and(|v| !v.is_null() && *v != json!(false))
            {
                if let Ok(r) = drv.call("session/resume", resume_params.clone()).await {
                    let sid = r["sessionId"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| prev.to_string());
                    resumed = Some((sid, r));
                }
            } else if caps.get("loadSession").and_then(Value::as_bool) == Some(true) {
                if let Ok(r) = drv.call("session/load", resume_params).await {
                    let sid = r["sessionId"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| prev.to_string());
                    resumed = Some((sid, r));
                }
            }
        }
    }

    let was_resumed = resumed.is_some();
    let (resolved_sid, mut session_res) = if let Some(pair) = resumed {
        pair
    } else {
        let new_res = drv
            .call(
                "session/new",
                json!({ "cwd": dir, "mcpServers": msg.mcp_servers.clone() }),
            )
            .await?;
        drv.log_rpc("out", "session/new", &format!("cwd: {}", dir.display()))
            .await;
        drv.startup_text = new_res
            .get("_meta")
            .and_then(Value::as_object)
            .and_then(|o| o.values().find_map(|v| v.get("startupInfo")?.as_str()))
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let sid = new_res["sessionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Agent 未返回 sessionId".to_string())?
            .to_string();
        (sid, new_res)
    };

    let _ = drv.sink.send(json!({"type":"session_update","session_id":msg.session_id,"kind":"session_ready","acp_session_key":resolved_sid,"resume_state":if was_resumed{"resumed"}else{"new"}})).await;
    if msg.supervisor_mode {
        apply_supervisor_mode(&mut drv, &resolved_sid, &session_res).await;
    } else {
        apply_subagent_mode(
            &mut drv,
            &resolved_sid,
            &session_res,
            msg.subagent_mode.as_deref(),
            &msg.permission_policy,
        )
        .await;
    }

    let catalog = extract_acp_model_catalog(&session_res);
    emit_agent_models(
        &drv.sink,
        msg.agent.id.as_deref(),
        Some(&msg.session_id),
        &catalog,
    )
    .await;

    let _applied_thinking = apply_acp_session_preferences(
        &mut drv,
        &resolved_sid,
        &mut session_res,
        &msg.model,
        &msg.thinking_level,
    )
    .await;

    let blocks = build_prompt_blocks(msg, dir, image_ok);
    drv.suppress_chunks = false;
    drv.emit_activity("connecting", "等待 Agent 响应…").await;
    drv.log_rpc(
        "out",
        "session/prompt",
        &format!("blocks: {}", blocks.len()),
    )
    .await;
    let prompt_req_id = drv
        .send_req(
            "session/prompt",
            json!({
                "sessionId": resolved_sid,
                "prompt": blocks,
                "_meta": {
                    "thinkingLevel": msg.thinking_level
                }
            }),
        )
        .await?;

    let mut cancel_rx = drv.cancel.clone();
    let cancelled = drv.wait_resp_or_cancel(prompt_req_id, &mut cancel_rx).await;
    for (_, mut term) in drv.terminals.drain() {
        let _ = term.done_tx.send(true);
        if let Some(ktx) = term.kill_tx.take() {
            let _ = ktx.send(());
        }
    }
    let cancelled = cancelled?;
    if cancelled {
        let _ = drv
            .notify("session/cancel", json!({ "sessionId": resolved_sid }))
            .await;
        let _ = tokio::time::timeout(Duration::from_secs(4), drv.wait_resp(prompt_req_id)).await;
    }

    // 把最后一条活动流式块（思考或正文）收尾标成 done
    drv.stream.finish_active(&drv.sink, &drv.session_id).await;
    drv.emit_activity("idle", "").await;
    Ok(Some(resolved_sid))
}

async fn apply_supervisor_mode<W: AsyncWrite + Unpin + Send>(
    drv: &mut Driver<W>,
    session_id: &str,
    session_res: &Value,
) {
    let Some(options) = session_res.get("configOptions").and_then(Value::as_array) else {
        drv.log_rpc("sys", "supervisor_mode", "unsupported").await;
        return;
    };
    for wanted in ["read-only", "plan", "default"] {
        let Some((config_id, value)) = options.iter().find_map(|option| {
            let id = option["id"].as_str().unwrap_or("");
            let category = option["category"].as_str().unwrap_or("");
            let name = option["name"].as_str().unwrap_or("");
            let mode_like = [id, category, name]
                .iter()
                .any(|part| part.to_ascii_lowercase().contains("mode"));
            if !mode_like {
                return None;
            }
            let value = collect_config_option_values(&option["options"])
                .into_iter()
                .find(|candidate| candidate.eq_ignore_ascii_case(wanted))?;
            Some((if id.is_empty() { "mode" } else { id }.to_string(), value))
        }) else {
            continue;
        };
        if drv
            .call(
                "session/set_config_option",
                json!({
                    "sessionId": session_id,
                    "configId": config_id,
                    "value": value,
                }),
            )
            .await
            .is_ok()
        {
            drv.log_rpc(
                "out",
                "session/set_config_option",
                &format!("{config_id}={value}"),
            )
            .await;
        }
        return;
    }
    drv.log_rpc("sys", "supervisor_mode", "unsupported").await;
}

/// 根据子代理 `(mode, permission_policy)` 尝试通过 ACP `session/set_config_option`
/// 协议级下发只读模式或按需审批模式，避免静默继承外部 CLI 的全自动放行配置。
async fn apply_subagent_mode<W: AsyncWrite + Unpin + Send>(
    drv: &mut Driver<W>,
    session_id: &str,
    session_res: &Value,
    subagent_mode: Option<&str>,
    permission_policy: &str,
) {
    let Some(options) = session_res.get("configOptions").and_then(Value::as_array) else {
        return;
    };
    let is_read = subagent_mode.is_some_and(|m| m.eq_ignore_ascii_case("read"));
    let policy = if permission_policy.trim().is_empty() {
        "auto_read"
    } else {
        permission_policy.trim()
    };

    // 1. 优先下发 mode 类配置：read 强制 read-only/plan；非 allow_all 尽量选 default/on-request 避免 full-access。
    let mode_targets: &[&str] = if is_read {
        &["read-only", "plan"]
    } else if matches!(policy, "ask" | "auto_read") {
        &["default"]
    } else {
        &[]
    };
    let mut applied_mode: Option<String> = None;
    for wanted in mode_targets {
        let Some((config_id, value)) = options.iter().find_map(|option| {
            let id = option["id"].as_str().unwrap_or("");
            let category = option["category"].as_str().unwrap_or("");
            let name = option["name"].as_str().unwrap_or("");
            let mode_like = [id, category, name]
                .iter()
                .any(|part| part.to_ascii_lowercase().contains("mode"));
            if !mode_like {
                return None;
            }
            let value = collect_config_option_values(&option["options"])
                .into_iter()
                .find(|candidate| candidate.eq_ignore_ascii_case(wanted))?;
            Some((if id.is_empty() { "mode" } else { id }.to_string(), value))
        }) else {
            continue;
        };
        if drv
            .call(
                "session/set_config_option",
                json!({
                    "sessionId": session_id,
                    "configId": config_id,
                    "value": value,
                }),
            )
            .await
            .is_ok()
        {
            applied_mode = Some(format!("{config_id}={value}"));
            drv.log_rpc("out", "session/set_config_option", &format!("{config_id}={value}"))
                .await;
            break;
        }
    }

    // 2. 若策略为 ask / auto_read，尝试下发独立的 approval 选项（如 on-request / untrusted）。
    let mut applied_approval: Option<String> = None;
    if matches!(policy, "ask" | "auto_read") {
        let approval_targets: &[&str] = if policy == "ask" {
            &["untrusted", "on-request", "ask", "default"]
        } else {
            &["on-request", "untrusted", "ask", "default"]
        };
        for wanted in approval_targets {
            let Some((config_id, value)) = options.iter().find_map(|option| {
                let id = option["id"].as_str().unwrap_or("");
                let category = option["category"].as_str().unwrap_or("");
                let name = option["name"].as_str().unwrap_or("");
                let appr_like = [id, category, name]
                    .iter()
                    .any(|part| part.to_ascii_lowercase().contains("approv"));
                if !appr_like {
                    return None;
                }
                let value = collect_config_option_values(&option["options"])
                    .into_iter()
                    .find(|candidate| candidate.eq_ignore_ascii_case(wanted))?;
                Some((if id.is_empty() { "approval_policy" } else { id }.to_string(), value))
            }) else {
                continue;
            };
            if drv
                .call(
                    "session/set_config_option",
                    json!({
                        "sessionId": session_id,
                        "configId": config_id,
                        "value": value,
                    }),
                )
                .await
                .is_ok()
            {
                applied_approval = Some(format!("{config_id}={value}"));
                drv.log_rpc("out", "session/set_config_option", &format!("{config_id}={value}"))
                    .await;
                break;
            }
        }
    }

    if applied_mode.is_none() && applied_approval.is_none() && (is_read || matches!(policy, "ask" | "auto_read")) {
        drv.log_rpc(
            "sys",
            "subagent_mode",
            &format!("unmanaged(mode={},policy={policy})", subagent_mode.unwrap_or("default")),
        )
        .await;
    }
}

fn extract_tool_preview(tool: &Value) -> String {
    if let Some(name) = tool["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return name.chars().take(80).collect();
    }
    if let Some(title) = tool["title"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return title.chars().take(80).collect();
    }
    if let Some(raw) = tool.get("rawInput") {
        for key in ["command", "cmd", "path", "file_path", "file", "pattern", "query"] {
            if let Some(s) = raw.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                return s.chars().take(80).collect();
            }
        }
        if let Some(arr) = raw.get("command").and_then(Value::as_array) {
            let joined: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
            if !joined.is_empty() {
                return joined.join(" ").chars().take(80).collect();
            }
        }
        if !raw.is_null() {
            let compact = raw.to_string();
            if compact != "{}" && compact != "[]" && !compact.is_empty() {
                return compact.chars().take(80).collect();
            }
        }
    }
    String::new()
}
fn is_model_config_option(o: &Value) -> bool {
    o["category"].as_str() == Some("model") || o["id"].as_str() == Some("model")
}

/// Keeps cached `session_res["configOptions"]` in sync after `session/set_config_option`.
/// Handles full snapshots (containing the `model` option), partial deltas (e.g. only `reasoning_effort`),
/// and empty `{}` acknowledgements by patching `currentValue` in place.
fn sync_config_options_after_set(
    session_res: &mut Value,
    updated_opts: Option<Value>,
    cfg_id: &str,
    new_val: &str,
) {
    let mut merged: Vec<Value> = match (
        session_res.get("configOptions").and_then(Value::as_array),
        updated_opts.and_then(|v| match v {
            Value::Array(arr) => Some(arr),
            _ => None,
        }),
    ) {
        (Some(existing), Some(incoming)) => {
            let incoming_full_snapshot = incoming.iter().any(|o| {
                is_model_config_option(o) && o.get("options").and_then(Value::as_array).is_some()
            });
            if incoming_full_snapshot || existing.is_empty() {
                incoming
            } else {
                let mut out = existing.clone();
                for inc in incoming {
                    let inc_id = inc["id"].as_str().unwrap_or("");
                    if !inc_id.is_empty() {
                        if let Some(slot) = out
                            .iter_mut()
                            .find(|cur| cur["id"].as_str() == Some(inc_id))
                        {
                            if let (Some(slot_obj), Some(inc_obj)) =
                                (slot.as_object_mut(), inc.as_object())
                            {
                                for (k, v) in inc_obj {
                                    slot_obj.insert(k.clone(), v.clone());
                                }
                            } else {
                                *slot = inc;
                            }
                            continue;
                        }
                    }
                    out.push(inc);
                }
                out
            }
        }
        (None, Some(incoming)) => incoming,
        (Some(existing), None) => existing.clone(),
        (None, None) => return,
    };

    if let Some(opt) = merged.iter_mut().find(|o| {
        o["id"].as_str() == Some(cfg_id)
            || (cfg_id == "model" && is_model_config_option(o))
            || (is_thinking_config_option(o)
                && matches!(
                    cfg_id,
                    "reasoning_effort" | "thinking_level" | "thought_level" | "effort"
                ))
    }) {
        if let Some(obj) = opt.as_object_mut() {
            obj.insert("currentValue".into(), Value::String(new_val.to_string()));
        }
    }

    if let Some(root) = session_res.as_object_mut() {
        root.insert("configOptions".into(), Value::Array(merged));
    }
}

async fn apply_acp_session_preferences<W: AsyncWrite + Unpin + Send>(
    drv: &mut Driver<W>,
    session_id: &str,
    session_res: &mut Value,
    raw_model: &str,
    raw_thinking: &str,
) -> Option<String> {
    let want_model = raw_model.trim();

    if !want_model.is_empty() && !pi_rpc_client::is_default_model_placeholder(want_model) {
        let model_cfg = session_res
            .get("configOptions")
            .and_then(Value::as_array)
            .and_then(|arr| arr.iter().find(|o| is_model_config_option(o)))
            .cloned();

        if let Some(opt) = model_cfg {
            let cfg_id = opt["id"].as_str().unwrap_or("model").to_string();
            let cur_val = opt["currentValue"].as_str().map(str::to_string);
            let pairs = collect_config_option_pairs(&opt["options"]);
            let matched = match_option_pair(&pairs, want_model).or_else(|| {
                if pairs.is_empty() {
                    Some(want_model.to_string())
                } else {
                    None
                }
            });
            if let Some(target_val) = matched {
                if cur_val.as_deref() != Some(target_val.as_str()) {
                    drv.latest_config_options = None;
                    if let Ok(resp) = drv
                        .call(
                            "session/set_config_option",
                            json!({
                                "sessionId": session_id,
                                "configId": cfg_id,
                                "value": target_val,
                            }),
                        )
                        .await
                    {
                        drv.log_rpc(
                            "out",
                            "session/set_config_option",
                            &format!("{cfg_id}={target_val}"),
                        )
                        .await;
                        let updated_opts = resp
                            .get("configOptions")
                            .filter(|v| v.is_array())
                            .cloned()
                            .or_else(|| drv.latest_config_options.take());
                        let confirmed_model = updated_opts
                            .as_ref()
                            .and_then(Value::as_array)
                            .and_then(|arr| arr.iter().find(|o| is_model_config_option(o)))
                            .and_then(|o| o["currentValue"].as_str())
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| target_val.clone());
                        sync_config_options_after_set(
                            session_res,
                            updated_opts,
                            &cfg_id,
                            &confirmed_model,
                        );
                    }
                }
            }
        } else {
            let legacy_models: Vec<(String, String)> = session_res
                .pointer("/models/availableModels")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            let id = item["modelId"]
                                .as_str()
                                .or_else(|| item["id"].as_str())?
                                .trim();
                            if id.is_empty() {
                                return None;
                            }
                            let name = item["name"].as_str().unwrap_or("").trim();
                            Some((id.to_string(), name.to_string()))
                        })
                        .collect()
                })
                .unwrap_or_default();

            let matched = match_legacy_acp_model(&legacy_models, want_model).or_else(|| {
                if legacy_models.is_empty() {
                    Some(want_model.to_string())
                } else {
                    None
                }
            });
            let cur_legacy = session_res
                .pointer("/models/currentModelId")
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(target_id) = matched {
                if cur_legacy.as_deref() != Some(target_id.as_str()) {
                    if drv
                        .call(
                            "session/set_model",
                            json!({ "sessionId": session_id, "modelId": target_id }),
                        )
                        .await
                        .is_ok()
                    {
                        drv.log_rpc("out", "session/set_model", &target_id).await;
                        if let Some(models_obj) = session_res
                            .get_mut("models")
                            .and_then(Value::as_object_mut)
                        {
                            models_obj.insert("currentModelId".into(), json!(target_id));
                        }
                    }
                }
            }
        }
    }

    let mut applied_thinking: Option<String> = None;
    let effort_candidates = acp_thinking_candidates(raw_thinking);
    let effort_cfg = session_res
        .get("configOptions")
        .and_then(Value::as_array)
        .and_then(|arr| arr.iter().find(|o| is_thinking_config_option(o)))
        .cloned();
    if let Some(opt) = effort_cfg {
        let cfg_id = opt["id"].as_str().unwrap_or("reasoning_effort").to_string();
        let cur_val = opt["currentValue"].as_str().map(str::to_string);
        applied_thinking = cur_val.clone();
        if !effort_candidates.is_empty() {
            let avail = collect_config_option_values(&opt["options"]);
            let pairs = collect_config_option_pairs(&opt["options"]);
            let chosen = effort_candidates
                .iter()
                .find_map(|cand| avail.iter().find(|v| v.eq_ignore_ascii_case(cand)).cloned())
                .or_else(|| {
                    effort_candidates
                        .iter()
                        .find_map(|cand| match_option_pair(&pairs, cand))
                })
                .or_else(|| {
                    if avail.is_empty() {
                        effort_candidates.first().cloned()
                    } else {
                        None
                    }
                });
            if let Some(target_level) = chosen {
                if cur_val.as_deref() == Some(target_level.as_str()) {
                    applied_thinking = Some(target_level);
                } else {
                    drv.latest_config_options = None;
                    if let Ok(resp) = drv
                        .call(
                            "session/set_config_option",
                            json!({
                                "sessionId": session_id,
                                "configId": cfg_id,
                                "value": target_level,
                            }),
                        )
                        .await
                    {
                        let updated_opts = resp
                            .get("configOptions")
                            .filter(|v| v.is_array())
                            .cloned()
                            .or_else(|| drv.latest_config_options.take());
                        let confirmed = updated_opts
                            .as_ref()
                            .and_then(Value::as_array)
                            .and_then(|arr| {
                                arr.iter().find(|o| {
                                    o["id"].as_str() == Some(cfg_id.as_str())
                                        || is_thinking_config_option(o)
                                })
                            })
                            .and_then(|o| o["currentValue"].as_str())
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| target_level.clone());
                        sync_config_options_after_set(
                            session_res,
                            updated_opts,
                            &cfg_id,
                            &confirmed,
                        );
                        applied_thinking = Some(confirmed);
                        drv.log_rpc(
                            "out",
                            "session/set_config_option",
                            &format!("{cfg_id}={target_level}"),
                        )
                        .await;
                    }
                }
            }
        }
    }
    let req_trim = raw_thinking.trim();
    if !req_trim.is_empty() || applied_thinking.is_some() {
        let actual = applied_thinking.clone().unwrap_or_default();
        let downgraded = !req_trim.is_empty()
            && !actual.is_empty()
            && !req_trim.eq_ignore_ascii_case(&actual);
        let _ = drv
            .sink
            .send(json!({
                "type": "session_update",
                "session_id": drv.session_id,
                "kind": "thinking_applied",
                "requested": req_trim,
                "actual": actual,
                "downgraded": downgraded,
            }))
            .await;
    }
    applied_thinking
}

fn match_option_pair(pairs: &[(String, String)], want: &str) -> Option<String> {
    if let Some((v, _)) = pairs.iter().find(|(v, _)| v == want) {
        return Some(v.clone());
    }
    if let Some((v, _)) = pairs.iter().find(|(v, _)| v.eq_ignore_ascii_case(want)) {
        return Some(v.clone());
    }
    pairs
        .iter()
        .find(|(_, name)| !name.is_empty() && name.eq_ignore_ascii_case(want))
        .map(|(v, _)| v.clone())
}

fn match_legacy_acp_model(models: &[(String, String)], want: &str) -> Option<String> {
    if let Some(hit) = match_option_pair(models, want) {
        return Some(hit);
    }
    models
        .iter()
        .find(|(id, _)| {
            id.split('[')
                .next()
                .is_some_and(|base| base.eq_ignore_ascii_case(want))
        })
        .map(|(id, _)| id.clone())
}

pub fn acp_thinking_candidates(raw: &str) -> Vec<String> {
    let key = raw.trim().to_ascii_lowercase();
    let values: &[&str] = match key.as_str() {
        "关" | "off" | "none" => &["none", "off", "minimal", "low"],
        "minimal" => &["minimal", "low", "none", "off"],
        "低" | "low" => &["low", "minimal", "medium"],
        "中" | "medium" => &["medium", "high", "low"],
        "高" | "high" => &["high", "medium", "xhigh"],
        "xhigh" => &["xhigh", "high", "max", "ultra"],
        "max" => &["max", "ultra", "xhigh", "high"],
        "ultra" => &["ultra", "max", "xhigh", "high"],
        _ if !raw.trim().is_empty() => return vec![raw.trim().to_string()],
        _ => &[],
    };
    values.iter().map(|value| (*value).to_string()).collect()
}
pub(super) fn session_upload_dir(msg: &PromptStartMsg) -> Option<PathBuf> {
    let session_id = Uuid::parse_str(msg.session_id.trim()).ok()?;
    let directory_id = msg.run_id.unwrap_or(session_id);
    Some(
        super::host_data_dir()
            .join("uploads")
            .join(directory_id.to_string()),
    )
}

pub(super) fn restrict_dir_owner(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = path;
}

pub(super) fn restrict_file_owner(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn build_prompt_blocks(msg: &PromptStartMsg, dir: &Path, image_ok: bool) -> Vec<Value> {
    let mut blocks = Vec::new();
    let upload_dir = session_upload_dir(msg);
    for att in &msg.attachments {
        if let Some(b64) = &att.data_base64 {
            if image_ok && att.mime.starts_with("image/") {
                blocks.push(json!({
                    "type": "image",
                    "mimeType": att.mime,
                    "data": b64,
                }));
                continue;
            }
            let Some(ref udir) = upload_dir else {
                continue;
            };
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                let _ = std::fs::create_dir_all(udir);
                restrict_dir_owner(udir);
                let safe_name: String = att
                    .file_name
                    .replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_")
                    .chars()
                    .take(120)
                    .collect();
                let dest = udir.join(format!("{}_{safe_name}", Uuid::new_v4().simple()));
                if std::fs::write(&dest, bytes).is_ok() {
                    restrict_file_owner(&dest);
                    blocks.push(json!({
                        "type": "resource_link",
                        "uri": file_uri(&dest),
                        "name": att.file_name,
                        "mimeType": att.mime,
                    }));
                }
            }
        }
    }
    for f in &msg.files {
        let clean = f.trim().trim_start_matches('@');
        if !clean.is_empty() && permission::path_inside_root(clean, dir) {
            let path = if Path::new(clean).is_absolute() {
                PathBuf::from(clean)
            } else {
                dir.join(clean)
            };
            blocks.push(json!({
                "type": "resource_link",
                "uri": file_uri(&path),
                "name": clean,
            }));
        }
    }
    if !msg.text.is_empty() {
        blocks.push(json!({
            "type": "text",
            "text": msg.text,
        }));
    }
    blocks
}

fn file_uri(p: &Path) -> String {
    let mut s = p.to_string_lossy().replace('\\', "/");
    if !s.starts_with('/') {
        s = format!("/{s}");
    }
    format!("file://{s}")
}

impl<W: AsyncWrite + Unpin + Send> Driver<W> {
    async fn log_rpc(&self, dir: &str, method: &str, summary: &str) {
        let _ = self
            .sink
            .send(json!({
                "type": "session_update",
                "session_id": self.session_id,
                "kind": "rpc_log",
                "entry": {
                    "dir": dir,
                    "method": method,
                    "summary": summary,
                }
            }))
            .await;
    }

    async fn write_line(&mut self, v: &Value) -> Result<(), String> {
        let mut s = v.to_string();
        s.push('\n');
        self.writer
            .write_all(s.as_bytes())
            .await
            .map_err(|e| format!("写入 Agent stdin 失败：{e}"))?;
        let _ = self.writer.flush().await;
        Ok(())
    }

    async fn send_req(&mut self, method: &str, params: Value) -> Result<u64, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.write_line(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))
        .await?;
        Ok(id)
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        self.write_line(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        }))
        .await
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.send_req(method, params).await?;
        self.wait_resp(id).await
    }

    async fn emit_activity(&mut self, phase: &str, detail: &str) {
        if self.last_activity.0 == phase && self.last_activity.1 == detail {
            return;
        }
        self.last_activity = (phase.to_string(), detail.to_string());
        let _ = self
            .sink
            .send(json!({
                "type": "session_update",
                "session_id": self.session_id,
                "kind": "activity",
                "phase": phase,
                "detail": detail,
            }))
            .await;
    }

    async fn emit_usage(&self, usage: Value) {
        let _ = self
            .sink
            .send(json!({
                "type": "session_update",
                "session_id": self.session_id,
                "kind": "activity",
                "phase": if self.last_activity.0.is_empty() { "responding" } else { &self.last_activity.0 },
                "detail": self.last_activity.1,
                "usage": usage,
            }))
            .await;
    }

    async fn wait_resp(&mut self, id: u64) -> Result<Value, String> {
        loop {
            let deadline = self.stream.next_flush_deadline();
            tokio::select! {
                biased;
                _ = async {
                    match deadline {
                        Some(d) => tokio::time::sleep_until(d).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    self.stream.flush_due(&self.sink, &self.session_id).await;
                }
                Some(resp) = self.outbound_rx.recv() => {
                    self.write_line(&resp).await?;
                }
                msg = self.rx.recv() => {
                    let msg = match msg {
                        Some(Some(v)) => v,
                        _ => return Err("Agent 进程意外退出".to_string()),
                    };
                    if let Some(res) = self.take_msg(id, msg).await? {
                        return res;
                    }
                }
            }
        }
    }

    async fn wait_resp_or_cancel(
        &mut self,
        id: u64,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<bool, String> {
        let mut cancel_closed = false;
        loop {
            if *cancel.borrow() {
                return Ok(true);
            }
            let deadline = self.stream.next_flush_deadline();
            tokio::select! {
                biased;
                changed = cancel.changed(), if !cancel_closed => {
                    match changed {
                        Ok(()) if *cancel.borrow() => return Ok(true),
                        Ok(()) => {}
                        Err(_) => cancel_closed = true,
                    }
                }
                _ = async {
                    match deadline {
                        Some(d) => tokio::time::sleep_until(d).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    self.stream.flush_due(&self.sink, &self.session_id).await;
                }
                Some(resp) = self.outbound_rx.recv() => {
                    self.write_line(&resp).await?;
                }
                msg = self.rx.recv() => {
                    let msg = match msg {
                        Some(Some(v)) => v,
                        _ => return Err("Agent 进程意外退出".to_string()),
                    };
                    if let Some(res) = self.take_msg(id, msg).await? {
                        res?;
                        return Ok(false);
                    }
                    if let Some(reason) = self.policy_violation.clone() {
                        return Err(format!("policy_violation: {reason}"));
                    }
                }
            }
        }
    }

    async fn take_msg(
        &mut self,
        id: u64,
        msg: Value,
    ) -> Result<Option<Result<Value, String>>, String> {
        if msg.get("id").and_then(Value::as_u64) == Some(id)
            && (msg.get("result").is_some() || msg.get("error").is_some())
        {
            return Ok(Some(match msg.get("error") {
                Some(e) => Err(e["message"].as_str().unwrap_or("agent error").to_string()),
                None => Ok(msg["result"].clone()),
            }));
        }
        if msg.get("id").is_some() && msg.get("method").is_some() {
            self.answer_request(&msg).await?;
        } else if let Some(method) = msg.get("method").and_then(Value::as_str) {
            self.on_notify(method, &msg["params"]).await;
        }
        Ok(None)
    }

    async fn on_notify(&mut self, method: &str, params: &Value) {
        if method != "session/update" {
            return;
        }
        let upd = &params["update"];
        if upd["sessionUpdate"].as_str() == Some("config_option_update") {
            if let Some(opts) = upd.get("configOptions").filter(|v| v.is_array()) {
                self.latest_config_options = Some(opts.clone());
            }
            return;
        }
        if self.suppress_chunks {
            return;
        }
        match upd["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => {
                let text = upd
                    .pointer("/content/text")
                    .and_then(Value::as_str)
                    .or_else(|| upd["content"].as_str());
                if let Some(t) = text {
                    if self.startup_text.as_deref() == Some(t) {
                        self.startup_text = None;
                        return;
                    }
                    let msg_id = upd["messageId"].as_str();
                    self.turn_text.push_str(t);
                    self.emit_activity("responding", "正在生成回复…").await;
                    self.stream
                        .push_text(t, msg_id, None, &self.sink, &self.session_id)
                        .await;
                }
            }
            Some("agent_thought_chunk") => {
                let text = upd
                    .pointer("/content/text")
                    .and_then(Value::as_str)
                    .or_else(|| upd["content"].as_str());
                if let Some(t) = text {
                    let msg_id = upd["messageId"].as_str();
                    self.emit_activity("thinking", "正在思考…").await;
                    self.stream
                        .push_thought(t, msg_id, None, &self.sink, &self.session_id)
                        .await;
                }
            }
            Some(kind_str @ ("tool_call" | "tool_call_update")) => {
                let is_create = kind_str == "tool_call";
                let tool_call_id = upd["toolCallId"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| Uuid::new_v4().to_string());

                if is_create || !self.tool_starts.contains_key(&tool_call_id) {
                    self.stream
                        .finish_active(&self.sink, &self.session_id)
                        .await;
                }

                let raw_status = upd["status"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let effective_status =
                    raw_status.or(if is_create { Some("pending") } else { None });
                if matches!(effective_status, Some("pending" | "in_progress")) {
                    self.tool_starts
                        .entry(tool_call_id.clone())
                        .or_insert_with(Instant::now);
                }
                let is_terminal = matches!(effective_status, Some("completed" | "failed"));
                let duration_ms = if is_terminal {
                    self.tool_starts
                        .remove(&tool_call_id)
                        .map(|t| t.elapsed().as_millis() as u64)
                } else {
                    None
                };

                let title = upd["title"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let name = upd["name"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(label) = title.or(name) {
                    if !is_terminal {
                        self.tool_titles
                            .insert(tool_call_id.clone(), label.to_string());
                    }
                }
                if is_terminal {
                    self.tool_titles.remove(&tool_call_id);
                }
                let tool_kind = upd["kind"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let input = extract_acp_raw_input(&upd["rawInput"]);
                let locations = extract_acp_locations(&upd["locations"]);

                let mut content_texts = Vec::new();
                let mut diffs = Vec::new();
                let mut terminal_snap: Option<String> = None;
                if let Some(arr) = upd["content"].as_array() {
                    for item in arr {
                        match item["type"].as_str() {
                            Some("content") => {
                                if let Some(t) = item
                                    .pointer("/content/text")
                                    .and_then(Value::as_str)
                                    .or_else(|| item["text"].as_str())
                                    .filter(|s| !s.is_empty())
                                {
                                    content_texts.push(t.to_string());
                                }
                            }
                            Some("diff") => {
                                if let Some(path) = item["path"]
                                    .as_str()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    diffs.push(json!({
                                        "path": path,
                                        "old_text": item["oldText"].as_str(),
                                        "new_text": item["newText"].as_str().unwrap_or(""),
                                    }));
                                }
                            }
                            Some("terminal") => {
                                if let Some(tid) = item["terminalId"]
                                    .as_str()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    self.tool_terminals
                                        .lock()
                                        .unwrap()
                                        .insert(tid.to_string(), tool_call_id.clone());
                                    if let Some(term) = self.terminals.get(tid) {
                                        let buf = term.output.lock().unwrap().clone();
                                        if !buf.is_empty() {
                                            terminal_snap = Some(buf);
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }

                let output = if !content_texts.is_empty() {
                    Some(content_texts.join("\n"))
                } else {
                    extract_acp_raw_output(&upd["rawOutput"]).or(terminal_snap)
                };

                let mut ev = json!({
                    "type": "session_update",
                    "session_id": self.session_id,
                    "kind": "tool_call",
                    "tool_call_id": tool_call_id,
                });
                if let Some(n) = name {
                    ev["name"] = json!(n);
                }
                if let Some(k) = tool_kind {
                    ev["tool_kind"] = json!(k);
                }
                if let Some(t) = title.or(if is_create { name } else { None }) {
                    ev["title"] = json!(t);
                }
                if let Some(st) = effective_status {
                    ev["status"] = json!(st);
                }
                if let Some(inp) = input {
                    ev["input"] = json!(inp);
                }
                if let Some(out) = output {
                    ev["output"] = json!(out);
                }
                if !locations.is_empty() {
                    ev["locations"] = json!(locations);
                }
                if !diffs.is_empty() {
                    ev["diffs"] = json!(diffs);
                }
                if let Some(ms) = duration_ms {
                    ev["duration_ms"] = json!(ms);
                }
                let _ = self.sink.send(ev).await;

                if is_terminal {
                    if let Some((next_id, _)) = self.tool_starts.iter().next() {
                        let next_detail = self
                            .tool_titles
                            .get(next_id)
                            .cloned()
                            .unwrap_or_else(|| "执行工具中…".to_string());
                        self.emit_activity("tooling", &next_detail).await;
                    } else {
                        self.emit_activity("connecting", "等待 Agent 响应…").await;
                    }
                } else if matches!(effective_status, Some("pending" | "in_progress"))
                    || (effective_status.is_none() && self.tool_starts.contains_key(&tool_call_id))
                {
                    let detail = title
                        .or(name)
                        .map(str::to_string)
                        .or_else(|| self.tool_titles.get(&tool_call_id).cloned())
                        .unwrap_or_else(|| "执行工具中…".to_string());
                    self.emit_activity("tooling", &detail).await;
                }
            }
            Some("plan") => {
                self.stream
                    .finish_active(&self.sink, &self.session_id)
                    .await;
                let steps: Vec<Value> = upd["entries"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .map(|e| {
                                let state = match e["status"].as_str() {
                                    Some("completed") => "done",
                                    Some("in_progress") => "active",
                                    _ => "pending",
                                };
                                json!({
                                    "label": e["content"].as_str().unwrap_or(""),
                                    "state": state,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let _ = self
                    .sink
                    .send(json!({
                        "type": "session_update",
                        "session_id": self.session_id,
                        "kind": "plan",
                        "run_key": self.plan_run_key,
                        "steps": steps,
                    }))
                    .await;
            }
            Some("usage_update") => {
                if let Some(u) = extract_acp_usage(upd) {
                    self.emit_usage(u).await;
                }
            }
            Some("compaction_update") => {
                let st = upd["status"].as_str().unwrap_or("in_progress");
                let detail = match st {
                    "in_progress" => "正在压缩上下文…",
                    "failed" => upd["error"].as_str().unwrap_or("上下文压缩失败"),
                    _ => "上下文已压缩",
                };
                if st == "in_progress" {
                    self.emit_activity("compacting", detail).await;
                }
                self.log_rpc("in", "session/compaction", detail).await;
            }
            Some("notice") => {
                let title = upd["title"].as_str().unwrap_or("");
                let desc = upd["description"].as_str().unwrap_or("");
                let summary = if desc.is_empty() {
                    title.to_string()
                } else {
                    format!("{title}: {desc}")
                };
                if !summary.is_empty() {
                    self.log_rpc("in", "session/notice", &summary).await;
                }
            }
            _ => {}
        }
    }

    async fn answer_request(&mut self, msg: &Value) -> Result<(), String> {
        let id = msg["id"].clone();
        let method = msg["method"].as_str().unwrap_or("");
        let params = &msg["params"];

        let resp_opt = match method {
            "session/request_permission" => Some(self.handle_permission_req(id, params).await?),
            "fs/read_text_file" if self.supervisor_mode => {
                let reason = "主管模式禁止调用 fs/read_text_file".to_string();
                self.policy_violation = Some(reason.clone());
                let _ = self.sink.send(json!({ "type": "session_update", "session_id": self.session_id, "kind": "policy_violation", "policy_violation": true, "error": reason })).await;
                Some(
                    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32003, "message": "policy_violation: fs disabled in supervisor mode" } }),
                )
            }
            "fs/write_text_file" if self.supervisor_mode => {
                let reason = "主管模式禁止调用 fs/write_text_file".to_string();
                self.policy_violation = Some(reason.clone());
                let _ = self.sink.send(json!({ "type": "session_update", "session_id": self.session_id, "kind": "policy_violation", "policy_violation": true, "error": reason })).await;
                Some(
                    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32003, "message": "policy_violation: fs disabled in supervisor mode" } }),
                )
            }
            "terminal/create" if self.supervisor_mode => {
                let reason = "主管模式禁止调用 terminal/create".to_string();
                self.policy_violation = Some(reason.clone());
                let _ = self.sink.send(json!({ "type": "session_update", "session_id": self.session_id, "kind": "policy_violation", "policy_violation": true, "error": reason })).await;
                Some(
                    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32003, "message": "policy_violation: terminal disabled in supervisor mode" } }),
                )
            }
            "fs/read_text_file" => Some(self.handle_fs_read(id, params).await?),
            "fs/write_text_file" => Some(self.handle_fs_write(id, params).await?),
            "terminal/create" => Some(self.handle_term_create(id, params).await?),
            "terminal/output" => Some(self.handle_term_output(id, params).await?),
            "terminal/wait_for_exit" => self.handle_term_wait(id, params).await?,
            "terminal/kill" => Some(self.handle_term_kill(id, params)),
            "terminal/release" => {
                if let Some(tid) = params["terminalId"].as_str() {
                    if let Some(mut t) = self.terminals.remove(tid) {
                        let _ = t.done_tx.send(true);
                        if let Some(ktx) = t.kill_tx.take() {
                            let _ = ktx.send(());
                        }
                    }
                }
                Some(json!({ "jsonrpc": "2.0", "id": id, "result": {} }))
            }
            _ => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("unsupported method: {method}") }
            })),
        };
        if let Some(resp) = resp_opt {
            self.write_line(&resp).await?;
        }
        Ok(())
    }

    async fn handle_permission_req(&mut self, id: Value, params: &Value) -> Result<Value, String> {
        let tool = &params["toolCall"];
        let kind = tool["kind"].as_str().unwrap_or("other");
        let title = tool["title"].as_str().unwrap_or("");
        let locations = permission::location_strings(&tool["locations"]);
        let options = params.get("options").cloned().unwrap_or(Value::Null);
        if self.supervisor_mode {
            let explicit_name = tool["name"].as_str().map(str::trim).filter(|s| !s.is_empty());
            let preview = extract_tool_preview(tool);
            // 1. 先拦截所有原生文件/终端 kind，防止通过 title 前缀绕过；
            //    始终返回 reject_once 阻止执行，并计入 max_blocked_tool_calls 允许模型自纠改用 dispatch_subagent。
            let is_native_kind = matches!(
                kind,
                "read" | "edit" | "write" | "delete" | "execute" | "shell" | "terminal"
            );
            if is_native_kind {
                let label = if preview.is_empty() {
                    kind.to_string()
                } else {
                    format!("{kind}: {preview}")
                };
                let rec = self.blocked_guard.record_blocked(label.clone());
                let _ = self.sink.send(json!({
                    "type": "session_update",
                    "session_id": self.session_id,
                    "kind": "tool_blocked",
                    "tool_name": label,
                    "native": true,
                    "count": rec.count,
                    "max": rec.max,
                })).await;
                if rec.reached_limit {
                    let reason = format!(
                        "主管模式禁止原生文件/终端操作，连续 {} 次被拦截（最近：{}），已中止本轮",
                        rec.count, label
                    );
                    self.policy_violation = Some(reason.clone());
                    let _ = self.sink.send(json!({
                        "type": "session_update",
                        "session_id": self.session_id,
                        "kind": "policy_violation",
                        "policy_violation": true,
                        "error": reason,
                    })).await;
                }
                let opt = permission::pick_option_id(&options, "reject_once");
                return Ok(permission_result(id, opt.as_deref()));
            }
            // 2. 仅对非原生 kind 匹配 MCP 白名单；优先匹配 tool.name，缺省时仅接受不含空白/路径穿越的纯 MCP 标识符。
            let candidate = explicit_name.or_else(|| {
                let t = title.trim();
                (!t.is_empty() && !t.contains(char::is_whitespace) && !t.contains("..") && !t.contains('\\'))
                    .then_some(t)
            });
            let allowed = candidate.is_some_and(|name| {
                is_allowed_supervisor_mcp_tool(name, &self.allowed_mcp_prefix)
                    || self.allowed_global_mcp_prefixes.iter().any(|p| {
                        let trimmed = p.trim();
                        !trimmed.is_empty() && is_allowed_supervisor_mcp_tool(name, trimmed)
                    })
            });
            if allowed {
                self.blocked_guard.record_allowed();
                let opt = permission::pick_option_id(&options, "allow_once");
                return Ok(permission_result(id, opt.as_deref()));
            }
            let tool_name = if preview.is_empty() { kind } else { preview.as_str() };
            // 未授权三方 MCP（如继承的 magpie-memory）：返回 reject_once + 可见步骤提示，让模型继续本轮；
            // 仅连续被拦截达到 max_blocked_tool_calls（默认 5）时才中止本轮。
            let rec = self.blocked_guard.record_blocked(tool_name.to_string());
            let _ = self.sink.send(json!({
                "type": "session_update",
                "session_id": self.session_id,
                "kind": "tool_blocked",
                "tool_name": tool_name,
                "count": rec.count,
                "max": rec.max,
            })).await;
            if rec.reached_limit {
                let reason = format!(
                    "连续 {} 次调用未授权工具被拦截（最近：{}），已中止本轮",
                    rec.count, tool_name
                );
                self.policy_violation = Some(reason.clone());
                let _ = self.sink.send(json!({
                    "type": "session_update",
                    "session_id": self.session_id,
                    "kind": "policy_violation",
                    "policy_violation": true,
                    "error": reason,
                })).await;
            }
            let opt = permission::pick_option_id(&options, "reject_once");
            return Ok(permission_result(id, opt.as_deref()));
        }

        let tool_id = tool["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(kind);
        let cmd_str = if !title.is_empty() {
            title.to_string()
        } else {
            format!("{kind} {}", locations.join(" "))
        };
        let gate_input = permission::PermissionGateInput {
            session_id: &self.session_id,
            cwd: &self.cwd,
            policy: &self.policy,
            read_only_subagent: self.read_only_subagent,
            tool_kind: kind,
            tool_id,
            locations: &locations,
            cmd_or_title: &cmd_str,
            raw_input: tool.get("rawInput"),
        };
        let (decision, key) = {
            let cache = self.perm_cache.lock().unwrap();
            permission::evaluate_permission_gate(&gate_input, &cache)
        };

        let (paths_in_scope, cache_eligible) = match decision {
            permission::PermissionGateDecision::DenyReadOnly => {
                let opt = permission::pick_option_id(&options, "reject_once");
                return Ok(permission_result(id, opt.as_deref()));
            }
            permission::PermissionGateDecision::Cached(cached) => {
                let opt = permission::pick_option_id(
                    &options,
                    if cached {
                        "allow_always"
                    } else {
                        "reject_always"
                    },
                );
                return Ok(permission_result(id, opt.as_deref()));
            }
            permission::PermissionGateDecision::AutoAllow => {
                let opt = permission::pick_option_id(&options, "allow_once");
                return Ok(permission_result(id, opt.as_deref()));
            }
            permission::PermissionGateDecision::AskUser {
                paths_in_scope,
                cache_eligible,
            } => (paths_in_scope, cache_eligible),
        };

        let reason = if paths_in_scope {
            format!("Agent 请求执行 {kind}")
        } else {
            format!("警告：目标路径超出工作目录！Agent 请求执行 {kind}")
        };
        let choice = self.ask_user_permission(kind, &cmd_str, &reason).await?;
        if choice.starts_with("allow") {
            self.emit_activity("tooling", &cmd_str).await;
        }
        permission::record_permission_gate_choice(
            &mut self.perm_cache.lock().unwrap(),
            cache_eligible,
            key,
            &choice,
        );
        let opt = permission::pick_option_id(&options, &choice);
        Ok(permission_result(id, opt.as_deref()))
    }

    async fn ask_user_permission(
        &mut self,
        tool_kind: &str,
        cmd: &str,
        reason: &str,
    ) -> Result<String, String> {
        if self.policy != "allow_all" {
            self.stream
                .finish_active(&self.sink, &self.session_id)
                .await;
            self.emit_activity("waiting_permission", cmd).await;
        }
        Ok(ask_user_permission_via_sink(
            &self.sink,
            &self.pending_perms,
            &self.cancel,
            &self.session_id,
            &self.cwd,
            &self.policy,
            tool_kind,
            cmd,
            reason,
        )
        .await)
    }

    async fn handle_fs_read(&mut self, id: Value, params: &Value) -> Result<Value, String> {
        let raw_path = params["path"].as_str().unwrap_or("");
        if !permission::path_inside_root(raw_path, &self.cwd) {
            return Ok(json_err(id, -32602, "路径不在当前工作目录内"));
        }
        if permission::evaluate_policy(
            &self.policy,
            "fs/read_text_file",
            &[raw_path.to_string()],
            &self.cwd,
        ) != Some(true)
        {
            let choice = self
                .ask_user_permission(
                    "fs/read_text_file",
                    raw_path,
                    &format!("读取工作目录文件 {raw_path}"),
                )
                .await?;
            if !choice.starts_with("allow") {
                return Ok(json_err(id, -32001, "用户拒绝读取"));
            }
            self.emit_activity("tooling", raw_path).await;
        }
        let target = if Path::new(raw_path).is_absolute() {
            PathBuf::from(raw_path)
        } else {
            self.cwd.join(raw_path)
        };
        if let Ok(meta) = tokio::fs::metadata(&target).await {
            if meta.len() > 2 * 1024 * 1024 {
                return Ok(json_err(id, -32002, "文件超过 2MB 上限，拒绝整文件读取"));
            }
        }
        match tokio::fs::read_to_string(&target).await {
            Ok(content) => {
                Ok(json!({ "jsonrpc": "2.0", "id": id, "result": { "content": content } }))
            }
            Err(e) => Ok(json_err(id, -32002, &format!("读取失败：{e}"))),
        }
    }

    async fn handle_fs_write(&mut self, id: Value, params: &Value) -> Result<Value, String> {
        let raw_path = params["path"].as_str().unwrap_or("");
        let content = params["content"].as_str().unwrap_or("");
        if !permission::path_inside_root(raw_path, &self.cwd) {
            return Ok(json_err(id, -32602, "路径不在当前工作目录内"));
        }
        if self.policy != "allow_all" {
            let choice = self
                .ask_user_permission(
                    "fs/write_text_file",
                    raw_path,
                    &format!("修改文件 {raw_path}"),
                )
                .await?;
            if !choice.starts_with("allow") {
                return Ok(json_err(id, -32001, "用户拒绝写入"));
            }
            self.emit_activity("tooling", raw_path).await;
        }
        let target = if Path::new(raw_path).is_absolute() {
            PathBuf::from(raw_path)
        } else {
            self.cwd.join(raw_path)
        };
        if let Some(parent) = target.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        match tokio::fs::write(&target, content.as_bytes()).await {
            Ok(()) => Ok(json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
            Err(e) => Ok(json_err(id, -32002, &format!("写入失败：{e}"))),
        }
    }

    async fn handle_term_create(&mut self, id: Value, params: &Value) -> Result<Value, String> {
        let prog = params["command"].as_str().unwrap_or("");
        let args: Vec<String> = params["args"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let display_cmd = if args.is_empty() {
            prog.to_string()
        } else {
            format!("{prog} {}", args.join(" "))
        };
        if self.policy != "allow_all" {
            let choice = self
                .ask_user_permission(
                    "terminal/run",
                    &display_cmd,
                    &format!("请求在 {} 执行命令", self.cwd.display()),
                )
                .await?;
            if !choice.starts_with("allow") {
                return Ok(json_err(id, -32001, "用户拒绝执行终端命令"));
            }
        }
        self.emit_activity("tooling", &display_cmd).await;
        let mut cmd = command::prepare(prog, &args);
        cmd.current_dir(&self.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command::configure_child_group(&mut cmd);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return Ok(json_err(id, -32002, &format!("启动命令失败：{e}"))),
        };
        let out_buf = Arc::new(Mutex::new(String::new()));
        if let Some(mut so) = child.stdout.take() {
            let b = out_buf.clone();
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut tmp = [0u8; 2048];
                while let Ok(n) = so.read(&mut tmp).await {
                    if n == 0 {
                        break;
                    }
                    let mut g = b.lock().unwrap();
                    if g.len() < 32768 {
                        g.push_str(&String::from_utf8_lossy(&tmp[..n]));
                    }
                }
            });
        }
        if let Some(mut se) = child.stderr.take() {
            let b = out_buf.clone();
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut tmp = [0u8; 2048];
                while let Ok(n) = se.read(&mut tmp).await {
                    if n == 0 {
                        break;
                    }
                    let mut g = b.lock().unwrap();
                    if g.len() < 32768 {
                        g.push_str(&String::from_utf8_lossy(&tmp[..n]));
                    }
                }
            });
        }
        let term_id = Uuid::new_v4().to_string();
        let (done_tx, mut done_rx) = watch::channel(false);
        let (exit_tx, exit_rx) = watch::channel::<Option<i32>>(None);
        let (kill_tx, mut kill_rx) = oneshot::channel::<()>();
        let done_tx_reaper = done_tx.clone();
        tokio::spawn(async move {
            tokio::select! {
                st = child.wait() => {
                    let c = st.ok().and_then(|s| s.code()).unwrap_or(-1);
                    let _ = exit_tx.send(Some(c));
                    let _ = done_tx_reaper.send(true);
                }
                _ = &mut kill_rx => {
                    command::kill_child_tree(&mut child).await;
                    let c = child.try_wait().ok().flatten().and_then(|s| s.code()).unwrap_or(-1);
                    let _ = exit_tx.send(Some(c));
                    let _ = done_tx_reaper.send(true);
                }
            }
        });
        let tid_watch = term_id.clone();
        let out_watch = out_buf.clone();
        let sink_watch = self.sink.clone();
        let sess_watch = self.session_id.clone();
        let tt_watch = self.tool_terminals.clone();
        tokio::spawn(async move {
            let mut last_len = 0usize;
            let mut interval = tokio::time::interval(Duration::from_millis(150));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        let tool_call_id = tt_watch.lock().unwrap().get(&tid_watch).cloned();
                        if let Some(tc_id) = tool_call_id {
                            let snap = {
                                let g = out_watch.lock().unwrap();
                                if g.len() > last_len {
                                    last_len = g.len();
                                    Some(g.clone())
                                } else {
                                    None
                                }
                            };
                            if let Some(out) = snap {
                                let _ = sink_watch.send(json!({
                                    "type": "session_update",
                                    "session_id": sess_watch,
                                    "kind": "tool_call",
                                    "tool_call_id": tc_id,
                                    "output": out,
                                })).await;
                            }
                        }
                    }
                    res = done_rx.changed() => {
                        if res.is_err() || *done_rx.borrow() {
                            break;
                        }
                    }
                }
            }
        });
        self.terminals.insert(
            term_id.clone(),
            ManagedTerminal {
                command: display_cmd,
                output: out_buf,
                exit_rx,
                kill_tx: Some(kill_tx),
                done_tx,
            },
        );
        Ok(json!({ "jsonrpc": "2.0", "id": id, "result": { "terminalId": term_id } }))
    }

    async fn handle_term_output(&mut self, id: Value, params: &Value) -> Result<Value, String> {
        let tid = params["terminalId"].as_str().unwrap_or("");
        let Some(term) = self.terminals.get(tid) else {
            return Ok(json_err(id, -32002, "unknown terminalId"));
        };
        let exit_code = *term.exit_rx.borrow();
        let out = term.output.lock().unwrap().clone();
        Ok(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "output": out,
                "truncated": false,
                "exitStatus": exit_code.map(|c| json!({ "exitCode": c }))
            }
        }))
    }

    async fn handle_term_wait(
        &mut self,
        id: Value,
        params: &Value,
    ) -> Result<Option<Value>, String> {
        let tid = params["terminalId"].as_str().unwrap_or("").to_string();
        let Some(term) = self.terminals.get(&tid) else {
            return Ok(Some(json_err(id, -32002, "unknown terminalId")));
        };
        let already = *term.exit_rx.borrow();
        if let Some(code) = already {
            let _ = term.done_tx.send(true);
            tokio::time::sleep(Duration::from_millis(20)).await;
            let out = term.output.lock().unwrap().clone();
            let cmd_str = term.command.clone();
            emit_terminal_final_via(
                &self.sink,
                &self.session_id,
                &self.tool_terminals,
                &tid,
                &cmd_str,
                &out,
                code,
            )
            .await;
            return Ok(Some(
                json!({ "jsonrpc": "2.0", "id": id, "result": { "exitCode": code } }),
            ));
        }

        let mut exit_rx = term.exit_rx.clone();
        let out_arc = term.output.clone();
        let cmd_str = term.command.clone();
        let tool_terminals = self.tool_terminals.clone();
        let sink = self.sink.clone();
        let session_id = self.session_id.clone();
        let outbound_tx = self.outbound_tx.clone();
        let mut cancel_rx = self.cancel.clone();
        tokio::spawn(async move {
            let code = loop {
                if let Some(c) = *exit_rx.borrow() {
                    break c;
                }
                if *cancel_rx.borrow() {
                    let _ = outbound_tx.send(json_err(id, -32000, "session cancelled"));
                    return;
                }
                tokio::select! {
                    biased;
                    res = cancel_rx.changed() => {
                        if res.is_err() || *cancel_rx.borrow() {
                            let _ = outbound_tx.send(json_err(id, -32000, "session cancelled"));
                            return;
                        }
                    }
                    res = exit_rx.changed() => {
                        if res.is_err() {
                            break (*exit_rx.borrow()).unwrap_or(-1);
                        }
                    }
                }
            };
            tokio::time::sleep(Duration::from_millis(20)).await;
            let out = out_arc.lock().unwrap().clone();
            emit_terminal_final_via(
                &sink,
                &session_id,
                &tool_terminals,
                &tid,
                &cmd_str,
                &out,
                code,
            )
            .await;
            let _ = outbound_tx.send(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "exitCode": code }
            }));
        });
        Ok(None)
    }

    fn handle_term_kill(&mut self, id: Value, params: &Value) -> Value {
        let tid = params["terminalId"].as_str().unwrap_or("");
        if let Some(mut t) = self.terminals.remove(tid) {
            let _ = t.done_tx.send(true);
            if let Some(ktx) = t.kill_tx.take() {
                let _ = ktx.send(());
            }
        }
        json!({ "jsonrpc": "2.0", "id": id, "result": {} })
    }
}

async fn emit_terminal_final_via(
    sink: &mpsc::Sender<Value>,
    session_id: &str,
    tool_terminals: &Arc<Mutex<HashMap<String, String>>>,
    tid: &str,
    cmd_str: &str,
    out: &str,
    code: i32,
) {
    let bound_tool_id = tool_terminals.lock().unwrap().get(tid).cloned();
    if let Some(tc_id) = bound_tool_id {
        let _ = sink
            .send(json!({
                "type": "session_update",
                "session_id": session_id,
                "kind": "tool_call",
                "tool_call_id": tc_id,
                "output": out,
            }))
            .await;
    } else {
        let _ = sink
            .send(json!({
                "type": "session_update",
                "session_id": session_id,
                "kind": "terminal_out",
                "command": cmd_str,
                "output": out,
                "exit_code": code,
            }))
            .await;
    }
}

fn extract_acp_raw_input(raw: &Value) -> Option<String> {
    if raw.is_null() {
        return None;
    }
    if let Some(s) = raw.as_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    if raw.as_object().is_some_and(|o| o.is_empty()) || raw.as_array().is_some_and(|a| a.is_empty())
    {
        return None;
    }
    serde_json::to_string_pretty(raw)
        .ok()
        .filter(|s| !s.is_empty())
}

fn extract_acp_raw_output(raw: &Value) -> Option<String> {
    if raw.is_null() {
        return None;
    }
    if let Some(s) = raw.as_str() {
        return Some(s.to_string());
    }
    if let Some(s) = raw["content"]
        .as_str()
        .or_else(|| raw["output"].as_str())
        .or_else(|| raw["text"].as_str())
    {
        return Some(s.to_string());
    }
    if raw["stdout"].is_string() || raw["stderr"].is_string() {
        let out = raw["stdout"].as_str().unwrap_or("");
        let err = raw["stderr"].as_str().unwrap_or("");
        let combined = match (out.is_empty(), err.is_empty()) {
            (false, false) => format!("{out}\n{err}"),
            (false, true) => out.to_string(),
            (true, false) => err.to_string(),
            (true, true) => String::new(),
        };
        return (!combined.is_empty()).then_some(combined);
    }
    serde_json::to_string_pretty(raw)
        .ok()
        .filter(|s| !s.is_empty())
}

fn extract_acp_locations(raw: &Value) -> Vec<String> {
    let Some(arr) = raw.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                return Some(s.to_string());
            }
            let path = item["path"].as_str()?.trim();
            if path.is_empty() {
                return None;
            }
            if let Some(line) = item["line"].as_u64() {
                Some(format!("{path}:{line}"))
            } else {
                Some(path.to_string())
            }
        })
        .collect()
}

fn extract_acp_usage(upd: &Value) -> Option<Value> {
    let mut obj = serde_json::Map::new();
    if let Some(v) = upd["used"].as_u64() {
        obj.insert("context_used".into(), json!(v));
    }
    if let Some(v) = upd["size"].as_u64() {
        obj.insert("context_size".into(), json!(v));
    }
    if let Some(v) = upd["inputTokens"]
        .as_u64()
        .or_else(|| upd["input_tokens"].as_u64())
    {
        obj.insert("input_tokens".into(), json!(v));
    }
    if let Some(v) = upd["outputTokens"]
        .as_u64()
        .or_else(|| upd["output_tokens"].as_u64())
    {
        obj.insert("output_tokens".into(), json!(v));
    }
    if let Some(v) = upd["totalTokens"]
        .as_u64()
        .or_else(|| upd["total_tokens"].as_u64())
    {
        obj.insert("total_tokens".into(), json!(v));
    } else if let Some(v) = upd["used"].as_u64() {
        if !obj.contains_key("total_tokens") {
            obj.insert("total_tokens".into(), json!(v));
        }
    }
    if let Some(v) = upd["cachedReadTokens"]
        .as_u64()
        .or_else(|| upd["cacheRead"].as_u64())
        .or_else(|| upd["cache_read"].as_u64())
    {
        obj.insert("cache_read".into(), json!(v));
    }
    if obj.is_empty() {
        None
    } else {
        Some(Value::Object(obj))
    }
}

fn is_valid_mcp_tool_suffix(suffix: &str) -> bool {
    !suffix.is_empty()
        && !suffix.contains("..")
        && suffix
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn is_allowed_supervisor_mcp_tool(tool_name: &str, prefix: &str) -> bool {
    if prefix.is_empty() || tool_name.is_empty() {
        return false;
    }
    if tool_name.contains(char::is_whitespace) || tool_name.contains('\\') || tool_name.contains("..") {
        return false;
    }
    if tool_name == prefix {
        return true;
    }
    if let Some(rest) = tool_name.strip_prefix(prefix) {
        if let Some(after_sep) = rest.strip_prefix(['_', ':', '/', '.']) {
            if is_valid_mcp_tool_suffix(after_sep) {
                return true;
            }
        }
    }
    for lead in ["mcp__", "mcp_"] {
        if let Some(after_lead) = tool_name.strip_prefix(lead) {
            if let Some(rest) = after_lead.strip_prefix(prefix) {
                if let Some(after_sep) = rest.strip_prefix('_') {
                    if is_valid_mcp_tool_suffix(after_sep) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn permission_result(id: Value, option_id: Option<&str>) -> Value {
    match option_id {
        Some(oid) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "outcome": { "outcome": "selected", "optionId": oid } }
        }),
        None => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "outcome": { "outcome": "cancelled" } }
        }),
    }
}

fn json_err(id: Value, code: i32, msg: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": msg }
    })
}

/// 方案 B：按会话隔离的常驻热 ACP 进程配置（`AcpWarmDriver` 复用进程与 `sessionId`）。
#[derive(Debug, Clone)]
pub struct WarmSessionConfig {
    pub agent: AgentConfig,
    pub cwd: PathBuf,
    pub model: String,
    pub thinking_level: String,
    pub mcp_servers: Vec<Value>,
    pub supervisor_mode: bool,
    pub isolate_default_customizations: bool,
    pub allowed_mcp_prefix: String,
    pub allowed_global_mcp_prefixes: Vec<String>,
    pub max_blocked_tool_calls: u32,
}

#[derive(Debug, Clone)]
pub struct WarmTurnOutcome {
    pub final_text: String,
    pub thinking_requested: String,
    pub thinking_actual: String,
    pub blocked_tools: Vec<String>,
    pub cancelled: bool,
    pub acp_session_id: String,
}

pub struct WarmAcpSession {
    child: tokio::process::Child,
    child_pid: Option<u32>,
    drv: Driver<tokio::process::ChildStdin>,
    session_id: String,
    session_res: Value,
    image_ok: bool,
    default_model: String,
    default_thinking: String,
    model_default_thinking: HashMap<String, String>,
    current_model: String,
    applied_thinking: String,
    turns: u32,
    last_used: Instant,
    stderr_tail: Arc<Mutex<String>>,
}

impl WarmAcpSession {
    pub async fn spawn(
        cfg: WarmSessionConfig,
        init_sink: mpsc::Sender<Value>,
        cancel: watch::Receiver<bool>,
        startup_timeout: Duration,
    ) -> Result<Self, String> {
        let _ = std::fs::create_dir_all(&cfg.cwd);
        let (prog, mut launch_args) = command::split_cmdline(&cfg.agent.cmd)?;
        if cfg.supervisor_mode
            && cfg.isolate_default_customizations
            && (cfg.agent.preset.eq_ignore_ascii_case("antigravity")
                || (prog.eq_ignore_ascii_case("agy")
                    && launch_args.iter().any(|a| a.eq_ignore_ascii_case("acp"))))
            && !launch_args
                .iter()
                .any(|a| a == "--include-default-customizations=false")
        {
            launch_args.push("--include-default-customizations=false".to_string());
        }

        let probe_msg = PromptStartMsg {
            session_id: "warm-init".into(),
            run_id: None,
            acp_session_key: None,
            cwd: cfg.cwd.to_string_lossy().into_owned(),
            agent: cfg.agent.clone(),
            model: cfg.model.clone(),
            thinking_level: cfg.thinking_level.clone(),
            permission_policy: "ask".into(),
            text: String::new(),
            files: Vec::new(),
            attachments: Vec::new(),
            supervisor_mode: cfg.supervisor_mode,
            isolate_default_customizations: cfg.isolate_default_customizations,
            wakeup_id: None,
            wakeup_token: None,
            server_http_url: None,
            worker_progress_token: None,
            use_worktree: false,
            task_id: None,
            base_branch: None,
            mcp_servers: cfg.mcp_servers.clone(),
            allowed_mcp_prefix: Some(cfg.allowed_mcp_prefix.clone()),
            system_prompt: None,
        subagent_mode: None,
        };
        let mut cmd =
            prepare_agent_command(&probe_msg, &prog, &launch_args, &init_sink, &cancel).await?;
        cmd.current_dir(&cfg.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command::configure_child_group(&mut cmd);
        for (k, v) in &cfg.agent.env {
            cmd.env(k, v);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("启动常驻主管 Agent 失败：{e}"))?;
        let child_pid = child.id();
        track_child_pid(child_pid);

        let stdin = child.stdin.take().ok_or("missing child stdin")?;
        let stdout = child.stdout.take().ok_or("missing child stdout")?;
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        if let Some(mut se) = child.stderr.take() {
            let tail = stderr_tail.clone();
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut buf = [0u8; 1024];
                loop {
                    match se.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if let Ok(mut g) = tail.lock() {
                                if g.len() < 2048 {
                                    g.push_str(&String::from_utf8_lossy(&buf[..n]));
                                }
                            }
                        }
                    }
                }
            });
        }

        let (tx, rx) = mpsc::unbounded_channel::<Option<Value>>();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&line) {
                            if tx.send(Some(v)).is_err() {
                                return;
                            }
                        }
                    }
                    _ => {
                        let _ = tx.send(None);
                        return;
                    }
                }
            }
        });

        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel::<Value>();
        let mut drv = Driver {
            session_id: "warm-init".into(),
            cwd: cfg.cwd.clone(),
            policy: "ask".into(),
            writer: stdin,
            rx,
            outbound_tx,
            outbound_rx,
            next_id: 1,
            suppress_chunks: true,
            startup_text: None,
            stream: StreamCoalescer::new(),
            plan_run_key: Uuid::new_v4().to_string(),
            tool_starts: HashMap::new(),
            tool_titles: HashMap::new(),
            tool_terminals: Arc::new(Mutex::new(HashMap::new())),
            last_activity: (String::new(), String::new()),
            sink: init_sink,
            pending_perms: Arc::new(Mutex::new(HashMap::new())),
            perm_cache: Arc::new(Mutex::new(PermissionCache::default())),
            cancel,
            terminals: HashMap::new(),
            supervisor_mode: cfg.supervisor_mode,
            read_only_subagent: false,
            allowed_mcp_prefix: if cfg.allowed_mcp_prefix.is_empty() {
                "chat-supervisor".into()
            } else {
                cfg.allowed_mcp_prefix
            },
            allowed_global_mcp_prefixes: cfg.allowed_global_mcp_prefixes,
            blocked_guard: BlockedToolTracker::new(cfg.max_blocked_tool_calls),
            turn_text: String::new(),
            policy_violation: None,
            latest_config_options: None,
        };

        let init_res = tokio::time::timeout(startup_timeout, async {
            let init_resp = drv
                .call(
                    "initialize",
                    json!({
                        "protocolVersion": 1,
                        "clientCapabilities": {
                            "fs": { "readTextFile": !cfg.supervisor_mode, "writeTextFile": !cfg.supervisor_mode },
                            "terminal": !cfg.supervisor_mode,
                        }
                    }),
                )
                .await?;
            let image_ok = init_resp
                .get("agentCapabilities")
                .and_then(|c| c.get("promptCapabilities"))
                .and_then(|p| p.get("image"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut new_res = drv
                .call(
                    "session/new",
                    json!({ "cwd": cfg.cwd, "mcpServers": cfg.mcp_servers }),
                )
                .await?;
            let sid = new_res["sessionId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Agent 未返回 sessionId".to_string())?
                .to_string();
            if cfg.supervisor_mode {
                apply_supervisor_mode(&mut drv, &sid, &new_res).await;
            }
            let initial_catalog = extract_acp_model_catalog(&new_res);
            let default_model = initial_catalog.default_model.unwrap_or_default();
            let default_thinking = initial_catalog.default_thinking.unwrap_or_default();
            let mut model_default_thinking = HashMap::new();
            if !default_model.is_empty() && !default_thinking.is_empty() {
                model_default_thinking
                    .insert(default_model.to_ascii_lowercase(), default_thinking.clone());
            }
            let applied_thinking = apply_acp_session_preferences(
                &mut drv,
                &sid,
                &mut new_res,
                &cfg.model,
                &cfg.thinking_level,
            )
            .await
            .unwrap_or_default();
            let current_model = extract_acp_model_catalog(&new_res)
                .default_model
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if !cfg.model.trim().is_empty() {
                        cfg.model.trim().to_string()
                    } else {
                        default_model.clone()
                    }
                });
            if !current_model.is_empty() && cfg.thinking_level.trim().is_empty() && !applied_thinking.is_empty() {
                model_default_thinking
                    .entry(current_model.to_ascii_lowercase())
                    .or_insert_with(|| applied_thinking.clone());
            }
            Ok::<_, String>((
                sid,
                new_res,
                default_model,
                default_thinking,
                model_default_thinking,
                current_model,
                applied_thinking,
                image_ok,
            ))
        })
        .await;

        let (
            session_id,
            session_res,
            default_model,
            default_thinking,
            model_default_thinking,
            current_model,
            applied_thinking,
            image_ok,
        ) = match init_res {
            Ok(Ok(tuple)) => tuple,
            Ok(Err(e)) => {
                command::kill_child_tree(&mut child).await;
                untrack_child_pid(child_pid);
                let tail = stderr_tail.lock().map(|g| g.trim().to_string()).unwrap_or_default();
                return Err(if tail.is_empty() { e } else { format!("{e} (stderr: {tail})") });
            }
            Err(_) => {
                command::kill_child_tree(&mut child).await;
                untrack_child_pid(child_pid);
                return Err("常驻主管 Agent 初始化超时".into());
            }
        };

        let (dead_tx, _) = mpsc::channel(1);
        drv.sink = dead_tx;
        Ok(Self {
            child,
            child_pid,
            drv,
            session_id,
            session_res,
            image_ok,
            default_model,
            default_thinking,
            model_default_thinking,
            current_model,
            applied_thinking,
            turns: 0,
            last_used: Instant::now(),
            stderr_tail,
        })
    }

    pub fn is_alive(&mut self) -> bool {
        self.child.try_wait().ok().flatten().is_none()
    }

    pub fn turns(&self) -> u32 {
        self.turns
    }

    pub fn last_used(&self) -> Instant {
        self.last_used
    }

    pub fn acp_session_id(&self) -> &str {
        &self.session_id
    }

    pub fn applied_thinking(&self) -> &str {
        &self.applied_thinking
    }

    pub fn update_guard(
        &mut self,
        allowed_global_mcp_prefixes: Vec<String>,
        max_blocked_tool_calls: u32,
    ) {
        self.drv.allowed_global_mcp_prefixes = allowed_global_mcp_prefixes;
        self.drv.blocked_guard.set_limit(max_blocked_tool_calls);
    }

    pub async fn run_turn(
        &mut self,
        turn_session_id: &str,
        text: &str,
        attachments: &[crate::store::StagedAttachment],
        model: &str,
        thinking_level: &str,
        sink: mpsc::Sender<Value>,
        cancel: watch::Receiver<bool>,
        turn_timeout: Duration,
    ) -> Result<WarmTurnOutcome, String> {
        if !self.is_alive() {
            return Err("常驻主管进程已退出".into());
        }
        self.drv.session_id = turn_session_id.to_string();
        self.drv.sink = sink;
        self.drv.cancel = cancel.clone();
        self.drv.stream = StreamCoalescer::new();
        self.drv.plan_run_key = Uuid::new_v4().to_string();
        self.drv.blocked_guard.reset_turn();
        self.drv.turn_text.clear();
        self.drv.policy_violation = None;
        self.drv.suppress_chunks = false;

        let req_model = model.trim();
        let req_thinking = thinking_level.trim();
        let target_model = if !req_model.is_empty() {
            req_model
        } else {
            self.default_model.as_str()
        };
        let model_changed =
            !target_model.is_empty() && !target_model.eq_ignore_ascii_case(&self.current_model);
        let fallback_thinking = self
            .model_default_thinking
            .get(&target_model.to_ascii_lowercase())
            .map(String::as_str)
            .unwrap_or(self.default_thinking.as_str());
        let target_thinking = if !req_thinking.is_empty() {
            req_thinking
        } else if !model_changed
            || self
                .model_default_thinking
                .contains_key(&target_model.to_ascii_lowercase())
        {
            fallback_thinking
        } else {
            ""
        };
        let thinking_changed = !target_thinking.is_empty()
            && !target_thinking.eq_ignore_ascii_case(&self.applied_thinking);

        if model_changed || thinking_changed {
            self.applied_thinking = apply_acp_session_preferences(
                &mut self.drv,
                &self.session_id,
                &mut self.session_res,
                target_model,
                target_thinking,
            )
            .await
            .unwrap_or_default();
            if !target_model.is_empty() {
                self.current_model = extract_acp_model_catalog(&self.session_res)
                    .default_model
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| target_model.to_string());
                if req_thinking.is_empty() && !self.applied_thinking.is_empty() {
                    self.model_default_thinking
                        .entry(self.current_model.to_ascii_lowercase())
                        .or_insert_with(|| self.applied_thinking.clone());
                }
            }
        }

        let prompt_blocks =
            crate::media::build_staged_prompt_blocks(text, attachments, self.image_ok);
        let prompt_res = tokio::time::timeout(turn_timeout, async {
            let prompt_req_id = self
                .drv
                .send_req(
                    "session/prompt",
                    json!({
                        "sessionId": self.session_id,
                        "prompt": prompt_blocks,
                        "_meta": { "thinkingLevel": req_thinking },
                    }),
                )
                .await?;
            let mut cancel_rx = cancel;
            let cancelled = self
                .drv
                .wait_resp_or_cancel(prompt_req_id, &mut cancel_rx)
                .await?;
            if cancelled {
                let _ = self
                    .drv
                    .notify("session/cancel", json!({ "sessionId": self.session_id }))
                    .await;
                let _ = tokio::time::timeout(
                    Duration::from_secs(3),
                    self.drv.wait_resp(prompt_req_id),
                )
                .await;
            }
            self.drv
                .stream
                .finish_active(&self.drv.sink, &self.drv.session_id)
                .await;
            self.drv.emit_activity("idle", "").await;
            Ok::<bool, String>(cancelled)
        })
        .await;

        // 立即释放本轮事件通道发送端，避免调用方 `ev_task` 等待 `sink_rx` 关闭时死锁。
        let (dead_tx, _) = mpsc::channel(1);
        self.drv.sink = dead_tx;

        let cancelled = match prompt_res {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => {
                let tail = self
                    .stderr_tail
                    .lock()
                    .map(|g| g.trim().to_string())
                    .unwrap_or_default();
                return Err(if tail.is_empty() || e.contains("policy_violation") {
                    e
                } else {
                    format!("{e} (stderr: {tail})")
                });
            }
            Err(_) => {
                let _ = self
                    .drv
                    .notify("session/cancel", json!({ "sessionId": self.session_id }))
                    .await;
                return Err(format!("主管推理超时（{}s）", turn_timeout.as_secs()));
            }
        };

        self.turns = self.turns.saturating_add(1);
        self.last_used = Instant::now();
        Ok(WarmTurnOutcome {
            final_text: std::mem::take(&mut self.drv.turn_text),
            thinking_requested: req_thinking.to_string(),
            thinking_actual: self.applied_thinking.clone(),
            blocked_tools: self.drv.blocked_guard.take_blocked_tools(),
            cancelled,
            acp_session_id: self.session_id.clone(),
        })
    }

    pub async fn close(mut self) {
        command::kill_child_tree(&mut self.child).await;
        if let Some(pid) = self.child_pid.take() {
            command::kill_pid_tree(pid).await;
            untrack_child_pid(Some(pid));
        }
    }
}

impl Drop for WarmAcpSession {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        if let Some(pid) = self.child_pid.take() {
            untrack_child_pid(Some(pid));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn acp_client_drives_initialize_prompt_permission_and_plan() {
        let dir = std::env::temp_dir().join(format!("acp_drv_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let (client_read, mut agent_write) = tokio::io::duplex(64 * 1024);
        let (mut agent_read, client_write) = tokio::io::duplex(64 * 1024);

        let (sink_tx, mut sink_rx) = mpsc::channel::<Value>(32);
        let pending_perms: PendingPerms = Arc::new(Mutex::new(HashMap::new()));
        let perm_cache = Arc::new(Mutex::new(PermissionCache::default()));
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let pending_clone = pending_perms.clone();
        let agent_task = tokio::spawn(async move {
            let mut lines = BufReader::new(&mut agent_read).lines();

            // 1. initialize
            let req1: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(req1["method"], "initialize");
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":req1["id"],"result":{"protocolVersion":1,"agentCapabilities":{"promptCapabilities":{"image":true}}}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            // 2. session/new
            let req2: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(req2["method"], "session/new");
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":req2["id"],"result":{"sessionId":"acp-test-1"}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            // 3. session/prompt
            let req3: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(req3["method"], "session/prompt");

            // Emit plan + ask permission + approve + chunk + done
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp-test-1","update":{"sessionUpdate":"plan","entries":[{"content":"Run check","status":"in_progress"}]}}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":99,"method":"session/request_permission","params":{"toolCall":{"title":"cargo check","kind":"execute","locations":[]},"options":[{"optionId":"allow_once","kind":"allow_once"},{"optionId":"reject_once","kind":"reject_once"}]}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let perm_resp: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(perm_resp["id"], 99);
            assert_eq!(perm_resp["result"]["outcome"]["optionId"], "allow_once");

            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp-test-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"All green!"}}}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":req3["id"],"result":{"stopReason":"end_turn"}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });

        // Auto-answer permission_request arriving on sink
        let responder = tokio::spawn(async move {
            let mut saw_plan = false;
            let mut saw_text = false;
            while let Some(ev) = sink_rx.recv().await {
                if ev["kind"] == "plan" {
                    saw_plan = true;
                } else if ev["kind"] == "text_delta" && ev["delta"] == "All green!" {
                    saw_text = true;
                } else if ev["kind"] == "permission_request" {
                    let req_id = ev["req_id"].as_str().unwrap().to_string();
                    let tx = pending_clone.lock().unwrap().remove(&req_id).unwrap();
                    let _ = tx.send("allow_once".to_string());
                }
            }
            (saw_plan, saw_text)
        });

        let msg = PromptStartMsg {
            run_id: None,
            session_id: "s-1".into(),
            acp_session_key: None,
            cwd: dir.to_string_lossy().into(),
            agent: AgentConfig {
                id: None,
                preset: String::new(),
                cmd: "mock".into(),
                env: HashMap::new(),
            },
            model: String::new(),
            thinking_level: "中".into(),
            permission_policy: "ask".into(),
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
        subagent_mode: None,
        };

        let out_key = drive_stdio(
            client_read,
            client_write,
            &msg,
            &dir,
            sink_tx,
            pending_perms,
            perm_cache,
            cancel_rx,
        )
        .await
        .unwrap();
        assert_eq!(out_key.as_deref(), Some("acp-test-1"));
        agent_task.await.unwrap();
        let (saw_plan, saw_text) = responder.await.unwrap();
        assert!(saw_plan && saw_text);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn probe_acp_stdio_prefers_config_options_and_deletes_temp_session() {
        let dir = std::env::temp_dir().join(format!("acp_probe_m_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let (client_read, mut agent_write) = tokio::io::duplex(32 * 1024);
        let (mut agent_read, client_write) = tokio::io::duplex(32 * 1024);

        let agent_task = tokio::spawn(async move {
            let mut lines = BufReader::new(&mut agent_read).lines();

            let req1: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(req1["method"], "initialize");
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({
                            "jsonrpc": "2.0",
                            "id": req1["id"],
                            "result": {
                                "protocolVersion": 1,
                                "agentCapabilities": { "sessionCapabilities": { "delete": {} } }
                            }
                        })
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let req2: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(req2["method"], "session/new");
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({
                            "jsonrpc": "2.0",
                            "id": req2["id"],
                            "result": {
                                "sessionId": "probe-sid-1",
                                "models": {
                                    "currentModelId": "xy-openai/gpt-6.2-astra[max]",
                                    "availableModels": [
                                        { "modelId": "xy-openai/gpt-6.2-astra[low]" },
                                        { "modelId": "xy-openai/gpt-6.2-astra[max]" }
                                    ]
                                },
                                "configOptions": [
                                    {
                                        "id": "model",
                                        "category": "model",
                                        "type": "select",
                                        "currentValue": "xy-openai/gpt-6.2-astra",
                                        "options": [
                                            { "value": "xy-open/glm-5.3", "name": "GLM-5.3" },
                                            { "value": "xy-openai/gpt-6.2-astra", "name": "6.2 Astra" }
                                        ]
                                    }
                                ]
                            }
                        })
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let req3: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(req3["method"], "session/delete");
            assert_eq!(req3["params"]["sessionId"], "probe-sid-1");
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({ "jsonrpc": "2.0", "id": req3["id"], "result": {} })
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });

        let probed = probe_acp_stdio(client_read, client_write, &dir)
            .await
            .unwrap();
        assert_eq!(
            probed.default_model.as_deref(),
            Some("xy-openai/gpt-6.2-astra")
        );
        assert_eq!(
            probed.model_options,
            vec!["xy-open/glm-5.3", "xy-openai/gpt-6.2-astra"]
        );
        agent_task.await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn acp_client_syncs_models_and_sets_config_options_for_model_and_thinking() {
        let dir = std::env::temp_dir().join(format!("acp_cfg_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let (client_read, mut agent_write) = tokio::io::duplex(32 * 1024);
        let (mut agent_read, client_write) = tokio::io::duplex(32 * 1024);
        let (sink_tx, mut sink_rx) = mpsc::channel::<Value>(32);
        let pending_perms: PendingPerms = Arc::new(Mutex::new(HashMap::new()));
        let perm_cache = Arc::new(Mutex::new(PermissionCache::default()));
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let agent_task = tokio::spawn(async move {
            let mut lines = BufReader::new(&mut agent_read).lines();

            let r1: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(r1["method"], "initialize");
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":r1["id"],"result":{"protocolVersion":1}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let r2: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(r2["method"], "session/new");
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({
                            "jsonrpc": "2.0",
                            "id": r2["id"],
                            "result": {
                                "sessionId": "acp-cfg-1",
                                "configOptions": [
                                    {
                                        "id": "model",
                                        "category": "model",
                                        "currentValue": "xy-openai/gpt-6.2-astra",
                                        "options": [
                                            { "value": "xy-open/glm-5.3", "name": "GLM-5.3" },
                                            { "value": "xy-openai/gpt-6.2-astra", "name": "6.2 Astra" }
                                        ]
                                    },
                                    {
                                        "id": "reasoning_effort",
                                        "category": "thought_level",
                                        "currentValue": "max",
                                        "options": [
                                            { "value": "low" },
                                            { "value": "high" },
                                            { "value": "max" }
                                        ]
                                    }
                                ]
                            }
                        })
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let r3: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(r3["method"], "session/set_config_option");
            assert_eq!(r3["params"]["configId"], "model");
            assert_eq!(r3["params"]["value"], "xy-open/glm-5.3");
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({
                            "jsonrpc": "2.0",
                            "id": r3["id"],
                            "result": {
                                "configOptions": [
                                    {
                                        "id": "reasoning_effort",
                                        "category": "thought_level",
                                        "currentValue": "max",
                                        "options": [
                                            { "value": "low" },
                                            { "value": "high" }
                                        ]
                                    }
                                ]
                            }
                        })
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let r4: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(r4["method"], "session/set_config_option");
            assert_eq!(r4["params"]["configId"], "reasoning_effort");
            assert_eq!(r4["params"]["value"], "low");
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({ "jsonrpc": "2.0", "id": r4["id"], "result": {} })
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let r5: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(r5["method"], "session/prompt");
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":r5["id"],"result":{"stopReason":"end_turn"}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });

        let msg = PromptStartMsg {
            run_id: None,
            session_id: "s-cfg".into(),
            acp_session_key: None,
            cwd: dir.to_string_lossy().into(),
            agent: AgentConfig {
                id: Some("ag-123".into()),
                preset: "codex".into(),
                cmd: "codex-acp".into(),
                env: HashMap::new(),
            },
            model: "xy-open/glm-5.3".into(),
            thinking_level: "低".into(),
            permission_policy: "ask".into(),
            text: "ping".into(),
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
        subagent_mode: None,
        };

        let out_key = drive_stdio(
            client_read,
            client_write,
            &msg,
            &dir,
            sink_tx,
            pending_perms,
            perm_cache,
            cancel_rx,
        )
        .await
        .unwrap();
        assert_eq!(out_key.as_deref(), Some("acp-cfg-1"));
        agent_task.await.unwrap();

        let mut synced_models: Option<Value> = None;
        while let Ok(ev) = sink_rx.try_recv() {
            if ev["type"] == "agent_models" {
                synced_models = Some(ev);
            }
        }
        let m_ev = synced_models.expect("should emit agent_models event");
        assert_eq!(m_ev["agent_id"], "ag-123");
        assert_eq!(m_ev["default_model"], "xy-openai/gpt-6.2-astra");
        assert_eq!(
            m_ev["model_options"],
            json!(["xy-open/glm-5.3", "xy-openai/gpt-6.2-astra"])
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn acp_client_streams_thoughts_tool_calls_diffs_usage_and_rotates_text_keys() {
        let dir = std::env::temp_dir().join(format!("acp_act_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let (client_read, mut agent_write) = tokio::io::duplex(64 * 1024);
        let (mut agent_read, client_write) = tokio::io::duplex(64 * 1024);
        let (sink_tx, mut sink_rx) = mpsc::channel::<Value>(64);
        let pending_perms: PendingPerms = Arc::new(Mutex::new(HashMap::new()));
        let perm_cache = Arc::new(Mutex::new(PermissionCache::default()));
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let agent_task = tokio::spawn(async move {
            let mut lines = BufReader::new(&mut agent_read).lines();

            let r1: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":r1["id"],"result":{"protocolVersion":1}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let r2: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":r2["id"],"result":{"sessionId":"acp-act-1"}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let r3: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(r3["method"], "session/prompt");

            let updates = vec![
                json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"Analyzing..."}}),
                json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Let me edit."}}),
                json!({
                    "sessionUpdate":"tool_call",
                    "toolCallId":"tc-edit-1",
                    "title":"Edit lib.rs",
                    "name":"edit_file",
                    "kind":"edit",
                    "status":"in_progress",
                    "rawInput":{"path":"src/lib.rs"},
                    "locations":[{"path":"src/lib.rs","line":10}]
                }),
                json!({
                    "sessionUpdate":"tool_call_update",
                    "toolCallId":"tc-edit-1",
                    "status":"completed",
                    "content":[{"type":"diff","path":"src/lib.rs","oldText":"fn a() {}","newText":"fn b() {}"}],
                    "rawOutput":{"ok":true}
                }),
                json!({"sessionUpdate":"usage_update","used":400,"size":200000}),
                json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Updated."}}),
            ];
            for upd in updates {
                agent_write
                    .write_all(
                        format!(
                            "{}\n",
                            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp-act-1","update":upd}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }

            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":r3["id"],"result":{"stopReason":"end_turn"}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });

        let msg = PromptStartMsg {
            run_id: None,
            session_id: "s-act".into(),
            acp_session_key: None,
            cwd: dir.to_string_lossy().into(),
            agent: AgentConfig {
                id: None,
                preset: "claude".into(),
                cmd: "claude-agent-acp".into(),
                env: HashMap::new(),
            },
            model: String::new(),
            thinking_level: "中".into(),
            permission_policy: "allow_all".into(),
            text: "edit".into(),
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
        subagent_mode: None,
        };

        drive_stdio(
            client_read,
            client_write,
            &msg,
            &dir,
            sink_tx,
            pending_perms,
            perm_cache,
            cancel_rx,
        )
        .await
        .unwrap();
        agent_task.await.unwrap();

        let mut events = Vec::new();
        while let Ok(ev) = sink_rx.try_recv() {
            events.push(ev);
        }

        assert!(events
            .iter()
            .any(|e| e["kind"] == "thought_delta" && e["delta"] == "Analyzing..."));
        assert!(events.iter().any(|e| e["kind"] == "thought_delta"
            && e["done"] == true
            && e["duration_ms"].is_u64()));

        let text_starts: Vec<String> = events
            .iter()
            .filter(|e| e["kind"] == "text_delta" && e["done"] == false)
            .filter_map(|e| e["turn_key"].as_str().map(str::to_string))
            .collect();
        assert_eq!(text_starts.len(), 2);
        assert_ne!(text_starts[0], text_starts[1]);

        let tc_done = events
            .iter()
            .find(|e| e["kind"] == "tool_call" && e["status"] == "completed")
            .unwrap();
        assert_eq!(tc_done["tool_call_id"], "tc-edit-1");
        assert_eq!(tc_done["diffs"][0]["path"], "src/lib.rs");
        assert!(tc_done["duration_ms"].is_u64());

        assert!(events
            .iter()
            .any(|e| e["kind"] == "activity" && e["usage"]["context_used"] == 400));
        assert_eq!(events.last().unwrap()["phase"], "idle");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn acp_client_preserves_tool_title_on_sparse_update_and_leaves_tooling_when_done() {
        let dir = std::env::temp_dir().join(format!("acp_sp_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let (client_read, mut agent_write) = tokio::io::duplex(32 * 1024);
        let (mut agent_read, client_write) = tokio::io::duplex(32 * 1024);
        let (sink_tx, mut sink_rx) = mpsc::channel::<Value>(32);
        let pending_perms: PendingPerms = Arc::new(Mutex::new(HashMap::new()));
        let perm_cache = Arc::new(Mutex::new(PermissionCache::default()));
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let agent_task = tokio::spawn(async move {
            let mut lines = BufReader::new(&mut agent_read).lines();

            let r1: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":r1["id"],"result":{"protocolVersion":1}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let r2: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":r2["id"],"result":{"sessionId":"acp-sp-1"}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let r3: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            for upd in [
                json!({
                    "sessionUpdate":"tool_call",
                    "toolCallId":"tc-sp-1",
                    "title":"bash: cargo test",
                    "name":"bash",
                    "kind":"execute",
                    "status":"in_progress"
                }),
                // 稀疏更新：不携带 title/name/status，只补 output
                json!({
                    "sessionUpdate":"tool_call_update",
                    "toolCallId":"tc-sp-1",
                    "content":[{"type":"content","text":"running..."}]
                }),
                json!({
                    "sessionUpdate":"tool_call_update",
                    "toolCallId":"tc-sp-1",
                    "status":"completed"
                }),
            ] {
                agent_write
                    .write_all(
                        format!(
                            "{}\n",
                            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp-sp-1","update":upd}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":r3["id"],"result":{"stopReason":"end_turn"}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });

        let msg = PromptStartMsg {
            run_id: None,
            session_id: "s-sp".into(),
            acp_session_key: None,
            cwd: dir.to_string_lossy().into(),
            agent: AgentConfig {
                id: None,
                preset: "codex".into(),
                cmd: "codex-acp".into(),
                env: HashMap::new(),
            },
            model: String::new(),
            thinking_level: "中".into(),
            permission_policy: "allow_all".into(),
            text: "test".into(),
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
        subagent_mode: None,
        };

        drive_stdio(
            client_read,
            client_write,
            &msg,
            &dir,
            sink_tx,
            pending_perms,
            perm_cache,
            cancel_rx,
        )
        .await
        .unwrap();
        agent_task.await.unwrap();

        let mut acts = Vec::new();
        while let Ok(ev) = sink_rx.try_recv() {
            if ev["kind"] == "activity" {
                acts.push((
                    ev["phase"].as_str().unwrap_or("").to_string(),
                    ev["detail"].as_str().unwrap_or("").to_string(),
                ));
            }
        }
        assert!(
            !acts.iter().any(|(_, d)| d == "执行工具中…"),
            "sparse update should not overwrite title with generic placeholder: {acts:?}"
        );
        let tooling_idx = acts
            .iter()
            .position(|(p, d)| p == "tooling" && d == "bash: cargo test")
            .expect("should report tooling with tool title");
        assert!(
            acts[tooling_idx + 1..]
                .iter()
                .any(|(p, _)| p == "connecting"),
            "should leave tooling phase once tool_call completes: {acts:?}"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn acp_client_term_wait_does_not_block_cancel_or_kill() {
        let dir = std::env::temp_dir().join(format!("acp_tw_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let (client_read, mut agent_write) = tokio::io::duplex(32 * 1024);
        let (mut agent_read, client_write) = tokio::io::duplex(32 * 1024);
        let (sink_tx, _sink_rx) = mpsc::channel::<Value>(32);
        let pending_perms: PendingPerms = Arc::new(Mutex::new(HashMap::new()));
        let perm_cache = Arc::new(Mutex::new(PermissionCache::default()));
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let (cmd_prog, cmd_args) = if cfg!(windows) {
            ("cmd", vec!["/C", "ping", "-n", "15", "127.0.0.1"])
        } else {
            ("sh", vec!["-c", "sleep 15"])
        };

        let agent_task = tokio::spawn(async move {
            let mut lines = BufReader::new(&mut agent_read).lines();

            let r1: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":r1["id"],"result":{"protocolVersion":1}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let r2: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":r2["id"],"result":{"sessionId":"acp-tw-1"}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let r3: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":101,"method":"terminal/create","params":{"command":cmd_prog,"args":cmd_args}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let create_resp: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let tid = create_resp["result"]["terminalId"]
                .as_str()
                .unwrap()
                .to_string();

            // 发起阻塞性 terminal/wait_for_exit 后，立即紧接着发 terminal/kill，验证不会被 wait 卡死
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":102,"method":"terminal/wait_for_exit","params":{"terminalId":tid}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":103,"method":"terminal/kill","params":{"terminalId":tid}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let mut saw_kill = false;
            let mut saw_wait = false;
            while !(saw_kill && saw_wait) {
                let line = tokio::time::timeout(Duration::from_secs(4), lines.next_line())
                    .await
                    .expect("wait/kill responses should arrive promptly without deadlock")
                    .unwrap()
                    .unwrap();
                let resp: Value = serde_json::from_str(&line).unwrap();
                if resp["id"] == 103 {
                    saw_kill = true;
                } else if resp["id"] == 102 {
                    saw_wait = true;
                }
            }

            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":r3["id"],"result":{"stopReason":"end_turn"}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });

        let msg = PromptStartMsg {
            run_id: None,
            session_id: "s-tw".into(),
            acp_session_key: None,
            cwd: dir.to_string_lossy().into(),
            agent: AgentConfig {
                id: None,
                preset: "codex".into(),
                cmd: "codex-acp".into(),
                env: HashMap::new(),
            },
            model: String::new(),
            thinking_level: "中".into(),
            permission_policy: "allow_all".into(),
            text: "wait".into(),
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
        subagent_mode: None,
        };

        tokio::time::timeout(
            Duration::from_secs(6),
            drive_stdio(
                client_read,
                client_write,
                &msg,
                &dir,
                sink_tx,
                pending_perms,
                perm_cache,
                cancel_rx,
            ),
        )
        .await
        .expect("drive_stdio should finish promptly without term wait deadlock")
        .unwrap();
        agent_task.await.unwrap();

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn supervisor_mcp_permission_matches_single_and_double_underscore_safely() {
        for allowed in [
            "chat-supervisor",
            "chat-supervisor_post_message",
            "chat-supervisor/post_message",
            "chat-supervisor:post_message",
            "chat-supervisor.post_message",
            "mcp__chat-supervisor__post_message",
            "mcp_chat-supervisor_post_message",
        ] {
            assert!(
                is_allowed_supervisor_mcp_tool(allowed, "chat-supervisor"),
                "expected allowed: {allowed}"
            );
        }
        for blocked in [
            "",
            "bash",
            "post_message",
            "chat-supervisor-evil_post_message",
            "mcp_chat-supervisor-evil_post_message",
            "mcp__chat-supervisor-evil__post_message",
            "mcp_other_post_message",
            "Run mcp_chat-supervisor_post_message",
            "chat-supervisor/../../Windows/System32/cmd.exe",
            "chat-supervisor/sub/cmd.exe /c whoami",
            "chat-supervisor\\cmd.exe",
        ] {
            assert!(
                !is_allowed_supervisor_mcp_tool(blocked, "chat-supervisor"),
                "expected blocked: {blocked}"
            );
        }
        assert!(!is_allowed_supervisor_mcp_tool(
            "mcp_chat-supervisor_post_message",
            ""
        ));
    }

    #[test]
    fn extract_tool_preview_falls_back_to_raw_input() {
        assert_eq!(
            extract_tool_preview(&json!({ "name": "mcp_chat-supervisor_find_projects" })),
            "mcp_chat-supervisor_find_projects"
        );
        assert_eq!(
            extract_tool_preview(&json!({ "title": "", "rawInput": { "command": "git status --short" } })),
            "git status --short"
        );
        assert_eq!(
            extract_tool_preview(&json!({ "rawInput": { "command": ["node", "--test"] } })),
            "node --test"
        );
        assert_eq!(
            extract_tool_preview(&json!({ "rawInput": { "path": "src.js" } })),
            "src.js"
        );
        assert_eq!(extract_tool_preview(&json!({})), "");
    }

    #[tokio::test]
    async fn probe_acp_stdio_discovers_per_model_thinking_and_config_option_update() {
        let dir = std::env::temp_dir().join(format!("acp_probe_think_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let (client_read, mut agent_write) = tokio::io::duplex(32 * 1024);
        let (mut agent_read, client_write) = tokio::io::duplex(32 * 1024);

        let agent_task = tokio::spawn(async move {
            let mut lines = BufReader::new(&mut agent_read).lines();

            let r1: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(r1["method"], "initialize");
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({
                            "jsonrpc": "2.0",
                            "id": r1["id"],
                            "result": {
                                "protocolVersion": 1,
                                "agentCapabilities": { "sessionCapabilities": { "delete": {} } }
                            }
                        })
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let r2: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(r2["method"], "session/new");
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({
                            "jsonrpc": "2.0",
                            "id": r2["id"],
                            "result": {
                                "sessionId": "probe-think-1",
                                "configOptions": [
                                    {
                                        "id": "model",
                                        "category": "model",
                                        "currentValue": "gpt-5.3-codex",
                                        "options": [
                                            { "value": "gpt-5.3-codex" },
                                            { "value": "gpt-5-mini" },
                                            { "value": "fast-no-think" }
                                        ]
                                    },
                                    {
                                        "id": "reasoning_effort",
                                        "category": "thought_level",
                                        "currentValue": "high",
                                        "options": [
                                            { "value": "low" },
                                            { "value": "medium" },
                                            { "value": "high" },
                                            { "value": "xhigh" }
                                        ]
                                    }
                                ]
                            }
                        })
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            // Model 2: gpt-5-mini returns configOptions via session/update config_option_update notification!
            let r3: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(r3["method"], "session/set_config_option");
            assert_eq!(r3["params"]["configId"], "model");
            assert_eq!(r3["params"]["value"], "gpt-5-mini");
            agent_write
                .write_all(
                    format!(
                        "{}\n{}\n",
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": "probe-think-1",
                                "update": {
                                    "sessionUpdate": "config_option_update",
                                    "configOptions": [
                                        {
                                            "id": "reasoning_effort",
                                            "category": "thought_level",
                                            "currentValue": "medium",
                                            "options": [
                                                { "value": "minimal" },
                                                { "value": "low" },
                                                { "value": "medium" }
                                            ]
                                        }
                                    ]
                                }
                            }
                        }),
                        json!({ "jsonrpc": "2.0", "id": r3["id"], "result": {} })
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            // Model 3: fast-no-think omits thought_level entirely -> explicitly recorded as empty []
            let r4: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(r4["method"], "session/set_config_option");
            assert_eq!(r4["params"]["value"], "fast-no-think");
            agent_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({
                            "jsonrpc": "2.0",
                            "id": r4["id"],
                            "result": {
                                "configOptions": [
                                    {
                                        "id": "model",
                                        "category": "model",
                                        "currentValue": "fast-no-think",
                                        "options": [
                                            { "value": "gpt-5.3-codex" },
                                            { "value": "gpt-5-mini" },
                                            { "value": "fast-no-think" }
                                        ]
                                    }
                                ]
                            }
                        })
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let r5: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(r5["method"], "session/delete");
            agent_write
                .write_all(
                    format!("{}\n", json!({ "jsonrpc": "2.0", "id": r5["id"], "result": {} }))
                        .as_bytes(),
                )
                .await
                .unwrap();
        });

        let probed = probe_acp_stdio(client_read, client_write, &dir)
            .await
            .unwrap();
        assert_eq!(probed.default_model.as_deref(), Some("gpt-5.3-codex"));
        assert_eq!(probed.default_thinking.as_deref(), Some("high"));
        assert_eq!(probed.thinking_options, vec!["low", "medium", "high", "xhigh"]);
        assert_eq!(
            probed.model_thinking_options.get("gpt-5.3-codex"),
            Some(&vec![
                "low".to_string(),
                "medium".to_string(),
                "high".to_string(),
                "xhigh".to_string()
            ])
        );
        assert_eq!(
            probed.model_thinking_options.get("gpt-5-mini"),
            Some(&vec![
                "minimal".to_string(),
                "low".to_string(),
                "medium".to_string()
            ])
        );
        assert_eq!(
            probed.model_thinking_options.get("fast-no-think"),
            Some(&Vec::<String>::new())
        );

        agent_task.await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn apply_acp_session_preferences_updates_cached_session_res_so_switch_back_is_sent() {
        let dir = std::env::temp_dir().join(format!("acp_switch_back_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let (client_read, mut agent_write) = tokio::io::duplex(32 * 1024);
        let (mut agent_read, client_write) = tokio::io::duplex(32 * 1024);
        let (tx, rx) = mpsc::unbounded_channel::<Option<Value>>();
        tokio::spawn(async move {
            let mut lines = BufReader::new(client_read).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&line) {
                            if tx.send(Some(v)).is_err() {
                                return;
                            }
                        }
                    }
                    _ => {
                        let _ = tx.send(None);
                        return;
                    }
                }
            }
        });
        let (sink, _sink_rx) = mpsc::channel::<Value>(16);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel::<Value>();
        let mut drv = Driver {
            session_id: "s-sb".into(),
            cwd: dir.clone(),
            policy: "ask".into(),
            writer: client_write,
            rx,
            outbound_tx,
            outbound_rx,
            next_id: 1,
            suppress_chunks: true,
            startup_text: None,
            stream: StreamCoalescer::new(),
            plan_run_key: String::new(),
            tool_starts: HashMap::new(),
            tool_titles: HashMap::new(),
            tool_terminals: Arc::new(Mutex::new(HashMap::new())),
            last_activity: (String::new(), String::new()),
            sink,
            pending_perms: Arc::new(Mutex::new(HashMap::new())),
            perm_cache: Arc::new(Mutex::new(PermissionCache::default())),
            cancel: cancel_rx,
            terminals: HashMap::new(),
            supervisor_mode: true,
            read_only_subagent: false,
            allowed_mcp_prefix: "chat-supervisor".into(),
            allowed_global_mcp_prefixes: Vec::new(),
            blocked_guard: BlockedToolTracker::new(5),
            turn_text: String::new(),
            policy_violation: None,
            latest_config_options: None,
        };

        let mut session_res = json!({
            "sessionId": "sid-1",
            "configOptions": [
                {
                    "id": "reasoning_effort",
                    "category": "thought_level",
                    "currentValue": "high",
                    "options": [{ "value": "low" }, { "value": "medium" }, { "value": "high" }]
                }
            ]
        });

        let agent_task = tokio::spawn(async move {
            let mut lines = BufReader::new(&mut agent_read).lines();
            let mut set_calls = Vec::new();
            for _ in 0..2 {
                let req: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(req["method"], "session/set_config_option");
                set_calls.push((
                    req["params"]["configId"].as_str().unwrap().to_string(),
                    req["params"]["value"].as_str().unwrap().to_string(),
                ));
                // Return sparse response `{}` (no configOptions echoed) to prove local cache still updates!
                agent_write
                    .write_all(
                        format!("{}\n", json!({ "jsonrpc": "2.0", "id": req["id"], "result": {} }))
                            .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
            set_calls
        });

        // Turn 1: high -> low
        let t1 = apply_acp_session_preferences(&mut drv, "sid-1", &mut session_res, "", "low")
            .await
            .unwrap();
        assert_eq!(t1, "low");
        assert_eq!(session_res["configOptions"][0]["currentValue"], "low");

        // Turn 2: low -> high (must NOT be skipped by stale session_res!)
        let t2 = apply_acp_session_preferences(&mut drv, "sid-1", &mut session_res, "", "high")
            .await
            .unwrap();
        assert_eq!(t2, "high");
        assert_eq!(session_res["configOptions"][0]["currentValue"], "high");

        let calls = agent_task.await.unwrap();
        assert_eq!(
            calls,
            vec![
                ("reasoning_effort".to_string(), "low".to_string()),
                ("reasoning_effort".to_string(), "high".to_string()),
            ]
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
