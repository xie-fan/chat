use chrono::Utc;
use fs2::FileExt;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};
use uuid::Uuid;

fn now() -> String {
    Utc::now().to_rfc3339()
}
fn ensure_monotonic_updated_at(prev_updated_at: Option<&str>, candidate: &str) -> String {
    let prev_dt = prev_updated_at
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc));
    let cand_dt = chrono::DateTime::parse_from_rfc3339(candidate)
        .ok()
        .map(|d| d.with_timezone(&Utc));
    match (prev_dt, cand_dt) {
        (Some(p), Some(c)) if c <= p => (p + chrono::Duration::nanoseconds(1)).to_rfc3339(),
        (Some(p), None) => (p + chrono::Duration::nanoseconds(1)).to_rfc3339(),
        _ => candidate.to_string(),
    }
}
fn encode<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_default()
}
fn decode<T: DeserializeOwned>(value: &str) -> Result<T, String> {
    serde_json::from_str(value).map_err(|e| e.to_string())
}

#[derive(Debug)]
pub struct HostStore {
    pub(crate) conn: Arc<Mutex<Connection>>,
    lock: Arc<File>,
    pub data_dir: PathBuf,
    config_version: Arc<AtomicU64>,
    identities_seen_ver: Arc<Mutex<HashMap<String, u64>>>,
    turn_seq_reserved: Arc<Mutex<HashMap<String, i64>>>,
    prefetched_staged_paths: Arc<Mutex<HashSet<PathBuf>>>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorLocalConfig {
    #[serde(default = "driver")]
    pub driver_kind: String,
    pub agent_id: Option<String>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub thinking_level: String,
    #[serde(default)]
    pub profile_md: String,
    #[serde(default)]
    pub allowed_global_mcp_prefixes: Vec<String>,
    #[serde(default = "yes")]
    pub isolate_default_customizations: bool,
    #[serde(default = "ttl")]
    pub warm_ttl_secs: u64,
    #[serde(default = "turns")]
    pub warm_max_turns: u32,
    #[serde(default = "parallel")]
    pub max_parallel_subagents: u32,
    #[serde(default = "blocked")]
    pub max_blocked_tool_calls: u32,
    #[serde(default = "approval")]
    pub approval_timeout_secs: u64,
    /// Local-only OpenAI-compatible API base URL for `builtin_api` driver (never synced to server).
    #[serde(default)]
    pub api_base_url: String,
    /// Local-only API key for `builtin_api` driver (stored ONLY in host SQLite, never synced to server).
    #[serde(default)]
    pub api_key: String,
    /// Per-request / turn timeout in seconds for `builtin_api` driver (`None` = unset, falls back to env var / default 120).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_timeout_secs: Option<u64>,
    /// Maximum ReAct tool-calling steps per turn for `builtin_api` driver (`None` = unset, falls back to env var / default 16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_max_steps: Option<u32>,
    /// Monotonic optimistic-concurrency version persisted in host SQLite (`kv_meta`).
    #[serde(default)]
    pub config_version: u64,
}
fn driver() -> String {
    "acp_cli".into()
}
fn yes() -> bool {
    true
}
fn ttl() -> u64 {
    900
}
fn turns() -> u32 {
    20
}
fn parallel() -> u32 {
    3
}
fn blocked() -> u32 {
    5
}
fn approval() -> u64 {
    600
}
fn api_timeout() -> u64 {
    120
}
fn api_max_steps() -> u32 {
    16
}
impl Default for SupervisorLocalConfig {
    fn default() -> Self {
        Self {
            driver_kind: driver(),
            agent_id: None,
            model: String::new(),
            thinking_level: String::new(),
            profile_md: String::new(),
            allowed_global_mcp_prefixes: vec![],
            isolate_default_customizations: true,
            warm_ttl_secs: 900,
            warm_max_turns: 20,
            max_parallel_subagents: 3,
            max_blocked_tool_calls: 5,
            approval_timeout_secs: 600,
            api_base_url: String::new(),
            api_key: String::new(),
            api_timeout_secs: None,
            api_max_steps: None,
            config_version: 0,
        }
    }
}

/// Result of a transactional compare-and-swap write on `supervisor_config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SupervisorConfigCasResult {
    Updated {
        config: SupervisorLocalConfig,
        previous: SupervisorLocalConfig,
    },
    Conflict {
        current: SupervisorLocalConfig,
    },
}

/// Effective `builtin_api` runtime settings after applying environment variable fallbacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBuiltinApiConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub timeout_secs: u64,
    pub max_steps: u32,
}

fn first_non_empty_env(keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Ok(v) = std::env::var(key) {
            let t = v.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

pub fn env_builtin_api_model() -> Option<String> {
    first_non_empty_env(&["CHAT_SUPERVISOR_API_MODEL", "OPENAI_MODEL"])
}

impl SupervisorLocalConfig {
    /// Resolves `builtin_api` settings with precedence: local SQLite config -> env vars -> defaults.
    pub fn resolve_builtin_api(&self) -> ResolvedBuiltinApiConfig {
        let base_url = if !self.api_base_url.trim().is_empty() {
            self.api_base_url.trim().to_string()
        } else {
            first_non_empty_env(&["CHAT_SUPERVISOR_API_BASE_URL", "OPENAI_BASE_URL"])
                .unwrap_or_else(|| "https://api.openai.com/v1".into())
        };
        let api_key = if !self.api_key.trim().is_empty() {
            self.api_key.trim().to_string()
        } else {
            first_non_empty_env(&["CHAT_SUPERVISOR_API_KEY", "OPENAI_API_KEY"]).unwrap_or_default()
        };
        let model = if !self.model.trim().is_empty() {
            self.model.trim().to_string()
        } else {
            env_builtin_api_model().unwrap_or_default()
        };
        let timeout_secs = self
            .api_timeout_secs
            .filter(|&v| v > 0)
            .or_else(|| {
                first_non_empty_env(&["CHAT_SUPERVISOR_API_TIMEOUT_SECS"])
                    .and_then(|s| s.parse::<u64>().ok())
                    .filter(|&v| v > 0)
            })
            .unwrap_or_else(api_timeout)
            .clamp(10, 600);
        let max_steps = self
            .api_max_steps
            .filter(|&v| v > 0)
            .or_else(|| {
                first_non_empty_env(&["CHAT_SUPERVISOR_API_MAX_STEPS"])
                    .and_then(|s| s.parse::<u32>().ok())
                    .filter(|&v| v > 0)
            })
            .unwrap_or_else(api_max_steps)
            .clamp(1, 64);

        ResolvedBuiltinApiConfig {
            base_url,
            api_key,
            model,
            timeout_secs,
            max_steps,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalPolicy {
    #[serde(default)]
    pub allow_all_local: bool,
    #[serde(default = "yes")]
    pub cloud_control_enabled: bool,
}
impl Default for LocalPolicy {
    fn default() -> Self {
        Self {
            allow_all_local: false,
            cloud_control_enabled: true,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct GrantEntry {
    pub user_id: String,
    pub role: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PermissionRule {
    pub id: String,
    pub identity_id: String,
    pub project_cwd: String,
    pub normalized_cmd: String,
    pub decision: String,
    pub created_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LocalAgent {
    pub id: String,
    pub preset: String,
    pub name: String,
    pub cmd: String,
    pub env: HashMap<String, String>,
    pub default_model: Option<String>,
    pub model_options: Vec<String>,
    pub default_thinking: Option<String>,
    pub thinking_options: Vec<String>,
    pub model_thinking_options: BTreeMap<String, Vec<String>>,
    pub thinking_probed: bool,
    pub supports_mcp: bool,
    pub supports_supervisor: bool,
    pub created_at: String,
    pub updated_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ScanRoot {
    pub id: String,
    pub path: String,
    pub label: String,
    pub created_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub path: String,
    pub description: String,
    pub is_favorite: bool,
    pub created_at: String,
    pub updated_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CustomMcpServer {
    pub name: String,
    pub transport: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub url: Option<String>,
    pub headers: HashMap<String, String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ModelProfile {
    pub id: String,
    pub name: String,
    pub description: String,
    pub agent_id: String,
    pub model: String,
    pub thinking_level: String,
    pub created_at: String,
    pub updated_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct IdentityProfileBinding {
    pub profile_id: String,
    pub preference: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ResolvedIdentityProfile {
    pub order: usize,
    pub profile_id: String,
    pub profile_name: String,
    pub description: String,
    pub agent_id: String,
    pub agent_name: Option<String>,
    pub agent_preset: Option<String>,
    pub supports_mcp: bool,
    pub model: String,
    pub thinking_level: String,
    pub preference: String,
    pub missing_profile: bool,
    pub missing_agent: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SubagentAttempt {
    pub attempt_index: u32,
    pub profile_id: Option<String>,
    pub profile_name: String,
    pub agent_id: Option<String>,
    pub agent_name: String,
    pub model: String,
    pub status: String,
    pub error_text: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SubagentIdentity {
    pub id: String,
    pub name: String,
    pub description: String,
    /// 旧版单值字段（保留以兼容旧库读取与降级镜像；新逻辑以 `profiles` 为准）
    pub agent_id: Option<String>,
    pub model: String,
    pub thinking_level: String,
    /// 按主备优先级排序的模型档位绑定列表（index 0 为主档）
    pub profiles: Vec<IdentityProfileBinding>,
    pub permission_policy: String,
    pub mode: String,
    pub use_worktree: bool,
    pub system_prompt: String,
    pub builtin_tools: Vec<String>,
    pub custom_mcp_servers: Vec<CustomMcpServer>,
    pub created_at: String,
    pub updated_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct BrainRun {
    pub id: String,
    pub conversation_id: String,
    pub trigger_kind: String,
    pub source_client_msg_id: Option<String>,
    pub source_server_msg_id: Option<String>,
    pub status: String,
    pub resumed: bool,
    pub model: String,
    pub thinking_requested: String,
    pub thinking_actual: String,
    pub final_text: Option<String>,
    pub error_text: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct BrainEvent {
    pub id: i64,
    pub run_id: String,
    pub conversation_id: String,
    pub seq: i64,
    pub kind: String,
    pub payload: Value,
    pub created_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SubagentRun {
    pub id: String,
    pub conversation_id: String,
    pub brain_run_id: Option<String>,
    pub source_client_msg_id: Option<String>,
    pub source_server_msg_id: Option<String>,
    pub identity_id: Option<String>,
    pub identity_name: String,
    pub profile_id: Option<String>,
    pub profile_name: String,
    pub agent_id: Option<String>,
    pub agent_name: String,
    pub preset: String,
    pub project_name: String,
    pub cwd: String,
    pub mode: String,
    pub use_worktree: bool,
    pub worktree_path: Option<String>,
    pub worktree_branch: Option<String>,
    pub baseline_commit: Option<String>,
    pub baseline_dirty_files: Vec<String>,
    pub title: String,
    pub prompt: String,
    pub model: String,
    pub thinking_requested: String,
    pub thinking_actual: String,
    pub status: String,
    pub acp_session_key: Option<String>,
    pub summary: Option<String>,
    pub error_text: Option<String>,
    pub diff: Value,
    pub elapsed_ms: Option<i64>,
    pub attempts: Vec<SubagentAttempt>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub updated_at: String,
    /// 单调递增的状态修订号：每次落库更新原子递增，用于前端拒绝同一次执行的过期/乱序状态事件。
    #[serde(default)]
    pub status_rev: u64,
}
impl SubagentRun {
    pub fn to_ref(&self, host_id: &str) -> Value {
        json!({
            "host_id": host_id,
            "run_id": self.id,
            "conversation_id": self.conversation_id,
            "identity_name": self.identity_name,
            "agent_name": self.agent_name,
            "project_name": self.project_name,
            "status": self.status,
            "title": self.title,
            "summary": self.summary,
            "model": self.model,
            "thinking_requested": self.thinking_requested,
            "thinking_actual": self.thinking_actual,
            "elapsed_ms": self.elapsed_ms,
            "can_drill_down": true
        })
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SubagentTurn {
    pub id: String,
    #[serde(alias = "run_id")]
    pub session_id: String,
    pub seq: i64,
    pub role: String,
    pub status: String,
    pub payload: Value,
    pub created_at: String,
    pub updated_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ApprovalRequest {
    pub id: String,
    pub server_approval_id: Option<String>,
    /// Written before POST so cancellation or restart cannot reopen offline arbitration.
    pub sync_uncertain: bool,
    pub conversation_id: String,
    pub subagent_run_id: Option<String>,
    pub identity_id: Option<String>,
    pub identity_name: String,
    pub project_name: String,
    pub cwd: String,
    pub tool_kind: String,
    pub tool_title: String,
    pub normalized_cmd: String,
    pub command_preview: String,
    pub status: String,
    pub decided_by: Option<String>,
    pub expires_at: Option<String>,
    pub created_at: String,
    pub decided_at: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct StagedAttachment {
    pub attachment_id: Option<String>,
    pub file_name: String,
    pub mime: String,
    pub size: i64,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub duration_ms: Option<i32>,
    pub local_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct QuotedMessagePreview {
    pub message_id: String,
    pub seq: i64,
    pub sender_name: String,
    pub excerpt: String,
    pub kind: String,
    pub deleted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CachedMessage {
    pub id: String,
    pub conversation_id: String,
    pub seq: i64,
    pub sender_id: String,
    pub sender_name: String,
    pub content: String,
    pub attachment: Option<StagedAttachment>,
    pub reply_to_preview: Option<QuotedMessagePreview>,
    pub created_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PendingReply {
    pub id: String,
    pub conversation_id: String,
    pub brain_run_id: Option<String>,
    pub source_client_msg_id: String,
    pub reply_to_server_msg_id: Option<String>,
    pub server_msg_id: Option<String>,
    pub reply_client_msg_id: String,
    pub content: String,
    pub subagent_refs: Value,
    pub attachment_path: Option<String>,
    pub attachment_name: Option<String>,
    pub attachment_mime: Option<String>,
    pub attachment_id: Option<String>,
    pub status: String,
    pub error_text: Option<String>,
    pub attempts: i64,
    pub created_at: String,
    pub updated_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ProcessedMessage {
    pub dedupe_key: String,
    pub conversation_id: String,
    pub client_msg_id: Option<String>,
    pub server_msg_id: Option<String>,
    pub server_seq: Option<i64>,
    pub created_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PendingWakeup {
    pub id: String,
    pub conversation_id: String,
    pub seq: i64,
    pub request_json: String,
    pub created_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ToolIdempotency {
    pub key: String,
    pub brain_run_id: String,
    pub tool_name: String,
    pub response_json: Value,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Schedule {
    pub id: String,
    pub conversation_id: String,
    pub name: String,
    pub schedule_kind: String,
    pub interval_secs: Option<i64>,
    pub cron_expr: Option<String>,
    pub prompt: String,
    pub enabled: bool,
    pub max_runs: Option<i64>,
    pub run_count: i64,
    pub next_run_at: String,
    pub last_run_at: Option<String>,
    pub expires_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DirectSession {
    pub id: String,
    pub agent_id: String,
    pub cwd: String,
    pub title: String,
    pub selected_model: String,
    pub thinking_level: String,
    pub permission_policy: String,
    pub acp_session_key: Option<String>,
    pub running: bool,
    pub diff: Value,
    pub created_at: String,
    pub updated_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DirectTurn {
    pub id: String,
    pub session_id: String,
    pub seq: i64,
    pub role: String,
    pub status: String,
    pub payload: Value,
    pub created_at: String,
    pub updated_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PruneStats {
    pub runs: usize,
    pub replies: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

// 说明：
// - scan_roots / projects / brain_events / grant_cache / kv_meta / processed_messages /
//   pending_replies / tool_idempotency / permission_rules / cached_messages 直接读写各自关系表；
// - local_agents / subagent_identities / brain_runs / subagent_runs / subagent_turns /
//   approval_requests / schedules / direct_sessions / direct_turns 当前权威数据统一存于
//   entity_json(kind, id, payload)（同名关系表仅为向后兼容旧库结构保留，切勿手写 SQL 写入；
//   无头环境请使用 `chat-host init|status|agent|identity|project|supervisor` 子命令管理）。
const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS schema_migrations(version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS kv_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS grant_cache(user_id TEXT PRIMARY KEY, role TEXT NOT NULL, grants_version INTEGER NOT NULL, refreshed_at INTEGER NOT NULL, expires_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS local_agents(id TEXT PRIMARY KEY,preset TEXT NOT NULL,name TEXT NOT NULL,cmd TEXT NOT NULL,env_json TEXT NOT NULL,default_model TEXT,model_options_json TEXT NOT NULL,supports_mcp INTEGER NOT NULL,supports_supervisor INTEGER NOT NULL,created_at TEXT NOT NULL,updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS scan_roots(id TEXT PRIMARY KEY,path TEXT UNIQUE NOT NULL,label TEXT NOT NULL,created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS projects(id TEXT PRIMARY KEY,name TEXT NOT NULL,path TEXT UNIQUE NOT NULL,description TEXT NOT NULL,is_favorite INTEGER NOT NULL,created_at TEXT NOT NULL,updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS subagent_identities(id TEXT PRIMARY KEY,name TEXT NOT NULL,description TEXT NOT NULL,agent_id TEXT,model TEXT NOT NULL,thinking_level TEXT NOT NULL,permission_policy TEXT NOT NULL,mode TEXT NOT NULL,use_worktree INTEGER NOT NULL,system_prompt TEXT NOT NULL,builtin_tools_json TEXT NOT NULL,custom_mcp_json TEXT NOT NULL,created_at TEXT NOT NULL,updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS brain_runs(id TEXT PRIMARY KEY,conversation_id TEXT NOT NULL,trigger_kind TEXT NOT NULL,source_client_msg_id TEXT,source_server_msg_id TEXT,status TEXT NOT NULL,resumed INTEGER NOT NULL,model TEXT NOT NULL,thinking_requested TEXT NOT NULL,thinking_actual TEXT NOT NULL,final_text TEXT,error_text TEXT,started_at TEXT NOT NULL,finished_at TEXT);
CREATE TABLE IF NOT EXISTS brain_events(id INTEGER PRIMARY KEY AUTOINCREMENT,run_id TEXT NOT NULL,conversation_id TEXT NOT NULL,seq INTEGER NOT NULL,kind TEXT NOT NULL,payload_json TEXT NOT NULL,created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS subagent_runs(id TEXT PRIMARY KEY,conversation_id TEXT NOT NULL,brain_run_id TEXT,source_client_msg_id TEXT,source_server_msg_id TEXT,identity_id TEXT,identity_name TEXT NOT NULL,agent_id TEXT,agent_name TEXT NOT NULL,preset TEXT NOT NULL,project_name TEXT NOT NULL,cwd TEXT NOT NULL,mode TEXT NOT NULL,use_worktree INTEGER NOT NULL,worktree_path TEXT,worktree_branch TEXT,baseline_commit TEXT,baseline_dirty_files_json TEXT NOT NULL,title TEXT NOT NULL,prompt TEXT NOT NULL,model TEXT NOT NULL,thinking_requested TEXT NOT NULL,thinking_actual TEXT NOT NULL,status TEXT NOT NULL,acp_session_key TEXT,summary TEXT,error_text TEXT,diff_json TEXT,elapsed_ms INTEGER,started_at TEXT NOT NULL,finished_at TEXT,updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS subagent_turns(id TEXT PRIMARY KEY,run_id TEXT NOT NULL,seq INTEGER NOT NULL,role TEXT NOT NULL,status TEXT NOT NULL,payload_json TEXT NOT NULL,created_at TEXT NOT NULL,updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS approval_requests(id TEXT PRIMARY KEY,server_approval_id TEXT,conversation_id TEXT NOT NULL,subagent_run_id TEXT,identity_id TEXT,identity_name TEXT NOT NULL,project_name TEXT NOT NULL,cwd TEXT NOT NULL,tool_kind TEXT NOT NULL,tool_title TEXT NOT NULL,normalized_cmd TEXT NOT NULL,command_preview TEXT NOT NULL,status TEXT NOT NULL,decided_by TEXT,expires_at TEXT,created_at TEXT NOT NULL,decided_at TEXT);
CREATE TABLE IF NOT EXISTS permission_rules(id TEXT PRIMARY KEY,identity_id TEXT NOT NULL,project_cwd TEXT NOT NULL,normalized_cmd TEXT NOT NULL,decision TEXT NOT NULL,created_at TEXT NOT NULL,UNIQUE(identity_id,project_cwd,normalized_cmd));
CREATE TABLE IF NOT EXISTS processed_messages(dedupe_key TEXT PRIMARY KEY,conversation_id TEXT NOT NULL,client_msg_id TEXT,server_msg_id TEXT,server_seq INTEGER,created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS pending_replies(id TEXT PRIMARY KEY,conversation_id TEXT NOT NULL,source_client_msg_id TEXT NOT NULL,reply_to_server_msg_id TEXT,server_msg_id TEXT,reply_client_msg_id TEXT UNIQUE NOT NULL,content TEXT NOT NULL,subagent_refs_json TEXT NOT NULL,status TEXT NOT NULL,error_text TEXT,attempts INTEGER NOT NULL,created_at TEXT NOT NULL,updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS tool_idempotency(key TEXT PRIMARY KEY,brain_run_id TEXT NOT NULL,tool_name TEXT NOT NULL,response_json TEXT NOT NULL,created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS schedules(id TEXT PRIMARY KEY,conversation_id TEXT NOT NULL,name TEXT NOT NULL,schedule_kind TEXT NOT NULL,interval_secs INTEGER,cron_expr TEXT,prompt TEXT NOT NULL,enabled INTEGER NOT NULL,max_runs INTEGER,run_count INTEGER NOT NULL,next_run_at TEXT NOT NULL,last_run_at TEXT,expires_at TEXT,created_at TEXT NOT NULL,updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS direct_sessions(id TEXT PRIMARY KEY,agent_id TEXT NOT NULL,cwd TEXT NOT NULL,title TEXT NOT NULL,selected_model TEXT NOT NULL,thinking_level TEXT NOT NULL,permission_policy TEXT NOT NULL,acp_session_key TEXT,running INTEGER NOT NULL,diff_json TEXT NOT NULL,created_at TEXT NOT NULL,updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS direct_turns(id TEXT PRIMARY KEY,session_id TEXT NOT NULL,seq INTEGER NOT NULL,role TEXT NOT NULL,status TEXT NOT NULL,payload_json TEXT NOT NULL,created_at TEXT NOT NULL,updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS entity_json(kind TEXT NOT NULL,id TEXT NOT NULL,payload TEXT NOT NULL,created_at TEXT NOT NULL,updated_at TEXT NOT NULL,PRIMARY KEY(kind,id));
CREATE TABLE IF NOT EXISTS cached_messages(id TEXT PRIMARY KEY,conversation_id TEXT NOT NULL,seq INTEGER NOT NULL,sender_id TEXT NOT NULL,sender_name TEXT NOT NULL,content TEXT NOT NULL,created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS staged_media_pins(local_path TEXT PRIMARY KEY,owner_id TEXT NOT NULL,created_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_staged_media_pins_owner ON staged_media_pins(owner_id);
CREATE TABLE IF NOT EXISTS pending_wakeups(id TEXT PRIMARY KEY,conversation_id TEXT NOT NULL,seq INTEGER NOT NULL DEFAULT 0,request_json TEXT NOT NULL,created_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_pending_wakeups_conv_seq ON pending_wakeups(conversation_id,seq,created_at);
CREATE TABLE IF NOT EXISTS supervisor_context_epochs(conversation_id TEXT NOT NULL,epoch INTEGER NOT NULL,system_prompt TEXT NOT NULL,system_prompt_hash TEXT NOT NULL,tools_hash TEXT NOT NULL,summary_prefix TEXT,status TEXT NOT NULL DEFAULT 'active',created_at TEXT NOT NULL,updated_at TEXT NOT NULL,PRIMARY KEY(conversation_id,epoch));
CREATE TABLE IF NOT EXISTS supervisor_context_messages(id INTEGER PRIMARY KEY AUTOINCREMENT,conversation_id TEXT NOT NULL,epoch INTEGER NOT NULL,seq INTEGER NOT NULL,turn_index INTEGER NOT NULL DEFAULT 0,role TEXT NOT NULL,content TEXT,reasoning_content TEXT,tool_calls_json TEXT,tool_call_id TEXT,tool_name TEXT,approx_tokens INTEGER NOT NULL DEFAULT 0,created_at TEXT NOT NULL,UNIQUE(conversation_id,epoch,seq));
CREATE TABLE IF NOT EXISTS supervisor_compaction_drafts(id TEXT PRIMARY KEY,conversation_id TEXT NOT NULL,source_epoch INTEGER NOT NULL,from_turn INTEGER NOT NULL,to_turn INTEGER NOT NULL,summary_text TEXT NOT NULL,status TEXT NOT NULL DEFAULT 'staged',created_at TEXT NOT NULL,updated_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_brain_runs_conv ON brain_runs(conversation_id,started_at); CREATE INDEX IF NOT EXISTS idx_subagent_runs_conv ON subagent_runs(conversation_id,started_at); CREATE INDEX IF NOT EXISTS idx_approvals_status ON approval_requests(status); CREATE INDEX IF NOT EXISTS idx_replies_status ON pending_replies(status); CREATE INDEX IF NOT EXISTS idx_schedules_due ON schedules(enabled,next_run_at); CREATE INDEX IF NOT EXISTS idx_sup_ctx_msgs ON supervisor_context_messages(conversation_id,epoch,seq); CREATE INDEX IF NOT EXISTS idx_sup_compact_drafts ON supervisor_compaction_drafts(conversation_id,source_epoch,status);
"#;

impl HostStore {
    pub fn open(data_dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(data_dir.join("host-runtime.lock"))
            .map_err(|e| e.to_string())?;
        lock.try_lock_exclusive()
            .map_err(|e| format!("host runtime lock unavailable: {e}"))?;
        let conn = Connection::open(data_dir.join("host-runtime.db")).map_err(|e| e.to_string())?;
        conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;").map_err(|e| e.to_string())?;
        conn.execute_batch(SCHEMA).map_err(|e| e.to_string())?;
        let _ = conn.execute(
            "ALTER TABLE pending_replies ADD COLUMN server_msg_id TEXT",
            [],
        );
        for sql in [
            "ALTER TABLE pending_replies ADD COLUMN attachment_path TEXT",
            "ALTER TABLE pending_replies ADD COLUMN attachment_name TEXT",
            "ALTER TABLE pending_replies ADD COLUMN attachment_mime TEXT",
            "ALTER TABLE pending_replies ADD COLUMN attachment_id TEXT",
            "ALTER TABLE pending_replies ADD COLUMN brain_run_id TEXT",
            "CREATE INDEX IF NOT EXISTS idx_replies_brain_run ON pending_replies(brain_run_id)",
            "ALTER TABLE cached_messages ADD COLUMN attachment_json TEXT",
            "ALTER TABLE cached_messages ADD COLUMN reply_to_preview_json TEXT",
            "ALTER TABLE supervisor_context_messages ADD COLUMN reasoning_content TEXT",
        ] {
            let _ = conn.execute(sql, []);
        }
        conn.execute(
            "INSERT OR IGNORE INTO schema_migrations(version, applied_at) VALUES (1, ?1)",
            [now()],
        )
        .map_err(|e| e.to_string())?;
        let has_v2 = conn
            .query_row(
                "SELECT 1 FROM schema_migrations WHERE version = 2",
                [],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .unwrap_or(None)
            .is_some();
        if !has_v2 {
            if let Err(e) = migrate_v2_model_profiles(&conn) {
                eprintln!("[host-runtime] 警告：schema v2 模型档位迁移跳过（不阻塞启动）：{e}");
            }
        }
        let has_v3 = conn
            .query_row(
                "SELECT 1 FROM schema_migrations WHERE version = 3",
                [],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .unwrap_or(None)
            .is_some();
        if !has_v3 {
            if let Err(e) = migrate_v3_schedule_min_interval(&conn) {
                eprintln!(
                    "[host-runtime] 警告：schema v3 定时任务最小间隔迁移跳过（不阻塞启动）：{e}"
                );
            }
        }
        conn.execute(
            "INSERT OR IGNORE INTO kv_meta(key, value) VALUES (?1, '1')",
            [CONFIG_VERSION_KV_KEY],
        )
        .map_err(|e| e.to_string())?;
        let initial_ver = read_config_version_conn(&conn).unwrap_or(1);
        let _ = conn.execute(
            "DELETE FROM staged_media_pins WHERE owner_id LIKE 'inbox_commit:%'",
            [],
        );
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            lock: Arc::new(lock),
            data_dir: data_dir.to_path_buf(),
            config_version: Arc::new(AtomicU64::new(initial_ver)),
            identities_seen_ver: Arc::new(Mutex::new(HashMap::new())),
            turn_seq_reserved: Arc::new(Mutex::new(HashMap::new())),
            prefetched_staged_paths: Arc::new(Mutex::new(HashSet::new())),
        })
    }
    pub fn config_version(&self) -> u64 {
        let db = self.db();
        match read_config_version_conn(&db) {
            Ok(v) => {
                self.config_version.store(v, Ordering::Release);
                v
            }
            Err(_) => self.config_version.load(Ordering::Acquire),
        }
    }
    pub fn bump_config_version(&self) -> u64 {
        let db = self.db();
        match bump_config_version_conn(&db) {
            Ok(v) => {
                self.config_version.store(v, Ordering::Release);
                v
            }
            Err(_) => self.config_version.fetch_add(1, Ordering::AcqRel) + 1,
        }
    }
    /// 记录指定会话最近一次通过 `list_identities` / `list_capabilities` 观察到的配置版本。
    pub fn record_identities_seen(&self, conversation_id: &str, version: u64) {
        if conversation_id.trim().is_empty() {
            return;
        }
        self.identities_seen_ver
            .lock()
            .unwrap()
            .insert(conversation_id.to_string(), version);
    }
    /// 若该会话曾查询过身份配置，且之后本机 Agent/档位/身份发生过变更，返回 `true`。
    pub fn identities_stale_for(&self, conversation_id: &str) -> bool {
        let cur = self.config_version();
        self.identities_seen_ver
            .lock()
            .unwrap()
            .get(conversation_id)
            .is_some_and(|seen| *seen < cur)
    }
    pub fn open_default() -> Result<Self, String> {
        Self::open(&crate::host_data_dir())
    }
    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("host store mutex poisoned")
    }
    pub fn get_kv(&self, key: &str) -> Result<Option<String>, String> {
        self.db()
            .query_row("SELECT value FROM kv_meta WHERE key=?1", [key], |r| {
                r.get(0)
            })
            .optional()
            .map_err(|e| e.to_string())
    }
    pub fn put_kv(&self, key: &str, value: &str) -> Result<(), String> {
        self.db().execute("INSERT INTO kv_meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![key,value]).map(|_|()).map_err(|e| e.to_string())
    }
    pub fn delete_kv(&self, key: &str) -> Result<(), String> {
        self.db()
            .execute("DELETE FROM kv_meta WHERE key=?1", [key])
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    pub fn list_kv_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>, String> {
        let like = format!("{prefix}%");
        let db = self.db();
        let mut st = db
            .prepare("SELECT key, value FROM kv_meta WHERE key LIKE ?1 ORDER BY key")
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map([like], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }
    fn get_json<T: DeserializeOwned + Default>(&self, key: &str) -> Result<T, String> {
        Ok(self
            .get_kv(key)?
            .map(|v| decode(&v))
            .transpose()?
            .unwrap_or_default())
    }
    pub fn config(&self) -> Result<SupervisorLocalConfig, String> {
        let db = self.db();
        read_supervisor_config_conn(&db)
    }
    pub fn supervisor_config_version(&self) -> u64 {
        let Ok(db) = self.conn.lock() else {
            return 0;
        };
        db.query_row(
            "SELECT value FROM kv_meta WHERE key = ?1",
            params!["supervisor_config_version"],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
    }
    pub fn set_config(&self, value: &SupervisorLocalConfig) -> Result<(), String> {
        let mut db = self.db();
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let current = read_supervisor_config_conn(&tx)?;
        let next_ver = current.config_version.saturating_add(1);
        write_supervisor_config_conn(&tx, value, next_ver)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }
    pub fn compare_and_swap_config(
        &self,
        expected_version: u64,
        value: &SupervisorLocalConfig,
    ) -> Result<SupervisorConfigCasResult, String> {
        let mut db = self.db();
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let current = read_supervisor_config_conn(&tx)?;
        if current.config_version != expected_version {
            tx.commit().map_err(|e| e.to_string())?;
            return Ok(SupervisorConfigCasResult::Conflict { current });
        }
        let next_ver = current.config_version.saturating_add(1);
        let updated = write_supervisor_config_conn(&tx, value, next_ver)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(SupervisorConfigCasResult::Updated {
            config: updated,
            previous: current,
        })
    }
    pub fn set_config_checked<F>(
        &self,
        expected_version: Option<u64>,
        update: F,
    ) -> Result<(SupervisorLocalConfig, u64), String>
    where
        F: FnOnce(&mut SupervisorLocalConfig) -> Result<(), String>,
    {
        let mut db = self.db();
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let mut cfg = read_supervisor_config_conn(&tx)?;
        let current_ver = cfg.config_version;
        if let Some(expected) = expected_version {
            if expected != current_ver {
                return Err(format!(
                    "主管本地配置版本冲突（期望 v{expected}，当前 v{current_ver}），请刷新后重试"
                ));
            }
        }
        update(&mut cfg)?;
        let next_ver = current_ver.saturating_add(1);
        let updated = write_supervisor_config_conn(&tx, &cfg, next_ver)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok((updated, next_ver))
    }
    pub fn local_policy(&self) -> Result<LocalPolicy, String> {
        self.get_json("local_policy")
    }
    pub fn get_local_policy(&self) -> Result<LocalPolicy, String> {
        self.local_policy()
    }
    pub fn set_local_policy(&self, value: &LocalPolicy) -> Result<(), String> {
        self.put_kv("local_policy", &encode(value))
    }
    pub fn replace_grants(
        &self,
        grants: &[GrantEntry],
        version: i64,
        ttl: i64,
    ) -> Result<(), String> {
        self.replace_grants_for_host(None, grants, version, ttl, false)
    }
    pub fn replace_grants_for_host(
        &self,
        host_id: Option<&str>,
        grants: &[GrantEntry],
        version: i64,
        ttl: i64,
        authoritative: bool,
    ) -> Result<(), String> {
        let ver_key = match host_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(hid) => format!("grants_version:{hid}"),
            None => "grants_version".to_string(),
        };
        if !authoritative {
            let prev_version = self
                .get_kv(&ver_key)?
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            if version < prev_version {
                return Ok(());
            }
        }
        let db = self.db();
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM grant_cache", [])
            .map_err(|e| e.to_string())?;
        let t = Utc::now().timestamp();
        for g in grants {
            tx.execute(
                "INSERT INTO grant_cache VALUES(?1,?2,?3,?4,?5)",
                params![g.user_id, g.role, version, t, t + ttl],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.execute(
            "INSERT INTO kv_meta(key,value) VALUES(?1,?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![ver_key, version.to_string()],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    }
    pub fn list_grants(&self) -> Result<Vec<GrantEntry>, String> {
        let db = self.db();
        let mut statement = db
            .prepare("SELECT user_id,role FROM grant_cache")
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok(GrantEntry {
                    user_id: row.get(0)?,
                    role: row.get(1)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }
    pub fn check_local_lease(&self, user_id: &str, now_unix: i64) -> Result<String, String> {
        self.db()
            .query_row(
                "SELECT role FROM grant_cache WHERE user_id=?1 AND expires_at>?2",
                params![user_id, now_unix],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "local grant lease missing or expired".into())
    }
    pub fn upsert_permission_rule(&self, r: &PermissionRule) -> Result<(), String> {
        self.db().execute("INSERT INTO permission_rules VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(identity_id,project_cwd,normalized_cmd) DO UPDATE SET decision=excluded.decision",params![r.id,r.identity_id,r.project_cwd,r.normalized_cmd,r.decision,r.created_at]).map(|_|()).map_err(|e|e.to_string())
    }
    pub fn lookup_permission_rule(
        &self,
        i: &str,
        c: &str,
        n: &str,
    ) -> Result<Option<PermissionRule>, String> {
        self.db().query_row("SELECT id,identity_id,project_cwd,normalized_cmd,decision,created_at FROM permission_rules WHERE identity_id=?1 AND project_cwd=?2 AND normalized_cmd=?3",params![i,c,n],|r|Ok(PermissionRule{id:r.get(0)?,identity_id:r.get(1)?,project_cwd:r.get(2)?,normalized_cmd:r.get(3)?,decision:r.get(4)?,created_at:r.get(5)?})).optional().map_err(|e|e.to_string())
    }
    pub fn list_permission_rules(&self) -> Result<Vec<PermissionRule>, String> {
        self.db().prepare("SELECT id,identity_id,project_cwd,normalized_cmd,decision,created_at FROM permission_rules").map_err(|e|e.to_string())?.query_map([],|r|Ok(PermissionRule{id:r.get(0)?,identity_id:r.get(1)?,project_cwd:r.get(2)?,normalized_cmd:r.get(3)?,decision:r.get(4)?,created_at:r.get(5)?})).map_err(|e|e.to_string())?.collect::<Result<Vec<_>,_>>().map_err(|e|e.to_string())
    }
    pub fn delete_permission_rule(&self, id: &str) -> Result<(), String> {
        self.db()
            .execute("DELETE FROM permission_rules WHERE id=?1", [id])
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    pub fn list_projects(&self) -> Result<Vec<Project>, String> {
        self.db().prepare("SELECT id,name,path,description,is_favorite,created_at,updated_at FROM projects ORDER BY is_favorite DESC,name").map_err(|e|e.to_string())?.query_map([],|r|Ok(Project{id:r.get(0)?,name:r.get(1)?,path:r.get(2)?,description:r.get(3)?,is_favorite:r.get::<_,i64>(4)?!=0,created_at:r.get(5)?,updated_at:r.get(6)?})).map_err(|e|e.to_string())?.collect::<Result<Vec<_>,_>>().map_err(|e|e.to_string())
    }
    pub fn list_scan_roots(&self) -> Result<Vec<ScanRoot>, String> {
        self.db()
            .prepare("SELECT id,path,label,created_at FROM scan_roots ORDER BY path")
            .map_err(|e| e.to_string())?
            .query_map([], |r| {
                Ok(ScanRoot {
                    id: r.get(0)?,
                    path: r.get(1)?,
                    label: r.get(2)?,
                    created_at: r.get(3)?,
                })
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    pub fn record_cached_message(&self, m: &CachedMessage) -> Result<(), String> {
        let att_json = m.attachment.as_ref().map(encode);
        let quote_json = m.reply_to_preview.as_ref().map(encode);
        self.db()
            .execute(
                "INSERT OR REPLACE INTO cached_messages(id,conversation_id,seq,sender_id,sender_name,content,created_at,attachment_json,reply_to_preview_json) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    m.id,
                    m.conversation_id,
                    m.seq,
                    m.sender_id,
                    m.sender_name,
                    m.content,
                    m.created_at,
                    att_json,
                    quote_json
                ],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    pub fn list_cached_messages(
        &self,
        conversation_id: &str,
        limit: usize,
    ) -> Result<Vec<CachedMessage>, String> {
        let db = self.db();
        let mut st = db
            .prepare("SELECT id,conversation_id,seq,sender_id,sender_name,content,created_at,attachment_json,reply_to_preview_json FROM cached_messages WHERE conversation_id=?1 ORDER BY seq DESC LIMIT ?2")
            .map_err(|e| e.to_string())?;
        let mut v = st
            .query_map(params![conversation_id, limit as i64], |r| {
                let att_raw: Option<String> = r.get(7)?;
                let quote_raw: Option<String> = r.get(8)?;
                Ok(CachedMessage {
                    id: r.get(0)?,
                    conversation_id: r.get(1)?,
                    seq: r.get(2)?,
                    sender_id: r.get(3)?,
                    sender_name: r.get(4)?,
                    content: r.get(5)?,
                    created_at: r.get(6)?,
                    attachment: att_raw.as_deref().and_then(|s| decode(s).ok()),
                    reply_to_preview: quote_raw.as_deref().and_then(|s| decode(s).ok()),
                })
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        v.reverse();
        Ok(v)
    }
    fn put_entity<T: Serialize>(&self, kind: &str, id: &str, value: &T) -> Result<(), String> {
        self.db().execute("INSERT INTO entity_json(kind,id,payload,created_at,updated_at) VALUES(?1,?2,?3,?4,?4) ON CONFLICT(kind,id) DO UPDATE SET payload=excluded.payload,updated_at=excluded.updated_at", params![kind,id,encode(value),now()]).map(|_|()).map_err(|e|e.to_string())
    }
    fn get_entity<T: DeserializeOwned>(&self, kind: &str, id: &str) -> Result<Option<T>, String> {
        self.db()
            .query_row(
                "SELECT payload FROM entity_json WHERE kind=?1 AND id=?2",
                params![kind, id],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| e.to_string())
            .and_then(|v| v.map(|s| decode(&s)).transpose())
    }
    fn list_entities<T: DeserializeOwned>(
        &self,
        kind: &str,
        limit: Option<usize>,
    ) -> Result<Vec<T>, String> {
        let sql = "SELECT payload FROM entity_json WHERE kind=?1 ORDER BY updated_at DESC";
        let db = self.db();
        let mut st = db.prepare(sql).map_err(|e| e.to_string())?;
        let rows = st
            .query_map([kind], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            out.push(decode(&row.map_err(|e| e.to_string())?)?);
            if limit.is_some_and(|n| out.len() >= n) {
                break;
            }
        }
        Ok(out)
    }
    fn delete_entity(&self, kind: &str, id: &str) -> Result<(), String> {
        self.db()
            .execute(
                "DELETE FROM entity_json WHERE kind=?1 AND id=?2",
                params![kind, id],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn list_agents(&self) -> Result<Vec<LocalAgent>, String> {
        self.list_entities("agent", None)
    }
    pub fn get_agent(&self, id: &str) -> Result<Option<LocalAgent>, String> {
        self.get_entity("agent", id)
    }
    pub fn get_agent_snapshot(&self, id: &str) -> Result<Option<(LocalAgent, String)>, String> {
        let db = self.db();
        let raw = get_entity_raw_conn(&db, "agent", id)?;
        match raw {
            Some(payload) => Ok(Some((decode(&payload)?, payload))),
            None => Ok(None),
        }
    }
    pub fn upsert_agent(&self, a: &LocalAgent) -> Result<(), String> {
        self.upsert_agent_checked_inner(a, None)
    }
    pub fn upsert_agent_checked(
        &self,
        a: &LocalAgent,
        expected_snapshot: Option<&str>,
    ) -> Result<(), String> {
        self.upsert_agent_checked_inner(a, Some(expected_snapshot))
    }
    fn upsert_agent_checked_inner(
        &self,
        a: &LocalAgent,
        expected_snapshot: Option<Option<&str>>,
    ) -> Result<(), String> {
        let db = self.db();
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        if let Some(expected) = expected_snapshot {
            let current = get_entity_raw_conn(&tx, "agent", &a.id)?;
            if current.as_deref() != expected {
                return Err(match (expected, current) {
                    (Some(_), None) => "Agent 配置在等待确认期间已被删除，请重新加载后再试".into(),
                    (None, Some(_)) => {
                        "Agent 配置在等待确认期间已被其他窗口创建，请重新加载后再试".into()
                    }
                    _ => "Agent 配置在等待确认期间已被其他窗口修改，请重新加载后再保存".into(),
                });
            }
        }
        put_entity_conn(&tx, "agent", &a.id, a)?;
        let ver = bump_config_version_conn(&tx)?;
        tx.commit().map_err(|e| e.to_string())?;
        self.config_version.store(ver, Ordering::Release);
        Ok(())
    }
    pub fn delete_agent(&self, id: &str) -> Result<(), String> {
        let db = self.db();
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        let profiles: Vec<ModelProfile> = list_entities_conn(&tx, "model_profile")?;
        let profile_refs: Vec<String> = profiles
            .into_iter()
            .filter(|p| p.agent_id == id)
            .map(|p| p.name)
            .collect();
        if !profile_refs.is_empty() {
            return Err(format!(
                "本机 Agent 仍被以下模型档位引用，无法删除：{}",
                profile_refs.join("、")
            ));
        }
        let identities: Vec<SubagentIdentity> = list_entities_conn(&tx, "identity")?;
        let legacy_refs: Vec<String> = identities
            .into_iter()
            .filter(|i| i.profiles.is_empty() && i.agent_id.as_deref() == Some(id))
            .map(|i| i.name)
            .collect();
        if !legacy_refs.is_empty() {
            return Err(format!(
                "本机 Agent 仍被以下子代理引用，无法删除：{}",
                legacy_refs.join("、")
            ));
        }
        delete_entity_conn(&tx, "agent", id)?;
        let ver = bump_config_version_conn(&tx)?;
        tx.commit().map_err(|e| e.to_string())?;
        self.config_version.store(ver, Ordering::Release);
        Ok(())
    }

    pub fn list_model_profiles(&self) -> Result<Vec<ModelProfile>, String> {
        self.list_entities("model_profile", None)
    }
    pub fn get_model_profile(&self, id: &str) -> Result<Option<ModelProfile>, String> {
        self.get_entity("model_profile", id)
    }
    pub fn find_model_profile_by_name(&self, name: &str) -> Result<Option<ModelProfile>, String> {
        let needle = name.trim();
        Ok(self
            .list_model_profiles()?
            .into_iter()
            .find(|x| x.name.trim().eq_ignore_ascii_case(needle)))
    }
    pub fn upsert_model_profile(&self, p: &ModelProfile) -> Result<(), String> {
        let db = self.db();
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        upsert_model_profile_conn(&tx, p)?;
        let ver = bump_config_version_conn(&tx)?;
        tx.commit().map_err(|e| e.to_string())?;
        self.config_version.store(ver, Ordering::Release);
        Ok(())
    }
    pub fn delete_model_profile(&self, id: &str) -> Result<(), String> {
        let db = self.db();
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        let identities: Vec<SubagentIdentity> = list_entities_conn(&tx, "identity")?;
        let refs: Vec<String> = identities
            .into_iter()
            .filter(|i| i.profiles.iter().any(|b| b.profile_id == id))
            .map(|i| i.name)
            .collect();
        if !refs.is_empty() {
            return Err(format!(
                "模型档位仍被以下子代理引用，无法删除：{}",
                refs.join("、")
            ));
        }
        delete_entity_conn(&tx, "model_profile", id)?;
        let ver = bump_config_version_conn(&tx)?;
        tx.commit().map_err(|e| e.to_string())?;
        self.config_version.store(ver, Ordering::Release);
        Ok(())
    }
    pub fn resolve_identity_profiles(
        &self,
        ident: &SubagentIdentity,
        profiles_by_id: &HashMap<String, ModelProfile>,
        agents_by_id: &HashMap<String, LocalAgent>,
    ) -> Vec<ResolvedIdentityProfile> {
        resolve_identity_profiles_pure(ident, profiles_by_id, agents_by_id)
    }
    pub fn upsert_scan_root(&self, r: &ScanRoot) -> Result<(), String> {
        self.db()
            .execute(
                "INSERT INTO scan_roots(id,path,label,created_at) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(id) DO UPDATE SET path=excluded.path,label=excluded.label",
                params![r.id, r.path, r.label, r.created_at],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    pub fn delete_scan_root(&self, id: &str) -> Result<(), String> {
        self.db()
            .execute("DELETE FROM scan_roots WHERE id=?1", [id])
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    pub fn get_project(&self, id: &str) -> Result<Option<Project>, String> {
        self.db()
            .query_row(
                "SELECT id,name,path,description,is_favorite,created_at,updated_at FROM projects WHERE id=?1",
                [id],
                |r| {
                    Ok(Project {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        path: r.get(2)?,
                        description: r.get(3)?,
                        is_favorite: r.get::<_, i64>(4)? != 0,
                        created_at: r.get(5)?,
                        updated_at: r.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(|e| e.to_string())
    }
    pub fn upsert_project(&self, p: &Project) -> Result<(), String> {
        self.db()
            .execute(
                "INSERT INTO projects(id,name,path,description,is_favorite,created_at,updated_at)
                 VALUES(?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(id) DO UPDATE SET
                   name=excluded.name,path=excluded.path,description=excluded.description,
                   is_favorite=excluded.is_favorite,updated_at=excluded.updated_at",
                params![
                    p.id,
                    p.name,
                    p.path,
                    p.description,
                    if p.is_favorite { 1i64 } else { 0i64 },
                    p.created_at,
                    p.updated_at
                ],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    pub fn delete_project(&self, id: &str) -> Result<(), String> {
        self.db()
            .execute("DELETE FROM projects WHERE id=?1", [id])
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    pub fn list_identities(&self) -> Result<Vec<SubagentIdentity>, String> {
        self.list_entities("identity", None)
    }
    pub fn get_identity(&self, id: &str) -> Result<Option<SubagentIdentity>, String> {
        self.get_entity("identity", id)
    }
    pub fn get_identity_snapshot(
        &self,
        id: &str,
    ) -> Result<Option<(SubagentIdentity, String)>, String> {
        let db = self.db();
        let raw = get_entity_raw_conn(&db, "identity", id)?;
        match raw {
            Some(payload) => Ok(Some((decode(&payload)?, payload))),
            None => Ok(None),
        }
    }
    pub fn find_identity_by_name(&self, name: &str) -> Result<Option<SubagentIdentity>, String> {
        Ok(self
            .list_identities()?
            .into_iter()
            .find(|x| x.name.trim().eq_ignore_ascii_case(name.trim())))
    }
    pub fn upsert_identity(&self, x: &SubagentIdentity) -> Result<(), String> {
        self.upsert_identity_with_profile_checked(None, x, None)
    }
    pub fn upsert_identity_checked(
        &self,
        x: &SubagentIdentity,
        expected_snapshot: Option<&str>,
    ) -> Result<(), String> {
        self.upsert_identity_with_profile_checked(None, x, Some(expected_snapshot))
    }
    /// 在同一 SQLite 事务内可选新建模型档位并保存子代理身份，防止身份校验失败时残留孤立档位。
    pub fn upsert_identity_with_profile(
        &self,
        new_profile: Option<&ModelProfile>,
        x: &SubagentIdentity,
    ) -> Result<(), String> {
        self.upsert_identity_with_profile_checked(new_profile, x, None)
    }
    fn upsert_identity_with_profile_checked(
        &self,
        new_profile: Option<&ModelProfile>,
        x: &SubagentIdentity,
        expected_snapshot: Option<Option<&str>>,
    ) -> Result<(), String> {
        let name = x.name.trim();
        if name.is_empty() {
            return Err("子代理名称不能为空".into());
        }
        if x.profiles.is_empty() {
            return Err("请至少为子代理绑定 1 个模型档位".into());
        }
        let db = self.db();
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        if let Some(expected) = expected_snapshot {
            let current = get_entity_raw_conn(&tx, "identity", &x.id)?;
            if current.as_deref() != expected {
                return Err(match (expected, current) {
                    (Some(_), None) => {
                        "子代理身份配置在等待确认期间已被删除，请重新加载后再试".into()
                    }
                    (None, Some(_)) => {
                        "子代理身份配置在等待确认期间已被其他窗口创建，请重新加载后再试".into()
                    }
                    _ => "子代理身份配置在等待确认期间已被其他窗口修改，请重新加载后再保存".into(),
                });
            }
        }
        if let Some(p) = new_profile {
            upsert_model_profile_conn(&tx, p)?;
        }
        let existing: Vec<SubagentIdentity> = list_entities_conn(&tx, "identity")?;
        if existing
            .iter()
            .any(|it| it.id != x.id && it.name.trim().eq_ignore_ascii_case(name))
        {
            return Err(format!("已存在同名子代理：{name}"));
        }
        let all_profiles: HashMap<String, ModelProfile> =
            list_entities_conn::<ModelProfile>(&tx, "model_profile")?
                .into_iter()
                .map(|p| (p.id.clone(), p))
                .collect();
        let mut seen = HashSet::new();
        let mut cleaned_bindings = Vec::with_capacity(x.profiles.len());
        for b in &x.profiles {
            let pid = b.profile_id.trim();
            if pid.is_empty() {
                return Err("模型档位绑定缺少 profile_id".into());
            }
            if !seen.insert(pid.to_string()) {
                return Err(format!("同一子代理不能重复绑定模型档位：{pid}"));
            }
            if !all_profiles.contains_key(pid) {
                return Err(format!("绑定的模型档位不存在：{pid}"));
            }
            cleaned_bindings.push(IdentityProfileBinding {
                profile_id: pid.to_string(),
                preference: b.preference.trim().to_string(),
            });
        }
        let mut normalized = x.clone();
        normalized.name = name.to_string();
        normalized.description = x.description.trim().to_string();
        normalized.profiles = cleaned_bindings;
        // 镜像主档字段到旧版单值列，保持向后读兼容。
        if let Some(primary) = normalized
            .profiles
            .first()
            .and_then(|b| all_profiles.get(&b.profile_id))
        {
            normalized.agent_id = Some(primary.agent_id.clone());
            normalized.model = primary.model.clone();
            normalized.thinking_level = primary.thinking_level.clone();
        }
        put_entity_conn(&tx, "identity", &normalized.id, &normalized)?;
        let ver = bump_config_version_conn(&tx)?;
        tx.commit().map_err(|e| e.to_string())?;
        self.config_version.store(ver, Ordering::Release);
        Ok(())
    }
    pub fn delete_identity(&self, id: &str) -> Result<(), String> {
        let db = self.db();
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        delete_entity_conn(&tx, "identity", id)?;
        let ver = bump_config_version_conn(&tx)?;
        tx.commit().map_err(|e| e.to_string())?;
        self.config_version.store(ver, Ordering::Release);
        Ok(())
    }
    pub fn get_brain_run(&self, id: &str) -> Result<Option<BrainRun>, String> {
        self.get_entity("brain_run", id)
    }
    pub fn upsert_brain_run(&self, x: &BrainRun) -> Result<(), String> {
        self.put_entity("brain_run", &x.id, x)
    }
    pub fn list_brain_runs(&self, c: Option<&str>, limit: usize) -> Result<Vec<BrainRun>, String> {
        let mut v = self.list_entities::<BrainRun>("brain_run", None)?;
        if let Some(c) = c {
            v.retain(|x| x.conversation_id == c)
        };
        v.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        v.truncate(limit);
        Ok(v)
    }
    pub fn append_brain_event(
        &self,
        run_id: &str,
        conversation_id: &str,
        kind: &str,
        payload: &Value,
    ) -> Result<BrainEvent, String> {
        let db = self.db();
        let ts = now();
        let seq = db
            .query_row(
                "SELECT COALESCE(MAX(seq),0)+1 FROM brain_events WHERE run_id=?1",
                [run_id],
                |r| r.get::<_, i64>(0),
            )
            .map_err(|e| e.to_string())?;
        db.execute(
            "INSERT INTO brain_events(run_id,conversation_id,seq,kind,payload_json,created_at) VALUES(?1,?2,?3,?4,?5,?6)",
            params![run_id, conversation_id, seq, kind, encode(payload), ts],
        )
        .map_err(|e| e.to_string())?;
        let id = db.last_insert_rowid();
        Ok(BrainEvent {
            id,
            run_id: run_id.into(),
            conversation_id: conversation_id.into(),
            seq,
            kind: kind.into(),
            payload: payload.clone(),
            created_at: ts,
        })
    }
    pub fn list_brain_events(&self, run_id: &str, limit: usize) -> Result<Vec<BrainEvent>, String> {
        let db = self.db();
        let mut st = db
            .prepare("SELECT id,run_id,conversation_id,seq,kind,payload_json,created_at FROM brain_events WHERE run_id=?1 ORDER BY seq ASC LIMIT ?2")
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map(params![run_id, limit as i64], |r| {
                Ok(BrainEvent {
                    id: r.get(0)?,
                    run_id: r.get(1)?,
                    conversation_id: r.get(2)?,
                    seq: r.get(3)?,
                    kind: r.get(4)?,
                    payload: decode(&r.get::<_, String>(5)?).unwrap_or(Value::Null),
                    created_at: r.get(6)?,
                })
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string());
        rows
    }
    pub fn upsert_subagent_run(&self, x: &SubagentRun) -> Result<(), String> {
        let mut next = x.clone();
        self.upsert_subagent_run_monotone(&mut next)
    }
    /// 在单事务内原子读取现有 `status_rev`、`updated_at` 与已绑定的 `source_server_msg_id`，
    /// 确保版本与时间戳严格单调递增，并在同一来源身份（`conversation_id` + `source_client_msg_id`）下
    /// 保留并发 ACK 写入的 `source_server_msg_id` 后落库并回写到 `run`。
    /// 即使并发任务（审批 waiter、主循环、取消、追问、回声 ACK）交错写入，也不会碰撞、倒退或丢失来源引用。
    pub fn upsert_subagent_run_monotone(&self, run: &mut SubagentRun) -> Result<(), String> {
        let db = self.db();
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        let prev = get_entity_conn::<SubagentRun>(&tx, "subagent_run", &run.id)?;
        let prev_rev = prev.as_ref().map(|r| r.status_rev).unwrap_or(0);
        run.status_rev = prev_rev.max(run.status_rev).saturating_add(1);
        run.updated_at = ensure_monotonic_updated_at(
            prev.as_ref().map(|r| r.updated_at.as_str()),
            &run.updated_at,
        );
        if run
            .source_server_msg_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .is_none()
        {
            if let Some(cmid) = run
                .source_client_msg_id
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                let same_source = prev.as_ref().is_some_and(|p| {
                    p.conversation_id == run.conversation_id
                        && p.source_client_msg_id.as_deref() == Some(cmid)
                });
                if same_source {
                    if let Some(bound_id) = prev
                        .as_ref()
                        .and_then(|p| p.source_server_msg_id.as_deref())
                        .filter(|s| !s.is_empty())
                    {
                        run.source_server_msg_id = Some(bound_id.to_string());
                    }
                }
                if run
                    .source_server_msg_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .is_none()
                {
                    let bound_from_processed: Option<String> = tx
                        .query_row(
                            "SELECT server_msg_id FROM processed_messages WHERE conversation_id=?1 AND client_msg_id=?2 AND server_msg_id IS NOT NULL AND server_msg_id != ''",
                            params![&run.conversation_id, cmid],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|e| e.to_string())?;
                    if let Some(bound_id) = bound_from_processed {
                        run.source_server_msg_id = Some(bound_id);
                    }
                }
            }
        }
        put_entity_conn(&tx, "subagent_run", &run.id, run)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }
    pub fn get_subagent_run(&self, id: &str) -> Result<Option<SubagentRun>, String> {
        self.get_entity("subagent_run", id)
    }
    pub fn list_subagent_runs(
        &self,
        c: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SubagentRun>, String> {
        let mut v = self.list_entities::<SubagentRun>("subagent_run", None)?;
        if let Some(c) = c {
            v.retain(|x| x.conversation_id == c)
        };
        v.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        v.truncate(limit);
        Ok(v)
    }
    pub fn list_active_subagent_runs(&self, c: Option<&str>) -> Result<Vec<SubagentRun>, String> {
        Ok(self
            .list_subagent_runs(c, usize::MAX)?
            .into_iter()
            .filter(|x| {
                matches!(
                    x.status.as_str(),
                    "pending" | "queued" | "running" | "waiting_approval"
                )
            })
            .collect())
    }
    /// 宿主异常退出后重启时，将残留的未终态 `subagent_run` / `brain_run` 及关联 `pending_approval` 收敛为终态。
    pub fn recover_stale_runs(&self, now: &str) -> Result<(usize, usize), String> {
        let db = self.db();
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        let mut sub_count = 0usize;
        let all_runs: Vec<SubagentRun> = list_entities_conn(&tx, "subagent_run")?;
        for mut run in all_runs.into_iter().filter(|x| {
            matches!(
                x.status.as_str(),
                "pending" | "queued" | "running" | "waiting_approval"
            )
        }) {
            run.status = "failed".into();
            if run.error_text.as_deref().unwrap_or("").is_empty() {
                run.error_text = Some("宿主重启，任务已中断".into());
            }
            if run.finished_at.is_none() {
                run.finished_at = Some(now.to_string());
            }
            for attempt in &mut run.attempts {
                if matches!(
                    attempt.status.as_str(),
                    "pending" | "queued" | "running" | "waiting_approval"
                ) {
                    attempt.status = "failed".into();
                    if attempt.error_text.as_deref().unwrap_or("").is_empty() {
                        attempt.error_text = Some("宿主重启，任务已中断".into());
                    }
                    if attempt.finished_at.is_none() {
                        attempt.finished_at = Some(now.to_string());
                    }
                }
            }
            run.updated_at = ensure_monotonic_updated_at(Some(&run.updated_at), now);
            run.status_rev = run.status_rev.saturating_add(1);
            put_entity_conn(&tx, "subagent_run", &run.id, &run)?;
            // 同步收口该 run 下残留的未终态子轮次与 pending 审批，避免 UI 悬挂。
            for mut turn in list_entities_conn::<SubagentTurn>(&tx, "subagent_turn")? {
                if turn.session_id == run.id
                    && matches!(
                        turn.status.as_str(),
                        "streaming" | "running" | "pending" | "in_progress"
                    )
                {
                    turn.status = if turn.role == "permission" {
                        "cancelled".into()
                    } else {
                        "failed".into()
                    };
                    turn.updated_at = now.to_string();
                    put_entity_conn(&tx, "subagent_turn", &turn.id, &turn)?;
                }
            }
            cancel_pending_approvals_for_run_conn(&tx, &run.id, now)?;
            sub_count += 1;
        }
        let mut brain_count = 0usize;
        for mut br in list_entities_conn::<BrainRun>(&tx, "brain_run")? {
            if matches!(br.status.as_str(), "pending" | "queued" | "running") {
                br.status = "failed".into();
                if br.error_text.as_deref().unwrap_or("").is_empty() {
                    br.error_text = Some("宿主重启，推理已中断".into());
                }
                if br.finished_at.is_none() {
                    br.finished_at = Some(now.to_string());
                }
                put_entity_conn(&tx, "brain_run", &br.id, &br)?;
                brain_count += 1;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok((sub_count, brain_count))
    }
    /// 仅当 `subagent_run` 仍处于 `waiting_approval` 且最新活动 attempt 编号匹配时，原子恢复 `status = "running"`。
    /// 防止旧审批 waiter 持有陈旧快照覆盖主循环已写入的终态、档位或新 attempt。
    pub fn resume_waiting_approval_run(
        &self,
        run_id: &str,
        expected_attempt_index: u32,
        updated_at: &str,
    ) -> Result<Option<SubagentRun>, String> {
        let db = self.db();
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        let Some(mut run) = get_entity_conn::<SubagentRun>(&tx, "subagent_run", run_id)? else {
            return Ok(None);
        };
        let attempt_matches = run
            .attempts
            .last()
            .is_some_and(|a| a.attempt_index == expected_attempt_index && a.status == "running");
        if run.status != "waiting_approval" || !attempt_matches {
            return Ok(None);
        }
        run.status = "running".into();
        run.updated_at = ensure_monotonic_updated_at(Some(&run.updated_at), updated_at);
        run.status_rev = run.status_rev.saturating_add(1);
        put_entity_conn(&tx, "subagent_run", &run.id, &run)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(Some(run))
    }
    /// 在单事务内按 `conversation_id` 与 `source_client_msg_id` 仅绑定未绑定的 `source_server_msg_id`。
    /// 绝不修改 `status`、输出、`attempts`、`updated_at` 或 `status_rev`，避免拿旧快照覆盖并发完成的任务。
    pub fn bind_subagent_source_server_msg_id(
        &self,
        conversation_id: &str,
        client_msg_id: &str,
        server_msg_id: &str,
    ) -> Result<usize, String> {
        let db = self.db();
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        let updated = bind_subagent_source_server_msg_id_conn(
            &tx,
            conversation_id,
            client_msg_id,
            server_msg_id,
        )?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(updated)
    }
    pub fn upsert_subagent_turn(&self, x: &SubagentTurn) -> Result<(), String> {
        let db = self.db();
        put_entity_conn(&db, "subagent_turn", &x.id, x)?;
        let mut cache = self.turn_seq_reserved.lock().unwrap();
        let entry = cache.entry(x.session_id.clone()).or_insert(0);
        if x.seq > *entry {
            *entry = x.seq;
        }
        Ok(())
    }
    pub fn list_subagent_turns(
        &self,
        run_id: &str,
        after: Option<i64>,
        limit: usize,
    ) -> Result<Vec<SubagentTurn>, String> {
        let mut v = self.list_entities::<SubagentTurn>("subagent_turn", None)?;
        v.retain(|x| x.session_id == run_id && after.is_none_or(|n| x.seq > n));
        v.sort_by_key(|x| x.seq);
        v.truncate(limit);
        Ok(v)
    }
    /// 在 SQLite 连接互斥锁内原子分配递增的 `subagent_turn` 序号，避免并发写入撞号。
    pub fn next_subagent_turn_seq(&self, run_id: &str) -> Result<i64, String> {
        let db = self.db();
        let db_max = list_entities_conn::<SubagentTurn>(&db, "subagent_turn")?
            .into_iter()
            .filter(|x| x.session_id == run_id)
            .map(|x| x.seq)
            .max()
            .unwrap_or(0);
        let mut cache = self.turn_seq_reserved.lock().unwrap();
        let prev = cache.get(run_id).copied().unwrap_or(0).max(db_max);
        let next = prev + 1;
        cache.insert(run_id.to_string(), next);
        Ok(next)
    }
    /// 将指定 `subagent_run` 下所有尚未决断的审批置为 `cancelled`，返回被取消的审批列表。
    pub fn cancel_pending_approvals_for_run(
        &self,
        run_id: &str,
        decided_at: &str,
    ) -> Result<Vec<ApprovalRequest>, String> {
        let db = self.db();
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        let cancelled = cancel_pending_approvals_for_run_conn(&tx, run_id, decided_at)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(cancelled)
    }
    pub fn upsert_approval(&self, x: &ApprovalRequest) -> Result<(), String> {
        self.put_entity("approval", &x.id, x)
    }
    pub fn get_approval(&self, id: &str) -> Result<Option<ApprovalRequest>, String> {
        self.get_entity("approval", id)
    }
    /// Return the previous state. Share the same lock as offline resolution so only
    /// a still-pending, unbound approval can enter the HTTP creation path.
    pub(crate) fn set_approval_sync_uncertain(
        &self,
        id: &str,
        uncertain: bool,
    ) -> Result<Option<ApprovalRequest>, String> {
        let db = self.db();
        let Some(mut item) = get_entity_conn::<ApprovalRequest>(&db, "approval", id)? else {
            return Ok(None);
        };
        if item.status != "pending" || item.server_approval_id.is_some() {
            return Ok(None);
        }
        if item.sync_uncertain != uncertain {
            let previous = item.clone();
            item.sync_uncertain = uncertain;
            put_entity_conn(&db, "approval", id, &item)?;
            return Ok(Some(previous));
        }
        Ok(Some(item))
    }
    /// HTTP 创建响应可能晚于 approval_resolved，只在当前记录上补齐服务端 ID。
    pub fn attach_server_approval_id(
        &self,
        local_id: &str,
        server_id: &str,
    ) -> Result<Option<ApprovalRequest>, String> {
        let db = self.db();
        let Some(mut item) = get_entity_conn::<ApprovalRequest>(&db, "approval", local_id)? else {
            return Ok(None);
        };
        if let Some(existing) = &item.server_approval_id {
            if existing != server_id {
                return Err("审批已绑定其他服务端 ID".into());
            }
        } else {
            item.server_approval_id = Some(server_id.into());
            item.sync_uncertain = false;
            put_entity_conn(&db, "approval", local_id, &item)?;
        }
        Ok(Some(item))
    }
    pub fn get_approval_by_server_id(&self, id: &str) -> Result<Option<ApprovalRequest>, String> {
        Ok(self
            .list_entities::<ApprovalRequest>("approval", None)?
            .into_iter()
            .find(|x| x.server_approval_id.as_deref() == Some(id)))
    }
    pub fn list_approvals(
        &self,
        c: Option<&str>,
        pending: bool,
    ) -> Result<Vec<ApprovalRequest>, String> {
        let mut v = self.list_entities::<ApprovalRequest>("approval", None)?;
        if let Some(c) = c {
            v.retain(|x| x.conversation_id == c)
        };
        if pending {
            v.retain(|x| x.status == "pending")
        };
        Ok(v)
    }
    pub fn resolve_approval_if_pending(
        &self,
        id: &str,
        status: &str,
        decided_by: Option<&str>,
    ) -> Result<Option<ApprovalRequest>, String> {
        self.resolve_pending_approval(id, status, decided_by, false)
    }
    pub(crate) fn resolve_pending_approval(
        &self,
        id: &str,
        status: &str,
        decided_by: Option<&str>,
        require_unsynced: bool,
    ) -> Result<Option<ApprovalRequest>, String> {
        // Hold the SQLite connection mutex across read + conditional write so concurrent resolves are atomic.
        let db = self.db();
        let mut st = db
            .prepare("SELECT id, payload FROM entity_json WHERE kind='approval'")
            .map_err(|e| e.to_string())?;
        let mut matched: Option<ApprovalRequest> = None;
        let rows = st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (_row_id, raw) = row.map_err(|e| e.to_string())?;
            let item: ApprovalRequest = decode(&raw)?;
            if item.id == id || item.server_approval_id.as_deref() == Some(id) {
                matched = Some(item);
                break;
            }
        }
        drop(st);
        let Some(mut item) = matched else {
            return Ok(None);
        };
        if item.status != "pending" {
            return Ok(None);
        }
        if require_unsynced && item.sync_uncertain {
            return Err("approval_sync_in_progress: 审批同步结果待确认，请联网后重试".into());
        }
        if require_unsynced && item.server_approval_id.is_some() {
            return Err("审批已同步，请重试以提交服务端仲裁".into());
        }
        item.status = status.into();
        item.decided_by = decided_by.map(str::to_owned);
        item.decided_at = Some(now());
        put_entity_conn(&db, "approval", &item.id, &item)?;
        Ok(Some(item))
    }
    pub fn get_processed_by_client_id(&self, id: &str) -> Result<Option<ProcessedMessage>, String> {
        self.db().query_row("SELECT dedupe_key,conversation_id,client_msg_id,server_msg_id,server_seq,created_at FROM processed_messages WHERE client_msg_id=?1",[id],|r|Ok(ProcessedMessage{dedupe_key:r.get(0)?,conversation_id:r.get(1)?,client_msg_id:r.get(2)?,server_msg_id:r.get(3)?,server_seq:r.get(4)?,created_at:r.get(5)?})).optional().map_err(|e|e.to_string())
    }
    pub fn get_processed_by_server_id(&self, id: &str) -> Result<Option<ProcessedMessage>, String> {
        self.db().query_row("SELECT dedupe_key,conversation_id,client_msg_id,server_msg_id,server_seq,created_at FROM processed_messages WHERE server_msg_id=?1",[id],|r|Ok(ProcessedMessage{dedupe_key:r.get(0)?,conversation_id:r.get(1)?,client_msg_id:r.get(2)?,server_msg_id:r.get(3)?,server_seq:r.get(4)?,created_at:r.get(5)?})).optional().map_err(|e|e.to_string())
    }
    pub fn record_processed_message(&self, x: &ProcessedMessage) -> Result<bool, String> {
        let n = self
            .db()
            .execute(
                "INSERT OR IGNORE INTO processed_messages VALUES(?1,?2,?3,?4,?5,?6)",
                params![
                    x.dedupe_key,
                    x.conversation_id,
                    x.client_msg_id,
                    x.server_msg_id,
                    x.server_seq,
                    x.created_at
                ],
            )
            .map_err(|e| e.to_string())?;
        Ok(n > 0)
    }
    /// Atomically persist inbox deduplication state, cached message, and the durable
    /// `pending_wakeups` entry in a single SQLite transaction so an ACKed message can
    /// never be lost across a host restart even if its wakeup was still queued in memory.
    pub fn commit_inbox_message_with_wakeup(
        &self,
        processed: &ProcessedMessage,
        cached: &CachedMessage,
        wakeup: &PendingWakeup,
    ) -> Result<bool, String> {
        let att_json = cached.attachment.as_ref().map(encode);
        let quote_json = cached.reply_to_preview.as_ref().map(encode);
        let mut db = self.db();
        let tx = db.transaction().map_err(|e| e.to_string())?;
        let already_processed_by_client = if processed.dedupe_key.starts_with("server:") {
            if let Some(cmid) = processed
                .client_msg_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                tx.query_row(
                    "SELECT 1 FROM processed_messages WHERE client_msg_id=?1 LIMIT 1",
                    [cmid],
                    |r| r.get::<_, i64>(0),
                )
                .optional()
                .map_err(|e| e.to_string())?
                .is_some()
            } else {
                false
            }
        } else {
            false
        };
        let inserted = if already_processed_by_client {
            false
        } else {
            tx.execute(
                "INSERT OR IGNORE INTO processed_messages VALUES(?1,?2,?3,?4,?5,?6)",
                params![
                    processed.dedupe_key,
                    processed.conversation_id,
                    processed.client_msg_id,
                    processed.server_msg_id,
                    processed.server_seq,
                    processed.created_at
                ],
            )
            .map_err(|e| e.to_string())?
                > 0
        };
        if inserted {
            tx.execute(
                "INSERT OR REPLACE INTO cached_messages(id,conversation_id,seq,sender_id,sender_name,content,created_at,attachment_json,reply_to_preview_json) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    cached.id,
                    cached.conversation_id,
                    cached.seq,
                    cached.sender_id,
                    cached.sender_name,
                    cached.content,
                    cached.created_at,
                    att_json,
                    quote_json
                ],
            )
            .map_err(|e| e.to_string())?;
            tx.execute(
                "INSERT OR IGNORE INTO pending_wakeups(id,conversation_id,seq,request_json,created_at) VALUES(?1,?2,?3,?4,?5)",
                params![
                    wakeup.id,
                    wakeup.conversation_id,
                    wakeup.seq,
                    wakeup.request_json,
                    wakeup.created_at
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(inserted)
    }
    pub fn list_pending_wakeups(&self) -> Result<Vec<PendingWakeup>, String> {
        let db = self.db();
        let mut st = db
            .prepare("SELECT id,conversation_id,seq,request_json,created_at FROM pending_wakeups ORDER BY conversation_id ASC, seq ASC, created_at ASC, rowid ASC")
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map([], |r| {
                Ok(PendingWakeup {
                    id: r.get(0)?,
                    conversation_id: r.get(1)?,
                    seq: r.get(2)?,
                    request_json: r.get(3)?,
                    created_at: r.get(4)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }
    pub fn delete_pending_wakeup(&self, id: &str) -> Result<usize, String> {
        self.db()
            .execute("DELETE FROM pending_wakeups WHERE id=?1", [id])
            .map_err(|e| e.to_string())
    }
    /// Check whether a durable wakeup (`pending_wakeups.id == brain_run.id`) has already
    /// persisted an explicit terminal `BrainRun` state, so restart recovery stays idempotent
    /// without misclassifying mid-turn `post_message` progress replies as full completion.
    pub fn is_wakeup_already_finalized(&self, wakeup_id: &str) -> Result<bool, String> {
        let db = self.db();
        if let Some(run) = get_entity_conn::<BrainRun>(&db, "brain_run", wakeup_id)? {
            if run.status == "completed" {
                return Ok(true);
            }
            if run.status == "failed" && run.error_text.as_deref() != Some("宿主重启，推理已中断")
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
    /// Atomically persist `post_message` reply chunks (with echo check and `INSERT OR IGNORE`
    /// on deterministic `reply_client_msg_id`) and write the `tool_idempotency` cache record
    /// in a single SQLite transaction. Returns `(inserted_chunk_indices, cached_response_json)`.
    pub fn persist_post_message_replies(
        &self,
        idempotency_key: &str,
        brain_run_id: &str,
        replies: &mut [PendingReply],
    ) -> Result<(Vec<usize>, Value), String> {
        let mut db = self.db();
        let tx = db.transaction().map_err(|e| e.to_string())?;
        let mut inserted_indices = Vec::new();
        let mut reply_ids = Vec::with_capacity(replies.len());
        let mut still_waiting = false;
        for (idx, reply) in replies.iter_mut().enumerate() {
            if insert_pending_reply_with_echo_check_conn(&tx, reply)? {
                inserted_indices.push(idx);
                if reply.status == "waiting_echo" {
                    still_waiting = true;
                }
                reply_ids.push(reply.id.clone());
            } else if let Some((existing_id, existing_status)) = tx
                .query_row(
                    "SELECT id, status FROM pending_replies WHERE reply_client_msg_id=?1",
                    [&reply.reply_client_msg_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()
                .map_err(|e| e.to_string())?
            {
                reply.id = existing_id.clone();
                reply.status = existing_status.clone();
                if existing_status == "waiting_echo" {
                    still_waiting = true;
                }
                reply_ids.push(existing_id);
            } else {
                reply_ids.push(reply.id.clone());
            }
        }
        let resp = serde_json::json!({
            "status": if still_waiting { "waiting_echo" } else { "queued" },
            "posted_count": reply_ids.len(),
            "reply_ids": reply_ids,
        });
        tx.execute(
            "INSERT INTO tool_idempotency VALUES(?1,?2,?3,?4,?5) ON CONFLICT(key) DO UPDATE SET response_json=excluded.response_json",
            params![idempotency_key, brain_run_id, "post_message", encode(&resp), now()],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok((inserted_indices, resp))
    }
    /// Atomically persist the terminal `BrainRun`, optional `final_text` brain event,
    /// any auto-generated `PendingReply` rows (with echo check and `INSERT OR IGNORE`),
    /// and (when `delete_pending_wakeup` is true) delete the matching `pending_wakeups`
    /// row in a single SQLite transaction. Returns the indices of newly inserted replies.
    pub fn finalize_brain_run_with_replies(
        &self,
        run: &BrainRun,
        final_text_event: Option<&str>,
        replies: &mut [PendingReply],
        delete_pending_wakeup: bool,
    ) -> Result<Vec<usize>, String> {
        self.finalize_brain_run_with_replies_cancellable(
            run,
            final_text_event,
            replies,
            delete_pending_wakeup,
            None,
        )
    }

    pub fn finalize_brain_run_with_replies_cancellable(
        &self,
        run: &BrainRun,
        final_text_event: Option<&str>,
        replies: &mut [PendingReply],
        delete_pending_wakeup: bool,
        cancel_flag: Option<&AtomicBool>,
    ) -> Result<Vec<usize>, String> {
        if cancel_flag.is_some_and(|f| f.load(Ordering::SeqCst)) {
            return Err("supervisor engine shutting down".into());
        }
        let mut db = self.db();
        if cancel_flag.is_some_and(|f| f.load(Ordering::SeqCst)) {
            return Err("supervisor engine shutting down".into());
        }
        let tx = db.transaction().map_err(|e| e.to_string())?;
        put_entity_conn(&tx, "brain_run", &run.id, run)?;
        if cancel_flag.is_some_and(|f| f.load(Ordering::SeqCst)) {
            return Err("supervisor engine shutting down".into());
        }
        if let Some(text) = final_text_event.filter(|t| !t.trim().is_empty()) {
            let ts = now();
            let seq = tx
                .query_row(
                    "SELECT COALESCE(MAX(seq),0)+1 FROM brain_events WHERE run_id=?1",
                    [&run.id],
                    |r| r.get::<_, i64>(0),
                )
                .map_err(|e| e.to_string())?;
            tx.execute(
                "INSERT INTO brain_events(run_id,conversation_id,seq,kind,payload_json,created_at) VALUES(?1,?2,?3,?4,?5,?6)",
                params![
                    run.id,
                    run.conversation_id,
                    seq,
                    "final_text",
                    encode(&serde_json::json!({ "text": text })),
                    ts
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        let mut inserted_indices = Vec::new();
        for (idx, reply) in replies.iter_mut().enumerate() {
            if insert_pending_reply_with_echo_check_conn(&tx, reply)? {
                inserted_indices.push(idx);
            }
        }
        if delete_pending_wakeup {
            tx.execute("DELETE FROM pending_wakeups WHERE id=?1", [&run.id])
                .map_err(|e| e.to_string())?;
        }
        if cancel_flag.is_some_and(|f| f.load(Ordering::SeqCst)) {
            return Err("supervisor engine shutting down".into());
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(inserted_indices)
    }

    #[cfg(test)]
    pub fn set_busy_timeout_ms(&self, ms: u64) -> Result<(), String> {
        self.db()
            .execute_batch(&format!("PRAGMA busy_timeout = {ms};"))
            .map_err(|e| e.to_string())
    }
    pub fn bind_processed_server_id(&self, c: &str, s: &str, seq: i64) -> Result<bool, String> {
        let db = self.db();
        let updated = db
            .execute(
                "UPDATE processed_messages SET server_msg_id=?2,server_seq=?3 WHERE client_msg_id=?1",
                params![c, s, seq],
            )
            .map_err(|e| e.to_string())?
            > 0;
        let _ = db.execute("DELETE FROM staged_media_pins WHERE owner_id=?1", [c]);
        Ok(updated)
    }
    /// 在单事务内原子持久化本机回显绑定：
    /// 1. 绑定 `processed_messages.server_msg_id` 与 `server_seq`（若无对应 `client_msg_id` 返回 `Ok(None)`）；
    /// 2. 清理该 `client_msg_id` 对应的 `staged_media_pins`；
    /// 3. 仅更新匹配子代理未绑定的 `source_server_msg_id`（不覆盖并发完成的状态/输出/版本）；
    /// 4. 将 `waiting_echo` 待发回复推进为 `ready` 并返回该来源下的全部 `ready` 待发回复。
    /// 任一步骤写错均回滚事务并返回 `Err`，确保调用方只在完整持久化后才 ACK。
    pub fn commit_inbox_echo_binding(
        &self,
        conversation_id: &str,
        client_msg_id: &str,
        server_msg_id: &str,
        server_seq: i64,
    ) -> Result<Option<Vec<PendingReply>>, String> {
        let db = self.db();
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        let updated = tx
            .execute(
                "UPDATE processed_messages SET server_msg_id=?2,server_seq=?3 WHERE client_msg_id=?1",
                params![client_msg_id, server_msg_id, server_seq],
            )
            .map_err(|e| e.to_string())?
            > 0;
        if !updated {
            return Ok(None);
        }
        tx.execute(
            "DELETE FROM staged_media_pins WHERE owner_id=?1",
            [client_msg_id],
        )
        .map_err(|e| e.to_string())?;

        bind_subagent_source_server_msg_id_conn(
            &tx,
            conversation_id,
            client_msg_id,
            server_msg_id,
        )?;

        tx.execute(
            "UPDATE pending_replies SET reply_to_server_msg_id=?2,status='ready',updated_at=?3 WHERE source_client_msg_id=?1 AND status='waiting_echo'",
            params![client_msg_id, server_msg_id, now()],
        )
        .map_err(|e| e.to_string())?;

        let ready = {
            let mut st = tx
                .prepare("SELECT id,conversation_id,source_client_msg_id,reply_to_server_msg_id,server_msg_id,reply_client_msg_id,content,subagent_refs_json,status,error_text,attempts,created_at,updated_at,attachment_path,attachment_name,attachment_mime,attachment_id,brain_run_id FROM pending_replies WHERE source_client_msg_id=?1 AND status='ready' ORDER BY created_at ASC")
                .map_err(|e| e.to_string())?;
            let rows = st
                .query_map([client_msg_id], Self::row_reply)
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| e.to_string())?);
            }
            out
        };

        tx.commit().map_err(|e| e.to_string())?;
        Ok(Some(ready))
    }
    pub fn pin_staged_media(&self, local_path: &str, owner_id: &str) -> Result<(), String> {
        if local_path.trim().is_empty() || owner_id.trim().is_empty() {
            return Ok(());
        }
        self.db()
            .execute(
                "INSERT OR REPLACE INTO staged_media_pins(local_path, owner_id, created_at) VALUES(?1, ?2, ?3)",
                params![local_path, owner_id, now()],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    pub fn unpin_staged_media_by_owner(&self, owner_id: &str) -> Result<usize, String> {
        self.db()
            .execute(
                "DELETE FROM staged_media_pins WHERE owner_id=?1",
                [owner_id],
            )
            .map_err(|e| e.to_string())
    }
    pub fn pin_prefetched_staged_path(&self, path: &Path) {
        self.prefetched_staged_paths
            .lock()
            .unwrap()
            .insert(path.to_path_buf());
    }
    pub fn unpin_prefetched_staged_path(&self, path: &Path) {
        self.prefetched_staged_paths.lock().unwrap().remove(path);
    }
    pub fn list_prefetched_staged_paths(&self) -> HashSet<PathBuf> {
        self.prefetched_staged_paths.lock().unwrap().clone()
    }
    /// Collect all staged media file paths that are still waiting to be uploaded
    /// (pending supervisor replies without `attachment_id`, plus pinned offline user attachments).
    pub fn list_protected_staged_paths(&self) -> HashSet<PathBuf> {
        let mut out = HashSet::new();
        let db = self.db();
        if let Ok(mut st) = db.prepare(
            "SELECT attachment_path FROM pending_replies WHERE attachment_path IS NOT NULL AND attachment_id IS NULL AND status IN ('waiting_echo','ready')",
        ) {
            if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
                for p in rows.flatten() {
                    if !p.trim().is_empty() {
                        out.insert(PathBuf::from(p));
                    }
                }
            }
        }
        if let Ok(mut st) = db.prepare("SELECT local_path FROM staged_media_pins") {
            if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
                for p in rows.flatten() {
                    if !p.trim().is_empty() {
                        out.insert(PathBuf::from(p));
                    }
                }
            }
        }
        if let Ok(mut st) = db.prepare("SELECT request_json FROM pending_wakeups") {
            if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
                for raw in rows.flatten() {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                        if let Some(atts) = v.get("attachments").and_then(|a| a.as_array()) {
                            for att in atts {
                                if let Some(lp) = att.get("local_path").and_then(|s| s.as_str()) {
                                    if !lp.trim().is_empty() {
                                        out.insert(PathBuf::from(lp));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        out
    }
    pub fn clear_grants_cache(&self) -> Result<(), String> {
        let db = self.db();
        db.execute("DELETE FROM grant_cache", [])
            .map_err(|e| e.to_string())?;
        db.execute(
            "DELETE FROM kv_meta WHERE key='grants_version' OR key LIKE 'grants_version:%'",
            [],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub fn insert_pending_reply(&self, x: &PendingReply) -> Result<(), String> {
        let mut copy = x.clone();
        self.insert_pending_reply_with_echo_check(&mut copy)
    }
    /// 单锁原子写入 `pending_replies`：若 `source_client_msg_id` 的服务端回声已先到达，
    /// 直接将 `status` 提升为 `ready` 并补全 `reply_to_server_msg_id`，杜绝永久卡在 `waiting_echo`。
    pub fn insert_pending_reply_with_echo_check(&self, x: &mut PendingReply) -> Result<(), String> {
        let db = self.db();
        insert_pending_reply_with_echo_check_conn(&db, x).map(|_| ())
    }
    fn row_reply(r: &Row<'_>) -> rusqlite::Result<PendingReply> {
        Ok(PendingReply {
            id: r.get(0)?,
            conversation_id: r.get(1)?,
            source_client_msg_id: r.get(2)?,
            reply_to_server_msg_id: r.get(3)?,
            server_msg_id: r.get(4)?,
            reply_client_msg_id: r.get(5)?,
            content: r.get(6)?,
            subagent_refs: decode(&r.get::<_, String>(7)?).unwrap_or(Value::Null),
            status: r.get(8)?,
            error_text: r.get(9)?,
            attempts: r.get(10)?,
            created_at: r.get(11)?,
            updated_at: r.get(12)?,
            attachment_path: r.get(13)?,
            attachment_name: r.get(14)?,
            attachment_mime: r.get(15)?,
            attachment_id: r.get(16)?,
            brain_run_id: r.get(17)?,
        })
    }
    pub fn get_pending_reply(&self, id: &str) -> Result<Option<PendingReply>, String> {
        self.db()
            .query_row(
                "SELECT id,conversation_id,source_client_msg_id,reply_to_server_msg_id,server_msg_id,
                        reply_client_msg_id,content,subagent_refs_json,status,error_text,attempts,
                        created_at,updated_at,attachment_path,attachment_name,attachment_mime,
                        attachment_id,brain_run_id FROM pending_replies WHERE id=?1",
                [id],
                Self::row_reply,
            )
            .optional()
            .map_err(|e| e.to_string())
    }
    pub fn list_pending_replies(
        &self,
        c: Option<&str>,
        status: Option<&str>,
    ) -> Result<Vec<PendingReply>, String> {
        let db = self.db();
        let mut st = db
            .prepare("SELECT id,conversation_id,source_client_msg_id,reply_to_server_msg_id,server_msg_id,reply_client_msg_id,content,subagent_refs_json,status,error_text,attempts,created_at,updated_at,attachment_path,attachment_name,attachment_mime,attachment_id,brain_run_id FROM pending_replies ORDER BY created_at ASC")
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map([], Self::row_reply)
            .map_err(|e| e.to_string())?;
        let mut v = Vec::new();
        for x in rows {
            let x = x.map_err(|e| e.to_string())?;
            if c.is_none_or(|z| z == x.conversation_id) && status.is_none_or(|z| z == x.status) {
                v.push(x)
            }
        }
        Ok(v)
    }
    pub fn mark_replies_ready_for_source(
        &self,
        src: &str,
        srv: &str,
    ) -> Result<Vec<PendingReply>, String> {
        self.db().execute("UPDATE pending_replies SET reply_to_server_msg_id=?2,status='ready',updated_at=?3 WHERE source_client_msg_id=?1 AND status='waiting_echo'",params![src,srv,now()]).map_err(|e|e.to_string())?;
        Ok(self
            .list_pending_replies(None, Some("ready"))?
            .into_iter()
            .filter(|r| r.source_client_msg_id == src)
            .collect())
    }
    pub fn mark_replies_local_only_for_source(
        &self,
        src: &str,
        reason: &str,
    ) -> Result<Vec<PendingReply>, String> {
        self.db().execute("UPDATE pending_replies SET status='local_only',error_text=?2,updated_at=?3 WHERE source_client_msg_id=?1 AND status IN ('waiting_echo','ready')",params![src,reason,now()]).map_err(|e|e.to_string())?;
        Ok(self
            .list_pending_replies(None, Some("local_only"))?
            .into_iter()
            .filter(|r| r.source_client_msg_id == src)
            .collect())
    }
    pub fn set_pending_reply_attachment_id(
        &self,
        id: &str,
        attachment_id: &str,
    ) -> Result<(), String> {
        self.db()
            .execute(
                "UPDATE pending_replies SET attachment_id=?2,updated_at=?3 WHERE id=?1",
                params![id, attachment_id, now()],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    pub fn update_pending_reply_status(
        &self,
        id: &str,
        status: &str,
        server: Option<&str>,
        err: Option<&str>,
        inc: bool,
    ) -> Result<Option<PendingReply>, String> {
        // 发送期间用户可能已丢弃源消息，迟到的 HTTP 结果不能重新激活 local_only。
        let changed = self
            .db()
            .execute(
                "UPDATE pending_replies SET status=?2,server_msg_id=COALESCE(?3,server_msg_id),
             error_text=?4,attempts=attempts+?5,updated_at=?6 WHERE id=?1 AND status='ready'",
                params![id, status, server, err, inc, now()],
            )
            .map_err(|e| e.to_string())?;
        if changed == 0 {
            return Ok(None);
        }
        self.get_pending_reply(id)
    }

    pub fn get_tool_idempotency(&self, key: &str) -> Result<Option<Value>, String> {
        self.db()
            .query_row(
                "SELECT response_json FROM tool_idempotency WHERE key=?1",
                [key],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| e.to_string())
            .and_then(|v| v.map(|s| decode(&s)).transpose())
    }
    pub fn put_tool_idempotency(
        &self,
        key: &str,
        run: &str,
        name: &str,
        response: &Value,
    ) -> Result<(), String> {
        self.db().execute("INSERT INTO tool_idempotency VALUES(?1,?2,?3,?4,?5) ON CONFLICT(key) DO UPDATE SET response_json=excluded.response_json",params![key,run,name,encode(response),now()]).map(|_|()).map_err(|e|e.to_string())
    }
    pub fn list_schedules(&self, c: Option<&str>) -> Result<Vec<Schedule>, String> {
        let mut v = self.list_entities::<Schedule>("schedule", None)?;
        if let Some(c) = c {
            v.retain(|x| x.conversation_id == c)
        };
        Ok(v)
    }
    pub fn upsert_schedule(&self, x: &Schedule) -> Result<(), String> {
        self.put_entity("schedule", &x.id, x)
    }
    pub fn delete_schedule(&self, id: &str) -> Result<(), String> {
        self.delete_entity("schedule", id)
    }
    pub fn list_due_schedules(&self, now_iso: &str) -> Result<Vec<Schedule>, String> {
        Ok(self
            .list_schedules(None)?
            .into_iter()
            .filter(|x| {
                if !x.enabled {
                    return false;
                }
                if let Some(exp) = x
                    .expires_at
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if crate::guardrails::rfc3339_lte(exp, now_iso) {
                        return false;
                    }
                }
                crate::guardrails::rfc3339_lte(&x.next_run_at, now_iso)
            })
            .collect())
    }

    pub fn disable_expired_schedules(&self, now_iso: &str) -> Result<usize, String> {
        let mut disabled = 0;
        for mut sched in self.list_schedules(None)? {
            if !sched.enabled {
                continue;
            }
            let expired = sched
                .expires_at
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_some_and(|exp| crate::guardrails::rfc3339_lte(exp, now_iso));
            if expired {
                sched.enabled = false;
                sched.updated_at = now_iso.to_string();
                self.upsert_schedule(&sched)?;
                disabled += 1;
            }
        }
        Ok(disabled)
    }

    pub fn list_direct_sessions(&self) -> Result<Vec<DirectSession>, String> {
        let mut v: Vec<DirectSession> = self.list_entities("direct_session", None)?;
        v.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(v)
    }
    pub fn get_direct_session(&self, id: &str) -> Result<Option<DirectSession>, String> {
        self.get_entity("direct_session", id)
    }
    pub fn upsert_direct_session(&self, s: &DirectSession) -> Result<(), String> {
        self.put_entity("direct_session", &s.id, s)
    }
    pub fn delete_direct_session(&self, id: &str) -> Result<(), String> {
        self.delete_entity("direct_session", id)?;
        let turns: Vec<DirectTurn> = self.list_entities("direct_turn", None)?;
        for t in turns {
            if t.session_id == id {
                let _ = self.delete_entity("direct_turn", &t.id);
            }
        }
        Ok(())
    }
    pub fn upsert_direct_turn(&self, t: &DirectTurn) -> Result<(), String> {
        self.put_entity("direct_turn", &t.id, t)
    }
    pub fn list_direct_turns(&self, session_id: &str) -> Result<Vec<DirectTurn>, String> {
        let mut v: Vec<DirectTurn> = self.list_entities("direct_turn", None)?;
        v.retain(|t| t.session_id == session_id);
        v.sort_by_key(|t| t.seq);
        Ok(v)
    }

    /// Per-conversation & DB size retention cleanup with hard protection for active runs,
    /// runs referenced by pending approvals, and unsynced pending_replies.
    pub fn prune_retention(
        &self,
        max_per_conv: usize,
        max_bytes: u64,
    ) -> Result<PruneStats, String> {
        let db_path = self.data_dir.join("host-runtime.db");
        let bytes_before = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);
        let pending_apprs = self.list_approvals(None, true)?;
        let protected_runs: std::collections::HashSet<String> = pending_apprs
            .into_iter()
            .filter_map(|a| a.subagent_run_id)
            .collect();

        let is_active_status = |st: &str| matches!(st, "pending" | "running" | "waiting_approval");
        let mut removed_runs = 0usize;

        // 1. Subagent runs: keep newest max_per_conv terminal runs per conversation.
        let mut all_sub = self.list_entities::<SubagentRun>("subagent_run", None)?;
        all_sub.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        let mut per_conv: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let mut drop_sub_ids = Vec::new();
        for run in &all_sub {
            if is_active_status(&run.status) || protected_runs.contains(&run.id) {
                continue;
            }
            let cnt = per_conv.entry(run.conversation_id.clone()).or_insert(0);
            *cnt += 1;
            if *cnt > max_per_conv {
                drop_sub_ids.push(run.id.clone());
            }
        }
        for id in &drop_sub_ids {
            self.delete_entity("subagent_run", id)?;
            self.db()
                .execute("DELETE FROM subagent_turns WHERE run_id=?1", [id])
                .map_err(|e| e.to_string())?;
            for t in self.list_subagent_turns(id, None, usize::MAX)? {
                let _ = self.delete_entity("subagent_turn", &t.id);
            }
            removed_runs += 1;
        }

        // 2. Brain runs: keep newest max_per_conv terminal runs per conversation.
        let mut all_brain = self.list_entities::<BrainRun>("brain_run", None)?;
        all_brain.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        let mut b_conv: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for br in &all_brain {
            if is_active_status(&br.status) {
                continue;
            }
            let cnt = b_conv.entry(br.conversation_id.clone()).or_insert(0);
            *cnt += 1;
            if *cnt > max_per_conv {
                self.delete_entity("brain_run", &br.id)?;
                self.db()
                    .execute("DELETE FROM brain_events WHERE run_id=?1", [&br.id])
                    .map_err(|e| e.to_string())?;
                removed_runs += 1;
            }
        }

        // 3. Only delete synced pending_replies older than 7 days; NEVER touch waiting_echo / ready.
        let cutoff = (chrono::Utc::now() - chrono::Duration::days(7)).to_rfc3339();
        let removed_replies = self
            .db()
            .execute(
                "DELETE FROM pending_replies WHERE status='synced' AND updated_at < ?1",
                [cutoff],
            )
            .map_err(|e| e.to_string())?;

        // 4. Size cap eviction if DB still exceeds max_bytes.
        let mut cur_bytes = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);
        if max_bytes > 0 && cur_bytes > max_bytes {
            let mut oldest: Vec<SubagentRun> = self
                .list_entities::<SubagentRun>("subagent_run", None)?
                .into_iter()
                .filter(|r| !is_active_status(&r.status) && !protected_runs.contains(&r.id))
                .collect();
            oldest.sort_by(|a, b| a.started_at.cmp(&b.started_at));
            for run in oldest.into_iter().take(25) {
                self.delete_entity("subagent_run", &run.id)?;
                let _ = self
                    .db()
                    .execute("DELETE FROM subagent_turns WHERE run_id=?1", [&run.id]);
                if let Ok(turns) = self.list_subagent_turns(&run.id, None, usize::MAX) {
                    for t in turns {
                        let _ = self.delete_entity("subagent_turn", &t.id);
                    }
                }
                removed_runs += 1;
            }
            let _ = self.db().execute_batch("PRAGMA incremental_vacuum(200);");
            cur_bytes = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);
        }

        Ok(PruneStats {
            runs: removed_runs,
            replies: removed_replies,
            bytes_before,
            bytes_after: cur_bytes,
        })
    }
}

fn put_entity_conn<T: Serialize>(
    conn: &Connection,
    kind: &str,
    id: &str,
    value: &T,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO entity_json(kind,id,payload,created_at,updated_at) VALUES(?1,?2,?3,?4,?4)
         ON CONFLICT(kind,id) DO UPDATE SET payload=excluded.payload,updated_at=excluded.updated_at",
        params![kind, id, encode(value), now()],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

fn get_entity_raw_conn(conn: &Connection, kind: &str, id: &str) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT payload FROM entity_json WHERE kind=?1 AND id=?2",
        params![kind, id],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .map_err(|e| e.to_string())
}

fn get_entity_conn<T: DeserializeOwned>(
    conn: &Connection,
    kind: &str,
    id: &str,
) -> Result<Option<T>, String> {
    get_entity_raw_conn(conn, kind, id)?
        .map(|s| decode(&s))
        .transpose()
}

fn bind_subagent_source_server_msg_id_conn(
    conn: &Connection,
    conversation_id: &str,
    client_msg_id: &str,
    server_msg_id: &str,
) -> Result<usize, String> {
    // 先在 SQL 层限定到当前 conversation_id、source_client_msg_id 且未绑定 source_server_msg_id 的记录，
    // 用 CASE WHEN json_valid(payload) 隔离其他会话/来源的损坏或无法解码的旧记录，避免堵死当前回显事务。
    let payloads = {
        let mut st = conn
            .prepare(
                "SELECT payload FROM entity_json
                 WHERE kind = 'subagent_run'
                   AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.conversation_id') END = ?1
                   AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.source_client_msg_id') END = ?2
                   AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.source_server_msg_id') END IS NULL
                 ORDER BY updated_at DESC",
            )
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map(params![conversation_id, client_msg_id], |r| {
                r.get::<_, String>(0)
            })
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| e.to_string())?);
        }
        out
    };
    let mut updated = 0usize;
    for raw in payloads {
        let mut run: SubagentRun = decode(&raw)?;
        if run.conversation_id == conversation_id
            && run.source_client_msg_id.as_deref() == Some(client_msg_id)
            && run.source_server_msg_id.is_none()
        {
            run.source_server_msg_id = Some(server_msg_id.to_string());
            put_entity_conn(conn, "subagent_run", &run.id, &run)?;
            updated += 1;
        }
    }
    Ok(updated)
}

fn list_entities_conn<T: DeserializeOwned>(
    conn: &Connection,
    kind: &str,
) -> Result<Vec<T>, String> {
    let mut st = conn
        .prepare("SELECT payload FROM entity_json WHERE kind=?1 ORDER BY updated_at DESC")
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map([kind], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in rows {
        out.push(decode(&row.map_err(|e| e.to_string())?)?);
    }
    Ok(out)
}

fn list_entities_conn_tolerant<T: DeserializeOwned>(
    conn: &Connection,
    kind: &str,
) -> Result<Vec<T>, String> {
    let mut st = conn
        .prepare("SELECT id, payload FROM entity_json WHERE kind=?1 ORDER BY updated_at DESC")
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map([kind], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in rows {
        let (id, raw) = row.map_err(|e| e.to_string())?;
        match decode::<T>(&raw) {
            Ok(v) => out.push(v),
            Err(e) => eprintln!(
                "[host-runtime] 警告：跳过损坏的 entity_json 行 (kind={kind}, id={id})：{e}"
            ),
        }
    }
    Ok(out)
}

fn delete_entity_conn(conn: &Connection, kind: &str, id: &str) -> Result<(), String> {
    conn.execute(
        "DELETE FROM entity_json WHERE kind=?1 AND id=?2",
        params![kind, id],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

fn insert_pending_reply_with_echo_check_conn(
    conn: &Connection,
    x: &mut PendingReply,
) -> Result<bool, String> {
    if x.status == "waiting_echo" && !x.source_client_msg_id.is_empty() {
        let bound: Option<String> = conn
            .query_row(
                "SELECT server_msg_id FROM processed_messages WHERE client_msg_id=?1 AND server_msg_id IS NOT NULL LIMIT 1",
                [&x.source_client_msg_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some(sid) = bound.filter(|s| !s.is_empty()) {
            x.status = "ready".into();
            if x.reply_to_server_msg_id.is_none() {
                x.reply_to_server_msg_id = Some(sid);
            }
        }
    }
    let n = conn
        .execute(
            "INSERT OR IGNORE INTO pending_replies(id,conversation_id,source_client_msg_id,reply_to_server_msg_id,server_msg_id,reply_client_msg_id,content,subagent_refs_json,status,error_text,attempts,created_at,updated_at,attachment_path,attachment_name,attachment_mime,attachment_id,brain_run_id) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?12,?13,?14,?15,?16,?17)",
            params![
                x.id,
                x.conversation_id,
                x.source_client_msg_id,
                x.reply_to_server_msg_id,
                x.server_msg_id,
                x.reply_client_msg_id,
                x.content,
                encode(&x.subagent_refs),
                x.status,
                x.error_text,
                x.attempts,
                x.created_at,
                x.attachment_path,
                x.attachment_name,
                x.attachment_mime,
                x.attachment_id,
                x.brain_run_id
            ],
        )
        .map_err(|e| e.to_string())?;
    Ok(n > 0)
}

const CONFIG_VERSION_KV_KEY: &str = "config_version";
const SUPERVISOR_CONFIG_KV_KEY: &str = "supervisor_config";
const SUPERVISOR_CONFIG_VERSION_KV_KEY: &str = "supervisor_config_version";

fn read_supervisor_config_conn(conn: &Connection) -> Result<SupervisorLocalConfig, String> {
    let (raw_cfg, raw_ver): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT
                (SELECT value FROM kv_meta WHERE key = ?1),
                (SELECT value FROM kv_meta WHERE key = ?2)",
            params![SUPERVISOR_CONFIG_KV_KEY, SUPERVISOR_CONFIG_VERSION_KV_KEY],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| e.to_string())?;
    let mut cfg: SupervisorLocalConfig =
        raw_cfg.map(|v| decode(&v)).transpose()?.unwrap_or_default();
    let ver = raw_ver
        .as_deref()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(cfg.config_version);
    cfg.config_version = ver;
    Ok(cfg)
}

fn write_supervisor_config_conn(
    conn: &Connection,
    value: &SupervisorLocalConfig,
    next_version: u64,
) -> Result<SupervisorLocalConfig, String> {
    let mut stored = value.clone();
    stored.config_version = next_version;
    let encoded = encode(&stored);
    conn.execute(
        "INSERT INTO kv_meta(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![SUPERVISOR_CONFIG_KV_KEY, encoded],
    )
    .map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO kv_meta(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![SUPERVISOR_CONFIG_VERSION_KV_KEY, next_version.to_string()],
    )
    .map_err(|e| e.to_string())?;
    Ok(stored)
}

fn read_config_version_conn(conn: &Connection) -> Result<u64, String> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM kv_meta WHERE key=?1",
            [CONFIG_VERSION_KV_KEY],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    Ok(raw
        .as_deref()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(1))
}

fn bump_config_version_conn(conn: &Connection) -> Result<u64, String> {
    let next = read_config_version_conn(conn)?.saturating_add(1);
    conn.execute(
        "INSERT INTO kv_meta(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![CONFIG_VERSION_KV_KEY, next.to_string()],
    )
    .map_err(|e| e.to_string())?;
    Ok(next)
}

fn upsert_model_profile_conn(conn: &Connection, p: &ModelProfile) -> Result<(), String> {
    let name = p.name.trim();
    if name.is_empty() {
        return Err("模型档位名称不能为空".into());
    }
    let agent_id = p.agent_id.trim();
    if agent_id.is_empty() {
        return Err("模型档位必须绑定一个本机 Agent".into());
    }
    if get_entity_conn::<LocalAgent>(conn, "agent", agent_id)?.is_none() {
        return Err(format!("指定的本机 Agent 不存在：{agent_id}"));
    }
    let existing: Vec<ModelProfile> = list_entities_conn(conn, "model_profile")?;
    if existing
        .iter()
        .any(|x| x.id != p.id && x.name.trim().eq_ignore_ascii_case(name))
    {
        return Err(format!("已存在同名模型档位：{name}"));
    }
    let mut normalized = p.clone();
    normalized.name = name.to_string();
    normalized.description = p.description.trim().to_string();
    normalized.agent_id = agent_id.to_string();
    normalized.model = p.model.trim().to_string();
    normalized.thinking_level = p.thinking_level.trim().to_string();
    put_entity_conn(conn, "model_profile", &normalized.id, &normalized)
}

fn cancel_pending_approvals_for_run_conn(
    conn: &Connection,
    run_id: &str,
    decided_at: &str,
) -> Result<Vec<ApprovalRequest>, String> {
    let mut cancelled = Vec::new();
    for mut appr in list_entities_conn::<ApprovalRequest>(conn, "approval")? {
        if appr.subagent_run_id.as_deref() == Some(run_id) && appr.status == "pending" {
            appr.status = "cancelled".into();
            appr.decided_by = Some("system".into());
            appr.decided_at = Some(decided_at.to_string());
            put_entity_conn(conn, "approval", &appr.id, &appr)?;
            cancelled.push(appr);
        }
    }
    Ok(cancelled)
}

pub fn agent_effective_supports_mcp(agent: &LocalAgent) -> bool {
    let is_pi = agent.preset.eq_ignore_ascii_case("pi")
        || agent.cmd.to_ascii_lowercase().contains("--mode rpc");
    agent.supports_mcp && !is_pi
}

pub fn resolve_identity_profiles_pure(
    ident: &SubagentIdentity,
    profiles_by_id: &HashMap<String, ModelProfile>,
    agents_by_id: &HashMap<String, LocalAgent>,
) -> Vec<ResolvedIdentityProfile> {
    if !ident.profiles.is_empty() {
        return ident
            .profiles
            .iter()
            .enumerate()
            .map(
                |(idx, binding)| match profiles_by_id.get(&binding.profile_id) {
                    Some(prof) => match agents_by_id.get(&prof.agent_id) {
                        Some(ag) => ResolvedIdentityProfile {
                            order: idx + 1,
                            profile_id: prof.id.clone(),
                            profile_name: prof.name.clone(),
                            description: prof.description.clone(),
                            agent_id: prof.agent_id.clone(),
                            agent_name: Some(ag.name.clone()),
                            agent_preset: Some(ag.preset.clone()),
                            supports_mcp: agent_effective_supports_mcp(ag),
                            model: if prof.model.trim().is_empty() {
                                ag.default_model.clone().unwrap_or_default()
                            } else {
                                prof.model.clone()
                            },
                            thinking_level: prof.thinking_level.clone(),
                            preference: binding.preference.clone(),
                            missing_profile: false,
                            missing_agent: false,
                        },
                        None => ResolvedIdentityProfile {
                            order: idx + 1,
                            profile_id: prof.id.clone(),
                            profile_name: prof.name.clone(),
                            description: prof.description.clone(),
                            agent_id: prof.agent_id.clone(),
                            agent_name: None,
                            agent_preset: None,
                            supports_mcp: false,
                            model: prof.model.clone(),
                            thinking_level: prof.thinking_level.clone(),
                            preference: binding.preference.clone(),
                            missing_profile: false,
                            missing_agent: true,
                        },
                    },
                    None => ResolvedIdentityProfile {
                        order: idx + 1,
                        profile_id: binding.profile_id.clone(),
                        profile_name: format!("（已删除档位 {}）", binding.profile_id),
                        description: String::new(),
                        agent_id: String::new(),
                        agent_name: None,
                        agent_preset: None,
                        supports_mcp: false,
                        model: String::new(),
                        thinking_level: String::new(),
                        preference: binding.preference.clone(),
                        missing_profile: true,
                        missing_agent: true,
                    },
                },
            )
            .collect();
    }
    // 兼容未迁移的旧版单值身份（例如迁移时宿主尚无任何 LocalAgent）
    if let Some(ref aid) = ident.agent_id.as_ref().filter(|s| !s.trim().is_empty()) {
        let ag = agents_by_id.get(aid.as_str());
        return vec![ResolvedIdentityProfile {
            order: 1,
            profile_id: String::new(),
            profile_name: ag
                .map(|a| a.name.clone())
                .unwrap_or_else(|| "默认配置".into()),
            description: String::new(),
            agent_id: (*aid).clone(),
            agent_name: ag.map(|a| a.name.clone()),
            agent_preset: ag.map(|a| a.preset.clone()),
            supports_mcp: ag.is_some_and(agent_effective_supports_mcp),
            model: if ident.model.trim().is_empty() {
                ag.and_then(|a| a.default_model.clone()).unwrap_or_default()
            } else {
                ident.model.clone()
            },
            thinking_level: ident.thinking_level.clone(),
            preference: String::new(),
            missing_profile: true,
            missing_agent: ag.is_none(),
        }];
    }
    Vec::new()
}

fn unique_profile_name(base: &str, used_lower: &mut HashSet<String>) -> String {
    let trimmed = base.trim();
    let candidate = if trimmed.is_empty() {
        "默认档位".to_string()
    } else {
        trimmed.to_string()
    };
    if used_lower.insert(candidate.to_ascii_lowercase()) {
        return candidate;
    }
    for n in 2..=10000 {
        let next = format!("{candidate} #{n}");
        if used_lower.insert(next.to_ascii_lowercase()) {
            return next;
        }
    }
    let fallback = format!("{candidate}-{}", Uuid::new_v4());
    used_lower.insert(fallback.to_ascii_lowercase());
    fallback
}

/// 单事务幂等迁移（schema v2）：将旧版 `SubagentIdentity` 的单值 `(agent_id, model, thinking_level)`
/// 按三元组去重抽取为可复用 `ModelProfile` 并回填 `profiles`。
fn migrate_v2_model_profiles(conn: &Connection) -> Result<(), String> {
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let agents: Vec<LocalAgent> = list_entities_conn_tolerant(&tx, "agent")?;
    let agents_by_id: HashMap<String, LocalAgent> =
        agents.iter().map(|a| (a.id.clone(), a.clone())).collect();
    let fallback_agent_id = agents.first().map(|a| a.id.clone());

    let existing_profiles: Vec<ModelProfile> = list_entities_conn_tolerant(&tx, "model_profile")?;
    let mut used_names: HashSet<String> = existing_profiles
        .iter()
        .map(|p| p.name.trim().to_ascii_lowercase())
        .collect();
    let mut dedup: HashMap<(String, String, String), String> = existing_profiles
        .iter()
        .map(|p| {
            (
                (
                    p.agent_id.trim().to_string(),
                    p.model.trim().to_string(),
                    p.thinking_level.trim().to_ascii_lowercase(),
                ),
                p.id.clone(),
            )
        })
        .collect();

    let identities: Vec<SubagentIdentity> = list_entities_conn_tolerant(&tx, "identity")?;
    let ts = now();
    let mut created_profiles = 0usize;
    let mut migrated_identities = 0usize;

    for mut ident in identities {
        if !ident.profiles.is_empty() {
            continue;
        }
        let Some(aid) = ident
            .agent_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| fallback_agent_id.clone())
        else {
            // 既没有旧 agent_id，宿主也尚无任何 LocalAgent：跳过不强行造空档位。
            continue;
        };
        let model = ident.model.trim().to_string();
        let thinking = ident.thinking_level.trim().to_string();
        let key = (aid.clone(), model.clone(), thinking.to_ascii_lowercase());
        let profile_id = if let Some(existing_id) = dedup.get(&key) {
            existing_id.clone()
        } else {
            let agent_label = agents_by_id
                .get(&aid)
                .map(|a| a.name.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    format!(
                        "已删除 Agent ({})",
                        &aid.chars().take(8).collect::<String>()
                    )
                });
            let mut parts = vec![agent_label];
            if !model.is_empty() {
                parts.push(model.clone());
            }
            if !thinking.is_empty() {
                parts.push(thinking.clone());
            }
            let base_name = parts.join(" · ");
            let name = unique_profile_name(&base_name, &mut used_names);
            let pid = format!("prof-{}", Uuid::new_v4());
            let prof = ModelProfile {
                id: pid.clone(),
                name,
                description: String::new(),
                agent_id: aid.clone(),
                model: model.clone(),
                thinking_level: thinking.clone(),
                created_at: ts.clone(),
                updated_at: ts.clone(),
            };
            put_entity_conn(&tx, "model_profile", &prof.id, &prof)?;
            dedup.insert(key, pid.clone());
            created_profiles += 1;
            pid
        };
        ident.agent_id = Some(aid);
        ident.model = model;
        ident.thinking_level = thinking;
        ident.profiles = vec![IdentityProfileBinding {
            profile_id,
            preference: String::new(),
        }];
        ident.updated_at = ts.clone();
        put_entity_conn(&tx, "identity", &ident.id, &ident)?;
        migrated_identities += 1;
    }

    tx.execute(
        "INSERT OR IGNORE INTO schema_migrations(version, applied_at) VALUES (2, ?1)",
        [ts],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    if created_profiles > 0 || migrated_identities > 0 {
        eprintln!(
            "[host-runtime] schema v2 迁移完成：抽取模型档位 {created_profiles} 个，更新子代理 {migrated_identities} 个。"
        );
    }
    Ok(())
}

/// 单事务幂等迁移（schema v3）：将历史低于最低间隔（60s）的 `interval` 定时任务
/// 升级为 `MIN_SCHEDULE_INTERVAL_SECS`（60s），使持久化周期、界面展示与实际执行保持一致。
fn migrate_v3_schedule_min_interval(conn: &Connection) -> Result<(), String> {
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let schedules: Vec<Schedule> = list_entities_conn_tolerant(&tx, "schedule")?;
    let min_secs = crate::guardrails::MIN_SCHEDULE_INTERVAL_SECS;
    let ts = now();
    let mut migrated = 0usize;

    for mut sched in schedules {
        if sched.schedule_kind == "interval"
            && sched.interval_secs.is_none_or(|secs| secs < min_secs)
        {
            sched.interval_secs = Some(min_secs);
            sched.updated_at = ts.clone();
            put_entity_conn(&tx, "schedule", &sched.id, &sched)?;
            migrated += 1;
        }
    }

    tx.execute(
        "INSERT OR IGNORE INTO schema_migrations(version, applied_at) VALUES (3, ?1)",
        [ts],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    if migrated > 0 {
        eprintln!(
            "[host-runtime] schema v3 迁移完成：已将 {migrated} 个低于 {min_secs}s 的定时任务周期提升至 {min_secs}s。"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "chat-host-store-test-{}-{}",
            tag,
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn exclusive_lock_rejects_second_open() {
        let dir = temp_dir("lock");
        let s1 = HostStore::open(&dir).expect("first open succeeds");
        assert!(HostStore::open(&dir).is_err(), "second open must fail lock");
        drop(s1);
        assert!(HostStore::open(&dir).is_ok(), "reopen after drop succeeds");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn projects_scan_roots_replies_approvals_and_prune() {
        let dir = temp_dir("crud");
        let store = HostStore::open(&dir).unwrap();
        let ts = now();

        store
            .upsert_scan_root(&ScanRoot {
                id: "sr1".into(),
                path: dir.to_string_lossy().into_owned(),
                label: "root".into(),
                created_at: ts.clone(),
            })
            .unwrap();
        assert_eq!(store.list_scan_roots().unwrap().len(), 1);

        store
            .upsert_project(&Project {
                id: "p1".into(),
                name: "chat".into(),
                path: dir.to_string_lossy().into_owned(),
                description: "main".into(),
                is_favorite: true,
                created_at: ts.clone(),
                updated_at: ts.clone(),
            })
            .unwrap();
        assert_eq!(store.list_projects().unwrap().len(), 1);
        assert_eq!(store.get_project("p1").unwrap().unwrap().name, "chat");

        // Echo-driven pending_replies transitions
        store
            .insert_pending_reply(&PendingReply {
                id: "pr1".into(),
                conversation_id: "c1".into(),
                source_client_msg_id: "cm-user-1".into(),
                reply_to_server_msg_id: None,
                server_msg_id: None,
                reply_client_msg_id: "cm-reply-1".into(),
                content: "hello".into(),
                subagent_refs: json!([]),
                status: "waiting_echo".into(),
                error_text: None,
                attempts: 0,
                created_at: ts.clone(),
                updated_at: ts.clone(),
                ..Default::default()
            })
            .unwrap();
        let ready = store
            .mark_replies_ready_for_source("cm-user-1", "srv-user-1")
            .unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(
            ready[0].reply_to_server_msg_id.as_deref(),
            Some("srv-user-1")
        );

        // Atomic approval resolution (first writer wins)
        store
            .upsert_approval(&ApprovalRequest {
                id: "ap1".into(),
                server_approval_id: Some("sap1".into()),
                sync_uncertain: false,
                conversation_id: "c1".into(),
                subagent_run_id: Some("run-protected".into()),
                identity_id: None,
                identity_name: "Reviewer".into(),
                project_name: "chat".into(),
                cwd: ".".into(),
                tool_kind: "execute".into(),
                tool_title: "test".into(),
                normalized_cmd: "cargo test".into(),
                command_preview: "cargo test".into(),
                status: "pending".into(),
                decided_by: None,
                expires_at: None,
                created_at: ts.clone(),
                decided_at: None,
            })
            .unwrap();
        let first = store
            .resolve_approval_if_pending("sap1", "allow_once", Some("Alice"))
            .unwrap();
        assert!(first.is_some());
        let second = store
            .resolve_approval_if_pending("ap1", "reject_once", Some("Bob"))
            .unwrap();
        assert!(second.is_none());

        // Tool idempotency
        store
            .put_tool_idempotency("k1", "br1", "dispatch_subagent", &json!({"run_id": "r1"}))
            .unwrap();
        assert_eq!(
            store.get_tool_idempotency("k1").unwrap().unwrap()["run_id"],
            "r1"
        );

        // Prune hard-protects active runs & unsynced replies
        for i in 0..4 {
            let mut run = SubagentRun {
                id: format!("r{i}"),
                conversation_id: "c1".into(),
                brain_run_id: None,
                source_client_msg_id: None,
                source_server_msg_id: None,
                identity_id: None,
                identity_name: "Rev".into(),
                profile_id: None,
                profile_name: String::new(),
                agent_id: None,
                agent_name: "Codex".into(),
                preset: "codex".into(),
                project_name: "chat".into(),
                cwd: ".".into(),
                mode: "read".into(),
                use_worktree: false,
                worktree_path: None,
                worktree_branch: None,
                baseline_commit: None,
                baseline_dirty_files: vec![],
                title: format!("t{i}"),
                prompt: "p".into(),
                model: "m".into(),
                thinking_requested: "max".into(),
                thinking_actual: "max".into(),
                status: if i == 0 {
                    "running".into()
                } else {
                    "completed".into()
                },
                acp_session_key: None,
                summary: None,
                error_text: None,
                diff: Value::Null,
                elapsed_ms: None,
                attempts: vec![],
                started_at: format!("2026-12-05T10:00:0{i}Z"),
                finished_at: None,
                updated_at: ts.clone(),
                status_rev: 0,
            };
            if i == 0 {
                run.started_at = "2026-12-05T09:00:00Z".into();
            }
            store.upsert_subagent_run(&run).unwrap();
        }
        let stats = store.prune_retention(1, 0).unwrap();
        assert_eq!(stats.runs, 2);
        assert!(
            store.get_subagent_run("r0").unwrap().is_some(),
            "active run protected"
        );
        assert!(
            store.get_subagent_run("r3").unwrap().is_some(),
            "newest terminal kept"
        );
        assert_eq!(
            store.list_pending_replies(Some("c1"), None).unwrap().len(),
            1
        );

        store
            .upsert_subagent_turn(&SubagentTurn {
                id: "t-stream".into(),
                session_id: "r0".into(),
                seq: 1,
                role: "agent_text".into(),
                status: "streaming".into(),
                payload: json!({"text": "partial"}),
                created_at: ts.clone(),
                updated_at: ts.clone(),
            })
            .unwrap();
        store
            .upsert_subagent_turn(&SubagentTurn {
                id: "t-perm".into(),
                session_id: "r0".into(),
                seq: 2,
                role: "permission".into(),
                status: "pending".into(),
                payload: json!({}),
                created_at: ts.clone(),
                updated_at: ts.clone(),
            })
            .unwrap();
        let (sub_rec, brain_rec) = store.recover_stale_runs("2026-12-05T11:00:00Z").unwrap();
        assert_eq!(sub_rec, 1);
        assert_eq!(brain_rec, 0);
        let r0 = store.get_subagent_run("r0").unwrap().unwrap();
        assert_eq!(r0.status, "failed");
        assert!(r0.finished_at.is_some());
        let r0_turns = store.list_subagent_turns("r0", None, 10).unwrap();
        assert_eq!(r0_turns[0].status, "failed");
        assert_eq!(r0_turns[1].status, "cancelled");

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_entity_json_deserializes_with_missing_fields() {
        let identity: SubagentIdentity = serde_json::from_value(json!({
            "id": "id-legacy",
            "name": "旧版身份",
            "mode": "read_only"
        }))
        .expect("legacy SubagentIdentity without builtin_tools should deserialize");
        assert_eq!(identity.id, "id-legacy");
        assert!(identity.builtin_tools.is_empty());
        assert!(identity.custom_mcp_servers.is_empty());

        let direct: DirectSession = serde_json::from_value(json!({
            "id": "ds-legacy",
            "agent_id": "ag-1",
            "cwd": "/tmp",
            "title": "旧会话"
        }))
        .expect("legacy DirectSession without diff should deserialize");
        assert_eq!(direct.id, "ds-legacy");
        assert!(direct.diff.is_null());
        assert!(!direct.running);
    }

    #[test]
    fn v2_migration_deduplicates_handles_none_dangling_corrupt_and_is_idempotent() {
        let dir = temp_dir("mig-v2");
        {
            let conn = Connection::open(dir.join("host-runtime.db")).unwrap();
            conn.execute_batch(SCHEMA).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations(version, applied_at) VALUES (1, '2026-12-01T00:00:00Z')",
                [],
            )
            .unwrap();
            let ag = LocalAgent {
                id: "ag-1".into(),
                preset: "codex".into(),
                name: "Codex".into(),
                cmd: "codex-acp".into(),
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            };
            put_entity_conn(&conn, "agent", &ag.id, &ag).unwrap();
            for (id, name, aid, model, think) in [
                ("id-1", "Coder", Some("ag-1"), "gpt-6.2", "high"),
                ("id-2", "Reviewer", Some("ag-1"), "gpt-6.2", "high"),
                ("id-3", "NoAgent", None, "", "medium"),
                ("id-4", "Dangling", Some("ag-deleted"), "claude-4", "max"),
            ] {
                let row = json!({
                    "id": id,
                    "name": name,
                    "description": "",
                    "agent_id": aid,
                    "model": model,
                    "thinking_level": think,
                    "permission_policy": "auto_read",
                    "mode": "read",
                    "use_worktree": false,
                    "system_prompt": "",
                    "builtin_tools": ["report_progress"],
                    "custom_mcp_servers": [],
                    "created_at": "2026-12-01T00:00:00Z",
                    "updated_at": "2026-12-01T00:00:00Z"
                });
                conn.execute(
                    "INSERT INTO entity_json(kind,id,payload,created_at,updated_at) VALUES('identity',?1,?2,'2026-12-01','2026-12-01')",
                    params![id, row.to_string()],
                )
                .unwrap();
            }
            // 插入一条损坏 JSON 行：迁移必须跳过而不是让 open 失败
            conn.execute(
                "INSERT INTO entity_json(kind,id,payload,created_at,updated_at) VALUES('identity','id-bad','{broken','2026-12-01','2026-12-01')",
                [],
            )
            .unwrap();
        }

        let store = HostStore::open(&dir).expect("open must succeed despite corrupt row");
        // 清理损坏行后核验实体
        store.delete_entity("identity", "id-bad").unwrap();
        let profiles = store.list_model_profiles().unwrap();
        // (ag-1, gpt-6.2, high) 被 id-1 和 id-2 去重共用；(ag-1, "", medium) 给 id-3；(ag-deleted, claude-4, max) 给 id-4
        assert_eq!(profiles.len(), 3);
        let id1 = store.get_identity("id-1").unwrap().unwrap();
        let id2 = store.get_identity("id-2").unwrap().unwrap();
        let id3 = store.get_identity("id-3").unwrap().unwrap();
        let id4 = store.get_identity("id-4").unwrap().unwrap();
        assert_eq!(id1.profiles.len(), 1);
        assert_eq!(id1.profiles[0].profile_id, id2.profiles[0].profile_id);
        assert_eq!(id3.profiles.len(), 1);
        assert_eq!(id3.agent_id.as_deref(), Some("ag-1"));
        assert_eq!(id4.profiles.len(), 1);
        drop(store);

        // 重开必须幂等，档位数量不变
        let store2 = HostStore::open(&dir).unwrap();
        assert_eq!(store2.list_model_profiles().unwrap().len(), 3);
        drop(store2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_profile_identity_integrity_version_and_atomic_seq() {
        let dir = temp_dir("integrity");
        let store = HostStore::open(&dir).unwrap();
        let v0 = store.config_version();
        store
            .upsert_agent(&LocalAgent {
                id: "ag-1".into(),
                preset: "codex".into(),
                name: "Codex".into(),
                cmd: "codex-acp".into(),
                supports_mcp: true,
                supports_supervisor: true,
                ..Default::default()
            })
            .unwrap();
        assert!(store.config_version() > v0);

        // 缺少或不存在的 agent 拒绝
        assert!(store
            .upsert_model_profile(&ModelProfile {
                id: "p-bad".into(),
                name: "Bad".into(),
                agent_id: "ag-missing".into(),
                ..Default::default()
            })
            .is_err());

        store
            .upsert_model_profile(&ModelProfile {
                id: "p-1".into(),
                name: "Codex 深度".into(),
                agent_id: "ag-1".into(),
                model: "gpt-6.2".into(),
                thinking_level: "max".into(),
                ..Default::default()
            })
            .unwrap();
        // 大小写不敏感重名拒绝
        assert!(store
            .upsert_model_profile(&ModelProfile {
                id: "p-dup".into(),
                name: "codex 深度".into(),
                agent_id: "ag-1".into(),
                ..Default::default()
            })
            .is_err());

        // 删除被档位引用的 Agent 被阻断
        let err_ag = store.delete_agent("ag-1").unwrap_err();
        assert!(err_ag.contains("Codex 深度"));

        // 空绑定与重复绑定拒绝
        assert!(store
            .upsert_identity(&SubagentIdentity {
                id: "id-empty".into(),
                name: "Empty".into(),
                profiles: vec![],
                ..Default::default()
            })
            .is_err());
        assert!(store
            .upsert_identity(&SubagentIdentity {
                id: "id-dup".into(),
                name: "Dup".into(),
                profiles: vec![
                    IdentityProfileBinding {
                        profile_id: "p-1".into(),
                        preference: "".into()
                    },
                    IdentityProfileBinding {
                        profile_id: "p-1".into(),
                        preference: "again".into()
                    },
                ],
                ..Default::default()
            })
            .is_err());

        store
            .upsert_identity(&SubagentIdentity {
                id: "id-dev".into(),
                name: "开发".into(),
                mode: "write".into(),
                permission_policy: "auto_read".into(),
                profiles: vec![IdentityProfileBinding {
                    profile_id: "p-1".into(),
                    preference: "负责后端开发".into(),
                }],
                ..Default::default()
            })
            .unwrap();
        // 镜像主档到旧单值列
        let saved = store.get_identity("id-dev").unwrap().unwrap();
        assert_eq!(saved.agent_id.as_deref(), Some("ag-1"));
        assert_eq!(saved.model, "gpt-6.2");
        assert_eq!(saved.thinking_level, "max");

        // 同名身份拒绝
        assert!(store
            .upsert_identity(&SubagentIdentity {
                id: "id-dev-2".into(),
                name: "开发".into(),
                profiles: vec![IdentityProfileBinding {
                    profile_id: "p-1".into(),
                    preference: "".into(),
                }],
                ..Default::default()
            })
            .is_err());

        // 删除被身份引用的档位被阻断
        let err_prof = store.delete_model_profile("p-1").unwrap_err();
        assert!(err_prof.contains("开发"));

        // config_version 过期追踪
        let seen = store.config_version();
        store.record_identities_seen("conv-1", seen);
        assert!(!store.identities_stale_for("conv-1"));
        store.bump_config_version();
        assert!(store.identities_stale_for("conv-1"));
        assert!(!store.identities_stale_for("conv-never-seen"));

        // 原子递增 subagent_turn_seq
        let s1 = store.next_subagent_turn_seq("run-seq").unwrap();
        let s2 = store.next_subagent_turn_seq("run-seq").unwrap();
        assert_eq!((s1, s2), (1, 2));

        // 清理 run 残留审批 + recover_stale_runs 收口进行中 attempt
        store
            .upsert_approval(&ApprovalRequest {
                id: "ap-1".into(),
                conversation_id: "conv-1".into(),
                subagent_run_id: Some("run-stale".into()),
                status: "pending".into(),
                ..Default::default()
            })
            .unwrap();
        let cancelled = store
            .cancel_pending_approvals_for_run("run-stale", "2026-12-07T00:00:00Z")
            .unwrap();
        assert_eq!(cancelled.len(), 1);
        assert_eq!(
            store.get_approval("ap-1").unwrap().unwrap().status,
            "cancelled"
        );

        store
            .upsert_subagent_run(&SubagentRun {
                id: "run-stale".into(),
                conversation_id: "conv-1".into(),
                status: "running".into(),
                attempts: vec![SubagentAttempt {
                    attempt_index: 1,
                    profile_name: "Codex 深度".into(),
                    status: "running".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        // 未手动取消的 pending 审批必须由 recover_stale_runs 在同事务内自动收口
        store
            .upsert_approval(&ApprovalRequest {
                id: "ap-stale-auto".into(),
                conversation_id: "conv-1".into(),
                subagent_run_id: Some("run-stale".into()),
                status: "pending".into(),
                ..Default::default()
            })
            .unwrap();
        store.recover_stale_runs("2026-12-07T00:01:00Z").unwrap();
        let recovered = store.get_subagent_run("run-stale").unwrap().unwrap();
        assert_eq!(recovered.attempts[0].status, "failed");
        assert!(recovered.attempts[0].finished_at.is_some());
        assert_eq!(
            store.get_approval("ap-stale-auto").unwrap().unwrap().status,
            "cancelled"
        );

        // resume_waiting_approval_run 原子条件恢复：仅匹配 waiting_approval 且 attempt_index 一致时生效
        store
            .upsert_subagent_run(&SubagentRun {
                id: "run-wait".into(),
                conversation_id: "conv-1".into(),
                status: "waiting_approval".into(),
                attempts: vec![SubagentAttempt {
                    attempt_index: 2,
                    profile_name: "备档".into(),
                    status: "running".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        assert!(store
            .resume_waiting_approval_run("run-wait", 1, "2026-12-07T00:02:00Z")
            .unwrap()
            .is_none());
        assert_eq!(
            store.get_subagent_run("run-wait").unwrap().unwrap().status,
            "waiting_approval"
        );
        let resumed = store
            .resume_waiting_approval_run("run-wait", 2, "2026-12-07T00:02:01Z")
            .unwrap()
            .expect("matching attempt should resume");
        assert_eq!(resumed.status, "running");
        assert_eq!(resumed.status_rev, 2);
        // 即使主循环持有旧快照（status_rev 仍为 1 且 updated_at 相同或更旧），
        // upsert_subagent_run_monotone 仍严格递增 status_rev 至 3 并推进 updated_at（至少 +1ns）
        let mut stale_snapshot = resumed.clone();
        stale_snapshot.status = "completed".into();
        stale_snapshot.status_rev = 1;
        stale_snapshot.updated_at = "2026-12-07T00:02:01Z".into();
        store
            .upsert_subagent_run_monotone(&mut stale_snapshot)
            .unwrap();
        assert_eq!(stale_snapshot.status_rev, 3);
        let resumed_ts = chrono::DateTime::parse_from_rfc3339(&resumed.updated_at).unwrap();
        let completed_ts =
            chrono::DateTime::parse_from_rfc3339(&stale_snapshot.updated_at).unwrap();
        assert!(
            completed_ts > resumed_ts,
            "updated_at must advance strictly even on same-instant write: {} vs {}",
            stale_snapshot.updated_at,
            resumed.updated_at
        );
        assert_eq!(
            store
                .get_subagent_run("run-wait")
                .unwrap()
                .unwrap()
                .status_rev,
            3
        );
        assert!(store
            .resume_waiting_approval_run("run-wait", 2, "2026-12-07T00:02:02Z")
            .unwrap()
            .is_none());

        // bind_subagent_source_server_msg_id 仅原子更新 source_server_msg_id，
        // 绝不修改已完成任务的 status / summary / finished_at / updated_at / attempts / status_rev
        let mut completed_run = SubagentRun {
            id: "run-bind-done".into(),
            conversation_id: "conv-bind".into(),
            source_client_msg_id: Some("cm-bind-1".into()),
            source_server_msg_id: None,
            status: "completed".into(),
            summary: Some("final output".into()),
            finished_at: Some("2026-12-07T00:03:00Z".into()),
            updated_at: "2026-12-07T00:03:00Z".into(),
            ..Default::default()
        };
        store
            .upsert_subagent_run_monotone(&mut completed_run)
            .unwrap();
        let rev_before = completed_run.status_rev;
        let updated_before = completed_run.updated_at.clone();
        let mut other_conv_run = SubagentRun {
            id: "run-bind-other-conv".into(),
            conversation_id: "conv-other".into(),
            source_client_msg_id: Some("cm-bind-1".into()),
            source_server_msg_id: None,
            status: "completed".into(),
            updated_at: "2026-12-07T00:03:00Z".into(),
            ..Default::default()
        };
        store
            .upsert_subagent_run_monotone(&mut other_conv_run)
            .unwrap();
        let bound_count = store
            .bind_subagent_source_server_msg_id("conv-bind", "cm-bind-1", "srv-bind-1")
            .unwrap();
        assert_eq!(bound_count, 1);
        let after_bind = store.get_subagent_run("run-bind-done").unwrap().unwrap();
        assert_eq!(
            after_bind.source_server_msg_id.as_deref(),
            Some("srv-bind-1")
        );
        assert_eq!(after_bind.status, "completed");
        assert_eq!(after_bind.summary.as_deref(), Some("final output"));
        assert_eq!(
            after_bind.finished_at.as_deref(),
            Some("2026-12-07T00:03:00Z")
        );
        assert_eq!(after_bind.updated_at, updated_before);
        assert_eq!(after_bind.status_rev, rev_before);
        // 不同会话的同名 client_msg_id 不得误绑定
        assert!(store
            .get_subagent_run("run-bind-other-conv")
            .unwrap()
            .unwrap()
            .source_server_msg_id
            .is_none());
        // 幂等：已绑定后再次调用不会覆盖或改动
        let bound_again = store
            .bind_subagent_source_server_msg_id("conv-bind", "cm-bind-1", "srv-bind-other")
            .unwrap();
        assert_eq!(bound_again, 0);
        assert_eq!(
            store
                .get_subagent_run("run-bind-done")
                .unwrap()
                .unwrap()
                .source_server_msg_id
                .as_deref(),
            Some("srv-bind-1")
        );

        // 相反顺序（先读 -> ACK 绑定 -> 再收尾整行写入）：同一来源身份下在写事务内保留已绑定的 source_server_msg_id
        let mut running_for_finalize = SubagentRun {
            id: "run-read-bind-finalize".into(),
            conversation_id: "conv-rbf".into(),
            source_client_msg_id: Some("cm-rbf-1".into()),
            source_server_msg_id: None,
            status: "running".into(),
            updated_at: "2026-12-07T00:04:00Z".into(),
            ..Default::default()
        };
        store
            .upsert_subagent_run_monotone(&mut running_for_finalize)
            .unwrap();
        // 1. 先读（模拟收尾前持有未绑定的旧对象）
        let mut stale_finalizing = store
            .get_subagent_run("run-read-bind-finalize")
            .unwrap()
            .unwrap();
        assert!(stale_finalizing.source_server_msg_id.is_none());
        // 2. 并发 ACK 补齐来源 ID
        assert_eq!(
            store
                .bind_subagent_source_server_msg_id("conv-rbf", "cm-rbf-1", "srv-rbf-1")
                .unwrap(),
            1
        );
        // 3. 再收尾写入（旧对象 source_server_msg_id 仍为 None）
        stale_finalizing.status = "completed".into();
        stale_finalizing.summary = Some("done after bind".into());
        stale_finalizing.finished_at = Some("2026-12-07T00:04:05Z".into());
        stale_finalizing.updated_at = "2026-12-07T00:04:05Z".into();
        store
            .upsert_subagent_run_monotone(&mut stale_finalizing)
            .unwrap();
        // 内存对象与持久化记录都必须保留已绑定的 source_server_msg_id
        assert_eq!(
            stale_finalizing.source_server_msg_id.as_deref(),
            Some("srv-rbf-1")
        );
        let persisted_rbf = store
            .get_subagent_run("run-read-bind-finalize")
            .unwrap()
            .unwrap();
        assert_eq!(persisted_rbf.status, "completed");
        assert_eq!(persisted_rbf.summary.as_deref(), Some("done after bind"));
        assert_eq!(
            persisted_rbf.source_server_msg_id.as_deref(),
            Some("srv-rbf-1")
        );
        assert_eq!(persisted_rbf.status_rev, 2);

        // 不同来源身份（不同 source_client_msg_id 或不同 conversation_id）不得误继承旧的 source_server_msg_id
        let mut diff_cmid = persisted_rbf.clone();
        diff_cmid.source_client_msg_id = Some("cm-rbf-other".into());
        diff_cmid.source_server_msg_id = None;
        diff_cmid.updated_at = "2026-12-07T00:04:10Z".into();
        store.upsert_subagent_run_monotone(&mut diff_cmid).unwrap();
        assert!(diff_cmid.source_server_msg_id.is_none());
        assert!(store
            .get_subagent_run("run-read-bind-finalize")
            .unwrap()
            .unwrap()
            .source_server_msg_id
            .is_none());

        // 若 ACK 先更新了 processed_messages 尚未写到 subagent_run，写事务同样按同一来源身份补齐
        store
            .record_processed_message(&ProcessedMessage {
                dedupe_key: "client:cm-pm-only".into(),
                conversation_id: "conv-pm".into(),
                client_msg_id: Some("cm-pm-only".into()),
                server_msg_id: None,
                server_seq: None,
                created_at: "2026-12-07T00:05:00Z".into(),
            })
            .unwrap();
        store
            .bind_processed_server_id("cm-pm-only", "srv-pm-only", 42)
            .unwrap();
        let mut pm_run = SubagentRun {
            id: "run-pm-fallback".into(),
            conversation_id: "conv-pm".into(),
            source_client_msg_id: Some("cm-pm-only".into()),
            source_server_msg_id: None,
            status: "completed".into(),
            updated_at: "2026-12-07T00:05:01Z".into(),
            ..Default::default()
        };
        store.upsert_subagent_run_monotone(&mut pm_run).unwrap();
        assert_eq!(pm_run.source_server_msg_id.as_deref(), Some("srv-pm-only"));
        assert_eq!(
            store
                .get_subagent_run("run-pm-fallback")
                .unwrap()
                .unwrap()
                .source_server_msg_id
                .as_deref(),
            Some("srv-pm-only")
        );
        // upsert_identity_with_profile 身份名冲突时回滚自动新建的档位，不留孤立记录
        let before_profs = store.list_model_profiles().unwrap().len();
        let dup_res = store.upsert_identity_with_profile(
            Some(&ModelProfile {
                id: "prof-orphan-check".into(),
                name: "不应残留".into(),
                agent_id: "ag-1".into(),
                model: "m-orphan".into(),
                thinking_level: "low".into(),
                ..Default::default()
            }),
            &SubagentIdentity {
                id: "id-dup-check".into(),
                name: "开发".into(),
                profiles: vec![IdentityProfileBinding {
                    profile_id: "prof-orphan-check".into(),
                    preference: String::new(),
                }],
                ..Default::default()
            },
        );
        assert!(dup_res.is_err());
        assert_eq!(store.list_model_profiles().unwrap().len(), before_profs);
        assert!(store
            .get_model_profile("prof-orphan-check")
            .unwrap()
            .is_none());

        // config_version 持久化在 kv_meta，跨连接/外部进程写入后立即反映为 stale
        let cur_ver = store.config_version();
        store.record_identities_seen("conv-cross", cur_ver);
        assert!(!store.identities_stale_for("conv-cross"));
        store
            .put_kv("config_version", &(cur_ver + 3).to_string())
            .unwrap();
        assert_eq!(store.config_version(), cur_ver + 3);
        assert!(store.identities_stale_for("conv-cross"));

        drop(store);
        let reopened = HostStore::open(&dir).unwrap();
        assert_eq!(reopened.config_version(), cur_ver + 3);
        drop(reopened);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_v3_upgrades_legacy_sub_60s_interval_schedules() {
        let dir = temp_dir("migrate-v3-schedules");
        let store = HostStore::open(&dir).unwrap();
        let ts = now();

        // Simulate legacy pre-v3 schedules (30s, 59s, valid 120s, and cron)
        let mk = |id: &str, kind: &str, interval: Option<i64>, cron: Option<&str>| Schedule {
            id: id.into(),
            conversation_id: "conv-1".into(),
            name: id.into(),
            schedule_kind: kind.into(),
            interval_secs: interval,
            cron_expr: cron.map(str::to_owned),
            prompt: "check".into(),
            enabled: true,
            max_runs: None,
            run_count: 0,
            next_run_at: ts.clone(),
            last_run_at: None,
            expires_at: None,
            created_at: ts.clone(),
            updated_at: ts.clone(),
        };
        store
            .upsert_schedule(&mk("s-30", "interval", Some(30), None))
            .unwrap();
        store
            .upsert_schedule(&mk("s-59", "interval", Some(59), None))
            .unwrap();
        store
            .upsert_schedule(&mk("s-120", "interval", Some(120), None))
            .unwrap();
        store
            .upsert_schedule(&mk("s-cron", "cron", None, Some("*/5 * * * *")))
            .unwrap();

        // Remove schema_migrations version 3 so reopening triggers v3 migration
        store
            .db()
            .execute("DELETE FROM schema_migrations WHERE version = 3", [])
            .unwrap();
        drop(store);

        let migrated = HostStore::open(&dir).unwrap();
        let list = migrated.list_schedules(Some("conv-1")).unwrap();
        let by_id = |id: &str| list.iter().find(|s| s.id == id).unwrap();
        assert_eq!(by_id("s-30").interval_secs, Some(60));
        assert_eq!(by_id("s-59").interval_secs, Some(60));
        assert_eq!(by_id("s-120").interval_secs, Some(120));
        assert_eq!(by_id("s-cron").interval_secs, None);
        drop(migrated);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_builtin_api_distinguishes_explicit_defaults_from_unset_env_fallback() {
        let prev_timeout = std::env::var("CHAT_SUPERVISOR_API_TIMEOUT_SECS").ok();
        let prev_steps = std::env::var("CHAT_SUPERVISOR_API_MAX_STEPS").ok();

        std::env::set_var("CHAT_SUPERVISOR_API_TIMEOUT_SECS", "45");
        std::env::set_var("CHAT_SUPERVISOR_API_MAX_STEPS", "6");

        // 1. Unset (`None`) falls back to environment variables
        let unset_cfg: SupervisorLocalConfig =
            serde_json::from_str(r#"{"driver_kind":"builtin_api"}"#).unwrap();
        assert_eq!(unset_cfg.api_timeout_secs, None);
        assert_eq!(unset_cfg.api_max_steps, None);
        let resolved_unset = unset_cfg.resolve_builtin_api();
        assert_eq!(resolved_unset.timeout_secs, 45);
        assert_eq!(resolved_unset.max_steps, 6);

        // 2. Explicitly saved `120` / `16` (the default numbers) must NOT be overridden by env vars
        let explicit_cfg: SupervisorLocalConfig = serde_json::from_str(
            r#"{"driver_kind":"builtin_api","api_timeout_secs":120,"api_max_steps":16}"#,
        )
        .unwrap();
        assert_eq!(explicit_cfg.api_timeout_secs, Some(120));
        assert_eq!(explicit_cfg.api_max_steps, Some(16));
        let resolved_explicit = explicit_cfg.resolve_builtin_api();
        assert_eq!(resolved_explicit.timeout_secs, 120);
        assert_eq!(resolved_explicit.max_steps, 16);

        // 3. When env vars are cleared, unset falls back to defaults (120 / 16)
        std::env::remove_var("CHAT_SUPERVISOR_API_TIMEOUT_SECS");
        std::env::remove_var("CHAT_SUPERVISOR_API_MAX_STEPS");
        let resolved_default = unset_cfg.resolve_builtin_api();
        assert_eq!(resolved_default.timeout_secs, 120);
        assert_eq!(resolved_default.max_steps, 16);

        // Restore original env vars
        match prev_timeout {
            Some(v) => std::env::set_var("CHAT_SUPERVISOR_API_TIMEOUT_SECS", v),
            None => std::env::remove_var("CHAT_SUPERVISOR_API_TIMEOUT_SECS"),
        }
        match prev_steps {
            Some(v) => std::env::set_var("CHAT_SUPERVISOR_API_MAX_STEPS", v),
            None => std::env::remove_var("CHAT_SUPERVISOR_API_MAX_STEPS"),
        }
    }

    #[test]
    fn compare_and_swap_config_enforces_version_and_preserves_concurrent_writes() {
        let dir = std::env::temp_dir().join(format!("chat_cas_cfg_{}", Uuid::new_v4()));
        let store = HostStore::open(&dir).unwrap();

        // Initial default config starts at version 0
        let init = store.config().unwrap();
        assert_eq!(init.config_version, 0);
        assert_eq!(init.driver_kind, "acp_cli");

        // First CAS with matching base version 0 succeeds -> v1
        let mut first_cfg = init.clone();
        first_cfg.driver_kind = "builtin_api".into();
        first_cfg.model = "deepseek-chat".into();
        let res1 = store.compare_and_swap_config(0, &first_cfg).unwrap();
        let (saved_v1, prev_v0) = match res1 {
            SupervisorConfigCasResult::Updated { config, previous } => (config, previous),
            other => panic!("expected Updated, got {other:?}"),
        };
        assert_eq!(saved_v1.config_version, 1);
        assert_eq!(saved_v1.model, "deepseek-chat");
        assert_eq!(prev_v0.config_version, 0);
        assert_eq!(prev_v0.driver_kind, "acp_cli");

        // Stale form (still at base version 0) must conflict and NOT overwrite v1
        let mut stale_cfg = init.clone();
        stale_cfg.model = "stale-model".into();
        match store.compare_and_swap_config(0, &stale_cfg).unwrap() {
            SupervisorConfigCasResult::Conflict { current } => {
                assert_eq!(current.config_version, 1);
                assert_eq!(current.model, "deepseek-chat");
            }
            other => panic!("expected Conflict, got {other:?}"),
        }

        // Another window saves on top of v1 -> v2
        let mut other_win_cfg = saved_v1.clone();
        other_win_cfg.model = "gpt-4o-other-window".into();
        let res2 = store.compare_and_swap_config(1, &other_win_cfg).unwrap();
        let saved_v2 = match res2 {
            SupervisorConfigCasResult::Updated { config, .. } => config,
            other => panic!("expected Updated, got {other:?}"),
        };
        assert_eq!(saved_v2.config_version, 2);

        // Compensating rollback from first save expects v1 -> MUST conflict and preserve v2
        match store.compare_and_swap_config(1, &prev_v0).unwrap() {
            SupervisorConfigCasResult::Conflict { current } => {
                assert_eq!(current.config_version, 2);
                assert_eq!(current.model, "gpt-4o-other-window");
            }
            other => panic!("expected Conflict on rollback, got {other:?}"),
        }
        assert_eq!(store.config().unwrap().model, "gpt-4o-other-window");

        // Unconditional set_config (e.g. CLI) also bumps version -> v3
        let mut cli_cfg = saved_v2.clone();
        cli_cfg.model = "cli-override".into();
        store.set_config(&cli_cfg).unwrap();
        let after_cli = store.config().unwrap();
        assert_eq!(after_cli.config_version, 3);
        assert_eq!(after_cli.model, "cli-override");

        // CAS expecting v2 now conflicts with CLI's v3
        match store.compare_and_swap_config(2, &prev_v0).unwrap() {
            SupervisorConfigCasResult::Conflict { current } => {
                assert_eq!(current.config_version, 3);
                assert_eq!(current.model, "cli-override");
            }
            other => panic!("expected Conflict after set_config, got {other:?}"),
        }

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compare_and_swap_config_serializes_concurrent_writers_in_sqlite_tx() {
        let dir = std::env::temp_dir().join(format!("chat_cas_race_{}", Uuid::new_v4()));
        let store = Arc::new(HostStore::open(&dir).unwrap());
        let base = store.config().unwrap();
        assert_eq!(base.config_version, 0);

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for idx in 0..2 {
            let st = store.clone();
            let bar = barrier.clone();
            let mut candidate = base.clone();
            candidate.driver_kind = "builtin_api".into();
            candidate.model = format!("model-writer-{idx}");
            handles.push(std::thread::spawn(move || {
                bar.wait();
                st.compare_and_swap_config(0, &candidate).unwrap()
            }));
        }

        let results: Vec<SupervisorConfigCasResult> =
            handles.into_iter().map(|h| h.join().unwrap()).collect();
        let updated_count = results
            .iter()
            .filter(|r| matches!(r, SupervisorConfigCasResult::Updated { .. }))
            .count();
        let conflict_count = results
            .iter()
            .filter(|r| matches!(r, SupervisorConfigCasResult::Conflict { .. }))
            .count();
        assert_eq!(
            updated_count, 1,
            "exactly one concurrent CAS writer must win"
        );
        assert_eq!(
            conflict_count, 1,
            "the other concurrent CAS writer must conflict"
        );

        let final_cfg = store.config().unwrap();
        assert_eq!(final_cfg.config_version, 1);
        for res in results {
            if let SupervisorConfigCasResult::Conflict { current } = res {
                assert_eq!(current, final_cfg);
            }
        }

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
impl Drop for HostStore {
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}
