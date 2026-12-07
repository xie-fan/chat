use crate::acp_client::PromptStartMsg;
use crate::auth::{ExecConfirmRequest, HostCallbacks};
use crate::{dirs, permission};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecFingerprint {
    pub cwd: String,
    pub cmd: String,
    pub env: BTreeMap<String, String>,
}

pub fn has_unsafe_probe_env(env: &HashMap<String, String>) -> bool {
    env.keys().any(|key| {
        let key = key.trim().to_ascii_uppercase();
        key.starts_with("LD_")
            || key.starts_with("DYLD_")
            || matches!(
                key.as_str(),
                "PATH"
                    | "PATHEXT"
                    | "NODE_OPTIONS"
                    | "COMSPEC"
                    | "BASH_ENV"
                    | "ENV"
                    | "SHELL"
                    | "PYTHONPATH"
                    | "RUBYOPT"
                    | "PERL5OPT"
            )
    })
}

pub fn exec_fingerprint(cwd: &Path, command: &str, env: &BTreeMap<String, String>) -> String {
    let value = json!({ "cwd": cwd.to_string_lossy(), "cmd": command, "env": env });
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&value).expect("fingerprint JSON is serializable"));
    hex::encode(hash.finalize())
}

fn trust_key(fp: &str) -> String {
    format!("trust_fingerprints:{fp}")
}

fn agent_trust_key(fp: &str) -> String {
    format!("agent_trust:{fp}")
}

/// 严格校验新建 Agent 的启动命令是否与已知内置预设的默认命令完全一致。
pub fn is_default_preset_cmd(preset: &str, cmd: &str) -> bool {
    let c = cmd.trim();
    match preset.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude-code" | "claude_code" => c == "claude-code-acp",
        "codex" => c == "codex-acp",
        "gemini" => c == "gemini --experimental-acp",
        "opencode" => c == "opencode acp",
        "pi" => c == "pi --mode rpc",
        "antigravity" | "agy" => {
            c == "agy acp" || c == "agy acp --include-default-customizations=false"
        }
        _ => false,
    }
}

pub fn agent_config_fingerprint(command: &str, env: &HashMap<String, String>) -> String {
    let map: BTreeMap<_, _> = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    exec_fingerprint(Path::new("__agent__"), command.trim(), &map)
}

pub fn record_trusted_agent_config(
    store: &crate::store::HostStore,
    command: &str,
    env: &HashMap<String, String>,
) -> Result<(), String> {
    let fp = agent_config_fingerprint(command, env);
    store.put_kv(
        &agent_trust_key(&fp),
        &json!({ "cmd": command.trim(), "env": env }).to_string(),
    )
}

pub fn is_agent_config_trusted(
    store: &crate::store::HostStore,
    preset: &str,
    command: &str,
    env: &HashMap<String, String>,
) -> bool {
    if has_unsafe_probe_env(env) {
        return false;
    }
    if env.is_empty() && is_default_preset_cmd(preset, command) {
        return true;
    }
    let fp = agent_config_fingerprint(command, env);
    store
        .get_kv(&agent_trust_key(&fp))
        .ok()
        .flatten()
        .is_some()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateError {
    /// 与具体工作目录相关的前置错误（跨档位不可恢复，应立即终止回退）
    InvalidCwd(String),
    /// 单个 Agent 的环境变量不安全（该档位不可用，可回退到其他已信任档位）
    UnsafeEnv(String),
    /// 单个 Agent 启动命令尚未经过本地安全确认（该档位不可用，可回退到其他已信任档位）
    UntrustedAgent(String),
}

impl GateError {
    pub fn message(&self) -> &str {
        match self {
            Self::InvalidCwd(s) | Self::UnsafeEnv(s) | Self::UntrustedAgent(s) => s,
        }
    }
    pub fn is_fatal_for_fallback(&self) -> bool {
        matches!(self, Self::InvalidCwd(_))
    }
}

impl std::fmt::Display for GateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

pub fn verify_cwd_runtime_gate(cwd: &Path, options: &ExecGateOptions) -> Result<(), GateError> {
    let norm = permission::resolve_path(cwd)
        .ok_or_else(|| GateError::InvalidCwd(format!("工作区路径无效：{}", cwd.display())))?;
    if dirs::is_sensitive_path(&norm) {
        return Err(GateError::InvalidCwd(
            "拒绝在敏感系统目录启动 Agent".into(),
        ));
    }
    if !options.allow_cwds.is_empty()
        && !options
            .allow_cwds
            .iter()
            .any(|root| permission::path_inside_root(&norm.to_string_lossy(), root))
    {
        return Err(GateError::InvalidCwd(format!(
            "工作区目录 {} 未在 --allow-cwd 允许范围内",
            norm.display()
        )));
    }
    Ok(())
}

pub fn verify_agent_runtime_gate_typed(
    store: &crate::store::HostStore,
    preset: &str,
    command: &str,
    env: &HashMap<String, String>,
    cwd: Option<&Path>,
    options: &ExecGateOptions,
) -> Result<(), GateError> {
    if let Some(dir) = cwd {
        verify_cwd_runtime_gate(dir, options)?;
    }
    if has_unsafe_probe_env(env) {
        return Err(GateError::UnsafeEnv(
            "Agent 环境变量包含不安全键（PATH/LD_*/NODE_OPTIONS 等），已拒绝启动".into(),
        ));
    }
    if options.trust_agents || is_agent_config_trusted(store, preset, command, env) {
        return Ok(());
    }
    Err(GateError::UntrustedAgent(
        "Agent 启动命令或环境变量尚未经过本地安全确认；请在桌面端重新保存确认，或以 --trust-agents 启动无头宿主".into(),
    ))
}

pub fn verify_agent_runtime_gate(
    store: &crate::store::HostStore,
    preset: &str,
    command: &str,
    env: &HashMap<String, String>,
    cwd: Option<&Path>,
    options: &ExecGateOptions,
) -> Result<(), String> {
    verify_agent_runtime_gate_typed(store, preset, command, env, cwd, options)
        .map_err(|e| e.to_string())
}

fn normalize_policy(policy: &str, allow_all_local: bool) -> String {
    if policy.trim().is_empty() {
        return "auto_read".into();
    }
    if policy == "allow_all" && !allow_all_local {
        return "auto_read".into();
    }
    policy.to_string()
}

pub fn apply_permission_policy(msg: &mut PromptStartMsg, allow_all_local: bool) {
    msg.permission_policy = normalize_policy(&msg.permission_policy, allow_all_local);
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecGateOptions {
    pub trust_agents: bool,
    #[serde(default)]
    pub allow_cwds: Vec<PathBuf>,
}

impl Default for ExecGateOptions {
    fn default() -> Self {
        Self {
            trust_agents: false,
            allow_cwds: Vec::new(),
        }
    }
}

pub async fn authorize_prompt_exec(
    store: &crate::store::HostStore,
    msg: &mut PromptStartMsg,
    options: &ExecGateOptions,
    callbacks: Option<&dyn HostCallbacks>,
) -> Result<(), String> {
    let raw = Path::new(&msg.cwd);
    let cwd =
        permission::resolve_path(raw).ok_or_else(|| format!("工作区路径无效：{}", msg.cwd))?;
    if !cwd.is_dir() {
        return Err(format!("工作区目录不存在：{}", msg.cwd));
    }
    if dirs::is_sensitive_path(&cwd) {
        return Err("拒绝访问敏感系统目录".into());
    }
    if !options.allow_cwds.is_empty()
        && !options
            .allow_cwds
            .iter()
            .any(|root| permission::path_inside_root(&cwd.to_string_lossy(), root))
    {
        return Err(format!("工作区目录 {} 未在允许范围内", cwd.display()));
    }
    let env: BTreeMap<String, String> = msg
        .agent
        .env
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let fp = exec_fingerprint(&cwd, &msg.agent.cmd, &env);
    let allow_all_local = store
        .get_local_policy()
        .map(|p| p.allow_all_local)
        .unwrap_or(false);
    apply_permission_policy(msg, allow_all_local);
    if store.get_kv(&trust_key(&fp)).ok().flatten().is_some() {
        return Ok(());
    }
    if let Some(callback) = callbacks {
        let request = ExecConfirmRequest {
            req_id: Uuid::new_v4().to_string(),
            session_id: Some(msg.session_id.clone()),
            cwd: cwd.to_string_lossy().into_owned(),
            command: msg.agent.cmd.clone(),
            env: env
                .iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect(),
        };
        let approved =
            tokio::time::timeout(Duration::from_secs(60), callback.confirm_exec(request))
                .await
                .map_err(|_| "本地安全确认已超时，未执行 Agent".to_string())?;
        if !approved {
            return Err("本地安全确认已拒绝或超时，未执行 Agent".into());
        }
        store.put_kv(
            &trust_key(&fp),
            &json!({"cwd": cwd, "cmd": msg.agent.cmd, "env": env }).to_string(),
        )?;
        return Ok(());
    }
    if options.trust_agents {
        Ok(())
    } else {
        Err("无头宿主尚未信任此 Agent 启动配置，请显式传入 --trust-agents 后重试".into())
    }
}

pub async fn confirm_config_change(
    store: &crate::store::HostStore,
    callbacks: Option<&dyn HostCallbacks>,
    label: &str,
    command: &str,
    env: &HashMap<String, String>,
) -> Result<(), String> {
    let Some(callback) = callbacks else {
        return Err("配置变更需要桌面端确认".into());
    };
    let request = ExecConfirmRequest {
        req_id: Uuid::new_v4().to_string(),
        session_id: None,
        cwd: label.to_string(),
        command: command.to_string(),
        env: env
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect(),
    };
    let approved = tokio::time::timeout(Duration::from_secs(60), callback.confirm_exec(request))
        .await
        .map_err(|_| "配置变更确认超时".to_string())?;
    if !approved {
        return Err("配置变更已拒绝".into());
    }
    let map: BTreeMap<_, _> = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let fp = exec_fingerprint(Path::new(label), command, &map);
    store.put_kv(
        &trust_key(&fp),
        &json!({"label": label, "cmd": command, "env": env}).to_string(),
    )?;
    record_trusted_agent_config(store, command, env)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProjectCandidate {
    pub project_id: Option<String>,
    pub name: String,
    pub path: String,
    pub is_registered: bool,
    pub is_favorite: bool,
    pub match_score: i32,
}

pub fn find_projects(
    store: &crate::store::HostStore,
    query: &str,
    allow_scan_roots: bool,
) -> Result<Vec<ProjectCandidate>, String> {
    let needle = query.trim().to_ascii_lowercase();
    let mut out = Vec::new();
    let projects = store.list_projects()?;
    let registered: HashSet<String> = projects
        .iter()
        .filter_map(|p| permission::resolve_path(Path::new(&p.path)))
        .map(|p| p.to_string_lossy().to_ascii_lowercase())
        .collect();
    for project in projects {
        let name = project.name.clone();
        let path = project.path.clone();
        let score = if needle.is_empty() {
            100
        } else if name.to_ascii_lowercase() == needle {
            1000
        } else if name.to_ascii_lowercase().contains(&needle)
            || path.to_ascii_lowercase().contains(&needle)
        {
            500
        } else {
            continue;
        };
        out.push(ProjectCandidate {
            project_id: Some(project.id),
            name,
            path,
            is_registered: true,
            is_favorite: project.is_favorite,
            match_score: score,
        });
    }
    if allow_scan_roots {
        for root in store.list_scan_roots()? {
            scan_root(&mut out, &root.path, &needle, 0, &registered)?;
        }
    }
    out.sort_by(|a, b| {
        b.match_score
            .cmp(&a.match_score)
            .then_with(|| a.path.cmp(&b.path))
    });
    out.dedup_by(|a, b| a.path == b.path);
    Ok(out)
}

fn scan_root(
    out: &mut Vec<ProjectCandidate>,
    root: &str,
    needle: &str,
    depth: usize,
    registered: &HashSet<String>,
) -> Result<(), String> {
    if depth > 2 {
        return Ok(());
    }
    let Some(root_path) = permission::resolve_path(Path::new(root)) else {
        return Ok(());
    };
    if dirs::is_sensitive_path(&root_path) {
        return Ok(());
    }
    let Ok(entries) = std::fs::read_dir(&root_path) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.')
            || matches!(
                name.as_str(),
                ".chat-worktrees" | "node_modules" | "target" | "dist" | "__pycache__" | "venv"
            )
        {
            continue;
        }
        let Some(norm) = permission::resolve_path(&path) else {
            continue;
        };
        if !norm.starts_with(&root_path) || dirs::is_sensitive_path(&norm) {
            continue;
        }
        if path.is_dir() {
            let has_marker = [".git", "package.json", "Cargo.toml", "pyproject.toml"]
                .iter()
                .any(|m| path.join(m).exists());
            let norm_key = norm.to_string_lossy().to_ascii_lowercase();
            if has_marker
                && !registered.contains(&norm_key)
                && (needle.is_empty() || name.to_ascii_lowercase().contains(needle))
            {
                out.push(ProjectCandidate {
                    project_id: None,
                    name: name.clone(),
                    path: norm.to_string_lossy().into_owned(),
                    is_registered: false,
                    is_favorite: false,
                    match_score: 100,
                });
            }
            let _ = scan_root(out, &norm.to_string_lossy(), needle, depth + 1, registered);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unsafe_env_detected() {
        let mut e = HashMap::new();
        e.insert("PATH".into(), "x".into());
        assert!(has_unsafe_probe_env(&e));
    }
    #[test]
    fn policy_defaults_safe() {
        assert_eq!(normalize_policy("", false), "auto_read");
        assert_eq!(normalize_policy("allow_all", false), "auto_read");
    }
}
