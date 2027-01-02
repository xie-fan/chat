//! Built-in native tools for the Host-First Built-in Agent (`DirectApiDriver`).
//!
//! 6 focused, self-contained tools (zero external CLI/ACP harness dependency):
//! 1. `post_message`    — send chat reply (optionally attaching a local file)
//! 2. `schedule_wakeup` — register a local `once` / `interval` / `cron` wakeup
//! 3. `list_dir`        — list files and subdirectories on this host
//! 4. `read_file`       — read a UTF-8 text file with optional line range
//! 5. `write_file`      — write/create a UTF-8 text file on this host
//! 6. `run_command`     — execute a shell command with timeout & process-tree cleanup

use crate::cron::CronExpr;
use crate::guardrails::{self, WakeupMessageState};
use crate::job_object::ProcessJobGuard;
use crate::store::{HostStore, PendingReply, Schedule, StagedAttachment};
use chrono::{DateTime, Duration, Utc};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

pub const MAX_MESSAGE_CHARS: usize = 4000;
pub const MAX_MESSAGE_CHUNKS: usize = 5;
const MAX_READ_BYTES: usize = 64 * 1024;
const MAX_WRITE_BYTES: usize = 512 * 1024;
const MAX_CMD_OUTPUT_BYTES: usize = 32 * 1024;
const DEFAULT_CMD_TIMEOUT_SECS: u64 = 60;
const MAX_CMD_TIMEOUT_SECS: u64 = 300;
const SCRUBBED_HOST_ENV_KEYS: &[&str] = &[
    "DATABASE_URL",
    "JWT_SECRET",
    "AGENT_MASTER_KEY",
    "AGENT_SERVICE_TOKEN",
    "AGENT_INTERNAL_BIND",
    "CHAT_HOST_DATA_DIR",
    "CHAT_HOST_TOKEN",
    "CHAT_ACCESS_TOKEN",
    "CHAT_REFRESH_TOKEN",
    "CHAT_SUPERVISOR_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
];
const BLOCKED_CREDENTIAL_FILENAMES: &[&str] = &[
    "host-auth.json",
    "local-mcp.json",
    "host-runtime.db",
    "host-runtime.db-wal",
    "host-runtime.db-shm",
    "host-runtime.lock",
    "antigravity-sidecar-bridge.json",
    "install-id",
];

#[derive(Debug, Clone, Default)]
pub(crate) struct LocalToolPolicy {
    pub authorized_roots: Option<Vec<PathBuf>>,
    pub scrub_host_env: bool,
    pub blocked_dirs: Vec<PathBuf>,
}

pub(crate) fn is_blocked_credential_filename(p: &Path) -> bool {
    p.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|name| {
            BLOCKED_CREDENTIAL_FILENAMES.contains(&name.to_ascii_lowercase().as_str())
        })
}

pub(crate) fn is_blocked_path(p: &Path, policy: &LocalToolPolicy) -> bool {
    if crate::dirs::is_sensitive_path(p) {
        return true;
    }
    if is_blocked_credential_filename(p) {
        return true;
    }
    policy.blocked_dirs.iter().any(|dir| p.starts_with(dir))
}

fn coded_err(status: u16, code: &str, message: impl Into<String>) -> (u16, Value) {
    (status, json!({ "code": code, "error": message.into() }))
}

pub const BUILTIN_TOOL_NAMES: &[&str] = &[
    "post_message",
    "schedule_wakeup",
    "list_dir",
    "read_file",
    "write_file",
    "run_command",
];

#[derive(Debug, Clone)]
pub(crate) struct BlockedToolTracker {
    max_blocked_tool_calls: u32,
    consecutive_blocked: u32,
    blocked_tools: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockedToolRecord {
    pub count: u32,
    pub max: u32,
    pub reached_limit: bool,
}

impl BlockedToolTracker {
    pub fn new(max_blocked_tool_calls: u32) -> Self {
        Self {
            max_blocked_tool_calls: max_blocked_tool_calls.max(1),
            consecutive_blocked: 0,
            blocked_tools: Vec::new(),
        }
    }

    pub fn record_allowed(&mut self) {
        self.consecutive_blocked = 0;
    }

    pub fn record_blocked(&mut self, tool_label: impl Into<String>) -> BlockedToolRecord {
        self.consecutive_blocked = self.consecutive_blocked.saturating_add(1);
        self.blocked_tools.push(tool_label.into());
        let max = self.max_blocked_tool_calls.max(1);
        BlockedToolRecord {
            count: self.consecutive_blocked,
            max,
            reached_limit: self.consecutive_blocked >= max,
        }
    }

    pub fn into_blocked_tools(self) -> Vec<String> {
        self.blocked_tools
    }
}

pub fn builtin_tool_definitions(allow_local_tools: bool) -> Vec<Value> {
    let mut tools = vec![
        json!({
            "name": "post_message",
            "description": "向当前聊天会话发送消息（可选附带本机文件路径 file_path 上传为附件）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "content": { "type": "string", "description": "要发送的消息正文" },
                    "file_path": { "type": "string", "description": "可选：要随消息上传的本机文件路径" },
                    "conversation_id": { "type": "string", "description": "可选：目标会话 ID（聊天触发时锁定当前会话）" }
                },
                "required": [],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "schedule_wakeup",
            "description": "安排本机定时巡检或定时提醒（支持 once / interval / cron）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "任务名称" },
                    "schedule_kind": { "type": "string", "enum": ["once", "interval", "cron"] },
                    "interval_secs": { "type": "integer", "description": "interval 模式的秒数（>=60）" },
                    "cron_expr": { "type": "string", "description": "5 段 cron 表达式（如 '0 9 * * *'）" },
                    "run_at": { "type": "string", "description": "once 模式的 RFC3339 触发时间" },
                    "prompt": { "type": "string", "description": "触发时要执行的检查指令" },
                    "max_runs": { "type": "integer", "description": "可选：最大执行次数" },
                    "conversation_id": { "type": "string" }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }
        }),
    ];

    if allow_local_tools {
        tools.extend([
            json!({
                "name": "list_dir",
                "description": "列出本机指定目录中的文件与子目录（跳过敏感密钥目录）。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "目标目录路径（支持 ~，空串默认用户主目录）" },
                        "max_depth": { "type": "integer", "description": "递归深度，默认 1，最大 4" },
                        "max_entries": { "type": "integer", "description": "最多返回条目数，默认 100，最大 300" }
                    },
                    "required": [],
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "read_file",
                "description": "读取本机文本文件内容（支持指定起止行号，自动限制读取体积）。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "文件路径（支持 ~）" },
                        "start_line": { "type": "integer", "description": "起始行号（从 1 开始，可选）" },
                        "end_line": { "type": "integer", "description": "结束行号（包含，可选）" }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "write_file",
                "description": "在本机创建或覆写 UTF-8 文本文件（拒绝写入敏感凭证路径）。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "目标文件路径（支持 ~）" },
                        "content": { "type": "string", "description": "完整文本内容（最大 512 KiB）" },
                        "create_dirs": { "type": "boolean", "description": "父目录不存在时是否自动创建，默认 true" }
                    },
                    "required": ["path", "content"],
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "run_command",
                "description": "在本机指定工作目录下执行 Shell 命令并返回 stdout/stderr 与退出码（带超时保护）。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "要执行的 Shell 命令" },
                        "cwd": { "type": "string", "description": "工作目录（可选，默认用户主目录）" },
                        "timeout_secs": { "type": "integer", "description": "超时秒数，默认 60，最大 300" }
                    },
                    "required": ["command"],
                    "additionalProperties": false
                }
            }),
        ]);
    }
    tools
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallContext {
    pub brain_run_id: String,
    pub conversation_id: String,
    pub conv_type: String,
    pub source_client_msg_id: String,
    pub source_server_msg_id: Option<String>,
    pub requester_user_id: String,
    pub requester_host_role: Option<String>,
    pub trigger_kind: String,
    pub host_id: String,
    #[serde(default)]
    pub attachments: Vec<StagedAttachment>,
}

impl ToolCallContext {
    pub fn can_operate(&self) -> bool {
        self.requester_host_role
            .as_deref()
            .is_some_and(|r| matches!(r, "owner" | "operator"))
            || self.trigger_kind == "cron"
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepEvent {
    pub conversation_id: String,
    pub brain_run_id: String,
    pub phase: String,
    pub label: String,
    pub detail: Option<String>,
    pub is_error: bool,
    pub ts: i64,
}

pub trait ToolRuntimeHooks: Send + Sync {
    fn on_step(&self, s: StepEvent) -> BoxFuture<'static, ()>;
    fn on_pending_reply(&self, reply: PendingReply) -> BoxFuture<'static, ()>;
}

pub fn split_message_chunks(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.chars().count() <= MAX_MESSAGE_CHARS {
        return vec![trimmed.to_string()];
    }
    let mut chunks = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;
    for para in trimmed.split("\n\n") {
        let p_len = para.chars().count();
        if cur_len > 0 && cur_len + 2 + p_len <= MAX_MESSAGE_CHARS {
            cur.push_str("\n\n");
            cur.push_str(para);
            cur_len += 2 + p_len;
        } else if p_len <= MAX_MESSAGE_CHARS {
            if !cur.is_empty() {
                chunks.push(std::mem::take(&mut cur));
                if chunks.len() >= MAX_MESSAGE_CHUNKS {
                    return chunks;
                }
            }
            cur.push_str(para);
            cur_len = p_len;
        } else {
            if !cur.is_empty() {
                chunks.push(std::mem::take(&mut cur));
                cur_len = 0;
                if chunks.len() >= MAX_MESSAGE_CHUNKS {
                    return chunks;
                }
            }
            let mut slice = String::new();
            let mut count = 0usize;
            for ch in para.chars() {
                slice.push(ch);
                count += 1;
                if count >= MAX_MESSAGE_CHARS {
                    chunks.push(std::mem::take(&mut slice));
                    count = 0;
                    if chunks.len() >= MAX_MESSAGE_CHUNKS {
                        return chunks;
                    }
                }
            }
            if !slice.is_empty() {
                cur = slice;
                cur_len = count;
            }
        }
    }
    if !cur.is_empty() && chunks.len() < MAX_MESSAGE_CHUNKS {
        chunks.push(cur);
    }
    chunks
}

pub struct LocalToolExecutor {
    store: Arc<HostStore>,
    hooks: Arc<dyn ToolRuntimeHooks>,
    wakeup_msgs: Arc<Mutex<HashMap<String, WakeupMessageState>>>,
}

impl LocalToolExecutor {
    pub fn new(store: Arc<HostStore>, hooks: Arc<dyn ToolRuntimeHooks>) -> Self {
        Self {
            store,
            hooks,
            wakeup_msgs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn wakeup_message_state(&self, brain_run_id: &str) -> WakeupMessageState {
        self.wakeup_msgs
            .lock()
            .unwrap()
            .get(brain_run_id)
            .copied()
            .unwrap_or_default()
    }

    pub fn clear_wakeup_state(&self, brain_run_id: &str) {
        self.wakeup_msgs.lock().unwrap().remove(brain_run_id);
    }

    fn supervisor_policy(&self) -> LocalToolPolicy {
        let blocked_dir = self
            .store
            .data_dir
            .canonicalize()
            .unwrap_or_else(|_| self.store.data_dir.clone());
        LocalToolPolicy {
            authorized_roots: None,
            scrub_host_env: true,
            blocked_dirs: vec![blocked_dir],
        }
    }

    fn require_local_tools_enabled(&self, ctx: &ToolCallContext) -> Result<(), (u16, Value)> {
        guardrails::require_operator(ctx)?;
        let cfg = self.store.config().unwrap_or_default();
        if !cfg.allow_local_tools {
            return Err((
                403,
                json!({ "error": "本机原生工具已在主管设置中关闭（allow_local_tools = false）" }),
            ));
        }
        Ok(())
    }

    pub async fn execute(&self, ctx: &ToolCallContext, tool_name: &str, args: Value) -> (u16, Value) {
        let now_ms = Utc::now().timestamp_millis();
        self.hooks
            .on_step(StepEvent {
                conversation_id: ctx.conversation_id.clone(),
                brain_run_id: ctx.brain_run_id.clone(),
                phase: "tool".into(),
                label: format!("调用 {tool_name}"),
                detail: summarize_tool_args(tool_name, &args),
                is_error: false,
                ts: now_ms,
            })
            .await;

        let res = match tool_name {
            "post_message" => self.tool_post_message(ctx, args).await,
            "schedule_wakeup" => self.tool_schedule_wakeup(ctx, args),
            "list_dir" => self.tool_list_dir(ctx, args),
            "read_file" => self.tool_read_file(ctx, args),
            "write_file" => self.tool_write_file(ctx, args),
            "run_command" => self.tool_run_command(ctx, args).await,
            _ => Err((400, json!({ "error": format!("未知工具：{tool_name}") }))),
        };
        match res {
            Ok(v) => (200, v),
            Err((code, v)) => (code, v),
        }
    }

    async fn tool_post_message(
        &self,
        ctx: &ToolCallContext,
        args: Value,
    ) -> Result<Value, (u16, Value)> {
        let target_conv = args
            .get("conversation_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&ctx.conversation_id)
            .to_string();
        guardrails::validate_target_conversation(&self.store, ctx, &target_conv, "post_message")?;

        let text = args
            .get("content")
            .or_else(|| args.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let file_path = args
            .get("file_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let staged_file = if let Some(fp) = file_path {
            self.require_local_tools_enabled(ctx)?;
            let canon = crate::media::validate_outbound_file_path(fp)
                .map_err(|e| (400, json!({ "error": e })))?;
            if is_blocked_path(&canon, &self.supervisor_policy()) {
                return Err(coded_err(403, "sensitive_path", "拒绝上传敏感路径文件"));
            }
            let bytes =
                std::fs::read(&canon).map_err(|e| (400, json!({ "error": format!("读取附件失败：{e}") })))?;
            let fname = canon
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("attachment");
            let staged = crate::media::stage_bytes(&self.store.data_dir, fname, None, &bytes)
                .map_err(|e| (400, json!({ "error": e })))?;
            Some(staged)
        } else {
            None
        };

        if text.is_empty() && staged_file.is_none() {
            return Err((400, json!({ "error": "content 和 file_path 不能同时为空" })));
        }

        let chunks = if text.is_empty() {
            vec![String::new()]
        } else {
            split_message_chunks(&text)
        };
        guardrails::reserve_wakeup_message_slot(
            &self.wakeup_msgs,
            &ctx.brain_run_id,
            chunks.len() as u32,
        )?;

        let mut sent_ids = Vec::new();
        let ts = Utc::now().to_rfc3339();
        let initial_status = if ctx.source_server_msg_id.is_some()
            || ctx.source_client_msg_id.is_empty()
            || target_conv != ctx.conversation_id
        {
            "ready"
        } else {
            "waiting_echo"
        };

        for (idx, chunk) in chunks.iter().enumerate() {
            let att = if idx == 0 { staged_file.as_ref() } else { None };
            let reply = PendingReply {
                id: Uuid::new_v4().to_string(),
                conversation_id: target_conv.clone(),
                source_client_msg_id: ctx.source_client_msg_id.clone(),
                reply_to_server_msg_id: if target_conv == ctx.conversation_id {
                    ctx.source_server_msg_id.clone()
                } else {
                    None
                },
                reply_client_msg_id: Uuid::new_v4().to_string(),
                content: chunk.clone(),
                attachment_path: att.map(|a| a.local_path.clone()),
                attachment_name: att.map(|a| a.file_name.clone()),
                attachment_mime: att.map(|a| a.mime.clone()),
                status: initial_status.to_string(),
                error_text: None,
                attempts: 0,
                created_at: ts.clone(),
                updated_at: ts.clone(),
            };
            self.store
                .insert_pending_reply(&reply)
                .map_err(|e| (500, json!({ "error": e })))?;
            sent_ids.push(reply.reply_client_msg_id.clone());
            self.hooks.on_pending_reply(reply).await;
        }

        guardrails::commit_wakeup_message_slot(
            &self.wakeup_msgs,
            &ctx.brain_run_id,
            chunks.len() as u32,
            target_conv == ctx.conversation_id,
        );

        Ok(json!({
            "ok": true,
            "conversation_id": target_conv,
            "chunks": chunks.len(),
            "reply_client_msg_ids": sent_ids,
        }))
    }

    fn tool_schedule_wakeup(
        &self,
        ctx: &ToolCallContext,
        args: Value,
    ) -> Result<Value, (u16, Value)> {
        guardrails::require_operator(ctx)?;
        let target_conv = args
            .get("conversation_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&ctx.conversation_id)
            .to_string();
        guardrails::validate_target_conversation(
            &self.store,
            ctx,
            &target_conv,
            "schedule_wakeup",
        )?;

        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| (400, json!({ "error": "prompt 不能为空" })))?
            .to_string();
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("定时巡检")
            .to_string();
        let kind = args
            .get("schedule_kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if args.get("cron_expr").and_then(Value::as_str).is_some() {
                    "cron"
                } else if args.get("interval_secs").and_then(Value::as_i64).is_some() {
                    "interval"
                } else {
                    "once"
                }
            })
            .to_string();

        let now = Utc::now();
        let (interval_secs, cron_expr, next_run_at) = match kind.as_str() {
            "once" => {
                let raw = args
                    .get("run_at")
                    .or_else(|| args.get("at"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let dt = match raw {
                    Some(s) => DateTime::parse_from_rfc3339(s)
                        .map_err(|_| (400, json!({ "error": "run_at 需为有效的 RFC3339 时间" })))?
                        .with_timezone(&Utc),
                    None => now + Duration::minutes(5),
                };
                (None, None, dt.to_rfc3339())
            }
            "interval" => {
                let secs = args
                    .get("interval_secs")
                    .and_then(Value::as_i64)
                    .unwrap_or(3600);
                (Some(secs), None, (now + Duration::seconds(secs.max(60))).to_rfc3339())
            }
            "cron" => {
                let expr_str = args
                    .get("cron_expr")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| (400, json!({ "error": "cron 模式需要 cron_expr" })))?;
                let parsed = CronExpr::parse(expr_str)
                    .map_err(|e| (400, json!({ "error": format!("cron 表达式无效：{e}") })))?;
                let next = parsed
                    .next_after(now)
                    .ok_or_else(|| (400, json!({ "error": "无法计算下次 cron 触发时间" })))?;
                (None, Some(expr_str.to_string()), next.to_rfc3339())
            }
            _ => {
                return Err((
                    400,
                    json!({ "error": "schedule_kind 仅支持 once / interval / cron" }),
                ))
            }
        };

        let mut sched = Schedule {
            id: Uuid::new_v4().to_string(),
            conversation_id: target_conv,
            name,
            schedule_kind: kind,
            interval_secs,
            cron_expr,
            prompt,
            enabled: true,
            max_runs: args.get("max_runs").and_then(Value::as_i64).filter(|&n| n > 0),
            run_count: 0,
            next_run_at,
            last_run_at: None,
            expires_at: None,
            created_at: now.to_rfc3339(),
            updated_at: now.to_rfc3339(),
        };
        guardrails::validate_schedule_bounds(&self.store, &mut sched)?;
        let saved = self
            .store
            .upsert_schedule(sched)
            .map_err(|e| (500, json!({ "error": e })))?;
        Ok(json!({ "ok": true, "schedule": saved }))
    }

    fn tool_list_dir(&self, ctx: &ToolCallContext, args: Value) -> Result<Value, (u16, Value)> {
        self.require_local_tools_enabled(ctx)?;
        exec_list_dir(&args, &self.supervisor_policy())
    }

    fn tool_read_file(&self, ctx: &ToolCallContext, args: Value) -> Result<Value, (u16, Value)> {
        self.require_local_tools_enabled(ctx)?;
        exec_read_file(&args, &self.supervisor_policy())
    }

    fn tool_write_file(&self, ctx: &ToolCallContext, args: Value) -> Result<Value, (u16, Value)> {
        self.require_local_tools_enabled(ctx)?;
        exec_write_file(&args, &self.supervisor_policy())
    }

    async fn tool_run_command(
        &self,
        ctx: &ToolCallContext,
        args: Value,
    ) -> Result<Value, (u16, Value)> {
        self.require_local_tools_enabled(ctx)?;
        exec_run_command(&args, &self.supervisor_policy()).await
    }
}

pub(crate) fn exec_list_dir(args: &Value, policy: &LocalToolPolicy) -> Result<Value, (u16, Value)> {
    let raw_path = args.get("path").and_then(Value::as_str).unwrap_or("").trim();
    let root = if raw_path.is_empty() {
        if let Some(ref roots) = policy.authorized_roots {
            if roots.is_empty() {
                return Err(coded_err(403, "no_authorized_directories", "尚未配置已授权目录"));
            }
            if roots.len() > 1 {
                let entries: Vec<Value> = roots
                    .iter()
                    .map(|p| {
                        let name = p
                            .file_name()
                            .and_then(|s| s.to_str())
                            .map(str::to_owned)
                            .unwrap_or_else(|| crate::dirs::clean_path_str(p));
                        json!({
                            "name": name,
                            "path": crate::dirs::clean_path_str(p),
                            "kind": "dir",
                            "size": 0,
                        })
                    })
                    .collect();
                return Ok(json!({
                    "path": "",
                    "count": entries.len(),
                    "truncated": false,
                    "entries": entries,
                }));
            }
            roots[0].clone()
        } else {
            ::dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
        }
    } else {
        crate::dirs::expand_tilde(raw_path)
    };
    let canon = root
        .canonicalize()
        .map_err(|e| (400, json!({ "error": format!("目录不存在或无法访问：{e}") })))?;
    if is_blocked_path(&canon, policy) {
        return Err(coded_err(403, "sensitive_path", "拒绝访问敏感路径"));
    }
    if let Some(ref roots) = policy.authorized_roots {
        if roots.is_empty() {
            return Err(coded_err(403, "no_authorized_directories", "尚未配置已授权目录"));
        }
        if !crate::personal_agent::is_within_roots(&canon, roots) {
            return Err(coded_err(
                403,
                "path_outside_authorized_dirs",
                "目标目录脱离已授权目录范围",
            ));
        }
    }
    if !canon.is_dir() {
        return Err((400, json!({ "error": "目标路径不是目录" })));
    }
    let max_depth = args
        .get("max_depth")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .clamp(1, 4) as usize;
    let max_entries = args
        .get("max_entries")
        .and_then(Value::as_u64)
        .unwrap_or(100)
        .clamp(1, 300) as usize;

    let mut entries = Vec::new();
    let mut truncated = false;
    collect_dir_entries(
        &canon,
        1,
        max_depth,
        max_entries,
        policy,
        &mut entries,
        &mut truncated,
    );
    Ok(json!({
        "path": crate::dirs::clean_path_str(&canon),
        "count": entries.len(),
        "truncated": truncated,
        "entries": entries,
    }))
}

pub(crate) fn exec_read_file(args: &Value, policy: &LocalToolPolicy) -> Result<Value, (u16, Value)> {
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (400, json!({ "error": "path 不能为空" })))?;
    let expanded = crate::dirs::expand_tilde(raw_path);
    if is_blocked_path(&expanded, policy) {
        return Err(coded_err(403, "sensitive_path", "拒绝读取敏感凭证路径"));
    }
    let canon = expanded
        .canonicalize()
        .map_err(|e| (400, json!({ "error": format!("文件不存在或无法访问：{e}") })))?;
    if is_blocked_path(&canon, policy) {
        return Err(coded_err(403, "sensitive_path", "拒绝读取敏感凭证路径"));
    }
    if let Some(ref roots) = policy.authorized_roots {
        if roots.is_empty() {
            return Err(coded_err(403, "no_authorized_directories", "尚未配置已授权目录"));
        }
        if !crate::personal_agent::is_within_roots(&canon, roots) {
            return Err(coded_err(
                403,
                "path_outside_authorized_dirs",
                "目标文件脱离已授权目录范围",
            ));
        }
    }
    let meta = std::fs::metadata(&canon)
        .map_err(|e| (400, json!({ "error": format!("读取文件信息失败：{e}") })))?;
    if !meta.is_file() {
        return Err((400, json!({ "error": "目标路径不是普通文件" })));
    }
    if meta.len() > 2 * 1024 * 1024 {
        return Err((
            400,
            json!({ "error": "文件超过 2 MiB 文本读取上限，请用 run_command 分段查看" }),
        ));
    }
    let raw = std::fs::read_to_string(&canon)
        .map_err(|e| (400, json!({ "error": format!("无法以 UTF-8 文本读取该文件：{e}") })))?;
    let lines: Vec<&str> = raw.lines().collect();
    let total_lines = lines.len();
    let start = args
        .get("start_line")
        .and_then(Value::as_u64)
        .map(|n| n.max(1) as usize)
        .unwrap_or(1);
    let end = args
        .get("end_line")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).min(total_lines.max(1)))
        .unwrap_or(total_lines);

    let selected = if total_lines == 0 || start > total_lines || end < start {
        String::new()
    } else {
        lines[(start - 1)..end.min(total_lines)].join("\n")
    };
    let (content, truncated) = truncate_utf8(&selected, MAX_READ_BYTES);
    Ok(json!({
        "path": crate::dirs::clean_path_str(&canon),
        "total_lines": total_lines,
        "start_line": start,
        "end_line": end.min(total_lines),
        "truncated": truncated,
        "content": content,
    }))
}

pub(crate) fn exec_write_file(args: &Value, policy: &LocalToolPolicy) -> Result<Value, (u16, Value)> {
    exec_write_file_with_options(args, policy, false)
}

pub(crate) fn exec_write_file_with_options(
    args: &Value,
    policy: &LocalToolPolicy,
    skip_if_unchanged: bool,
) -> Result<Value, (u16, Value)> {
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (400, json!({ "error": "path 不能为空" })))?;
    let content = args
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| (400, json!({ "error": "content 必须为字符串" })))?;
    if content.len() > MAX_WRITE_BYTES {
        return Err((
            400,
            json!({ "error": format!("写入内容超过 {} KiB 上限", MAX_WRITE_BYTES / 1024) }),
        ));
    }
    let target = crate::dirs::expand_tilde(raw_path);
    if is_blocked_path(&target, policy) {
        return Err(coded_err(403, "sensitive_path", "拒绝写入敏感路径"));
    }
    if let Some(ref roots) = policy.authorized_roots {
        if roots.is_empty() {
            return Err(coded_err(403, "no_authorized_directories", "尚未配置已授权目录"));
        }
        let resolved = crate::personal_agent::resolve_nonexistent_path_within_roots(&target, roots)
            .map_err(|e| coded_err(403, "path_outside_authorized_dirs", e))?;
        if is_blocked_path(&resolved, policy) {
            return Err(coded_err(403, "sensitive_path", "拒绝写入敏感路径"));
        }
    } else {
        let resolved = crate::personal_agent::resolve_nonexistent_path(&target)
            .map_err(|e| coded_err(403, "sensitive_path", e))?;
        if is_blocked_path(&resolved, policy) {
            return Err(coded_err(403, "sensitive_path", "拒绝写入敏感路径"));
        }
    }
    match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(coded_err(403, "sensitive_path", "拒绝通过符号链接写入文件"));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err((400, json!({ "error": format!("目标路径无法访问：{e}") })));
        }
    }
    if target.exists() {
        let canon_existing = target
            .canonicalize()
            .map_err(|e| (400, json!({ "error": format!("目标路径无法访问：{e}") })))?;
        if is_blocked_path(&canon_existing, policy) {
            return Err(coded_err(403, "sensitive_path", "拒绝写入敏感路径"));
        }
        if let Some(ref roots) = policy.authorized_roots {
            if !crate::personal_agent::is_within_roots(&canon_existing, roots) {
                return Err(coded_err(
                    403,
                    "path_outside_authorized_dirs",
                    "目标文件脱离已授权目录范围",
                ));
            }
        }
        if skip_if_unchanged {
            if let Ok(meta) = std::fs::metadata(&canon_existing) {
                if meta.is_file() && meta.len() == content.len() as u64 {
                    if let Ok(existing_bytes) = std::fs::read(&canon_existing) {
                        if existing_bytes.as_slice() == content.as_bytes() {
                            return Ok(json!({
                                "ok": true,
                                "path": crate::dirs::clean_path_str(&canon_existing),
                                "bytes_written": 0,
                                "skipped_unchanged": true,
                            }));
                        }
                    }
                }
            }
        }
    }
    let create_dirs = args
        .get("create_dirs")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if let Some(parent) = target.parent() {
        let check_parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            if !parent.exists() {
                if create_dirs {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| (500, json!({ "error": format!("创建目录失败：{e}") })))?;
                } else {
                    return Err((400, json!({ "error": "父目录不存在" })));
                }
            }
            parent
        };
        let canon_parent = check_parent
            .canonicalize()
            .map_err(|e| (400, json!({ "error": format!("父目录无法访问：{e}") })))?;
        if is_blocked_path(&canon_parent, policy) {
            return Err(coded_err(403, "sensitive_path", "拒绝写入敏感目录"));
        }
        if let Some(ref roots) = policy.authorized_roots {
            if !crate::personal_agent::is_within_roots(&canon_parent, roots) {
                return Err(coded_err(
                    403,
                    "path_outside_authorized_dirs",
                    "父目录脱离已授权目录范围",
                ));
            }
        }
    }
    match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(coded_err(403, "sensitive_path", "拒绝通过符号链接写入文件"));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err((500, json!({ "error": format!("检查目标文件失败：{e}") })));
        }
    }
    std::fs::write(&target, content.as_bytes())
        .map_err(|e| (500, json!({ "error": format!("写入文件失败：{e}") })))?;
    let final_path = target
        .canonicalize()
        .map(|p| crate::dirs::clean_path_str(&p))
        .unwrap_or_else(|_| target.to_string_lossy().into_owned());
    Ok(json!({
        "ok": true,
        "path": final_path,
        "bytes_written": content.len(),
        "skipped_unchanged": false,
    }))
}

/// Verifies whether an authorized `write_file` destination already holds the exact expected bytes
/// (without modifying the file or returning any file content). Rejects unauthorized/sensitive paths.
pub(crate) fn verify_write_file_unchanged(
    raw_path: &str,
    policy: &LocalToolPolicy,
    expected_sha256: &str,
    expected_bytes: u64,
) -> Result<Value, (u16, Value)> {
    use sha2::{Digest, Sha256};

    let raw_path = raw_path.trim();
    if raw_path.is_empty() {
        return Err((400, json!({ "error": "path 不能为空" })));
    }
    if expected_bytes > MAX_WRITE_BYTES as u64 {
        return Err((
            400,
            json!({ "error": format!("校验内容超过 {} KiB 上限", MAX_WRITE_BYTES / 1024) }),
        ));
    }
    let target = crate::dirs::expand_tilde(raw_path);
    if is_blocked_path(&target, policy) {
        return Err(coded_err(403, "sensitive_path", "拒绝访问敏感路径"));
    }
    if let Some(ref roots) = policy.authorized_roots {
        if roots.is_empty() {
            return Err(coded_err(403, "no_authorized_directories", "尚未配置已授权目录"));
        }
        let resolved = crate::personal_agent::resolve_nonexistent_path_within_roots(&target, roots)
            .map_err(|e| coded_err(403, "path_outside_authorized_dirs", e))?;
        if is_blocked_path(&resolved, policy) {
            return Err(coded_err(403, "sensitive_path", "拒绝访问敏感路径"));
        }
    } else {
        let resolved = crate::personal_agent::resolve_nonexistent_path(&target)
            .map_err(|e| coded_err(403, "sensitive_path", e))?;
        if is_blocked_path(&resolved, policy) {
            return Err(coded_err(403, "sensitive_path", "拒绝访问敏感路径"));
        }
    }
    if !target.exists() {
        return Ok(json!({ "ok": true, "exists": false, "matched": false }));
    }
    let canon = target
        .canonicalize()
        .map_err(|e| (400, json!({ "error": format!("文件无法访问：{e}") })))?;
    if is_blocked_path(&canon, policy) {
        return Err(coded_err(403, "sensitive_path", "拒绝访问敏感路径"));
    }
    if let Some(ref roots) = policy.authorized_roots {
        if !crate::personal_agent::is_within_roots(&canon, roots) {
            return Err(coded_err(
                403,
                "path_outside_authorized_dirs",
                "目标文件脱离已授权目录范围",
            ));
        }
    }
    let meta = std::fs::metadata(&canon)
        .map_err(|e| (400, json!({ "error": format!("读取文件信息失败：{e}") })))?;
    if !meta.is_file() {
        return Ok(json!({
            "ok": true,
            "exists": true,
            "matched": false,
            "path": crate::dirs::clean_path_str(&canon),
        }));
    }
    if meta.len() != expected_bytes {
        return Ok(json!({
            "ok": true,
            "exists": true,
            "matched": false,
            "path": crate::dirs::clean_path_str(&canon),
        }));
    }
    let bytes = std::fs::read(&canon)
        .map_err(|e| (400, json!({ "error": format!("读取文件失败：{e}") })))?;
    let actual_hash = hex::encode(Sha256::digest(&bytes));
    Ok(json!({
        "ok": true,
        "exists": true,
        "matched": actual_hash.eq_ignore_ascii_case(expected_sha256.trim()),
        "path": crate::dirs::clean_path_str(&canon),
    }))
}

pub(crate) enum RunCommandOutcome {
    Completed(Value),
    Canceled,
}

/// Validates personal-agent direct tool path/cwd/sensitive/root constraints BEFORE durably accepting an operation.
pub(crate) fn validate_local_tool_policy(
    tool: &str,
    args: &Value,
    policy: &LocalToolPolicy,
) -> Result<(), (u16, Value)> {
    let require_roots = || -> Result<&[PathBuf], (u16, Value)> {
        match policy.authorized_roots.as_deref() {
            Some(roots) if roots.is_empty() => Err(coded_err(
                403,
                "no_authorized_directories",
                "尚未配置已授权目录",
            )),
            Some(roots) => Ok(roots),
            None => Ok(&[]),
        }
    };
    let check_existing = |raw_path: &str, must_be_dir: bool| -> Result<(), (u16, Value)> {
        let expanded = crate::dirs::expand_tilde(raw_path);
        if is_blocked_path(&expanded, policy) {
            return Err(coded_err(403, "sensitive_path", "拒绝访问敏感路径"));
        }
        let canon = expanded
            .canonicalize()
            .map_err(|e| (400, json!({ "error": format!("路径不存在或无法访问：{e}") })))?;
        if is_blocked_path(&canon, policy) {
            return Err(coded_err(403, "sensitive_path", "拒绝访问敏感路径"));
        }
        let roots = require_roots()?;
        if policy.authorized_roots.is_some() && !crate::personal_agent::is_within_roots(&canon, roots) {
            return Err(coded_err(
                403,
                "path_outside_authorized_dirs",
                "目标路径脱离已授权目录范围",
            ));
        }
        if must_be_dir && !canon.is_dir() {
            return Err((400, json!({ "error": "目标路径不是目录" })));
        }
        if !must_be_dir && !canon.is_file() {
            return Err((400, json!({ "error": "目标路径不是普通文件" })));
        }
        Ok(())
    };

    match tool {
        "list_dir" => {
            let raw_path = args.get("path").and_then(Value::as_str).unwrap_or("").trim();
            if raw_path.is_empty() {
                let _ = require_roots()?;
                Ok(())
            } else {
                check_existing(raw_path, true)
            }
        }
        "read_file" => {
            let raw_path = args
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, json!({ "error": "path 不能为空" })))?;
            check_existing(raw_path, false)
        }
        "write_file" => {
            let raw_path = args
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, json!({ "error": "path 不能为空" })))?;
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| (400, json!({ "error": "content 必须为字符串" })))?;
            if content.len() > MAX_WRITE_BYTES {
                return Err((
                    400,
                    json!({ "error": format!("写入内容超过 {} KiB 上限", MAX_WRITE_BYTES / 1024) }),
                ));
            }
            let target = crate::dirs::expand_tilde(raw_path);
            if is_blocked_path(&target, policy) {
                return Err(coded_err(403, "sensitive_path", "拒绝写入敏感路径"));
            }
            if let Some(ref roots) = policy.authorized_roots {
                if roots.is_empty() {
                    return Err(coded_err(
                        403,
                        "no_authorized_directories",
                        "尚未配置已授权目录",
                    ));
                }
                let resolved =
                    crate::personal_agent::resolve_nonexistent_path_within_roots(&target, roots)
                        .map_err(|e| coded_err(403, "path_outside_authorized_dirs", e))?;
                if is_blocked_path(&resolved, policy) {
                    return Err(coded_err(403, "sensitive_path", "拒绝写入敏感路径"));
                }
            } else {
                let resolved = crate::personal_agent::resolve_nonexistent_path(&target)
                    .map_err(|e| coded_err(403, "sensitive_path", e))?;
                if is_blocked_path(&resolved, policy) {
                    return Err(coded_err(403, "sensitive_path", "拒绝写入敏感路径"));
                }
            }
            Ok(())
        }
        "run_command" => {
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, json!({ "error": "command 不能为空" })))?;
            let _ = command;
            match args.get("cwd").and_then(Value::as_str).map(str::trim) {
                Some(s) if !s.is_empty() => check_existing(s, true),
                _ => {
                    let roots = require_roots()?;
                    if policy.authorized_roots.is_some() && roots.len() > 1 {
                        return Err((
                            400,
                            json!({ "error": "存在多个已授权目录时必须显式指定 cwd" }),
                        ));
                    }
                    Ok(())
                }
            }
        }
        _ => Err(coded_err(
            400,
            "unsupported_local_tool",
            format!("不支持的个人 Agent 本机工具 {tool}"),
        )),
    }
}

pub(crate) async fn exec_run_command(
    args: &Value,
    policy: &LocalToolPolicy,
) -> Result<Value, (u16, Value)> {
    let (_tx, rx) = tokio::sync::watch::channel(false);
    match exec_run_command_cancellable(args, policy, rx).await? {
        RunCommandOutcome::Completed(v) => Ok(v),
        RunCommandOutcome::Canceled => Err((499, json!({ "code": "canceled", "error": "命令已取消" }))),
    }
}

async fn wait_for_cancel(cancel_rx: &mut tokio::sync::watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }
    loop {
        if cancel_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
        if *cancel_rx.borrow() {
            return;
        }
    }
}

pub(crate) async fn exec_run_command_cancellable(
    args: &Value,
    policy: &LocalToolPolicy,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<RunCommandOutcome, (u16, Value)> {
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (400, json!({ "error": "command 不能为空" })))?;
    let cwd = match args.get("cwd").and_then(Value::as_str).map(str::trim) {
        Some(s) if !s.is_empty() => {
            let p = crate::dirs::expand_tilde(s);
            let canon = p
                .canonicalize()
                .map_err(|e| (400, json!({ "error": format!("工作目录无效：{e}") })))?;
            if !canon.is_dir() {
                return Err((400, json!({ "error": "cwd 不是目录" })));
            }
            canon
        }
        _ => {
            if let Some(ref roots) = policy.authorized_roots {
                match roots.len() {
                    0 => {
                        return Err(coded_err(
                            403,
                            "no_authorized_directories",
                            "尚未配置已授权目录",
                        ))
                    }
                    1 => roots[0].clone(),
                    _ => {
                        return Err((
                            400,
                            json!({ "error": "存在多个已授权目录时必须显式指定 cwd" }),
                        ))
                    }
                }
            } else {
                ::dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
            }
        }
    };
    if is_blocked_path(&cwd, policy) {
        return Err(coded_err(403, "sensitive_path", "拒绝在敏感目录中执行命令"));
    }
    if let Some(ref roots) = policy.authorized_roots {
        if roots.is_empty() {
            return Err(coded_err(403, "no_authorized_directories", "尚未配置已授权目录"));
        }
        if !crate::personal_agent::is_within_roots(&cwd, roots) {
            return Err(coded_err(
                403,
                "path_outside_authorized_dirs",
                "工作目录脱离已授权目录范围",
            ));
        }
    }
    if *cancel_rx.borrow() {
        return Ok(RunCommandOutcome::Canceled);
    }
    let timeout_secs = args
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_CMD_TIMEOUT_SECS)
        .clamp(1, MAX_CMD_TIMEOUT_SECS);

    let wrapped_command;
    let mut cmd = if cfg!(windows) {
        wrapped_command = format!(
            "try {{ [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false) }} catch {{}};\n$OutputEncoding = [System.Text.UTF8Encoding]::new($false);\n{command}"
        );
        let mut c = tokio::process::Command::new("powershell");
        c.args(["-NoProfile", "-NonInteractive", "-Command", &wrapped_command]);
        c.env("PYTHONUTF8", "1").env("PYTHONIOENCODING", "utf-8");
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            c.creation_flags(CREATE_NO_WINDOW);
        }
        c
    } else {
        let mut c = tokio::process::Command::new("sh");
        c.args(["-c", command]);
        #[cfg(unix)]
        {
            c.process_group(0);
        }
        c
    };

    if policy.scrub_host_env {
        for key in SCRUBBED_HOST_ENV_KEYS {
            cmd.env_remove(key);
        }
    }

    cmd.current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut job = ProcessJobGuard::new().ok();
    let mut child = cmd
        .spawn()
        .map_err(|e| (500, json!({ "error": format!("启动命令失败：{e}") })))?;
    if let (Some(j), Some(pid)) = (&job, child.id()) {
        let _ = j.assign_pid(pid);
    }

    let (stdout_cap, mut stdout_task) =
        spawn_pipe_reader(child.stdout.take(), MAX_CMD_OUTPUT_BYTES);
    let (stderr_cap, mut stderr_task) =
        spawn_pipe_reader(child.stderr.take(), MAX_CMD_OUTPUT_BYTES);

    let sleep_timeout = tokio::time::sleep(std::time::Duration::from_secs(timeout_secs));
    tokio::pin!(sleep_timeout);

    let (canceled, timed_out, exit_code) = tokio::select! {
        biased;
        _ = wait_for_cancel(&mut cancel_rx) => {
            let _ = child.kill().await;
            if let Some(j) = job.take() {
                j.terminate_async().await;
            }
            let _ = tokio::time::timeout(std::time::Duration::from_secs(3), child.wait()).await;
            (true, false, None)
        },
        res = child.wait() => match res {
            Ok(status) => (false, false, status.code()),
            Err(e) => return Err((500, json!({ "error": format!("等待命令退出失败：{e}") }))),
        },
        _ = &mut sleep_timeout => {
            let _ = child.kill().await;
            if let Some(j) = job.take() {
                j.terminate_async().await;
            }
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), child.wait()).await;
            (false, true, None)
        },
    };

    if canceled {
        stdout_task.abort();
        stderr_task.abort();
        return Ok(RunCommandOutcome::Canceled);
    }

    let drain_deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
    let _ = tokio::time::timeout_at(drain_deadline, async {
        let _ = tokio::join!(&mut stdout_task, &mut stderr_task);
    })
    .await;

    let (stdout, stdout_truncated) = finalize_pipe_capture(&mut stdout_task, &stdout_cap).await;
    let (stderr, stderr_truncated) = finalize_pipe_capture(&mut stderr_task, &stderr_cap).await;

    if let Some(j) = job.take() {
        j.terminate_async().await;
    }

    Ok(RunCommandOutcome::Completed(json!({
        "exit_code": exit_code,
        "timed_out": timed_out,
        "cwd": crate::dirs::clean_path_str(&cwd),
        "stdout": stdout,
        "stdout_truncated": stdout_truncated,
        "stderr": stderr,
        "stderr_truncated": stderr_truncated,
    })))
}

fn summarize_tool_args(tool_name: &str, args: &Value) -> Option<String> {
    let raw = match tool_name {
        "list_dir" | "read_file" | "write_file" => args.get("path").and_then(Value::as_str),
        "run_command" => args.get("command").and_then(Value::as_str),
        "post_message" => args.get("content").and_then(Value::as_str),
        "schedule_wakeup" => args
            .get("name")
            .or_else(|| args.get("prompt"))
            .and_then(Value::as_str),
        _ => None,
    }?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let short: String = trimmed.chars().take(80).collect();
    Some(short)
}

fn collect_dir_entries(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    max_entries: usize,
    policy: &LocalToolPolicy,
    out: &mut Vec<Value>,
    truncated: &mut bool,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<_> = rd.flatten().collect();
    items.sort_by_key(|e| e.file_name());
    for entry in items {
        if out.len() >= max_entries {
            *truncated = true;
            return;
        }
        let path = entry.path();
        if is_blocked_path(&path, policy) {
            continue;
        }
        if let Ok(canon) = path.canonicalize() {
            if is_blocked_path(&canon, policy) {
                continue;
            }
            if let Some(ref roots) = policy.authorized_roots {
                if !crate::personal_agent::is_within_roots(&canon, roots) {
                    continue;
                }
            }
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let is_dir = meta.is_dir();
        out.push(json!({
            "name": entry.file_name().to_string_lossy(),
            "path": crate::dirs::clean_path_str(&path),
            "kind": if is_dir { "dir" } else { "file" },
            "size": if is_dir { 0 } else { meta.len() },
        }));
        if is_dir && depth < max_depth {
            collect_dir_entries(&path, depth + 1, max_depth, max_entries, policy, out, truncated);
        }
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_string(), true)
}

#[derive(Default)]
struct PipeCapture {
    bytes: Vec<u8>,
    truncated: bool,
    eof: bool,
}

fn spawn_pipe_reader<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    pipe: Option<R>,
    max_bytes: usize,
) -> (Arc<Mutex<PipeCapture>>, tokio::task::JoinHandle<()>) {
    let capture = Arc::new(Mutex::new(PipeCapture::default()));
    let Some(mut r) = pipe else {
        capture.lock().unwrap().eof = true;
        let handle = tokio::spawn(async {});
        return (capture, handle);
    };
    let cap_clone = capture.clone();
    let handle = tokio::spawn(async move {
        let mut chunk = [0u8; 4096];
        loop {
            match r.read(&mut chunk).await {
                Ok(0) | Err(_) => {
                    if let Ok(mut guard) = cap_clone.lock() {
                        guard.eof = true;
                    }
                    break;
                }
                Ok(n) => {
                    if let Ok(mut guard) = cap_clone.lock() {
                        if guard.bytes.len() < max_bytes {
                            let take = n.min(max_bytes - guard.bytes.len());
                            guard.bytes.extend_from_slice(&chunk[..take]);
                            if take < n {
                                guard.truncated = true;
                            }
                        } else {
                            guard.truncated = true;
                        }
                    }
                }
            }
        }
    });
    (capture, handle)
}

async fn finalize_pipe_capture(
    task: &mut tokio::task::JoinHandle<()>,
    capture: &Arc<Mutex<PipeCapture>>,
) -> (String, bool) {
    if !task.is_finished() {
        task.abort();
        let _ = task.await;
    }
    let guard = capture.lock().unwrap();
    let truncated = guard.truncated || !guard.eof;
    let text = decode_command_output(&guard.bytes, truncated);
    (text, truncated)
}

#[cfg(windows)]
mod windows_encoding {
    pub const CP_ACP: u32 = 0;
    pub const CP_OEMCP: u32 = 1;
    pub const MB_ERR_INVALID_CHARS: u32 = 0x0000_0008;

    #[link(name = "kernel32")]
    extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            dw_flags: u32,
            lp_multi_byte_str: *const u8,
            cb_multi_byte: i32,
            lp_wide_char_str: *mut u16,
            cch_wide_char: i32,
        ) -> i32;
        #[cfg(test)]
        pub fn GetACP() -> u32;
    }

    pub fn decode_codepage(bytes: &[u8], code_page: u32, flags: u32) -> Option<String> {
        if bytes.is_empty() {
            return Some(String::new());
        }
        let in_len = i32::try_from(bytes.len()).ok()?;
        let wide_len = unsafe {
            MultiByteToWideChar(
                code_page,
                flags,
                bytes.as_ptr(),
                in_len,
                std::ptr::null_mut(),
                0,
            )
        };
        if wide_len <= 0 {
            return None;
        }
        let mut wide = vec![0u16; wide_len as usize];
        let written = unsafe {
            MultiByteToWideChar(
                code_page,
                flags,
                bytes.as_ptr(),
                in_len,
                wide.as_mut_ptr(),
                wide_len,
            )
        };
        if written <= 0 {
            return None;
        }
        wide.truncate(written as usize);
        String::from_utf16(&wide).ok()
    }

    pub fn decode_acp_or_oem(bytes: &[u8]) -> Option<String> {
        decode_codepage(bytes, CP_ACP, MB_ERR_INVALID_CHARS)
            .or_else(|| decode_codepage(bytes, CP_OEMCP, MB_ERR_INVALID_CHARS))
            .or_else(|| decode_codepage(bytes, CP_ACP, 0))
    }
}

fn decode_command_output(buf: &[u8], truncated: bool) -> String {
    if buf.is_empty() {
        return String::new();
    }
    match std::str::from_utf8(buf) {
        Ok(s) => s.to_owned(),
        Err(e) => {
            if truncated && e.error_len().is_none() {
                if let Ok(s) = std::str::from_utf8(&buf[..e.valid_up_to()]) {
                    return s.to_owned();
                }
            }
            #[cfg(windows)]
            {
                if let Some(s) = windows_encoding::decode_acp_or_oem(buf) {
                    return s;
                }
            }
            String::from_utf8_lossy(buf).into_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    struct NoopHooks;
    impl ToolRuntimeHooks for NoopHooks {
        fn on_step(&self, _s: StepEvent) -> BoxFuture<'static, ()> {
            Box::pin(async {})
        }
        fn on_pending_reply(&self, _reply: PendingReply) -> BoxFuture<'static, ()> {
            Box::pin(async {})
        }
    }

    fn make_ctx(role: Option<&str>) -> ToolCallContext {
        ToolCallContext {
            brain_run_id: "run-1".into(),
            conversation_id: "conv-1".into(),
            conv_type: "dm".into(),
            source_client_msg_id: "cmsg-1".into(),
            source_server_msg_id: Some("smsg-1".into()),
            requester_user_id: "u1".into(),
            requester_host_role: role.map(str::to_string),
            trigger_kind: "chat_message".into(),
            host_id: "h1".into(),
            attachments: vec![],
        }
    }

    #[tokio::test]
    async fn native_file_dir_and_command_tools_work_and_enforce_permissions() {
        let dir = tempdir().unwrap();
        let data_dir = dir.path().join("host-data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let store = Arc::new(HostStore::open(&data_dir).unwrap());
        let exec = LocalToolExecutor::new(store.clone(), Arc::new(NoopHooks));
        let owner_ctx = make_ctx(Some("owner"));
        let viewer_ctx = make_ctx(Some("viewer"));

        let work = dir.path().join("sandbox");
        let file_path = work.join("hello.txt");

        // Viewer is denied local write/read/command
        let (st, _) = exec
            .execute(
                &viewer_ctx,
                "write_file",
                json!({ "path": file_path.to_string_lossy(), "content": "hi" }),
            )
            .await;
        assert_eq!(st, 403);

        // Owner writes, lists, reads
        let (st, v) = exec
            .execute(
                &owner_ctx,
                "write_file",
                json!({ "path": file_path.to_string_lossy(), "content": "line1\nline2\nline3" }),
            )
            .await;
        assert_eq!(st, 200, "write_file failed: {v}");

        let (st, v) = exec
            .execute(
                &owner_ctx,
                "list_dir",
                json!({ "path": work.to_string_lossy() }),
            )
            .await;
        assert_eq!(st, 200, "list_dir failed: {v}");
        assert_eq!(v["count"].as_u64(), Some(1));

        let (st, v) = exec
            .execute(
                &owner_ctx,
                "read_file",
                json!({ "path": file_path.to_string_lossy(), "start_line": 2, "end_line": 3 }),
            )
            .await;
        assert_eq!(st, 200, "read_file failed: {v}");
        assert_eq!(v["content"].as_str(), Some("line2\nline3"));

        // Owner runs a command
        let (st, v) = exec
            .execute(
                &owner_ctx,
                "run_command",
                json!({ "command": "echo hello_builtin_tool", "cwd": work.to_string_lossy() }),
            )
            .await;
        assert_eq!(st, 200, "run_command failed: {v}");
        assert_eq!(v["exit_code"].as_i64(), Some(0));
        assert!(v["stdout"].as_str().unwrap_or("").contains("hello_builtin_tool"));

        // Disabling allow_local_tools blocks even owner
        let mut cfg = store.config().unwrap();
        cfg.allow_local_tools = false;
        store.set_config(cfg).unwrap();
        let (st, _) = exec
            .execute(
                &owner_ctx,
                "list_dir",
                json!({ "path": work.to_string_lossy() }),
            )
            .await;
        assert_eq!(st, 403);
    }

    #[tokio::test]
    async fn sensitive_paths_are_rejected() {
        let dir = tempdir().unwrap();
        let data_dir = dir.path().join("host-data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let store = Arc::new(HostStore::open(&data_dir).unwrap());
        let exec = LocalToolExecutor::new(store, Arc::new(NoopHooks));
        let owner_ctx = make_ctx(Some("owner"));
        let env_file = dir.path().join("sandbox").join(".env");
        let (st, _) = exec
            .execute(
                &owner_ctx,
                "write_file",
                json!({ "path": env_file.to_string_lossy(), "content": "SECRET=1" }),
            )
            .await;
        assert_eq!(st, 403);
    }

    #[tokio::test]
    async fn supervisor_tools_block_data_dir_credentials_and_scrub_host_env() {
        let dir = tempdir().unwrap();
        let data_dir = dir.path().join("host-data");
        let work = dir.path().join("sandbox");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let store = Arc::new(HostStore::open(&data_dir).unwrap());
        let exec = LocalToolExecutor::new(store, Arc::new(NoopHooks));
        let owner_ctx = make_ctx(Some("owner"));

        // Credential files and arbitrary files inside data_dir are blocked across all tools.
        let data_note = data_dir.join("note.txt");
        std::fs::write(&data_note, "secret-data").unwrap();
        let bridge_file = data_dir.join("antigravity-sidecar-bridge.json");
        std::fs::write(&bridge_file, "{\"token\":\"abc\"}").unwrap();
        let install_id = data_dir.join("install-id");
        std::fs::write(&install_id, "uuid-123").unwrap();
        let outside_bridge = work.join("antigravity-sidecar-bridge.json");
        std::fs::write(&outside_bridge, "{\"token\":\"abc\"}").unwrap();
        let outside_install = work.join("install-id");
        std::fs::write(&outside_install, "uuid-123").unwrap();

        for blocked in [&data_note, &bridge_file, &install_id, &outside_bridge, &outside_install] {
            let (st_read, _) = exec
                .execute(&owner_ctx, "read_file", json!({ "path": blocked.to_string_lossy() }))
                .await;
            assert_eq!(st_read, 403, "read_file must block {}", blocked.display());

            let (st_write, _) = exec
                .execute(
                    &owner_ctx,
                    "write_file",
                    json!({ "path": blocked.to_string_lossy(), "content": "x" }),
                )
                .await;
            assert_eq!(st_write, 403, "write_file must block {}", blocked.display());

            let (st_post, _) = exec
                .execute(
                    &owner_ctx,
                    "post_message",
                    json!({ "content": "hi", "file_path": blocked.to_string_lossy() }),
                )
                .await;
            assert!(
                st_post == 400 || st_post == 403,
                "post_message file_path must block {}, got {st_post}",
                blocked.display()
            );
        }

        let (st_list, _) = exec
            .execute(&owner_ctx, "list_dir", json!({ "path": data_dir.to_string_lossy() }))
            .await;
        assert_eq!(st_list, 403);

        let (st_cmd, _) = exec
            .execute(
                &owner_ctx,
                "run_command",
                json!({ "command": "echo nope", "cwd": data_dir.to_string_lossy() }),
            )
            .await;
        assert_eq!(st_cmd, 403);

        // Scrubbed env keys must not leak to LocalToolExecutor::run_command.
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        struct EnvGuard(Vec<(&'static str, Option<String>)>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                for (k, prev) in &self.0 {
                    match prev {
                        Some(v) => std::env::set_var(k, v),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
        let _lock = ENV_LOCK.lock().unwrap();
        let keys = [
            "CHAT_HOST_TOKEN",
            "CHAT_ACCESS_TOKEN",
            "CHAT_REFRESH_TOKEN",
            "CHAT_SUPERVISOR_API_KEY",
        ];
        let _guard = EnvGuard(
            keys.iter()
                .map(|&k| {
                    let prev = std::env::var(k).ok();
                    std::env::set_var(k, format!("secret_{k}"));
                    (k, prev)
                })
                .collect(),
        );

        let cmd = if cfg!(windows) {
            "Write-Output \"$env:CHAT_HOST_TOKEN|$env:CHAT_ACCESS_TOKEN|$env:CHAT_REFRESH_TOKEN|$env:CHAT_SUPERVISOR_API_KEY\""
        } else {
            "printf '%s|%s|%s|%s' \"$CHAT_HOST_TOKEN\" \"$CHAT_ACCESS_TOKEN\" \"$CHAT_REFRESH_TOKEN\" \"$CHAT_SUPERVISOR_API_KEY\""
        };
        let (st, v) = exec
            .execute(
                &owner_ctx,
                "run_command",
                json!({ "command": cmd, "cwd": work.to_string_lossy() }),
            )
            .await;
        assert_eq!(st, 200, "run_command failed: {v}");
        let stdout = v["stdout"].as_str().unwrap_or("");
        assert_eq!(stdout.trim(), "|||", "scrubbed env keys leaked: {stdout}");
    }

    #[test]
    fn write_file_and_policy_reject_empty_roots_and_dangling_symlinks_without_creating_dirs() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let canon_root = root.canonicalize().unwrap();

        // Empty authorized_roots must be rejected across write_file, verify_write_file_unchanged, and validate_local_tool_policy.
        let empty_policy = LocalToolPolicy {
            authorized_roots: Some(vec![]),
            ..Default::default()
        };
        let write_args = json!({ "path": root.join("ok.txt").to_string_lossy(), "content": "hi" });
        assert_eq!(exec_write_file(&write_args, &empty_policy).unwrap_err().0, 403);
        assert_eq!(
            verify_write_file_unchanged(&root.join("ok.txt").to_string_lossy(), &empty_policy, "00", 2)
                .unwrap_err()
                .0,
            403
        );
        assert_eq!(
            validate_local_tool_policy("write_file", &write_args, &empty_policy)
                .unwrap_err()
                .0,
            403
        );

        // Symlink checks (dangling symlink and symlinked blocked dir).
        let dangling = root.join("dangling_out.txt");
        let outside_missing = outside.join("created_via_symlink.txt");
        let symlink_ok = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&outside_missing, &dangling).is_ok()
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_file(&outside_missing, &dangling).is_ok()
            }
        };
        if symlink_ok {
            let scoped_policy = LocalToolPolicy {
                authorized_roots: Some(vec![canon_root.clone()]),
                ..Default::default()
            };
            let sup_policy = LocalToolPolicy {
                authorized_roots: None,
                scrub_host_env: true,
                blocked_dirs: vec![outside.canonicalize().unwrap()],
            };
            let dangling_args =
                json!({ "path": dangling.to_string_lossy(), "content": "pwn" });

            assert_eq!(
                exec_write_file(&dangling_args, &scoped_policy).unwrap_err().0,
                403
            );
            assert_eq!(
                exec_write_file(&dangling_args, &sup_policy).unwrap_err().0,
                403
            );
            assert_eq!(
                verify_write_file_unchanged(
                    &dangling.to_string_lossy(),
                    &scoped_policy,
                    "00",
                    3
                )
                .unwrap_err()
                .0,
                403
            );
            assert_eq!(
                validate_local_tool_policy("write_file", &dangling_args, &scoped_policy)
                    .unwrap_err()
                    .0,
                403
            );
            assert!(
                !outside_missing.exists(),
                "dangling symlink target must never be created"
            );

            // Symlinked directory pointing to a blocked directory must fail BEFORE create_dir_all creates subdirs inside it!
            let link_dir = root.join("link_to_blocked");
            let dir_link_ok = {
                #[cfg(unix)]
                {
                    std::os::unix::fs::symlink(&outside, &link_dir).is_ok()
                }
                #[cfg(windows)]
                {
                    std::os::windows::fs::symlink_dir(&outside, &link_dir).is_ok()
                }
            };
            if dir_link_ok {
                let nested = link_dir.join("should_not_exist_dir").join("file.txt");
                let nested_args =
                    json!({ "path": nested.to_string_lossy(), "content": "x", "create_dirs": true });
                assert_eq!(
                    exec_write_file(&nested_args, &sup_policy).unwrap_err().0,
                    403
                );
                assert!(
                    !outside.join("should_not_exist_dir").exists(),
                    "create_dir_all must not run before ancestor validation"
                );
            }
        }

        // On Windows without symlink privilege, also verify NTFS junctions (unprivileged reparse points).
        #[cfg(windows)]
        {
            let scoped_policy = LocalToolPolicy {
                authorized_roots: Some(vec![canon_root.clone()]),
                ..Default::default()
            };
            let sup_policy = LocalToolPolicy {
                authorized_roots: None,
                scrub_host_env: true,
                blocked_dirs: vec![outside.canonicalize().unwrap()],
            };
            let junc_link = root.join("junc_to_blocked");
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &junc_link.to_string_lossy(),
                    &outside.to_string_lossy(),
                ])
                .output();
            if status.is_ok_and(|o| o.status.success()) {
                let nested = junc_link.join("should_not_exist_junc").join("file.txt");
                let nested_args =
                    json!({ "path": nested.to_string_lossy(), "content": "x", "create_dirs": true });
                assert_eq!(
                    exec_write_file(&nested_args, &scoped_policy).unwrap_err().0,
                    403
                );
                assert_eq!(
                    exec_write_file(&nested_args, &sup_policy).unwrap_err().0,
                    403
                );
                assert_eq!(
                    validate_local_tool_policy("write_file", &nested_args, &scoped_policy)
                        .unwrap_err()
                        .0,
                    403
                );
                assert!(
                    !outside.join("should_not_exist_junc").exists(),
                    "create_dir_all must not run before junction ancestor validation"
                );
                let _ = std::fs::remove_dir(&junc_link);
            }
        }
    }

    #[test]
    fn decode_command_output_handles_truncated_utf8_and_windows_codepage() {
        // Truncated multi-byte UTF-8 sequence at cap boundary must trim cleanly without replacement char.
        let utf8_bytes = "中文测试".as_bytes();
        // 3 bytes ("中") + 2 bytes of "文"
        let partial_utf8 = &utf8_bytes[..5];
        assert_eq!(decode_command_output(partial_utf8, true), "中");

        // GBK / CP936 bytes for "中文"
        let gbk_bytes = [0xD6, 0xD0, 0xCE, 0xC4];
        #[cfg(windows)]
        {
            assert_eq!(
                windows_encoding::decode_codepage(
                    &gbk_bytes,
                    936,
                    windows_encoding::MB_ERR_INVALID_CHARS
                ),
                Some("中文".to_string())
            );
            let decoded = decode_command_output(&gbk_bytes, false);
            assert!(
                !decoded.contains('\u{FFFD}'),
                "Windows ACP decoding should not emit U+FFFD: {decoded:?}"
            );
            if unsafe { windows_encoding::GetACP() } == 936 {
                assert_eq!(decoded, "中文");
            }
        }
    }

    #[tokio::test]
    async fn run_command_bounded_drain_preserves_partial_output_and_avoids_hang() {
        let dir = tempdir().unwrap();
        let policy = LocalToolPolicy {
            authorized_roots: Some(vec![dir.path().canonicalize().unwrap()]),
            ..Default::default()
        };
        let cwd = dir.path().to_string_lossy().into_owned();

        // 1. Background child holding stdout open past 500ms drain grace while parent exits 0.
        let cmd_lingering = if cfg!(windows) {
            "Write-Output 'hello-partial'; Start-Process -NoNewWindow -FilePath cmd -ArgumentList '/c','ping -n 10 127.0.0.1 >nul'"
        } else {
            "printf 'hello-partial\\n'; (sleep 10) </dev/null 2>/dev/null &"
        };
        let started = std::time::Instant::now();
        let res = exec_run_command(
            &json!({ "command": cmd_lingering, "cwd": cwd, "timeout_secs": 10 }),
            &policy,
        )
        .await
        .unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(4),
            "run_command hung waiting on lingering stdout: {elapsed:?}"
        );
        assert_eq!(res["exit_code"].as_i64(), Some(0));
        assert!(
            res["stdout"].as_str().unwrap_or("").contains("hello-partial"),
            "partial stdout lost on lingering pipe: {res}"
        );

        // 2. Command timeout preserves already-emitted partial stdout.
        let cmd_timeout = if cfg!(windows) {
            "Write-Output 'before-timeout'; [Console]::Out.Flush(); Start-Sleep -Seconds 10"
        } else {
            "printf 'before-timeout\\n'; sleep 10"
        };
        let res = exec_run_command(
            &json!({ "command": cmd_timeout, "cwd": dir.path().to_string_lossy(), "timeout_secs": 1 }),
            &policy,
        )
        .await
        .unwrap();
        assert_eq!(res["timed_out"].as_bool(), Some(true));
        assert!(
            res["stdout"].as_str().unwrap_or("").contains("before-timeout"),
            "partial stdout lost on timeout: {res}"
        );

        // 3. Cancellation terminates command promptly and returns Canceled.
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let cmd_cancel = if cfg!(windows) {
            "Start-Sleep -Seconds 30"
        } else {
            "sleep 30"
        };
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            let _ = cancel_tx.send(true);
        });
        let cancel_started = std::time::Instant::now();
        let outcome = exec_run_command_cancellable(
            &json!({ "command": cmd_cancel, "cwd": dir.path().to_string_lossy(), "timeout_secs": 30 }),
            &policy,
            cancel_rx,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, RunCommandOutcome::Canceled));
        assert!(
            cancel_started.elapsed() < std::time::Duration::from_secs(4),
            "cancel took too long"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn run_command_windows_powershell_outputs_utf8_chinese() {
        let dir = tempdir().unwrap();
        let policy = LocalToolPolicy {
            authorized_roots: Some(vec![dir.path().canonicalize().unwrap()]),
            ..Default::default()
        };
        let res = exec_run_command(
            &json!({
                "command": "Write-Output '中文测试'",
                "cwd": dir.path().to_string_lossy(),
                "timeout_secs": 10,
            }),
            &policy,
        )
        .await
        .unwrap();
        assert_eq!(res["exit_code"].as_i64(), Some(0));
        assert!(
            res["stdout"].as_str().unwrap_or("").contains("中文测试"),
            "PowerShell UTF-8 output garbled: {res}"
        );
    }
}
