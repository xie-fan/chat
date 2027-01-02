//! Minimal per-CLI invocation builders and session-ID / error classification helpers
//! for Codex, Pi, DeepSeek Harness (`dsh`), and Claude Code (`claude`).
//!
//! Verified contracts:
//! - Codex:
//!     create: `codex exec --sandbox workspace-write --json [--image <abs>...] -`
//!     resume: `codex exec --sandbox workspace-write resume --json <uuid> [--image <abs>...] -`
//! - Pi:
//!     create: `pi -p --mode json [@<abs>...]`
//!     resume: `pi -p --mode json --session <uuid> [@<abs>...]` (never `--session-id`, never `--continue`)
//! - DeepSeek Harness (`deepseek` / `dsh`):
//!     create: `dsh --profile headless --json`
//!     resume: `dsh --profile headless --json --session-id <session-<uuid>>`
//! - Claude Code (`claude`):
//!     create: `claude --print --output-format json`
//!     resume: `claude --print --output-format json --resume <uuid>`
//!
//! Security & privacy:
//! - Never uses `--last`, `--continue`, ID prefixes, or dangerous approval/sandbox bypass flags.
//! - Never transmits `stderr`, thinking/reasoning blocks, or debug traces in results or error messages.

use super::cli_parse;
use crate::pa_attachments::StagedOpAttachment;
use crate::personal_agent::normalized_dir_key;
use serde::{Deserialize, Serialize};
use std::path::Path;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct DeliveredAttachmentRecord {
    pub attachment_id: String,
    pub file_name: String,
    pub mime: String,
    pub delivery: &'static str,
    pub local_path: String,
}

#[derive(Debug, Clone)]
pub(crate) struct CliInvocationSpec {
    pub args: Vec<String>,
    pub stdin_bytes: Vec<u8>,
    pub delivered_instruction: String,
    pub delivered_attachment_paths: Vec<String>,
    pub delivered_attachments: Vec<DeliveredAttachmentRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CliParseOutcome {
    Completed {
        native_session_id: String,
        native_turn_id: Option<String>,
        content: String,
    },
    Failed {
        reason_code: &'static str,
        summary: String,
        native_session_id: Option<String>,
        not_started: bool,
    },
}

/// Validates exact full native session IDs per CLI (rejects prefixes, whitespace, and leading `-`).
pub(crate) fn is_valid_cli_session_id(executor: &str, raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() || s != raw || s.starts_with('-') || s.chars().any(char::is_control) {
        return false;
    }
    match executor {
        "codex" | "pi" | "claude" => s.len() == 36 && Uuid::parse_str(s).is_ok(),
        "deepseek" => s
            .strip_prefix("session-")
            .is_some_and(|rest| rest.len() == 36 && Uuid::parse_str(rest).is_ok()),
        _ => false,
    }
}

fn append_attachment_block(instruction: &str, attachments: &[&StagedOpAttachment]) -> String {
    if attachments.is_empty() {
        return instruction.to_string();
    }
    let mut out = String::with_capacity(instruction.len() + attachments.len() * 96 + 32);
    out.push_str(instruction);
    out.push_str("\n\n[Chat Attachments]\n");
    for att in attachments {
        let label = if att.file_name.trim().is_empty() {
            att.attachment_id.as_str()
        } else {
            att.file_name.as_str()
        };
        let mime = if att.mime.trim().is_empty() {
            "application/octet-stream"
        } else {
            att.mime.as_str()
        };
        out.push_str(&format!("- {label} ({mime}): {}\n", att.local_path));
    }
    out
}

pub(crate) fn build_cli_invocation(
    executor: &str,
    kind: &str,
    native_session_id: Option<&str>,
    instruction: &str,
    attachments: &[StagedOpAttachment],
) -> Result<CliInvocationSpec, (&'static str, String)> {
    if instruction.trim().is_empty() || instruction.contains('\0') {
        return Err((
            "invalid_instruction",
            "指令为空或包含非法 NUL 字符，任务尚未启动".into(),
        ));
    }
    if kind != "create" && kind != "append" {
        return Err((
            "invalid_operation_kind",
            format!("不支持的 CLI 操作类型：{kind}"),
        ));
    }
    let resume_id = if kind == "append" {
        let Some(raw) = native_session_id.filter(|s| !s.trim().is_empty()) else {
            return Err((
                "native_session_missing",
                "续聊操作缺少绑定的原生主会话 ID，任务尚未启动".into(),
            ));
        };
        if !is_valid_cli_session_id(executor, raw) {
            return Err((
                "invalid_native_session_id",
                format!("原生会话 ID 格式无效（拒绝前缀或非法格式），任务尚未启动：{executor}"),
            ));
        }
        Some(raw)
    } else {
        None
    };

    for att in attachments {
        if att.local_path.trim().is_empty() || att.local_path.contains('\0') {
            return Err((
                "attachment_delivery_failed",
                "附件本地路径无效，任务尚未启动".into(),
            ));
        }
    }

    let delivered_attachment_paths: Vec<String> =
        attachments.iter().map(|a| a.local_path.clone()).collect();
    let make_delivered =
        |att: &StagedOpAttachment, delivery: &'static str| DeliveredAttachmentRecord {
            attachment_id: att.attachment_id.clone(),
            file_name: att.file_name.clone(),
            mime: att.mime.clone(),
            delivery,
            local_path: att.local_path.clone(),
        };

    let (args, delivered_instruction, delivered_attachments) = match executor {
        "codex" => {
            let mut image_atts = Vec::new();
            let mut other_atts = Vec::new();
            let mut delivered = Vec::with_capacity(attachments.len());
            for att in attachments {
                if att.mime.trim().to_ascii_lowercase().starts_with("image/") {
                    image_atts.push(att);
                    delivered.push(make_delivered(att, "cli_flag_image"));
                } else {
                    other_atts.push(att);
                    delivered.push(make_delivered(att, "stdin_attachment_block"));
                }
            }
            let mut args = vec![
                "exec".to_string(),
                "--sandbox".to_string(),
                "workspace-write".to_string(),
            ];
            if let Some(sid) = resume_id {
                args.push("resume".to_string());
                args.push("--json".to_string());
                args.push(sid.to_string());
            } else {
                args.push("--json".to_string());
            }
            for img in &image_atts {
                args.push("--image".to_string());
                args.push(img.local_path.clone());
            }
            args.push("-".to_string());
            let delivered_instruction = append_attachment_block(instruction, &other_atts);
            (args, delivered_instruction, delivered)
        }
        "pi" => {
            let mut args = vec!["-p".to_string(), "--mode".to_string(), "json".to_string()];
            if let Some(sid) = resume_id {
                args.push("--session".to_string());
                args.push(sid.to_string());
            }
            let mut delivered = Vec::with_capacity(attachments.len());
            for att in attachments {
                args.push(format!("@{}", att.local_path));
                delivered.push(make_delivered(att, "cli_arg_at_path"));
            }
            // Always preserve exact raw instruction bytes on stdin for Pi.
            (args, instruction.to_string(), delivered)
        }
        "deepseek" => {
            let mut args = vec![
                "--profile".to_string(),
                "headless".to_string(),
                "--json".to_string(),
            ];
            if let Some(sid) = resume_id {
                args.push("--session-id".to_string());
                args.push(sid.to_string());
            }
            let all_refs: Vec<&StagedOpAttachment> = attachments.iter().collect();
            let delivered: Vec<DeliveredAttachmentRecord> = attachments
                .iter()
                .map(|a| make_delivered(a, "stdin_attachment_block"))
                .collect();
            let delivered_instruction = append_attachment_block(instruction, &all_refs);
            (args, delivered_instruction, delivered)
        }
        "claude" => {
            let mut args = vec![
                "--print".to_string(),
                "--output-format".to_string(),
                "json".to_string(),
            ];
            if let Some(sid) = resume_id {
                args.push("--resume".to_string());
                args.push(sid.to_string());
            }
            let all_refs: Vec<&StagedOpAttachment> = attachments.iter().collect();
            let delivered: Vec<DeliveredAttachmentRecord> = attachments
                .iter()
                .map(|a| make_delivered(a, "stdin_attachment_block"))
                .collect();
            let delivered_instruction = append_attachment_block(instruction, &all_refs);
            (args, delivered_instruction, delivered)
        }
        _ => {
            return Err((
                "unsupported_harness",
                format!("不支持的 CLI Harness：{executor}"),
            ));
        }
    };

    let stdin_bytes = delivered_instruction.as_bytes().to_vec();
    Ok(CliInvocationSpec {
        args,
        stdin_bytes,
        delivered_instruction,
        delivered_attachment_paths,
        delivered_attachments,
    })
}

/// Maps internal stderr / protocol error markers to safe structured error codes & Chinese summaries.
/// Never echoes raw stderr text back to the caller.
pub(super) fn classify_internal_failure(
    executor: &str,
    kind: &str,
    exit_code: Option<i32>,
    internal_diagnostic: &str,
    had_assistant_output: bool,
) -> (&'static str, String, bool) {
    let low = internal_diagnostic.to_ascii_lowercase();
    if low.contains("not a git repository")
        || low.contains("trusted directory")
        || low.contains("inside a trusted")
        || low.contains("git repo")
    {
        return (
            "codex_untrusted_directory",
            "目标目录不是受信任的 Git 仓库（Codex 原生安全限制，已拒绝跳过检查），任务尚未启动"
                .into(),
            true,
        );
    }
    if low.contains("not logged in")
        || low.contains("login required")
        || low.contains("please login")
        || low.contains("codex login")
        || low.contains("claude login")
        || low.contains("authentication")
        || low.contains("unauthenticated")
        || low.contains("unauthorized")
        || low.contains("invalid api key")
        || low.contains("missing api key")
        || low.contains("no api key")
        || low.contains("invalid_api_key")
        || low.contains("401")
    {
        return (
            "missing_native_login",
            format!("{executor} 缺少有效的本机原生登录或鉴权凭据，请在桌面端原生完成登录后重试"),
            !had_assistant_output,
        );
    }
    if low.contains("approval required")
        || low.contains("requires approval")
        || low.contains("permission denied by user")
        || low.contains("permission_denial")
        || low.contains("needs approval")
        || low.contains("user approval")
    {
        return (
            "native_approval_required",
            format!("{executor} 操作需要原生界面审批确认，请在对应原生界面处理"),
            false,
        );
    }
    if kind == "append"
        && (low.contains("no such session")
            || low.contains("unknown session")
            || low.contains("session not found")
            || low.contains("session does not exist")
            || low.contains("session_not_found")
            || low.contains("no such thread")
            || low.contains("unknown thread")
            || low.contains("thread not found")
            || low.contains("thread does not exist")
            || low.contains("thread_not_found")
            || low.contains("no conversation found")
            || low.contains("conversation not found")
            || low.contains("session expired")
            || low.contains("invalid session"))
    {
        return (
            "native_session_unavailable",
            format!("{executor} 原生会话在本机不存在或已不可用，无法安全续聊，任务尚未启动"),
            !had_assistant_output,
        );
    }
    if let Some(code) = exit_code {
        if code != 0 {
            return (
                "cli_exit_nonzero",
                format!("{executor} 执行异常退出（退出码 {code}）"),
                false,
            );
        }
    }
    (
        "cli_turn_failed",
        format!("{executor} 未能正常完成本轮执行"),
        false,
    )
}

pub(super) fn check_session_binding(
    executor: &str,
    kind: &str,
    expected_session_id: Option<&str>,
    observed_session_id: Option<&str>,
) -> Result<String, (&'static str, String)> {
    let Some(obs) = observed_session_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err((
            "native_session_missing",
            format!("{executor} 未返回有效的原生主会话 ID，已拒绝写入结果"),
        ));
    };
    if !is_valid_cli_session_id(executor, obs) {
        return Err((
            "invalid_native_session_id",
            format!("{executor} 返回的原生会话 ID 格式不合法，已拒绝写入结果"),
        ));
    }
    if kind == "append" {
        if let Some(exp) = expected_session_id {
            if exp != obs {
                return Err((
                    "native_session_conflict",
                    format!("{executor} 返回的会话 ID 与任务绑定的原生会话不一致，已拒绝串写"),
                ));
            }
        }
    }
    Ok(obs.to_string())
}

pub(super) fn paths_match_work_dir(observed_cwd: &str, expected_work_dir: &Path) -> bool {
    let obs_path = Path::new(observed_cwd);
    let obs_canon = obs_path
        .canonicalize()
        .map(|p| normalized_dir_key(&crate::dirs::clean_path_str(&p)))
        .unwrap_or_else(|_| normalized_dir_key(observed_cwd));
    let exp_canon = expected_work_dir
        .canonicalize()
        .map(|p| normalized_dir_key(&crate::dirs::clean_path_str(&p)))
        .unwrap_or_else(|_| normalized_dir_key(&crate::dirs::clean_path_str(expected_work_dir)));
    obs_canon == exp_canon
}

pub(crate) fn parse_cli_output(
    executor: &str,
    kind: &str,
    expected_session_id: Option<&str>,
    expected_work_dir: &Path,
    exit_code: Option<i32>,
    stdout: &str,
    stderr_internal: &str,
) -> CliParseOutcome {
    match executor {
        "codex" => cli_parse::parse_codex_output(
            kind,
            expected_session_id,
            exit_code,
            stdout,
            stderr_internal,
        ),
        "pi" => cli_parse::parse_pi_output(
            kind,
            expected_session_id,
            expected_work_dir,
            exit_code,
            stdout,
            stderr_internal,
        ),
        "deepseek" => cli_parse::parse_deepseek_output(
            kind,
            expected_session_id,
            exit_code,
            stdout,
            stderr_internal,
        ),
        "claude" => cli_parse::parse_claude_output(
            kind,
            expected_session_id,
            exit_code,
            stdout,
            stderr_internal,
        ),
        _ => CliParseOutcome::Failed {
            reason_code: "unsupported_harness",
            summary: format!("不支持的 CLI Harness：{executor}"),
            native_session_id: None,
            not_started: true,
        },
    }
}
