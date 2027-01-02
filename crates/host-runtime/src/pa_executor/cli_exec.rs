//! Shared execution lifecycle for local CLI Harness adapters (`codex`, `pi`, `deepseek`, `claude`).
//!
//! Responsibilities:
//! - Authorize working directory & project mapping, enforce native session-level serialization.
//! - Stage original attachments via authenticated host-op endpoint and clean them up on EVERY exit path.
//! - Spawn resolved executables directly (separate argv, zero shell interpolation, scrubbed env,
//!   Windows Job Object / Unix process group tree termination on cancel or timeout).
//! - Emit compact dispatched receipt + terminal outbox event without ever leaking stderr or thinking.

use super::cli_protocol::{
    build_cli_invocation, is_valid_cli_session_id, parse_cli_output, CliParseOutcome,
};
use super::cli_resolve::{resolve_cli_program, CLI_SCRUBBED_ENV_KEYS};
use super::format::{
    enforce_compact_json_budget, truncate_chars, MAX_PA_CONTENT_CHARS, MAX_PA_PAYLOAD_BYTES,
};
use super::{build_outbox_event, now_rfc3339, PaOperationRow, PaOutboxEvent};
use crate::daemon::HostRuntime;
use crate::job_object::ProcessJobGuard;
use crate::pa_attachments::{self, StagedOpAttachment};
use crate::personal_agent::{
    is_within_roots, normalized_dir_key, PersonalAgentLocalSettings, PersonalAgentScope,
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

const MAX_CLI_STDOUT_BYTES: usize = 4 * 1024 * 1024;
pub(super) const CLI_STDOUT_HEAD_CAP: usize = 512 * 1024;
pub(super) const CLI_STDOUT_TAIL_CAP: usize = MAX_CLI_STDOUT_BYTES - CLI_STDOUT_HEAD_CAP;
const MAX_CLI_STDERR_BYTES: usize = 64 * 1024;
const CLI_STDERR_HEAD_CAP: usize = 16 * 1024;
const CLI_STDERR_TAIL_CAP: usize = MAX_CLI_STDERR_BYTES - CLI_STDERR_HEAD_CAP;

struct StagedCleanupGuard<'a> {
    store: &'a crate::store::HostStore,
    operation_id: String,
}

impl Drop for StagedCleanupGuard<'_> {
    fn drop(&mut self) {
        pa_attachments::cleanup_operation_attachments(self.store, &self.operation_id);
    }
}

fn dir_matches_project(work_dir_key: &str, project_dirs: &[String]) -> bool {
    project_dirs.iter().any(|d| {
        let pk = normalized_dir_key(d);
        if work_dir_key == pk {
            return true;
        }
        if pk.ends_with('/') {
            work_dir_key.starts_with(&pk)
        } else {
            work_dir_key
                .strip_prefix(&pk)
                .is_some_and(|rest| rest.starts_with('/'))
        }
    })
}

fn validate_cli_work_dir(
    settings: &PersonalAgentLocalSettings,
    executor: &str,
    raw_work_dir: Option<&str>,
    expected_native_project_id: Option<&str>,
    host_data_dir: &Path,
) -> Result<PathBuf, (&'static str, String)> {
    let Some(raw_wd) = raw_work_dir.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err((
            "work_dir_required",
            "CLI 任务缺少明确的目标工作目录，任务尚未启动".into(),
        ));
    };
    let resolved = pa_attachments::resolve_harness_work_dir(raw_wd);
    let canon = resolved.canonicalize().map_err(|_| {
        (
            "work_dir_unavailable",
            "目标工作目录不存在或无法访问，任务尚未启动".into(),
        )
    })?;
    if !canon.is_dir() {
        return Err((
            "work_dir_unavailable",
            "目标工作目录不是有效目录，任务尚未启动".into(),
        ));
    }
    let blocked_data = host_data_dir
        .canonicalize()
        .unwrap_or_else(|_| host_data_dir.to_path_buf());
    let auth_roots = settings.authorized_roots();
    if auth_roots.is_empty()
        || crate::dirs::is_sensitive_path(&canon)
        || canon.starts_with(&blocked_data)
        || !is_within_roots(&canon, &auth_roots)
    {
        return Err((
            "path_outside_authorized_dirs",
            "目标工作目录不在本机已授权目录范围内，任务尚未启动".into(),
        ));
    }

    if let Some(exp_pid) = expected_native_project_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let wd_key = normalized_dir_key(&crate::dirs::clean_path_str(&canon));
        if let Some(known) = settings.projects.iter().find(|p| {
            p.source == "manual"
                && p.native_project_id.as_deref() == Some(exp_pid)
                && (p.native_harness.is_none() || p.native_harness.as_deref() == Some(executor))
        }) {
            if !known.directories.is_empty() && !dir_matches_project(&wd_key, &known.directories) {
                return Err((
                    "project_directory_conflict",
                    format!(
                        "目标项目（{exp_pid}）在本机绑定的目录与任务工作目录冲突，任务尚未启动"
                    ),
                ));
            }
        }
    }

    Ok(canon)
}

fn is_git_repository(dir: &Path) -> bool {
    let mut cur = Some(dir);
    while let Some(d) = cur {
        if d.join(".git").exists() {
            return true;
        }
        cur = d.parent();
    }
    false
}

pub(super) struct BoundedStreamCollector {
    head_cap: usize,
    tail_cap: usize,
    linear: Vec<u8>,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    overflowed: bool,
}

impl BoundedStreamCollector {
    pub(super) fn new(head_cap: usize, tail_cap: usize) -> Self {
        Self {
            head_cap,
            tail_cap,
            linear: Vec::with_capacity((head_cap + tail_cap).min(16 * 1024)),
            head: Vec::new(),
            tail: VecDeque::new(),
            overflowed: false,
        }
    }

    fn push_tail(&mut self, data: &[u8]) {
        if self.tail_cap == 0 || data.is_empty() {
            return;
        }
        if data.len() >= self.tail_cap {
            self.tail.clear();
            self.tail.extend(&data[data.len() - self.tail_cap..]);
        } else {
            let new_len = self.tail.len() + data.len();
            if new_len > self.tail_cap {
                self.tail.drain(..(new_len - self.tail_cap));
            }
            self.tail.extend(data);
        }
    }

    pub(super) fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        let total_cap = self.head_cap + self.tail_cap;
        if !self.overflowed {
            if self.linear.len() + chunk.len() <= total_cap {
                self.linear.extend_from_slice(chunk);
                return;
            }
            self.overflowed = true;
            let need_for_head = self.head_cap.saturating_sub(self.linear.len());
            let take = need_for_head.min(chunk.len());
            self.linear.extend_from_slice(&chunk[..take]);
            let rest = &chunk[take..];

            let prefix_len = self.head_cap.min(self.linear.len());
            let head_end = self.linear[..prefix_len]
                .iter()
                .rposition(|&b| b == b'\n')
                .map(|pos| pos + 1)
                .unwrap_or(prefix_len);
            let mut rem = std::mem::take(&mut self.linear);
            self.head = rem[..head_end].to_vec();
            self.push_tail(&rem[head_end..]);
            rem.clear();
            self.push_tail(rest);
            return;
        }
        self.push_tail(chunk);
    }

    pub(super) fn take_output(&mut self, drain_timed_out: bool) -> (String, bool) {
        if !self.overflowed {
            let bytes = std::mem::take(&mut self.linear);
            return (String::from_utf8_lossy(&bytes).into_owned(), drain_timed_out);
        }
        let tail_slice = self.tail.make_contiguous();
        let snapped_tail = match tail_slice.iter().position(|&b| b == b'\n') {
            Some(pos) if tail_slice[pos + 1..].iter().any(|b| !b.is_ascii_whitespace()) => {
                &tail_slice[pos + 1..]
            }
            _ => tail_slice,
        };
        let mut out = String::with_capacity(self.head.len() + snapped_tail.len() + 1);
        out.push_str(&String::from_utf8_lossy(&self.head));
        if !out.is_empty() && !out.ends_with('\n') && !snapped_tail.is_empty() {
            out.push('\n');
        }
        out.push_str(&String::from_utf8_lossy(snapped_tail));
        (out, true)
    }
}

fn spawn_bounded_stream_reader(
    mut stream: Option<impl tokio::io::AsyncRead + Unpin + Send + 'static>,
    head_cap: usize,
    tail_cap: usize,
) -> (
    tokio::task::JoinHandle<()>,
    Arc<Mutex<BoundedStreamCollector>>,
) {
    let collector = Arc::new(Mutex::new(BoundedStreamCollector::new(head_cap, tail_cap)));
    let collector_bg = collector.clone();
    let handle = tokio::spawn(async move {
        let Some(ref mut reader) = stream else {
            return;
        };
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut guard) = collector_bg.lock() {
                        guard.push(&chunk[..n]);
                    }
                }
            }
        }
    });
    (handle, collector)
}

async fn wait_cancel_signal(cancel_rx: &mut watch::Receiver<bool>) {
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

fn summary_from_content(executor: &str, content: &str) -> String {
    let first_line = content
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let raw = if first_line.is_empty() {
        format!("{executor} 已完成本轮执行")
    } else {
        format!("{executor}：{first_line}")
    };
    let (short, truncated) = truncate_chars(&raw, 397);
    if truncated {
        format!("{short}...")
    } else {
        short
    }
}

impl HostRuntime {
    fn finish_cli_failure(
        &self,
        scope: &PersonalAgentScope,
        op: &PaOperationRow,
        not_started: bool,
        reason_code: &str,
        summary: &str,
        native_session_id: Option<String>,
        extra: Value,
    ) {
        let mut map = match extra {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        map.insert("source".into(), json!("host_cli"));
        map.insert("not_started".into(), json!(not_started));
        map.insert("reason_code".into(), json!(reason_code));
        map.insert("error_code".into(), json!(reason_code));
        map.insert("error".into(), json!(summary));
        map.insert("executor".into(), json!(op.executor));
        let payload = enforce_compact_json_budget(Value::Object(map), MAX_PA_PAYLOAD_BYTES);
        let result_str = serde_json::to_string(&payload).ok();
        let mut ev = build_outbox_event(scope, op, "failed", summary, summary, payload);
        if native_session_id.is_some() {
            ev.native_session_id = native_session_id;
        }
        let _ = self.store.pa_finish_operation_with_event(
            scope,
            &op.operation_id,
            "failed",
            Some(summary),
            result_str.as_deref(),
            Some(reason_code),
            Some(summary),
            &ev,
        );
    }

    fn finish_cli_canceled_before_start(
        &self,
        scope: &PersonalAgentScope,
        op: &PaOperationRow,
        summary: &str,
    ) {
        let ev = build_outbox_event(
            scope,
            op,
            "canceled",
            summary,
            "",
            json!({
                "source": "host_cli",
                "executor": op.executor,
                "stopped": true,
                "canceled_before_start": true,
            }),
        );
        let _ = self.store.pa_finish_operation_with_event(
            scope,
            &op.operation_id,
            "canceled",
            Some(summary),
            None,
            None,
            None,
            &ev,
        );
    }

    pub(super) async fn execute_cli_harness_operation(
        &self,
        scope: &PersonalAgentScope,
        op: &PaOperationRow,
        req_val: &Value,
        settings: &PersonalAgentLocalSettings,
        mut cancel_rx: watch::Receiver<bool>,
    ) {
        let _cleanup_guard = StagedCleanupGuard {
            store: &self.store,
            operation_id: op.operation_id.clone(),
        };

        let work_dir_raw = req_val
            .get("work_dir")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let expected_native_project_id = req_val
            .get("native_project_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let instruction = req_val
            .get("instruction")
            .and_then(Value::as_str)
            .unwrap_or("");

        // 1. Validate authorized working directory & project boundary.
        let canon_work_dir = match validate_cli_work_dir(
            settings,
            &op.executor,
            work_dir_raw,
            expected_native_project_id,
            &self.data_dir,
        ) {
            Ok(d) => d,
            Err((code, msg)) => {
                self.finish_cli_failure(
                    scope,
                    op,
                    true,
                    code,
                    &msg,
                    None,
                    json!({ "work_dir": work_dir_raw }),
                );
                return;
            }
        };

        // 2. Enforce native session-level serialization (busy session queues follow-up on host too).
        let session_lock_key = format!(
            "{}|{}|{}|{}|{}",
            scope.server_url,
            scope.host_id,
            scope.account_user_id,
            op.executor,
            op.native_session_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&op.task_id)
        );
        let session_mutex = self.acquire_pa_session_mutex(&session_lock_key);
        let _session_guard = tokio::select! {
            biased;
            _ = wait_cancel_signal(&mut cancel_rx) => {
                let summary = format!("操作在等待会话锁期间已被取消（{}）", op.executor);
                self.finish_cli_canceled_before_start(scope, op, &summary);
                return;
            }
            guard = session_mutex.lock() => guard,
        };
        if *cancel_rx.borrow() {
            let summary = format!("操作在获取会话锁后已被取消（{}）", op.executor);
            self.finish_cli_canceled_before_start(scope, op, &summary);
            return;
        }

        // 3. Validate kind & native session ID rules before doing any work.
        if op.kind == "create"
            && op
                .native_session_id
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            self.finish_cli_failure(
                scope,
                op,
                true,
                "native_session_conflict",
                "新建操作携带了冲突的已有原生会话 ID，任务尚未启动",
                None,
                json!({}),
            );
            return;
        }
        if op.kind == "append" {
            match op
                .native_session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                None => {
                    self.finish_cli_failure(
                        scope,
                        op,
                        true,
                        "native_session_missing",
                        "续聊操作缺少绑定的原生主会话 ID，任务尚未启动",
                        None,
                        json!({}),
                    );
                    return;
                }
                Some(sid) if !is_valid_cli_session_id(&op.executor, sid) => {
                    self.finish_cli_failure(
                        scope,
                        op,
                        true,
                        "invalid_native_session_id",
                        "续聊原生会话 ID 格式无效（拒绝短前缀或非法格式），任务尚未启动",
                        None,
                        json!({}),
                    );
                    return;
                }
                Some(_) => {}
            }
        }

        // 4. Codex requires a trusted Git repository (never pass --skip-git-repo-check).
        if op.executor == "codex" && !is_git_repository(&canon_work_dir) {
            self.finish_cli_failure(
                scope,
                op,
                true,
                "codex_untrusted_directory",
                "目标工作目录不是受信任的 Git 仓库（Codex 要求真实 Git 仓库且不跳过安全检查），任务尚未启动",
                None,
                json!({ "work_dir": crate::dirs::clean_path_str(&canon_work_dir) }),
            );
            return;
        }

        // 5. Resolve CLI executable strictly from OS PATH (or isolated test path), forbidding CWD/work_dir/authorized dirs.
        let mut forbidden_dirs = settings.authorized_roots();
        forbidden_dirs.push(canon_work_dir.clone());
        forbidden_dirs.push(self.data_dir.clone());
        let resolved_prog = match resolve_cli_program(
            &op.executor,
            self.cli_search_paths_override(),
            &forbidden_dirs,
        ) {
            Ok(p) => p,
            Err(err) => {
                self.finish_cli_failure(
                    scope,
                    op,
                    true,
                    err.code(),
                    err.message(),
                    None,
                    json!({ "work_dir": crate::dirs::clean_path_str(&canon_work_dir) }),
                );
                return;
            }
        };

        // 6. Stage authorized original attachments strictly inside authorized work_dir.
        let attachment_ids: Vec<String> = req_val
            .get("attachment_ids")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let staged_files: Vec<StagedOpAttachment> = if attachment_ids.is_empty() {
            Vec::new()
        } else {
            let Some(host_token) = self
                .current_auth()
                .and_then(|a| a.host_token)
                .filter(|t| !t.trim().is_empty())
            else {
                self.finish_cli_failure(
                    scope,
                    op,
                    true,
                    "attachment_forbidden",
                    "宿主机缺少有效配对凭据，无法下载受限原件附件，任务尚未启动",
                    None,
                    json!({}),
                );
                return;
            };
            let stage_res = tokio::select! {
                biased;
                _ = wait_cancel_signal(&mut cancel_rx) => {
                    let summary = format!("操作在准备附件阶段已被取消（{}）", op.executor);
                    self.finish_cli_canceled_before_start(scope, op, &summary);
                    return;
                }
                res = pa_attachments::stage_operation_attachments(
                    &self.store,
                    &scope.server_url,
                    &host_token,
                    &op.task_id,
                    &op.operation_id,
                    &attachment_ids,
                    work_dir_raw,
                    settings,
                    &self.data_dir,
                ) => res,
            };
            match stage_res {
                Ok(batch) => batch.files,
                Err((code, msg)) => {
                    self.finish_cli_failure(
                        scope,
                        op,
                        true,
                        &code,
                        &msg,
                        None,
                        json!({ "work_dir": crate::dirs::clean_path_str(&canon_work_dir) }),
                    );
                    return;
                }
            }
        };

        // Verify staged attachment ownership & readability before invoking CLI (especially Pi @path).
        for att in &staged_files {
            let p = Path::new(&att.local_path);
            let ok = p
                .canonicalize()
                .ok()
                .is_some_and(|cp| cp.is_file() && cp.starts_with(&canon_work_dir));
            if !ok {
                self.finish_cli_failure(
                    scope,
                    op,
                    true,
                    "attachment_dir_unauthorized",
                    "临时附件文件不在目标工作目录内或不可读，任务尚未启动",
                    None,
                    json!({}),
                );
                return;
            }
        }

        // 7. Build per-CLI argv & exact verbatim stdin bytes.
        let spec = match build_cli_invocation(
            &op.executor,
            &op.kind,
            op.native_session_id.as_deref(),
            instruction,
            &staged_files,
        ) {
            Ok(s) => s,
            Err((code, msg)) => {
                self.finish_cli_failure(scope, op, true, code, &msg, None, json!({}));
                return;
            }
        };

        // 8. Re-check cancel flag and live authorization right before spawning child process.
        if *cancel_rx.borrow()
            || self
                .store
                .pa_get_operation(scope, &op.operation_id)
                .ok()
                .flatten()
                .is_some_and(|(latest, _)| latest.cancel_requested)
        {
            let summary = format!("操作在启动 {} 前已被取消", op.executor);
            self.finish_cli_canceled_before_start(scope, op, &summary);
            return;
        }
        if let Err((code, msg)) = self.verify_live_execution_auth(scope, op) {
            self.finish_cli_failure(scope, op, true, &code, &msg, None, json!({}));
            return;
        }

        // 9. Spawn child process directly (no shell), scrubbed env, process-tree job guard.
        let mut cmd = tokio::process::Command::new(&resolved_prog.program);
        cmd.args(&resolved_prog.prefix_args)
            .args(&spec.args)
            .current_dir(&canon_work_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(test)]
        for (k, v) in self.cli_test_seed_env() {
            cmd.env(k, v);
        }
        for key in CLI_SCRUBBED_ENV_KEYS {
            cmd.env_remove(key);
        }
        // 仅向 Chat 主动派发的 CLI 子进程注入非敏感操作关联标记：
        // 供本机托管 Hook 源头抑制冗余 done 回报，并在 approval/question 时携带受服务端复核的关联线索。
        cmd.env("CHAT_PA_MANAGED_EXEC", "1")
            .env("CHAT_PA_MANAGED_EXECUTOR", &op.executor)
            .env("CHAT_PA_MANAGED_TASK_ID", &op.task_id)
            .env("CHAT_PA_MANAGED_OP_ID", &op.operation_id);
        if let Some(home) = self.home_dir_override_ref() {
            cmd.env("HOME", home);
            #[cfg(windows)]
            cmd.env("USERPROFILE", home);
        }
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }

        let mut job = ProcessJobGuard::new().ok();
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                self.finish_cli_failure(
                    scope,
                    op,
                    true,
                    "cli_spawn_failed",
                    &format!("启动 {} 进程失败：{e}", op.executor),
                    None,
                    json!({ "cli_mode": resolved_prog.mode }),
                );
                return;
            }
        };
        if let (Some(j), Some(pid)) = (&job, child.id()) {
            let _ = j.assign_pid(pid);
        }

        // 10. Emit dispatched receipt event: keep verbatim delivered instruction in `content`
        //     (independent of 64 KiB JSON metadata budget) and compact attachment delivery records in `payload`.
        let instr_sha = hex::encode(Sha256::digest(&spec.stdin_bytes));
        let (delivered_content, delivered_truncated) =
            truncate_chars(&spec.delivered_instruction, MAX_PA_CONTENT_CHARS);
        let dispatch_summary = format!("指令已送达 {}，正在本机执行", op.executor);
        let dispatch_payload = enforce_compact_json_budget(
            json!({
                "source": "host_cli",
                "dispatched_to_native": true,
                "waiting_for_hook": false,
                "executor": op.executor,
                "cli_mode": resolved_prog.mode,
                "work_dir": crate::dirs::clean_path_str(&canon_work_dir),
                "attachment_count": spec.delivered_attachment_paths.len(),
                "delivered_attachments": spec.delivered_attachments,
                "delivered_instruction_bytes": spec.stdin_bytes.len(),
                "delivered_instruction_sha256": instr_sha,
                "delivered_instruction_truncated": delivered_truncated,
            }),
            MAX_PA_PAYLOAD_BYTES,
        );
        let ts = now_rfc3339();
        let dispatch_ev = PaOutboxEvent {
            event_id: format!("pa:{}:dispatched", op.operation_id),
            server_url: scope.server_url.clone(),
            host_id: scope.host_id.clone(),
            account_user_id: scope.account_user_id.clone(),
            task_id: op.task_id.clone(),
            operation_id: op.operation_id.clone(),
            kind: "running".to_string(),
            native_session_id: op.native_session_id.clone(),
            native_turn_id: None,
            summary: dispatch_summary.clone(),
            content: delivered_content,
            artifacts_json: "[]".to_string(),
            payload_json: dispatch_payload.to_string(),
            occurred_at: ts.clone(),
            acked_at: None,
            attempts: 0,
            last_sent_at: None,
            created_at: ts,
        };
        let _ = self.store.pa_mark_operation_dispatched(
            scope,
            &op.operation_id,
            Some(&dispatch_summary),
            serde_json::to_string(&dispatch_payload).ok().as_deref(),
            &dispatch_ev,
        );
        let rt_flush = self.clone();
        tokio::spawn(async move {
            rt_flush.flush_pa_outbox().await;
        });

        // 11. Concurrently feed exact stdin bytes and read bounded stdout/stderr.
        let stdin_pipe = child.stdin.take();
        let stdin_bytes = spec.stdin_bytes;
        let stdin_task = tokio::spawn(async move {
            if let Some(mut stdin) = stdin_pipe {
                let _ = stdin.write_all(&stdin_bytes).await;
                let _ = stdin.shutdown().await;
            }
        });
        let (mut stdout_task, stdout_collector) = spawn_bounded_stream_reader(
            child.stdout.take(),
            CLI_STDOUT_HEAD_CAP,
            CLI_STDOUT_TAIL_CAP,
        );
        let (mut stderr_task, stderr_collector) = spawn_bounded_stream_reader(
            child.stderr.take(),
            CLI_STDERR_HEAD_CAP,
            CLI_STDERR_TAIL_CAP,
        );

        let timeout = self.cli_execution_timeout();
        let timeout_sleep = tokio::time::sleep(timeout);
        tokio::pin!(timeout_sleep);

        let (canceled, timed_out, exit_code) = tokio::select! {
            biased;
            _ = wait_cancel_signal(&mut cancel_rx) => {
                let _ = child.kill().await;
                if let Some(j) = job.take() {
                    j.terminate_async().await;
                }
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                (true, false, None)
            }
            _ = &mut timeout_sleep => {
                let _ = child.kill().await;
                if let Some(j) = job.take() {
                    j.terminate_async().await;
                }
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                (false, true, None)
            }
            res = child.wait() => match res {
                Ok(status) => (false, false, status.code()),
                Err(_) => (false, false, None),
            },
        };

        stdin_task.abort();

        if canceled {
            stdout_task.abort();
            stderr_task.abort();
            let summary = format!("{} 执行已被中止（进程树已终止）", op.executor);
            let payload = enforce_compact_json_budget(
                json!({
                    "source": "host_cli",
                    "executor": op.executor,
                    "stopped": true,
                    "canceled_by_process_tree_kill": true,
                }),
                MAX_PA_PAYLOAD_BYTES,
            );
            let result_str = serde_json::to_string(&payload).ok();
            let ev = build_outbox_event(scope, op, "canceled", &summary, "", payload);
            let _ = self.store.pa_finish_operation_with_event(
                scope,
                &op.operation_id,
                "canceled",
                Some(&summary),
                result_str.as_deref(),
                None,
                None,
                &ev,
            );
            return;
        }

        if timed_out {
            stdout_task.abort();
            stderr_task.abort();
            self.finish_cli_failure(
                scope,
                op,
                false,
                "cli_timed_out",
                &format!("{} 执行超时（已终止进程树）", op.executor),
                None,
                json!({
                    "timed_out": true,
                    "timeout_secs": timeout.as_secs(),
                }),
            );
            return;
        }

        let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let (stdout_res, stderr_res) = tokio::join!(
            tokio::time::timeout_at(drain_deadline, &mut stdout_task),
            tokio::time::timeout_at(drain_deadline, &mut stderr_task),
        );
        let stdout_drain_timed_out = stdout_res.is_err();
        if stdout_drain_timed_out {
            stdout_task.abort();
        }
        let stderr_drain_timed_out = stderr_res.is_err();
        if stderr_drain_timed_out {
            stderr_task.abort();
        }
        if let Some(j) = job.take() {
            j.terminate_async().await;
        }
        let (stdout, stdout_truncated) = stdout_collector
            .lock()
            .map(|mut g| g.take_output(stdout_drain_timed_out))
            .unwrap_or_default();
        let (stderr_internal, _) = stderr_collector
            .lock()
            .map(|mut g| g.take_output(stderr_drain_timed_out))
            .unwrap_or_default();

        // 12. Parse verified public output (zero stderr or thinking leakage).
        match parse_cli_output(
            &op.executor,
            &op.kind,
            op.native_session_id.as_deref(),
            &canon_work_dir,
            exit_code,
            &stdout,
            &stderr_internal,
        ) {
            CliParseOutcome::Completed {
                native_session_id,
                native_turn_id,
                content,
            } => {
                let (bounded_content, content_truncated) =
                    truncate_chars(&content, MAX_PA_CONTENT_CHARS);
                let summary = summary_from_content(&op.executor, &bounded_content);
                let payload = enforce_compact_json_budget(
                    json!({
                        "source": "host_cli",
                        "executor": op.executor,
                        "cli_mode": resolved_prog.mode,
                        "exit_code": exit_code,
                        "native_session_id": native_session_id,
                        "attachment_count": spec.delivered_attachment_paths.len(),
                        "content_chars": bounded_content.chars().count(),
                        "content_truncated": content_truncated || stdout_truncated,
                        "delivered_instruction_sha256": instr_sha,
                    }),
                    MAX_PA_PAYLOAD_BYTES,
                );
                let result_str = serde_json::to_string(&payload).ok();
                let mut ev =
                    build_outbox_event(scope, op, "completed", &summary, &bounded_content, payload);
                ev.native_session_id = Some(native_session_id);
                ev.native_turn_id = native_turn_id;
                let _ = self.store.pa_finish_operation_with_event(
                    scope,
                    &op.operation_id,
                    "completed",
                    Some(&summary),
                    result_str.as_deref(),
                    None,
                    None,
                    &ev,
                );
            }
            CliParseOutcome::Failed {
                reason_code,
                summary,
                native_session_id,
                not_started,
            } => {
                self.finish_cli_failure(
                    scope,
                    op,
                    not_started,
                    reason_code,
                    &summary,
                    native_session_id,
                    json!({
                        "cli_mode": resolved_prog.mode,
                        "exit_code": exit_code,
                        "attachment_count": spec.delivered_attachment_paths.len(),
                    }),
                );
            }
        }
    }
}
