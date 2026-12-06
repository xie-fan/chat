use chrono::Utc;
use fs2::FileExt;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

fn now() -> String {
    Utc::now().to_rfc3339()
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
}
#[derive(Debug, Clone, Serialize, Deserialize)]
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
pub struct SubagentIdentity {
    pub id: String,
    pub name: String,
    pub description: String,
    pub agent_id: Option<String>,
    pub model: String,
    pub thinking_level: String,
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
    pub started_at: String,
    pub finished_at: Option<String>,
    pub updated_at: String,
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
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CachedMessage {
    pub id: String,
    pub conversation_id: String,
    pub seq: i64,
    pub sender_id: String,
    pub sender_name: String,
    pub content: String,
    pub created_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PendingReply {
    pub id: String,
    pub conversation_id: String,
    pub source_client_msg_id: String,
    pub reply_to_server_msg_id: Option<String>,
    pub server_msg_id: Option<String>,
    pub reply_client_msg_id: String,
    pub content: String,
    pub subagent_refs: Value,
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
CREATE INDEX IF NOT EXISTS idx_brain_runs_conv ON brain_runs(conversation_id,started_at); CREATE INDEX IF NOT EXISTS idx_subagent_runs_conv ON subagent_runs(conversation_id,started_at); CREATE INDEX IF NOT EXISTS idx_approvals_status ON approval_requests(status); CREATE INDEX IF NOT EXISTS idx_replies_status ON pending_replies(status); CREATE INDEX IF NOT EXISTS idx_schedules_due ON schedules(enabled,next_run_at);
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
        conn.execute(
            "INSERT OR IGNORE INTO schema_migrations(version, applied_at) VALUES (1, ?1)",
            [now()],
        )
        .map_err(|e| e.to_string())?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            lock: Arc::new(lock),
            data_dir: data_dir.to_path_buf(),
        })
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
            .query_map([like], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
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
        self.get_json("supervisor_config")
    }
    pub fn set_config(&self, value: &SupervisorLocalConfig) -> Result<(), String> {
        self.put_kv("supervisor_config", &encode(value))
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
        self.db().execute("INSERT OR REPLACE INTO cached_messages(id,conversation_id,seq,sender_id,sender_name,content,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)", params![m.id,m.conversation_id,m.seq,m.sender_id,m.sender_name,m.content,m.created_at]).map(|_|()).map_err(|e|e.to_string())
    }
    pub fn list_cached_messages(
        &self,
        conversation_id: &str,
        limit: usize,
    ) -> Result<Vec<CachedMessage>, String> {
        let db = self.db();
        let mut st=db.prepare("SELECT id,conversation_id,seq,sender_id,sender_name,content,created_at FROM cached_messages WHERE conversation_id=?1 ORDER BY seq DESC LIMIT ?2").map_err(|e|e.to_string())?;
        let mut v = st
            .query_map(params![conversation_id, limit as i64], |r| {
                Ok(CachedMessage {
                    id: r.get(0)?,
                    conversation_id: r.get(1)?,
                    seq: r.get(2)?,
                    sender_id: r.get(3)?,
                    sender_name: r.get(4)?,
                    content: r.get(5)?,
                    created_at: r.get(6)?,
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
    pub fn upsert_agent(&self, a: &LocalAgent) -> Result<(), String> {
        self.put_entity("agent", &a.id, a)
    }
    pub fn delete_agent(&self, id: &str) -> Result<(), String> {
        self.delete_entity("agent", id)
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
    pub fn find_identity_by_name(&self, name: &str) -> Result<Option<SubagentIdentity>, String> {
        Ok(self
            .list_identities()?
            .into_iter()
            .find(|x| x.name.trim().eq_ignore_ascii_case(name.trim())))
    }
    pub fn upsert_identity(&self, x: &SubagentIdentity) -> Result<(), String> {
        self.put_entity("identity", &x.id, x)
    }
    pub fn delete_identity(&self, id: &str) -> Result<(), String> {
        self.delete_entity("identity", id)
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
        self.put_entity("subagent_run", &x.id, x)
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
    /// 宿主异常退出后重启时，将残留的未终态 `subagent_run` / `brain_run` 收敛为 `failed`。
    pub fn recover_stale_runs(&self, now: &str) -> Result<(usize, usize), String> {
        let mut sub_count = 0usize;
        for mut run in self.list_active_subagent_runs(None)? {
            run.status = "failed".into();
            if run.error_text.as_deref().unwrap_or("").is_empty() {
                run.error_text = Some("宿主重启，任务已中断".into());
            }
            if run.finished_at.is_none() {
                run.finished_at = Some(now.to_string());
            }
            run.updated_at = now.to_string();
            self.upsert_subagent_run(&run)?;
            // 同步收口该 run 下残留的未终态子轮次，避免 UI 在已失败任务中继续显示转圈与打字光标。
            for mut turn in self.list_subagent_turns(&run.id, None, usize::MAX)? {
                if matches!(
                    turn.status.as_str(),
                    "streaming" | "running" | "pending" | "in_progress"
                ) {
                    turn.status = if turn.role == "permission" {
                        "cancelled".into()
                    } else {
                        "failed".into()
                    };
                    turn.updated_at = now.to_string();
                    self.upsert_subagent_turn(&turn)?;
                }
            }
            sub_count += 1;
        }
        let mut brain_count = 0usize;
        for mut br in self.list_brain_runs(None, usize::MAX)? {
            if matches!(br.status.as_str(), "pending" | "queued" | "running") {
                br.status = "failed".into();
                if br.error_text.as_deref().unwrap_or("").is_empty() {
                    br.error_text = Some("宿主重启，推理已中断".into());
                }
                if br.finished_at.is_none() {
                    br.finished_at = Some(now.to_string());
                }
                self.upsert_brain_run(&br)?;
                brain_count += 1;
            }
        }
        Ok((sub_count, brain_count))
    }
    pub fn upsert_subagent_turn(&self, x: &SubagentTurn) -> Result<(), String> {
        self.put_entity("subagent_turn", &x.id, x)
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
    pub fn next_subagent_turn_seq(&self, run_id: &str) -> Result<i64, String> {
        Ok(self
            .list_subagent_turns(run_id, None, usize::MAX)?
            .iter()
            .map(|x| x.seq)
            .max()
            .unwrap_or(0)
            + 1)
    }
    pub fn upsert_approval(&self, x: &ApprovalRequest) -> Result<(), String> {
        self.put_entity("approval", &x.id, x)
    }
    pub fn get_approval(&self, id: &str) -> Result<Option<ApprovalRequest>, String> {
        self.get_entity("approval", id)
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
        item.status = status.into();
        item.decided_by = decided_by.map(str::to_owned);
        item.decided_at = Some(now());
        db.execute(
            "INSERT INTO entity_json(kind,id,payload,created_at,updated_at) VALUES('approval',?1,?2,?3,?3)
             ON CONFLICT(kind,id) DO UPDATE SET payload=excluded.payload,updated_at=excluded.updated_at",
            params![item.id, encode(&item), now()],
        )
        .map_err(|e| e.to_string())?;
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
    pub fn bind_processed_server_id(&self, c: &str, s: &str, seq: i64) -> Result<bool, String> {
        Ok(self.db().execute("UPDATE processed_messages SET server_msg_id=?2,server_seq=?3 WHERE client_msg_id=?1",params![c,s,seq]).map_err(|e|e.to_string())?>0)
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
    pub fn insert_pending_reply_with_echo_check(
        &self,
        x: &mut PendingReply,
    ) -> Result<(), String> {
        let db = self.db();
        if x.status == "waiting_echo" && !x.source_client_msg_id.is_empty() {
            let bound: Option<String> = db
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
        db.execute(
            "INSERT INTO pending_replies(id,conversation_id,source_client_msg_id,reply_to_server_msg_id,server_msg_id,reply_client_msg_id,content,subagent_refs_json,status,error_text,attempts,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?12)",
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
                x.created_at
            ],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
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
        })
    }
    pub fn list_pending_replies(
        &self,
        c: Option<&str>,
        status: Option<&str>,
    ) -> Result<Vec<PendingReply>, String> {
        let db = self.db();
        let mut st=db.prepare("SELECT id,conversation_id,source_client_msg_id,reply_to_server_msg_id,server_msg_id,reply_client_msg_id,content,subagent_refs_json,status,error_text,attempts,created_at,updated_at FROM pending_replies ORDER BY created_at ASC").map_err(|e|e.to_string())?;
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
    pub fn update_pending_reply_status(
        &self,
        id: &str,
        status: &str,
        server: Option<&str>,
        err: Option<&str>,
        inc: bool,
    ) -> Result<Option<PendingReply>, String> {
        self.db().execute("UPDATE pending_replies SET status=?2,server_msg_id=COALESCE(?3,server_msg_id),error_text=?4,attempts=attempts+?5,updated_at=?6 WHERE id=?1",params![id,status,server,err,if inc{1}else{0},now()]).map_err(|e|e.to_string())?;
        self.list_pending_replies(None, None)?
            .into_iter()
            .find(|x| x.id == id)
            .map(Ok)
            .transpose()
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
            .filter(|x| x.enabled && x.next_run_at.as_str() <= now_iso)
            .collect())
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
                started_at: format!("2026-12-05T10:00:0{i}Z"),
                finished_at: None,
                updated_at: ts.clone(),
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
}
impl Drop for HostStore {
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}
