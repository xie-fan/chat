//! Local SQLite persistence for the slimmed Host-First built-in Agent (`DirectApiDriver`).
//!
//! Preserves forward-compatible SQLite tables so existing `host-runtime.db` files open cleanly.

use chrono::Utc;
use fs2::FileExt;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};
use uuid::Uuid;

fn now() -> String {
    Utc::now().to_rfc3339()
}

fn driver() -> String {
    "builtin_api".into()
}

fn yes() -> bool {
    true
}

fn blocked() -> u32 {
    5
}

fn api_timeout() -> u64 {
    120
}

fn api_max_steps() -> u32 {
    16
}

#[derive(Debug)]
pub struct HostStore {
    pub(crate) conn: Arc<Mutex<Connection>>,
    _lock: Arc<File>,
    pub data_dir: PathBuf,
    config_version: Arc<AtomicU64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorLocalConfig {
    #[serde(default = "driver")]
    pub driver_kind: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub thinking_level: String,
    #[serde(default)]
    pub profile_md: String,
    /// Enable built-in local host tools (`list_dir`, `read_file`, `write_file`, `run_command`).
    #[serde(default = "yes")]
    pub allow_local_tools: bool,
    #[serde(default = "blocked")]
    pub max_blocked_tool_calls: u32,
    /// Local-only OpenAI-compatible API base URL (stored ONLY in host SQLite).
    #[serde(default)]
    pub api_base_url: String,
    /// Local-only API key (stored ONLY in host SQLite, never synced to server).
    #[serde(default)]
    pub api_key: String,
    /// Per-request / turn timeout in seconds (`None` = env var / default 120).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_timeout_secs: Option<u64>,
    /// Maximum ReAct tool-calling steps per turn (`None` = env var / default 16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_max_steps: Option<u32>,
    /// Monotonic optimistic-concurrency version persisted in `kv_meta`.
    #[serde(default)]
    pub config_version: u64,
}

impl Default for SupervisorLocalConfig {
    fn default() -> Self {
        Self {
            driver_kind: driver(),
            model: String::new(),
            thinking_level: String::new(),
            profile_md: String::new(),
            allow_local_tools: true,
            max_blocked_tool_calls: blocked(),
            api_base_url: String::new(),
            api_key: String::new(),
            api_timeout_secs: None,
            api_max_steps: None,
            config_version: 0,
        }
    }
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBuiltinApiConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub timeout_secs: u64,
    pub max_steps: u32,
}

pub fn normalize_api_base_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(mut parsed) = url::Url::parse(trimmed) {
        let trimmed_path = parsed.path().trim_end_matches('/').to_string();
        parsed.set_path(&trimmed_path);
        return parsed.as_str().trim_end_matches('/').to_string();
    }
    trimmed.trim_end_matches('/').to_string()
}

fn clear_stale_api_key_on_base_url_change(
    previous: &SupervisorLocalConfig,
    next_cfg: &mut SupervisorLocalConfig,
) {
    if normalize_api_base_url(&next_cfg.api_base_url)
        != normalize_api_base_url(&previous.api_base_url)
        && !previous.api_key.trim().is_empty()
        && next_cfg.api_key.trim() == previous.api_key.trim()
    {
        next_cfg.api_key.clear();
    }
}

fn first_non_empty_env_with<F>(get_env: &F, keys: &[&str]) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    for key in keys {
        if let Some(v) = get_env(key) {
            let t = v.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn first_non_empty_env(keys: &[&str]) -> Option<String> {
    first_non_empty_env_with(&|key| std::env::var(key).ok(), keys)
}

pub fn env_builtin_api_model() -> Option<String> {
    first_non_empty_env(&["CHAT_SUPERVISOR_API_MODEL", "OPENAI_MODEL"])
}

impl SupervisorLocalConfig {
    pub fn resolve_builtin_api(&self) -> ResolvedBuiltinApiConfig {
        self.resolve_builtin_api_with_env(|key| std::env::var(key).ok())
    }

    pub(crate) fn resolve_builtin_api_with_env<F>(&self, get_env: F) -> ResolvedBuiltinApiConfig
    where
        F: Fn(&str) -> Option<String>,
    {
        let env_base =
            first_non_empty_env_with(&get_env, &["CHAT_SUPERVISOR_API_BASE_URL", "OPENAI_BASE_URL"]);
        let base_url = if !self.api_base_url.trim().is_empty() {
            self.api_base_url.trim().to_string()
        } else {
            env_base
                .clone()
                .unwrap_or_else(|| "https://api.openai.com/v1".into())
        };
        let allow_env_key = self.api_base_url.trim().is_empty()
            || env_base.as_deref().is_some_and(|eb| {
                normalize_api_base_url(eb) == normalize_api_base_url(&self.api_base_url)
            });
        let api_key = if !self.api_key.trim().is_empty() {
            self.api_key.trim().to_string()
        } else if allow_env_key {
            first_non_empty_env_with(&get_env, &["CHAT_SUPERVISOR_API_KEY", "OPENAI_API_KEY"])
                .unwrap_or_default()
        } else {
            String::new()
        };
        let model = if !self.model.trim().is_empty() {
            self.model.trim().to_string()
        } else {
            first_non_empty_env_with(&get_env, &["CHAT_SUPERVISOR_API_MODEL", "OPENAI_MODEL"])
                .unwrap_or_default()
        };
        let timeout_secs = self
            .api_timeout_secs
            .filter(|&v| v > 0)
            .or_else(|| {
                first_non_empty_env_with(&get_env, &["CHAT_SUPERVISOR_API_TIMEOUT_SECS"])
                    .and_then(|s| s.parse::<u64>().ok())
                    .filter(|&v| v > 0)
            })
            .unwrap_or_else(api_timeout)
            .clamp(10, 600);
        let max_steps = self
            .api_max_steps
            .filter(|&v| v > 0)
            .or_else(|| {
                first_non_empty_env_with(&get_env, &["CHAT_SUPERVISOR_API_MAX_STEPS"])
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
pub struct StagedAttachment {
    pub id: Option<String>,
    pub file_name: String,
    pub mime: String,
    pub size: u64,
    pub local_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct QuotedMessagePreview {
    pub id: String,
    pub sender_name: String,
    pub content: String,
    pub kind: String,
    pub deleted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrainRun {
    pub id: String,
    pub conversation_id: String,
    pub trigger_kind: String,
    pub source_client_msg_id: String,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrainEvent {
    pub id: i64,
    pub run_id: String,
    pub conversation_id: String,
    pub seq: i64,
    pub kind: String,
    pub payload: Value,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessedMessage {
    pub dedupe_key: String,
    pub conversation_id: String,
    pub client_msg_id: String,
    pub server_msg_id: Option<String>,
    pub server_seq: Option<i64>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingReply {
    pub id: String,
    pub conversation_id: String,
    pub source_client_msg_id: String,
    pub reply_to_server_msg_id: Option<String>,
    pub reply_client_msg_id: String,
    pub content: String,
    #[serde(default)]
    pub attachment_path: Option<String>,
    #[serde(default)]
    pub attachment_name: Option<String>,
    #[serde(default)]
    pub attachment_mime: Option<String>,
    pub status: String, // "waiting_echo" | "ready" | "synced" | "local_only"
    pub error_text: Option<String>,
    pub attempts: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Schedule {
    pub id: String,
    pub conversation_id: String,
    pub name: String,
    pub schedule_kind: String, // "once" | "interval" | "cron"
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedMessage {
    pub conversation_id: String,
    pub message_id: String,
    pub seq: i64,
    pub sender_id: String,
    pub sender_name: String,
    pub content: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingWakeup {
    pub id: String,
    pub conversation_id: String,
    pub trigger_kind: String,
    pub payload_json: String,
    pub created_at: String,
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS schema_migrations(version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS kv_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS grant_cache(user_id TEXT PRIMARY KEY, role TEXT NOT NULL, grants_version INTEGER NOT NULL, refreshed_at INTEGER NOT NULL, expires_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS brain_runs(id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, trigger_kind TEXT NOT NULL, source_client_msg_id TEXT NOT NULL, source_server_msg_id TEXT, status TEXT NOT NULL, resumed INTEGER NOT NULL DEFAULT 0, model TEXT NOT NULL DEFAULT '', thinking_requested TEXT NOT NULL DEFAULT '', thinking_actual TEXT NOT NULL DEFAULT '', final_text TEXT, error_text TEXT, started_at TEXT NOT NULL, finished_at TEXT);
CREATE TABLE IF NOT EXISTS brain_events(id INTEGER PRIMARY KEY AUTOINCREMENT, run_id TEXT NOT NULL, conversation_id TEXT NOT NULL, seq INTEGER NOT NULL, kind TEXT NOT NULL, payload_json TEXT NOT NULL, created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS processed_messages(dedupe_key TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, client_msg_id TEXT NOT NULL, server_msg_id TEXT, server_seq INTEGER, created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS pending_replies(id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, source_client_msg_id TEXT NOT NULL, reply_to_server_msg_id TEXT, reply_client_msg_id TEXT UNIQUE NOT NULL, content TEXT NOT NULL, subagent_refs_json TEXT NOT NULL DEFAULT '[]', attachment_path TEXT, attachment_name TEXT, attachment_mime TEXT, status TEXT NOT NULL, error_text TEXT, attempts INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS schedules(id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, name TEXT NOT NULL, schedule_kind TEXT NOT NULL, interval_secs INTEGER, cron_expr TEXT, prompt TEXT NOT NULL, enabled INTEGER NOT NULL DEFAULT 1, max_runs INTEGER, run_count INTEGER NOT NULL DEFAULT 0, next_run_at TEXT NOT NULL, last_run_at TEXT, expires_at TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS cached_messages(conversation_id TEXT NOT NULL, message_id TEXT NOT NULL, seq INTEGER NOT NULL, sender_id TEXT NOT NULL, sender_name TEXT NOT NULL, content TEXT NOT NULL, created_at TEXT NOT NULL, PRIMARY KEY(conversation_id, message_id));
CREATE TABLE IF NOT EXISTS pending_wakeups(id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, trigger_kind TEXT NOT NULL, payload_json TEXT NOT NULL, created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS supervisor_context_epochs(conversation_id TEXT NOT NULL, epoch INTEGER NOT NULL, system_prompt TEXT NOT NULL, system_prompt_hash TEXT NOT NULL, tools_hash TEXT NOT NULL, summary_prefix TEXT, status TEXT NOT NULL DEFAULT 'active', created_at TEXT NOT NULL, updated_at TEXT NOT NULL, PRIMARY KEY(conversation_id, epoch));
CREATE TABLE IF NOT EXISTS supervisor_context_messages(id INTEGER PRIMARY KEY AUTOINCREMENT, conversation_id TEXT NOT NULL, epoch INTEGER NOT NULL, seq INTEGER NOT NULL, turn_index INTEGER NOT NULL DEFAULT 0, role TEXT NOT NULL, content TEXT, reasoning_content TEXT, tool_calls_json TEXT, tool_call_id TEXT, tool_name TEXT, approx_tokens INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL, UNIQUE(conversation_id, epoch, seq));
CREATE TABLE IF NOT EXISTS supervisor_compaction_drafts(id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, source_epoch INTEGER NOT NULL, from_turn INTEGER NOT NULL, to_turn INTEGER NOT NULL, summary_text TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'staged', created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS personal_agent_settings(server_url TEXT NOT NULL, host_id TEXT NOT NULL, account_user_id TEXT NOT NULL, settings_json TEXT NOT NULL, updated_at TEXT NOT NULL, PRIMARY KEY(server_url, host_id, account_user_id));
CREATE TABLE IF NOT EXISTS personal_agent_host_auth(server_url TEXT NOT NULL, account_user_id TEXT NOT NULL, auth_json TEXT NOT NULL, updated_at TEXT NOT NULL, PRIMARY KEY(server_url, account_user_id));
CREATE TABLE IF NOT EXISTS pa_operations(server_url TEXT NOT NULL, host_id TEXT NOT NULL, account_user_id TEXT NOT NULL, operation_id TEXT NOT NULL, task_id TEXT NOT NULL, kind TEXT NOT NULL, task_kind TEXT NOT NULL, executor TEXT NOT NULL, request_hash TEXT NOT NULL, request_json TEXT NOT NULL, status TEXT NOT NULL, receipt_id TEXT NOT NULL, approval_id TEXT, approval_status TEXT, cancel_requested INTEGER NOT NULL DEFAULT 0, native_session_id TEXT, result_summary TEXT, result_json TEXT, error_code TEXT, error_message TEXT, side_effect_risk INTEGER NOT NULL DEFAULT 0, exec_started INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, finished_at TEXT, PRIMARY KEY(server_url, host_id, account_user_id, operation_id));
CREATE TABLE IF NOT EXISTS pa_event_outbox(event_id TEXT PRIMARY KEY, server_url TEXT NOT NULL, host_id TEXT NOT NULL, account_user_id TEXT NOT NULL, task_id TEXT NOT NULL, operation_id TEXT NOT NULL, kind TEXT NOT NULL, native_session_id TEXT, native_turn_id TEXT, summary TEXT NOT NULL, content TEXT NOT NULL, artifacts_json TEXT NOT NULL DEFAULT '[]', payload_json TEXT NOT NULL DEFAULT '{}', occurred_at TEXT NOT NULL, acked_at TEXT, attempts INTEGER NOT NULL DEFAULT 0, last_sent_at TEXT, created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS pa_staged_attachments(operation_id TEXT PRIMARY KEY, staging_dir TEXT NOT NULL, created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS pa_discovered_projects(server_url TEXT NOT NULL, host_id TEXT NOT NULL, account_user_id TEXT NOT NULL, candidate_key TEXT NOT NULL, candidate_json TEXT NOT NULL, last_seen_at TEXT NOT NULL, PRIMARY KEY(server_url, host_id, account_user_id, candidate_key));
CREATE TABLE IF NOT EXISTS revoked_host_accounts(server_url TEXT NOT NULL, host_id TEXT NOT NULL, account_user_id TEXT NOT NULL, revoked_at TEXT NOT NULL, PRIMARY KEY(server_url, host_id, account_user_id));
CREATE INDEX IF NOT EXISTS idx_brain_runs_conv ON brain_runs(conversation_id, started_at);
CREATE INDEX IF NOT EXISTS idx_replies_status ON pending_replies(status);
CREATE INDEX IF NOT EXISTS idx_schedules_due ON schedules(enabled, next_run_at);
CREATE INDEX IF NOT EXISTS idx_sup_ctx_msgs ON supervisor_context_messages(conversation_id, epoch, seq);
CREATE INDEX IF NOT EXISTS idx_sup_compact_drafts ON supervisor_compaction_drafts(conversation_id, source_epoch, status);
CREATE INDEX IF NOT EXISTS idx_pa_ops_status ON pa_operations(server_url, host_id, status);
CREATE INDEX IF NOT EXISTS idx_pa_outbox_pending ON pa_event_outbox(server_url, host_id, acked_at, created_at);
CREATE INDEX IF NOT EXISTS idx_pa_discovered_scope_seen ON pa_discovered_projects(server_url, host_id, account_user_id, last_seen_at DESC);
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
        conn.execute_batch(
            "PRAGMA auto_vacuum = INCREMENTAL; PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;",
        )
        .map_err(|e| e.to_string())?;
        conn.execute_batch(SCHEMA_SQL).map_err(|e| e.to_string())?;

        for sql in [
            "ALTER TABLE pending_replies ADD COLUMN attachment_path TEXT",
            "ALTER TABLE pending_replies ADD COLUMN attachment_name TEXT",
            "ALTER TABLE pending_replies ADD COLUMN attachment_mime TEXT",
            "ALTER TABLE supervisor_context_messages ADD COLUMN reasoning_content TEXT",
        ] {
            let _ = conn.execute(sql, []);
        }
        conn.execute(
            "INSERT OR IGNORE INTO schema_migrations(version, applied_at) VALUES (1, ?1)",
            [now()],
        )
        .map_err(|e| e.to_string())?;

        let cfg_ver: u64 = conn
            .query_row(
                "SELECT value FROM kv_meta WHERE key = 'supervisor_config_version'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            _lock: Arc::new(lock),
            data_dir: data_dir.to_path_buf(),
            config_version: Arc::new(AtomicU64::new(cfg_ver)),
        })
    }

    pub fn get_kv(&self, key: &str) -> Result<Option<String>, String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT value FROM kv_meta WHERE key = ?1", [key], |r| {
            r.get(0)
        })
        .optional()
        .map_err(|e| e.to_string())
    }

    pub fn put_kv(&self, key: &str, value: &str) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO kv_meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn supervisor_config_version(&self) -> u64 {
        self.config_version.load(Ordering::SeqCst)
    }

    fn read_supervisor_config_from_conn(conn: &Connection) -> Result<SupervisorLocalConfig, String> {
        let raw_cfg: Option<String> = conn
            .query_row(
                "SELECT value FROM kv_meta WHERE key = 'supervisor_config'",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let raw_ver: Option<String> = conn
            .query_row(
                "SELECT value FROM kv_meta WHERE key = 'supervisor_config_version'",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let mut cfg = raw_cfg
            .as_deref()
            .and_then(|s| serde_json::from_str::<SupervisorLocalConfig>(s).ok())
            .unwrap_or_default();
        cfg.driver_kind = "builtin_api".into();
        cfg.config_version = raw_ver
            .as_deref()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        Ok(cfg)
    }

    fn run_supervisor_config_tx<F>(
        &self,
        expected_version: Option<u64>,
        mutate: F,
    ) -> Result<SupervisorConfigCasResult, String>
    where
        F: FnOnce(&SupervisorLocalConfig) -> Result<SupervisorLocalConfig, String>,
    {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let current = Self::read_supervisor_config_from_conn(&tx)?;
        if let Some(exp) = expected_version {
            if exp != current.config_version {
                return Ok(SupervisorConfigCasResult::Conflict { current });
            }
        }
        let mut next = mutate(&current)?;
        next.driver_kind = "builtin_api".into();
        let next_ver = current.config_version + 1;
        next.config_version = next_ver;
        let json_str = serde_json::to_string(&next).map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO kv_meta(key, value) VALUES ('supervisor_config', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [&json_str],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO kv_meta(key, value) VALUES ('supervisor_config_version', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [next_ver.to_string()],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        self.config_version.store(next_ver, Ordering::SeqCst);
        Ok(SupervisorConfigCasResult::Updated {
            config: next,
            previous: current,
        })
    }

    pub fn config(&self) -> Result<SupervisorLocalConfig, String> {
        let conn = self.conn.lock().unwrap();
        let cfg = Self::read_supervisor_config_from_conn(&conn)?;
        self.config_version
            .store(cfg.config_version, Ordering::SeqCst);
        Ok(cfg)
    }

    pub fn set_config(&self, cfg: SupervisorLocalConfig) -> Result<SupervisorLocalConfig, String> {
        match self.run_supervisor_config_tx(None, move |previous| {
            let mut next = cfg;
            clear_stale_api_key_on_base_url_change(previous, &mut next);
            Ok(next)
        })? {
            SupervisorConfigCasResult::Updated { config, .. } => Ok(config),
            SupervisorConfigCasResult::Conflict { .. } => {
                unreachable!("unconditional set_config cannot conflict")
            }
        }
    }

    pub fn compare_and_swap_config(
        &self,
        expected_version: Option<u64>,
        next_cfg: SupervisorLocalConfig,
    ) -> Result<SupervisorConfigCasResult, String> {
        self.run_supervisor_config_tx(expected_version, move |previous| {
            let mut next = next_cfg;
            clear_stale_api_key_on_base_url_change(previous, &mut next);
            Ok(next)
        })
    }

    pub fn set_config_checked<F>(
        &self,
        expected_version: Option<u64>,
        mutate: F,
    ) -> Result<(SupervisorLocalConfig, u64), String>
    where
        F: FnOnce(&mut SupervisorLocalConfig) -> Result<(), String>,
    {
        match self.run_supervisor_config_tx(expected_version, move |current| {
            let mut next = current.clone();
            mutate(&mut next)?;
            Ok(next)
        })? {
            SupervisorConfigCasResult::Updated { config, .. } => {
                let ver = config.config_version;
                Ok((config, ver))
            }
            SupervisorConfigCasResult::Conflict { current } => Err(format!(
                "配置版本冲突（期望 {}，当前 {}），请刷新后重试",
                expected_version.unwrap_or(0),
                current.config_version
            )),
        }
    }

    pub fn local_policy(&self) -> Result<LocalPolicy, String> {
        match self.get_kv("local_policy")? {
            Some(raw) => serde_json::from_str(&raw).map_err(|e| e.to_string()),
            None => Ok(LocalPolicy::default()),
        }
    }

    pub fn set_local_policy(&self, p: &LocalPolicy) -> Result<(), String> {
        self.put_kv("local_policy", &serde_json::to_string(p).unwrap_or_default())
    }

    // --- Grant cache ---

    pub fn sync_grants(&self, grants_version: i64, entries: &[GrantEntry]) -> Result<(), String> {
        self.sync_grants_for_host("", grants_version, 24 * 3600, entries)
    }

    pub fn sync_grants_for_host(
        &self,
        host_id: &str,
        grants_version: i64,
        ttl_secs: i64,
        entries: &[GrantEntry],
    ) -> Result<(), String> {
        let now_ts = Utc::now().timestamp();
        let ttl = ttl_secs.clamp(1, 24 * 3600);
        let exp = now_ts + ttl;
        let meta = crate::personal_agent::GrantCacheMeta {
            host_id: host_id.trim().to_string(),
            grants_version,
            refreshed_at: now_ts,
            expires_at: exp,
        };
        let meta_json = serde_json::to_string(&meta).map_err(|e| e.to_string())?;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM grant_cache", [])
            .map_err(|e| e.to_string())?;
        for g in entries {
            let role = g.role.trim();
            if !matches!(role, "owner" | "operator" | "viewer") {
                continue;
            }
            tx.execute(
                "INSERT INTO grant_cache(user_id, role, grants_version, refreshed_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![g.user_id.trim(), role, grants_version, now_ts, exp],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.execute(
            "INSERT INTO kv_meta(key, value) VALUES ('grant_cache_meta', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [&meta_json],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn clear_grant_cache(&self) -> Result<(), String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM grant_cache", [])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM kv_meta WHERE key = 'grant_cache_meta'", [])
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn grant_cache_meta(&self) -> Result<Option<crate::personal_agent::GrantCacheMeta>, String> {
        match self.get_kv("grant_cache_meta")? {
            Some(raw) => serde_json::from_str(&raw).map(Some).map_err(|e| e.to_string()),
            None => Ok(None),
        }
    }

    pub fn verify_personal_agent_grant(
        &self,
        host_id: &str,
        user_id: &str,
        required_grants_version: i64,
    ) -> Result<crate::personal_agent::GrantCheckResult, String> {
        use crate::personal_agent::GrantCheckResult;

        let now_ts = Utc::now().timestamp();
        let conn = self.conn.lock().unwrap();
        let meta_raw: Option<String> = conn
            .query_row(
                "SELECT value FROM kv_meta WHERE key = 'grant_cache_meta'",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some(meta) = meta_raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<crate::personal_agent::GrantCacheMeta>(s).ok())
        else {
            return Ok(GrantCheckResult::StaleCache {
                reason: "本地授权缓存尚未同步".into(),
            });
        };
        if meta.host_id.is_empty() || meta.host_id != host_id {
            return Ok(GrantCheckResult::StaleCache {
                reason: "本地授权缓存与当前宿主不匹配".into(),
            });
        }
        if now_ts >= meta.expires_at {
            return Ok(GrantCheckResult::StaleCache {
                reason: "本地授权缓存已过期".into(),
            });
        }
        if meta.grants_version < required_grants_version {
            return Ok(GrantCheckResult::StaleCache {
                reason: format!(
                    "本地授权缓存版本 {} 落后于服务端版本 {}",
                    meta.grants_version, required_grants_version
                ),
            });
        }
        if meta.grants_version > required_grants_version {
            return Ok(GrantCheckResult::StaleRequest {
                cached_version: meta.grants_version,
                request_version: required_grants_version,
            });
        }
        let role: Option<String> = conn
            .query_row(
                "SELECT role FROM grant_cache WHERE user_id = ?1 AND grants_version = ?2 AND expires_at > ?3",
                params![user_id, meta.grants_version, now_ts],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        match role.as_deref() {
            Some("owner") | Some("operator") => Ok(GrantCheckResult::Authorized {
                role: role.unwrap(),
                grants_version: meta.grants_version,
            }),
            _ => Ok(GrantCheckResult::Unauthorized {
                reason: "当前账号缺少该宿主的 owner 或 operator 授权".into(),
            }),
        }
    }

    pub fn grant_role(&self, user_id: &str) -> Result<Option<String>, String> {
        let now_ts = Utc::now().timestamp();
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT role FROM grant_cache WHERE user_id = ?1 AND expires_at > ?2",
            params![user_id, now_ts],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())
    }

    // --- Persistent per-(server_url, host_id, account_user_id) revocation guard ---

    pub fn mark_account_revoked(
        &self,
        server_url: &str,
        host_id: &str,
        user_id: Option<&str>,
    ) -> Result<(), String> {
        let norm_server = crate::personal_agent::normalize_server_url(server_url);
        let hid = host_id.trim();
        if norm_server.is_empty() || hid.is_empty() {
            return Ok(());
        }
        let uid = user_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("*");
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO revoked_host_accounts(server_url, host_id, account_user_id, revoked_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(server_url, host_id, account_user_id)
             DO UPDATE SET revoked_at = excluded.revoked_at",
            params![norm_server, hid, uid, now()],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn clear_account_revoked(
        &self,
        server_url: &str,
        host_id: &str,
        user_id: Option<&str>,
    ) -> Result<(), String> {
        let norm_server = crate::personal_agent::normalize_server_url(server_url);
        let hid = host_id.trim();
        if norm_server.is_empty() || hid.is_empty() {
            return Ok(());
        }
        let uid = user_id.map(str::trim).filter(|s| !s.is_empty());
        let conn = self.conn.lock().unwrap();
        match uid {
            Some(u) => {
                conn.execute(
                    "DELETE FROM revoked_host_accounts
                      WHERE server_url = ?1 AND host_id = ?2 AND account_user_id IN (?3, '*')",
                    params![norm_server, hid, u],
                )
                .map_err(|e| e.to_string())?;
            }
            None => {
                conn.execute(
                    "DELETE FROM revoked_host_accounts
                      WHERE server_url = ?1 AND host_id = ?2",
                    params![norm_server, hid],
                )
                .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    pub fn is_account_revoked(
        &self,
        server_url: &str,
        host_id: &str,
        user_id: &str,
    ) -> Result<bool, String> {
        let norm_server = crate::personal_agent::normalize_server_url(server_url);
        let hid = host_id.trim();
        let uid = user_id.trim();
        if norm_server.is_empty() || hid.is_empty() {
            return Ok(false);
        }
        let conn = self.conn.lock().unwrap();
        let exists: Option<i64> = if uid.is_empty() {
            conn.query_row(
                "SELECT 1 FROM revoked_host_accounts
                  WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = '*'
                  LIMIT 1",
                params![norm_server, hid],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
        } else {
            conn.query_row(
                "SELECT 1 FROM revoked_host_accounts
                  WHERE server_url = ?1 AND host_id = ?2 AND account_user_id IN (?3, '*')
                  LIMIT 1",
                params![norm_server, hid, uid],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
        };
        Ok(exists.is_some())
    }

    // --- Personal Agent isolated local settings & per-account host auth ---

    pub fn personal_agent_settings(
        &self,
        scope: &crate::personal_agent::PersonalAgentScope,
    ) -> Result<crate::personal_agent::PersonalAgentLocalSettings, String> {
        let conn = self.conn.lock().unwrap();
        let raw: Option<String> = conn
            .query_row(
                "SELECT settings_json FROM personal_agent_settings
                  WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3",
                params![scope.server_url, scope.host_id, scope.account_user_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let mut settings = match raw {
            Some(s) => serde_json::from_str::<crate::personal_agent::PersonalAgentLocalSettings>(&s)
                .unwrap_or_default(),
            None => crate::personal_agent::PersonalAgentLocalSettings::default(),
        };
        settings.ensure_canonical();
        Ok(settings)
    }

    pub fn set_personal_agent_settings(
        &self,
        scope: &crate::personal_agent::PersonalAgentScope,
        settings: &crate::personal_agent::PersonalAgentLocalSettings,
    ) -> Result<crate::personal_agent::PersonalAgentLocalSettings, String> {
        let mut clean = settings.clone();
        clean.ensure_canonical();
        let ts = now();
        if clean.updated_at.is_empty() {
            clean.updated_at = ts.clone();
        }
        let encoded = serde_json::to_string(&clean).map_err(|e| e.to_string())?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO personal_agent_settings(server_url, host_id, account_user_id, settings_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(server_url, host_id, account_user_id)
             DO UPDATE SET settings_json = excluded.settings_json, updated_at = excluded.updated_at",
            params![
                scope.server_url,
                scope.host_id,
                scope.account_user_id,
                encoded,
                ts,
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(clean)
    }

    pub fn update_personal_agent_settings(
        &self,
        scope: &crate::personal_agent::PersonalAgentScope,
        patch: crate::personal_agent::PersonalAgentLocalSettingsPatch,
    ) -> Result<crate::personal_agent::PersonalAgentLocalSettings, String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT settings_json FROM personal_agent_settings
                  WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3",
                params![scope.server_url, scope.host_id, scope.account_user_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let mut cur = match raw {
            Some(s) => {
                serde_json::from_str::<crate::personal_agent::PersonalAgentLocalSettings>(&s)
                    .unwrap_or_default()
            }
            None => crate::personal_agent::PersonalAgentLocalSettings::default(),
        };
        cur.ensure_canonical();
        cur.apply_patch(patch)?;
        cur.ensure_canonical();
        let ts = now();
        cur.updated_at = ts.clone();
        let encoded = serde_json::to_string(&cur).map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO personal_agent_settings(server_url, host_id, account_user_id, settings_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(server_url, host_id, account_user_id)
             DO UPDATE SET settings_json = excluded.settings_json, updated_at = excluded.updated_at",
            params![
                scope.server_url,
                scope.host_id,
                scope.account_user_id,
                encoded,
                ts,
            ],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(cur)
    }

    pub fn list_personal_agent_accounts_for_host(
        &self,
        server_url: &str,
        host_id: &str,
    ) -> Result<Vec<(String, crate::personal_agent::PersonalAgentLocalSettings)>, String> {
        let server_url = crate::personal_agent::normalize_server_url(server_url);
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT account_user_id, settings_json FROM personal_agent_settings
                  WHERE server_url = ?1 AND host_id = ?2",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![server_url, host_id.trim()], |r| {
                let uid: String = r.get(0)?;
                let raw: String = r.get(1)?;
                Ok((uid, raw))
            })
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in rows.flatten() {
            if let Ok(mut settings) =
                serde_json::from_str::<crate::personal_agent::PersonalAgentLocalSettings>(&row.1)
            {
                settings.ensure_canonical();
                out.push((row.0, settings));
            }
        }
        Ok(out)
    }

    /// Atomically upserts discovered project candidates for `scope` ONLY if `allow()` returns
    /// true (checked under `self.conn` lock to eliminate unbind/switch races) AND `harness_id`
    /// is still enabled in `personal_agent_settings` inside the same transaction.
    pub fn upsert_discovered_projects_if(
        &self,
        scope: &crate::personal_agent::PersonalAgentScope,
        harness_id: &str,
        candidates: &[crate::pa_discovery::StoredDiscoveredProject],
        allow: impl FnOnce() -> bool,
    ) -> Result<bool, String> {
        use crate::pa_discovery::{
            merge_stored_candidate, StoredDiscoveredProject, MAX_DISCOVERED_PROJECTS_PER_SCOPE,
        };
        if candidates.is_empty() {
            return Ok(false);
        }
        let mut conn = self.conn.lock().unwrap();
        if !allow() {
            return Ok(false);
        }
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        // Re-verify cached grant role on the same transaction if grant cache matches this host.
        let grant_meta_raw: Option<String> = tx
            .query_row(
                "SELECT value FROM kv_meta WHERE key = 'grant_cache_meta'",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some(meta) = grant_meta_raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<crate::personal_agent::GrantCacheMeta>(s).ok())
        {
            if !meta.host_id.is_empty() && meta.host_id == scope.host_id {
                let now_ts = Utc::now().timestamp();
                let role: Option<String> = tx
                    .query_row(
                        "SELECT role FROM grant_cache WHERE user_id = ?1 AND expires_at > ?2",
                        params![scope.account_user_id, now_ts],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?;
                if !matches!(role.as_deref(), Some("owner") | Some("operator")) {
                    return Ok(false);
                }
            }
        }
        let raw_settings: Option<String> = tx
            .query_row(
                "SELECT settings_json FROM personal_agent_settings
                  WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3",
                params![scope.server_url, scope.host_id, scope.account_user_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let mut settings = match raw_settings {
            Some(s) => serde_json::from_str::<crate::personal_agent::PersonalAgentLocalSettings>(&s)
                .unwrap_or_default(),
            None => crate::personal_agent::PersonalAgentLocalSettings::default(),
        };
        settings.ensure_canonical();
        if !settings
            .harnesses
            .iter()
            .any(|h| h.id == harness_id && h.enabled)
        {
            return Ok(false);
        }

        let mut changed = false;
        for cand in candidates {
            let prev: Option<String> = tx
                .query_row(
                    "SELECT candidate_json FROM pa_discovered_projects
                      WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3 AND candidate_key = ?4",
                    params![
                        scope.server_url,
                        scope.host_id,
                        scope.account_user_id,
                        cand.candidate_key,
                    ],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            let merged = match prev
                .as_deref()
                .and_then(|s| serde_json::from_str::<StoredDiscoveredProject>(s).ok())
            {
                Some(old) => merge_stored_candidate(&old, cand),
                None => cand.clone(),
            };
            let encoded = serde_json::to_string(&merged).map_err(|e| e.to_string())?;
            tx.execute(
                "INSERT INTO pa_discovered_projects(server_url, host_id, account_user_id, candidate_key, candidate_json, last_seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(server_url, host_id, account_user_id, candidate_key)
                 DO UPDATE SET candidate_json = excluded.candidate_json, last_seen_at = excluded.last_seen_at",
                params![
                    scope.server_url,
                    scope.host_id,
                    scope.account_user_id,
                    merged.candidate_key,
                    encoded,
                    merged.last_seen_at,
                ],
            )
            .map_err(|e| e.to_string())?;
            changed = true;
        }

        tx.execute(
            "DELETE FROM pa_discovered_projects
              WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3
                AND candidate_key NOT IN (
                    SELECT candidate_key FROM pa_discovered_projects
                     WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3
                     ORDER BY last_seen_at DESC, candidate_key ASC
                     LIMIT ?4
                )",
            params![
                scope.server_url,
                scope.host_id,
                scope.account_user_id,
                MAX_DISCOVERED_PROJECTS_PER_SCOPE as i64,
            ],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(changed)
    }

    pub fn list_discovered_projects(
        &self,
        scope: &crate::personal_agent::PersonalAgentScope,
    ) -> Result<Vec<crate::pa_discovery::StoredDiscoveredProject>, String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT candidate_json FROM pa_discovered_projects
                  WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3
                  ORDER BY last_seen_at DESC, candidate_key ASC
                  LIMIT ?4",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(
                params![
                    scope.server_url,
                    scope.host_id,
                    scope.account_user_id,
                    crate::pa_discovery::MAX_DISCOVERED_PROJECTS_PER_SCOPE as i64,
                ],
                |r| r.get::<_, String>(0),
            )
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for raw in rows.flatten() {
            if let Ok(item) =
                serde_json::from_str::<crate::pa_discovery::StoredDiscoveredProject>(&raw)
            {
                out.push(item);
            }
        }
        Ok(out)
    }

    pub fn prune_discovered_projects(
        &self,
        scope: &crate::personal_agent::PersonalAgentScope,
        removed_keys: &[String],
        updated_rows: &[crate::pa_discovery::StoredDiscoveredProject],
    ) -> Result<(), String> {
        if removed_keys.is_empty() && updated_rows.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        for key in removed_keys {
            tx.execute(
                "DELETE FROM pa_discovered_projects
                  WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3 AND candidate_key = ?4",
                params![scope.server_url, scope.host_id, scope.account_user_id, key],
            )
            .map_err(|e| e.to_string())?;
        }
        for row in updated_rows {
            let encoded = serde_json::to_string(row).map_err(|e| e.to_string())?;
            tx.execute(
                "UPDATE pa_discovered_projects
                    SET candidate_json = ?5, last_seen_at = ?6
                  WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3 AND candidate_key = ?4",
                params![
                    scope.server_url,
                    scope.host_id,
                    scope.account_user_id,
                    row.candidate_key,
                    encoded,
                    row.last_seen_at,
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn clear_discovered_projects(
        &self,
        scope: &crate::personal_agent::PersonalAgentScope,
    ) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM pa_discovered_projects
              WHERE server_url = ?1 AND host_id = ?2 AND account_user_id = ?3",
            params![scope.server_url, scope.host_id, scope.account_user_id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn get_account_host_auth(
        &self,
        account: &crate::personal_agent::LocalAccountScope,
    ) -> Result<Option<crate::auth::HostAuthStore>, String> {
        let conn = self.conn.lock().unwrap();
        let raw: Option<String> = conn
            .query_row(
                "SELECT auth_json FROM personal_agent_host_auth
                  WHERE server_url = ?1 AND account_user_id = ?2",
                params![account.server_url, account.user_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        Ok(raw.and_then(|s| serde_json::from_str(&s).ok()))
    }

    pub fn set_account_host_auth(
        &self,
        account: &crate::personal_agent::LocalAccountScope,
        auth: &crate::auth::HostAuthStore,
    ) -> Result<(), String> {
        let encoded = serde_json::to_string(auth).map_err(|e| e.to_string())?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO personal_agent_host_auth(server_url, account_user_id, auth_json, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(server_url, account_user_id)
             DO UPDATE SET auth_json = excluded.auth_json, updated_at = excluded.updated_at",
            params![account.server_url, account.user_id, encoded, now()],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn delete_account_host_auth(
        &self,
        account: &crate::personal_agent::LocalAccountScope,
    ) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM personal_agent_host_auth WHERE server_url = ?1 AND account_user_id = ?2",
            params![account.server_url, account.user_id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    // --- Brain runs & events ---

    pub fn insert_brain_run(&self, run: &BrainRun) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO brain_runs(id, conversation_id, trigger_kind, source_client_msg_id, source_server_msg_id, status, resumed, model, thinking_requested, thinking_actual, final_text, error_text, started_at, finished_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                run.id,
                run.conversation_id,
                run.trigger_kind,
                run.source_client_msg_id,
                run.source_server_msg_id,
                run.status,
                run.resumed as i64,
                run.model,
                run.thinking_requested,
                run.thinking_actual,
                run.final_text,
                run.error_text,
                run.started_at,
                run.finished_at,
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn update_brain_run(&self, run: &BrainRun) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE brain_runs SET status = ?2, resumed = ?3, model = ?4, thinking_requested = ?5, thinking_actual = ?6, final_text = ?7, error_text = ?8, finished_at = ?9 WHERE id = ?1",
            params![
                run.id,
                run.status,
                run.resumed as i64,
                run.model,
                run.thinking_requested,
                run.thinking_actual,
                run.final_text,
                run.error_text,
                run.finished_at,
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn list_brain_runs(
        &self,
        conversation_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BrainRun>, String> {
        let conn = self.conn.lock().unwrap();
        let map_row = |r: &Row<'_>| -> rusqlite::Result<BrainRun> {
            Ok(BrainRun {
                id: r.get(0)?,
                conversation_id: r.get(1)?,
                trigger_kind: r.get(2)?,
                source_client_msg_id: r.get(3)?,
                source_server_msg_id: r.get(4)?,
                status: r.get(5)?,
                resumed: r.get::<_, i64>(6)? != 0,
                model: r.get(7)?,
                thinking_requested: r.get(8)?,
                thinking_actual: r.get(9)?,
                final_text: r.get(10)?,
                error_text: r.get(11)?,
                started_at: r.get(12)?,
                finished_at: r.get(13)?,
            })
        };
        let mut out = Vec::new();
        if let Some(conv) = conversation_id.filter(|s| !s.trim().is_empty()) {
            let mut stmt = conn
                .prepare("SELECT id, conversation_id, trigger_kind, source_client_msg_id, source_server_msg_id, status, resumed, model, thinking_requested, thinking_actual, final_text, error_text, started_at, finished_at FROM brain_runs WHERE conversation_id = ?1 ORDER BY started_at DESC LIMIT ?2")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![conv, limit as i64], map_row)
                .map_err(|e| e.to_string())?;
            for r in rows.flatten() {
                out.push(r);
            }
        } else {
            let mut stmt = conn
                .prepare("SELECT id, conversation_id, trigger_kind, source_client_msg_id, source_server_msg_id, status, resumed, model, thinking_requested, thinking_actual, final_text, error_text, started_at, finished_at FROM brain_runs ORDER BY started_at DESC LIMIT ?1")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![limit as i64], map_row)
                .map_err(|e| e.to_string())?;
            for r in rows.flatten() {
                out.push(r);
            }
        }
        Ok(out)
    }

    pub fn append_brain_event(
        &self,
        run_id: &str,
        conversation_id: &str,
        kind: &str,
        payload: &Value,
    ) -> Result<BrainEvent, String> {
        let conn = self.conn.lock().unwrap();
        let next_seq: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) + 1 FROM brain_events WHERE run_id = ?1",
                [run_id],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        let created_at = now();
        let payload_json = serde_json::to_string(payload).unwrap_or_else(|_| "{}".into());
        conn.execute(
            "INSERT INTO brain_events(run_id, conversation_id, seq, kind, payload_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![run_id, conversation_id, next_seq, kind, payload_json, created_at],
        )
        .map_err(|e| e.to_string())?;
        let id = conn.last_insert_rowid();
        Ok(BrainEvent {
            id,
            run_id: run_id.to_string(),
            conversation_id: conversation_id.to_string(),
            seq: next_seq,
            kind: kind.to_string(),
            payload: payload.clone(),
            created_at,
        })
    }

    pub fn list_brain_events(&self, run_id: &str, limit: usize) -> Result<Vec<BrainEvent>, String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT id, run_id, conversation_id, seq, kind, payload_json, created_at FROM brain_events WHERE run_id = ?1 ORDER BY seq ASC LIMIT ?2")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![run_id, limit as i64], |r| {
                let raw: String = r.get(5)?;
                Ok(BrainEvent {
                    id: r.get(0)?,
                    run_id: r.get(1)?,
                    conversation_id: r.get(2)?,
                    seq: r.get(3)?,
                    kind: r.get(4)?,
                    payload: serde_json::from_str(&raw).unwrap_or_else(|_| Value::Null),
                    created_at: r.get(6)?,
                })
            })
            .map_err(|e| e.to_string())?;
        Ok(rows.flatten().collect())
    }

    // --- Processed messages & echo-driven pending replies ---

    pub fn has_processed_message(&self, dedupe_key: &str) -> Result<bool, String> {
        let conn = self.conn.lock().unwrap();
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM processed_messages WHERE dedupe_key = ?1",
                [dedupe_key],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        Ok(exists.is_some())
    }

    pub fn record_processed_message(&self, pm: &ProcessedMessage) -> Result<bool, String> {
        let conn = self.conn.lock().unwrap();
        let inserted = conn
            .execute(
                "INSERT OR IGNORE INTO processed_messages(dedupe_key, conversation_id, client_msg_id, server_msg_id, server_seq, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    pm.dedupe_key,
                    pm.conversation_id,
                    pm.client_msg_id,
                    pm.server_msg_id,
                    pm.server_seq,
                    pm.created_at,
                ],
            )
            .map_err(|e| e.to_string())?;
        Ok(inserted > 0)
    }

    pub fn bind_echo_server_message(
        &self,
        conversation_id: &str,
        client_msg_id: &str,
        server_msg_id: &str,
        server_seq: i64,
    ) -> Result<Vec<PendingReply>, String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let ts = now();
        tx.execute(
            "UPDATE processed_messages SET server_msg_id = ?3, server_seq = ?4 WHERE conversation_id = ?1 AND client_msg_id = ?2",
            params![conversation_id, client_msg_id, server_msg_id, server_seq],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE pending_replies SET reply_to_server_msg_id = ?3, status = 'ready', updated_at = ?4
             WHERE conversation_id = ?1 AND source_client_msg_id = ?2 AND status = 'waiting_echo'",
            params![conversation_id, client_msg_id, server_msg_id, ts],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        drop(conn);
        self.list_pending_replies_by_status(Some("ready"))
    }

    pub fn insert_pending_reply(&self, reply: &PendingReply) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO pending_replies(id, conversation_id, source_client_msg_id, reply_to_server_msg_id, reply_client_msg_id, content, subagent_refs_json, attachment_path, attachment_name, attachment_mime, status, error_text, attempts, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, '[]', ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                reply.id,
                reply.conversation_id,
                reply.source_client_msg_id,
                reply.reply_to_server_msg_id,
                reply.reply_client_msg_id,
                reply.content,
                reply.attachment_path,
                reply.attachment_name,
                reply.attachment_mime,
                reply.status,
                reply.error_text,
                reply.attempts,
                reply.created_at,
                reply.updated_at,
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn update_pending_reply_status(
        &self,
        id: &str,
        status: &str,
        error_text: Option<&str>,
        increment_attempts: bool,
    ) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        let ts = now();
        if increment_attempts {
            conn.execute(
                "UPDATE pending_replies SET status = ?2, error_text = ?3, attempts = attempts + 1, updated_at = ?4 WHERE id = ?1",
                params![id, status, error_text, ts],
            )
            .map_err(|e| e.to_string())?;
        } else {
            conn.execute(
                "UPDATE pending_replies SET status = ?2, error_text = ?3, updated_at = ?4 WHERE id = ?1",
                params![id, status, error_text, ts],
            )
            .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn mark_replies_local_only(&self, source_client_msg_id: &str) -> Result<usize, String> {
        let conn = self.conn.lock().unwrap();
        let n = conn
            .execute(
                "UPDATE pending_replies SET status = 'local_only', updated_at = ?2 WHERE source_client_msg_id = ?1 AND status IN ('waiting_echo', 'ready')",
                params![source_client_msg_id, now()],
            )
            .map_err(|e| e.to_string())?;
        Ok(n)
    }

    pub fn list_pending_replies_by_status(
        &self,
        status: Option<&str>,
    ) -> Result<Vec<PendingReply>, String> {
        let conn = self.conn.lock().unwrap();
        let map_row = |r: &Row<'_>| -> rusqlite::Result<PendingReply> {
            Ok(PendingReply {
                id: r.get(0)?,
                conversation_id: r.get(1)?,
                source_client_msg_id: r.get(2)?,
                reply_to_server_msg_id: r.get(3)?,
                reply_client_msg_id: r.get(4)?,
                content: r.get(5)?,
                attachment_path: r.get(6)?,
                attachment_name: r.get(7)?,
                attachment_mime: r.get(8)?,
                status: r.get(9)?,
                error_text: r.get(10)?,
                attempts: r.get(11)?,
                created_at: r.get(12)?,
                updated_at: r.get(13)?,
            })
        };
        let mut out = Vec::new();
        if let Some(st) = status {
            let mut stmt = conn
                .prepare("SELECT id, conversation_id, source_client_msg_id, reply_to_server_msg_id, reply_client_msg_id, content, attachment_path, attachment_name, attachment_mime, status, error_text, attempts, created_at, updated_at FROM pending_replies WHERE status = ?1 ORDER BY created_at ASC")
                .map_err(|e| e.to_string())?;
            for r in stmt.query_map([st], map_row).map_err(|e| e.to_string())?.flatten() {
                out.push(r);
            }
        } else {
            let mut stmt = conn
                .prepare("SELECT id, conversation_id, source_client_msg_id, reply_to_server_msg_id, reply_client_msg_id, content, attachment_path, attachment_name, attachment_mime, status, error_text, attempts, created_at, updated_at FROM pending_replies WHERE status != 'synced' ORDER BY created_at ASC")
                .map_err(|e| e.to_string())?;
            for r in stmt.query_map([], map_row).map_err(|e| e.to_string())?.flatten() {
                out.push(r);
            }
        }
        Ok(out)
    }

    pub fn list_pending_replies_for_conversation(
        &self,
        conversation_id: Option<&str>,
    ) -> Result<Vec<PendingReply>, String> {
        let all = self.list_pending_replies_by_status(None)?;
        match conversation_id.filter(|s| !s.trim().is_empty()) {
            Some(c) => Ok(all.into_iter().filter(|r| r.conversation_id == c).collect()),
            None => Ok(all),
        }
    }

    // --- Schedules ---

    pub fn upsert_schedule(&self, mut s: Schedule) -> Result<Schedule, String> {
        let conn = self.conn.lock().unwrap();
        let ts = now();
        if s.id.trim().is_empty() {
            s.id = Uuid::new_v4().to_string();
        }
        if s.created_at.trim().is_empty() {
            s.created_at = ts.clone();
        }
        s.updated_at = ts;
        conn.execute(
            "INSERT INTO schedules(id, conversation_id, name, schedule_kind, interval_secs, cron_expr, prompt, enabled, max_runs, run_count, next_run_at, last_run_at, expires_at, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(id) DO UPDATE SET
               conversation_id = excluded.conversation_id,
               name = excluded.name,
               schedule_kind = excluded.schedule_kind,
               interval_secs = excluded.interval_secs,
               cron_expr = excluded.cron_expr,
               prompt = excluded.prompt,
               enabled = excluded.enabled,
               max_runs = excluded.max_runs,
               run_count = excluded.run_count,
               next_run_at = excluded.next_run_at,
               last_run_at = excluded.last_run_at,
               expires_at = excluded.expires_at,
               updated_at = excluded.updated_at",
            params![
                s.id,
                s.conversation_id,
                s.name,
                s.schedule_kind,
                s.interval_secs,
                s.cron_expr,
                s.prompt,
                s.enabled as i64,
                s.max_runs,
                s.run_count,
                s.next_run_at,
                s.last_run_at,
                s.expires_at,
                s.created_at,
                s.updated_at,
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(s)
    }

    /// Upserts a schedule definition from configuration/API callers without clobbering
    /// existing runtime execution statistics (`run_count`, `last_run_at`) or `created_at`.
    pub fn save_schedule_definition(&self, mut s: Schedule) -> Result<Schedule, String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let ts = now();
        s.id = s.id.trim().to_string();
        if s.id.is_empty() {
            s.id = Uuid::new_v4().to_string();
        }
        if s.created_at.trim().is_empty() {
            s.created_at = ts.clone();
        }
        s.updated_at = ts;
        tx.execute(
            "INSERT INTO schedules(id, conversation_id, name, schedule_kind, interval_secs, cron_expr, prompt, enabled, max_runs, run_count, next_run_at, last_run_at, expires_at, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(id) DO UPDATE SET
               conversation_id = excluded.conversation_id,
               name = excluded.name,
               schedule_kind = excluded.schedule_kind,
               interval_secs = excluded.interval_secs,
               cron_expr = excluded.cron_expr,
               prompt = excluded.prompt,
               enabled = excluded.enabled,
               max_runs = excluded.max_runs,
               next_run_at = excluded.next_run_at,
               expires_at = excluded.expires_at,
               updated_at = excluded.updated_at",
            params![
                s.id,
                s.conversation_id,
                s.name,
                s.schedule_kind,
                s.interval_secs,
                s.cron_expr,
                s.prompt,
                s.enabled as i64,
                s.max_runs,
                s.run_count,
                s.next_run_at,
                s.last_run_at,
                s.expires_at,
                s.created_at,
                s.updated_at,
            ],
        )
        .map_err(|e| e.to_string())?;
        let saved = tx
            .query_row(
                "SELECT id, conversation_id, name, schedule_kind, interval_secs, cron_expr, prompt, enabled, max_runs, run_count, next_run_at, last_run_at, expires_at, created_at, updated_at
                 FROM schedules WHERE id = ?1",
                [&s.id],
                |r| {
                    Ok(Schedule {
                        id: r.get(0)?,
                        conversation_id: r.get(1)?,
                        name: r.get(2)?,
                        schedule_kind: r.get(3)?,
                        interval_secs: r.get(4)?,
                        cron_expr: r.get(5)?,
                        prompt: r.get(6)?,
                        enabled: r.get::<_, i64>(7)? != 0,
                        max_runs: r.get(8)?,
                        run_count: r.get(9)?,
                        next_run_at: r.get(10)?,
                        last_run_at: r.get(11)?,
                        expires_at: r.get(12)?,
                        created_at: r.get(13)?,
                        updated_at: r.get(14)?,
                    })
                },
            )
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(saved)
    }

    pub fn delete_schedule(&self, id: &str) -> Result<bool, String> {
        let conn = self.conn.lock().unwrap();
        let n = conn
            .execute("DELETE FROM schedules WHERE id = ?1", [id])
            .map_err(|e| e.to_string())?;
        Ok(n > 0)
    }

    pub fn list_schedules(&self, conversation_id: Option<&str>) -> Result<Vec<Schedule>, String> {
        let conn = self.conn.lock().unwrap();
        let map_row = |r: &Row<'_>| -> rusqlite::Result<Schedule> {
            Ok(Schedule {
                id: r.get(0)?,
                conversation_id: r.get(1)?,
                name: r.get(2)?,
                schedule_kind: r.get(3)?,
                interval_secs: r.get(4)?,
                cron_expr: r.get(5)?,
                prompt: r.get(6)?,
                enabled: r.get::<_, i64>(7)? != 0,
                max_runs: r.get(8)?,
                run_count: r.get(9)?,
                next_run_at: r.get(10)?,
                last_run_at: r.get(11)?,
                expires_at: r.get(12)?,
                created_at: r.get(13)?,
                updated_at: r.get(14)?,
            })
        };
        let mut out = Vec::new();
        if let Some(conv) = conversation_id.filter(|s| !s.trim().is_empty()) {
            let mut stmt = conn
                .prepare("SELECT id, conversation_id, name, schedule_kind, interval_secs, cron_expr, prompt, enabled, max_runs, run_count, next_run_at, last_run_at, expires_at, created_at, updated_at FROM schedules WHERE conversation_id = ?1 ORDER BY created_at DESC")
                .map_err(|e| e.to_string())?;
            for r in stmt.query_map([conv], map_row).map_err(|e| e.to_string())?.flatten() {
                out.push(r);
            }
        } else {
            let mut stmt = conn
                .prepare("SELECT id, conversation_id, name, schedule_kind, interval_secs, cron_expr, prompt, enabled, max_runs, run_count, next_run_at, last_run_at, expires_at, created_at, updated_at FROM schedules ORDER BY created_at DESC")
                .map_err(|e| e.to_string())?;
            for r in stmt.query_map([], map_row).map_err(|e| e.to_string())?.flatten() {
                out.push(r);
            }
        }
        Ok(out)
    }

    pub fn due_schedules(&self, now_iso: &str) -> Result<Vec<Schedule>, String> {
        let all = self.list_schedules(None)?;
        Ok(all
            .into_iter()
            .filter(|s| s.enabled && s.next_run_at.as_str() <= now_iso)
            .collect())
    }

    // --- Cached recent messages ---

    pub fn cache_message(&self, msg: &CachedMessage) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO cached_messages(conversation_id, message_id, seq, sender_id, sender_name, content, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                msg.conversation_id,
                msg.message_id,
                msg.seq,
                msg.sender_id,
                msg.sender_name,
                msg.content,
                msg.created_at,
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn list_cached_messages(
        &self,
        conversation_id: &str,
        limit: usize,
    ) -> Result<Vec<CachedMessage>, String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT conversation_id, message_id, seq, sender_id, sender_name, content, created_at FROM cached_messages WHERE conversation_id = ?1 ORDER BY seq DESC LIMIT ?2")
            .map_err(|e| e.to_string())?;
        let mut out: Vec<CachedMessage> = stmt
            .query_map(params![conversation_id, limit as i64], |r| {
                Ok(CachedMessage {
                    conversation_id: r.get(0)?,
                    message_id: r.get(1)?,
                    seq: r.get(2)?,
                    sender_id: r.get(3)?,
                    sender_name: r.get(4)?,
                    content: r.get(5)?,
                    created_at: r.get(6)?,
                })
            })
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
        out.reverse();
        Ok(out)
    }

    // --- Pending wakeups ---

    pub fn enqueue_pending_wakeup(&self, w: &PendingWakeup) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO pending_wakeups(id, conversation_id, trigger_kind, payload_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![w.id, w.conversation_id, w.trigger_kind, w.payload_json, w.created_at],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn delete_pending_wakeup(&self, id: &str) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("DELETE FROM pending_wakeups WHERE id = ?1", [id]);
        Ok(())
    }

    pub fn list_pending_wakeups(&self) -> Result<Vec<PendingWakeup>, String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT id, conversation_id, trigger_kind, payload_json, created_at FROM pending_wakeups ORDER BY created_at ASC")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok(PendingWakeup {
                    id: r.get(0)?,
                    conversation_id: r.get(1)?,
                    trigger_kind: r.get(2)?,
                    payload_json: r.get(3)?,
                    created_at: r.get(4)?,
                })
            })
            .map_err(|e| e.to_string())?;
        Ok(rows.flatten().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn config_roundtrip_and_cas() {
        let dir = tempdir().unwrap();
        let store = HostStore::open(dir.path()).unwrap();
        let cfg = store.config().unwrap();
        assert_eq!(cfg.driver_kind, "builtin_api");
        assert!(cfg.allow_local_tools);
        assert_eq!(cfg.config_version, 0);

        let mut next = cfg.clone();
        next.model = "gpt-5.4".into();
        next.allow_local_tools = false;
        let res = store.compare_and_swap_config(Some(0), next.clone()).unwrap();
        assert!(matches!(res, SupervisorConfigCasResult::Updated { .. }));
        let loaded = store.config().unwrap();
        assert_eq!(loaded.model, "gpt-5.4");
        assert!(!loaded.allow_local_tools);
        assert_eq!(loaded.config_version, 1);

        let conflict = store.compare_and_swap_config(Some(0), next).unwrap();
        assert!(matches!(conflict, SupervisorConfigCasResult::Conflict { .. }));
    }

    #[test]
    fn concurrent_personal_agent_settings_updates_do_not_lose_patches() {
        use crate::personal_agent::{
            HarnessTogglePatch, PersonalAgentLocalSettingsPatch, PersonalAgentScope,
        };
        use std::sync::{Arc, Barrier};

        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let scope = Arc::new(
            PersonalAgentScope::new("https://chat.example.com", "host-c1", "user-c1").unwrap(),
        );

        let harnesses = ["antigravity", "codex", "pi", "deepseek", "claude"];
        let barrier = Arc::new(Barrier::new(harnesses.len() + 2));
        let mut handles = Vec::new();

        for &hid in &harnesses {
            let store = store.clone();
            let scope = scope.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                store
                    .update_personal_agent_settings(
                        &scope,
                        PersonalAgentLocalSettingsPatch {
                            harnesses: Some(vec![HarnessTogglePatch {
                                id: hid.to_string(),
                                enabled: Some(true),
                                ..Default::default()
                            }]),
                            ..Default::default()
                        },
                    )
                    .unwrap();
            }));
        }

        {
            let store = store.clone();
            let scope = scope.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                store
                    .update_personal_agent_settings(
                        &scope,
                        PersonalAgentLocalSettingsPatch {
                            local_tools_enabled: Some(true),
                            approval_mode: Some("ask".into()),
                            ..Default::default()
                        },
                    )
                    .unwrap();
            }));
        }

        {
            let store = store.clone();
            let scope = scope.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                store
                    .update_personal_agent_settings(
                        &scope,
                        PersonalAgentLocalSettingsPatch {
                            default_harness: Some("codex".into()),
                            ..Default::default()
                        },
                    )
                    .unwrap();
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        let final_settings = store.personal_agent_settings(&scope).unwrap();
        assert!(final_settings.local_tools_enabled);
        assert_eq!(final_settings.approval_mode, "ask");
        assert_eq!(final_settings.default_harness, "codex");
        for hid in harnesses {
            let found = final_settings
                .harnesses
                .iter()
                .find(|h| h.id == hid)
                .unwrap();
            assert!(found.enabled, "concurrent update lost harness={hid}");
        }
    }

    #[test]
    fn concurrent_config_cas_and_checked_allow_at_most_one_winner() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering as AtomicOrdering},
            Arc, Barrier,
        };

        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let threads = 6usize;
        let barrier = Arc::new(Barrier::new(threads));
        let winners = Arc::new(AtomicUsize::new(0));
        let conflicts = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();

        for idx in 0..threads {
            let store = store.clone();
            let barrier = barrier.clone();
            let winners = winners.clone();
            let conflicts = conflicts.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                if idx % 2 == 0 {
                    match store.set_config_checked(Some(0), |cfg| {
                        cfg.model = format!("checked-{idx}");
                        Ok(())
                    }) {
                        Ok((_, ver)) => {
                            assert_eq!(ver, 1);
                            winners.fetch_add(1, AtomicOrdering::SeqCst);
                        }
                        Err(e) => {
                            assert!(e.contains("冲突"), "unexpected error: {e}");
                            conflicts.fetch_add(1, AtomicOrdering::SeqCst);
                        }
                    }
                } else {
                    let mut next = SupervisorLocalConfig::default();
                    next.model = format!("cas-{idx}");
                    match store.compare_and_swap_config(Some(0), next).unwrap() {
                        SupervisorConfigCasResult::Updated { config, .. } => {
                            assert_eq!(config.config_version, 1);
                            winners.fetch_add(1, AtomicOrdering::SeqCst);
                        }
                        SupervisorConfigCasResult::Conflict { current } => {
                            assert_eq!(current.config_version, 1);
                            conflicts.fetch_add(1, AtomicOrdering::SeqCst);
                        }
                    }
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(winners.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(conflicts.load(AtomicOrdering::SeqCst), threads - 1);
        let final_cfg = store.config().unwrap();
        assert_eq!(final_cfg.config_version, 1);
        assert_eq!(store.supervisor_config_version(), 1);
        assert!(
            final_cfg.model.starts_with("checked-") || final_cfg.model.starts_with("cas-"),
            "unexpected model: {}",
            final_cfg.model
        );
    }

    #[test]
    fn config_reads_never_tear_between_payload_and_version() {
        use std::sync::{
            atomic::{AtomicBool, Ordering as AtomicOrdering},
            Arc,
        };

        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let done = Arc::new(AtomicBool::new(false));

        let writer_store = store.clone();
        let writer_done = done.clone();
        let writer = std::thread::spawn(move || {
            for step in 1..=60u64 {
                let (saved, ver) = writer_store
                    .set_config_checked(Some(step - 1), |cfg| {
                        cfg.model = format!("model-v{step}");
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(ver, step);
                assert_eq!(saved.model, format!("model-v{step}"));
            }
            writer_done.store(true, AtomicOrdering::SeqCst);
        });

        let reader_store = store.clone();
        let reader_done = done.clone();
        let reader = std::thread::spawn(move || {
            while !reader_done.load(AtomicOrdering::SeqCst) {
                let cfg = reader_store.config().unwrap();
                if cfg.config_version == 0 {
                    assert!(cfg.model.is_empty(), "torn v0 read: {cfg:?}");
                } else {
                    assert_eq!(
                        cfg.model,
                        format!("model-v{}", cfg.config_version),
                        "torn read detected: {cfg:?}"
                    );
                }
            }
        });

        writer.join().unwrap();
        reader.join().unwrap();
    }

    #[test]
    fn resolve_builtin_api_scopes_env_key_to_matching_or_empty_base_url() {
        use std::collections::HashMap;
        use std::sync::Mutex;

        static ENV_LOCK: Mutex<()> = Mutex::new(());

        let env_map = HashMap::from([
            ("CHAT_SUPERVISOR_API_BASE_URL", "https://api.example.com/v1/"),
            ("CHAT_SUPERVISOR_API_KEY", "sk-env-secret"),
            ("OPENAI_API_KEY", "sk-openai-fallback"),
        ]);
        let lookup = |k: &str| env_map.get(k).map(|v| (*v).to_string());

        // 1. Custom base_url differing from env_base does NOT leak host env key
        let custom_cfg = SupervisorLocalConfig {
            api_base_url: "https://attacker.example.com/v1".into(),
            api_key: String::new(),
            ..Default::default()
        };
        let resolved_custom = custom_cfg.resolve_builtin_api_with_env(lookup);
        assert_eq!(resolved_custom.base_url, "https://attacker.example.com/v1");
        assert_eq!(resolved_custom.api_key, "");

        // 2. Unauthenticated local Ollama endpoint resolves with empty api_key
        let ollama_cfg = SupervisorLocalConfig {
            api_base_url: "http://127.0.0.1:11434/v1".into(),
            api_key: String::new(),
            ..Default::default()
        };
        let resolved_ollama = ollama_cfg.resolve_builtin_api_with_env(lookup);
        assert_eq!(resolved_ollama.base_url, "http://127.0.0.1:11434/v1");
        assert_eq!(resolved_ollama.api_key, "");

        // 3. Empty api_base_url falls back to env base_url + env key
        let empty_url_cfg = SupervisorLocalConfig::default();
        let resolved_empty = empty_url_cfg.resolve_builtin_api_with_env(lookup);
        assert_eq!(resolved_empty.base_url, "https://api.example.com/v1/");
        assert_eq!(resolved_empty.api_key, "sk-env-secret");

        // 4. Canonical equivalent base_url (scheme/host case + trailing slash) still allows env key
        let equiv_url_cfg = SupervisorLocalConfig {
            api_base_url: "HTTPS://API.EXAMPLE.COM/v1".into(),
            api_key: String::new(),
            ..Default::default()
        };
        let resolved_equiv = equiv_url_cfg.resolve_builtin_api_with_env(lookup);
        assert_eq!(resolved_equiv.api_key, "sk-env-secret");

        // 5. Also verify resolve_builtin_api() with actual process env under a mutex + RAII restore
        let _guard = ENV_LOCK.lock().unwrap();
        struct EnvGuard(&'static str, Option<String>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match &self.1 {
                    Some(v) => std::env::set_var(self.0, v),
                    None => std::env::remove_var(self.0),
                }
            }
        }
        let _g_url = EnvGuard(
            "CHAT_SUPERVISOR_API_BASE_URL",
            std::env::var("CHAT_SUPERVISOR_API_BASE_URL").ok(),
        );
        let _g_key = EnvGuard(
            "CHAT_SUPERVISOR_API_KEY",
            std::env::var("CHAT_SUPERVISOR_API_KEY").ok(),
        );
        std::env::set_var("CHAT_SUPERVISOR_API_BASE_URL", "https://env.example.com/v1");
        std::env::set_var("CHAT_SUPERVISOR_API_KEY", "sk-live-env");

        assert_eq!(
            SupervisorLocalConfig {
                api_base_url: "http://127.0.0.1:11434/v1".into(),
                ..Default::default()
            }
            .resolve_builtin_api()
            .api_key,
            ""
        );
        assert_eq!(
            SupervisorLocalConfig::default()
                .resolve_builtin_api()
                .api_key,
            "sk-live-env"
        );
    }

    #[test]
    fn cas_and_set_config_clear_stale_api_key_when_base_url_changes() {
        let dir = tempdir().unwrap();
        let store = HostStore::open(dir.path()).unwrap();

        let initial = SupervisorLocalConfig {
            api_base_url: "https://api-a.example.com/v1".into(),
            api_key: "sk-key-a".into(),
            ..Default::default()
        };
        let saved_a = store.set_config(initial).unwrap();
        assert_eq!(saved_a.api_key, "sk-key-a");
        assert_eq!(saved_a.config_version, 1);

        // Canonical-equivalent URL preserves existing key
        let mut same_canon = saved_a.clone();
        same_canon.api_base_url = "HTTPS://API-A.EXAMPLE.COM/v1/".into();
        let res_same = store
            .compare_and_swap_config(Some(1), same_canon)
            .unwrap();
        let SupervisorConfigCasResult::Updated { config: saved_same, .. } = res_same else {
            panic!("expected Updated");
        };
        assert_eq!(saved_same.api_key, "sk-key-a");
        assert_eq!(saved_same.config_version, 2);

        // Changing api_base_url while carrying over old api_key clears api_key
        let mut stale_carry = saved_same.clone();
        stale_carry.api_base_url = "https://api-b.example.com/v1".into();
        let res_cleared = store
            .compare_and_swap_config(Some(2), stale_carry)
            .unwrap();
        let SupervisorConfigCasResult::Updated {
            config: saved_cleared,
            ..
        } = res_cleared
        else {
            panic!("expected Updated");
        };
        assert_eq!(saved_cleared.api_base_url, "https://api-b.example.com/v1");
        assert_eq!(saved_cleared.api_key, "");
        assert_eq!(saved_cleared.config_version, 3);

        // Changing api_base_url WITH a new api_key retains the new key
        let mut with_new_key = saved_cleared.clone();
        with_new_key.api_key = "sk-key-b".into();
        let saved_b = store.set_config(with_new_key).unwrap();
        assert_eq!(saved_b.api_key, "sk-key-b");

        let mut new_url_new_key = saved_b.clone();
        new_url_new_key.api_base_url = "https://api-c.example.com/v1".into();
        new_url_new_key.api_key = "sk-key-c".into();
        let res_c = store
            .compare_and_swap_config(Some(saved_b.config_version), new_url_new_key)
            .unwrap();
        let SupervisorConfigCasResult::Updated { config: saved_c, .. } = res_c else {
            panic!("expected Updated");
        };
        assert_eq!(saved_c.api_key, "sk-key-c");

        // Unconditional set_config changing api_base_url with unchanged api_key also clears it
        let mut set_stale = saved_c.clone();
        set_stale.api_base_url = "https://api-d.example.com/v1".into();
        let saved_d = store.set_config(set_stale).unwrap();
        assert_eq!(saved_d.api_key, "");
    }

    #[test]
    fn persistent_account_revocation_survives_reopen_and_isolates_scopes() {
        let dir = tempdir().unwrap();
        {
            let store = HostStore::open(dir.path()).unwrap();
            assert!(!store
                .is_account_revoked("https://chat.example.com", "host-1", "user-a")
                .unwrap());

            // Per-account revocation is scoped by (server_url, host_id, user_id)
            store
                .mark_account_revoked("https://chat.example.com/", "host-1", Some("user-a"))
                .unwrap();
            assert!(store
                .is_account_revoked("https://chat.example.com", "host-1", "user-a")
                .unwrap());
            assert!(!store
                .is_account_revoked("https://chat.example.com", "host-1", "user-b")
                .unwrap());
            assert!(!store
                .is_account_revoked("https://chat.example.com", "host-2", "user-a")
                .unwrap());
            assert!(!store
                .is_account_revoked("https://other.example.com", "host-1", "user-a")
                .unwrap());

            // Host-wide revocation (`*`) blocks any user on that host until cleared
            store
                .mark_account_revoked("https://chat.example.com", "host-2", None)
                .unwrap();
            assert!(store
                .is_account_revoked("https://chat.example.com", "host-2", "user-b")
                .unwrap());
        }

        // Reopening store preserves revocation markers across restart; clearing grant_cache does not clear them
        let store2 = HostStore::open(dir.path()).unwrap();
        store2.clear_grant_cache().unwrap();
        assert!(store2
            .is_account_revoked("https://chat.example.com", "host-1", "user-a")
            .unwrap());
        assert!(store2
            .is_account_revoked("https://chat.example.com", "host-2", "user-b")
            .unwrap());

        // Clearing specific user clears that user (and `*`), leaving other revoked users intact
        store2
            .clear_account_revoked("https://chat.example.com", "host-2", Some("user-b"))
            .unwrap();
        assert!(!store2
            .is_account_revoked("https://chat.example.com", "host-2", "user-b")
            .unwrap());
        assert!(store2
            .is_account_revoked("https://chat.example.com", "host-1", "user-a")
            .unwrap());

        store2
            .clear_account_revoked("https://chat.example.com", "host-1", Some("user-a"))
            .unwrap();
        assert!(!store2
            .is_account_revoked("https://chat.example.com", "host-1", "user-a")
            .unwrap());
    }

    #[test]
    fn save_schedule_definition_preserves_run_stats_and_created_at_on_same_id_update() {
        let dir = tempdir().unwrap();
        let store = HostStore::open(dir.path()).unwrap();

        let original_created_at = "2027-01-01T00:00:00Z".to_string();
        let initial = Schedule {
            id: "sched-m33".into(),
            conversation_id: "conv-1".into(),
            name: "Initial Check".into(),
            schedule_kind: "interval".into(),
            interval_secs: Some(300),
            cron_expr: None,
            prompt: "check status".into(),
            enabled: true,
            max_runs: Some(10),
            run_count: 0,
            next_run_at: "2027-01-01T00:05:00Z".into(),
            last_run_at: None,
            expires_at: Some("2027-02-01T00:00:00Z".into()),
            created_at: original_created_at.clone(),
            updated_at: original_created_at.clone(),
        };
        let created = store.save_schedule_definition(initial).unwrap();
        assert_eq!(created.run_count, 0);
        assert_eq!(created.last_run_at, None);
        assert_eq!(created.created_at, original_created_at);

        // Runtime tick advances run_count and sets last_run_at via upsert_schedule.
        let mut ticked = created.clone();
        ticked.run_count = 4;
        ticked.last_run_at = Some("2027-01-01T00:20:00Z".into());
        ticked.next_run_at = "2027-01-01T00:25:00Z".into();
        let ticked_saved = store.upsert_schedule(ticked).unwrap();
        assert_eq!(ticked_saved.run_count, 4);
        assert_eq!(
            ticked_saved.last_run_at.as_deref(),
            Some("2027-01-01T00:20:00Z")
        );

        // Updating definition with same id and zeroed stats preserves run_count, last_run_at, and created_at.
        let edited = Schedule {
            id: "sched-m33".into(),
            conversation_id: "conv-2".into(),
            name: "Updated Check".into(),
            schedule_kind: "cron".into(),
            interval_secs: None,
            cron_expr: Some("*/10 * * * *".into()),
            prompt: "updated prompt".into(),
            enabled: false,
            max_runs: Some(25),
            run_count: 0,
            next_run_at: "2027-01-01T00:30:00Z".into(),
            last_run_at: None,
            expires_at: Some("2027-03-01T00:00:00Z".into()),
            created_at: "2099-01-01T00:00:00Z".into(),
            updated_at: String::new(),
        };
        let saved = store.save_schedule_definition(edited).unwrap();
        assert_eq!(saved.conversation_id, "conv-2");
        assert_eq!(saved.name, "Updated Check");
        assert_eq!(saved.schedule_kind, "cron");
        assert_eq!(saved.interval_secs, None);
        assert_eq!(saved.cron_expr.as_deref(), Some("*/10 * * * *"));
        assert_eq!(saved.prompt, "updated prompt");
        assert!(!saved.enabled);
        assert_eq!(saved.max_runs, Some(25));
        assert_eq!(saved.next_run_at, "2027-01-01T00:30:00Z");
        assert_eq!(saved.run_count, 4);
        assert_eq!(saved.last_run_at.as_deref(), Some("2027-01-01T00:20:00Z"));
        assert_eq!(saved.created_at, original_created_at);

        let listed = store.list_schedules(None).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].run_count, 4);
        assert_eq!(
            listed[0].last_run_at.as_deref(),
            Some("2027-01-01T00:20:00Z")
        );
        assert_eq!(listed[0].created_at, original_created_at);
    }
}
