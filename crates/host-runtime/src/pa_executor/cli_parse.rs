//! Per-CLI structured stdout/JSONL output parsers for Codex, Pi, DeepSeek Harness (`dsh`), and Claude Code (`claude`).
//!
//! Security & privacy:
//! - Extracts only public assistant outputs and verified native session IDs.
//! - Never returns raw `stderr`, thinking/reasoning blocks, or debug traces to callers.

use super::cli_protocol::{
    check_session_binding, classify_internal_failure, paths_match_work_dir, CliParseOutcome,
};
use serde_json::Value;
use std::path::Path;

pub(super) fn parse_codex_output(
    kind: &str,
    expected_session_id: Option<&str>,
    exit_code: Option<i32>,
    stdout: &str,
    stderr_internal: &str,
) -> CliParseOutcome {
    let mut thread_id: Option<String> = None;
    let mut session_conflict = false;
    let mut turn_id: Option<String> = None;
    let mut last_agent_message: Option<String> = None;
    let mut saw_turn_completed = false;
    let mut saw_turn_failed = false;
    let mut diag = String::from(stderr_internal);

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(ev_type) = v.get("type").and_then(Value::as_str) else {
            continue;
        };
        match ev_type {
            "thread.started" => {
                if let Some(tid) = v
                    .get("thread_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if let Some(ref prev) = thread_id {
                        if prev != tid {
                            session_conflict = true;
                        }
                    } else {
                        thread_id = Some(tid.to_string());
                    }
                }
            }
            "item.completed" => {
                if let Some(item) = v.get("item").and_then(Value::as_object) {
                    if item.get("type").and_then(Value::as_str) == Some("agent_message") {
                        let text = item
                            .get("text")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .or_else(|| {
                                item.get("content").and_then(Value::as_array).map(|parts| {
                                    parts
                                        .iter()
                                        .filter(|p| {
                                            matches!(
                                                p.get("type").and_then(Value::as_str),
                                                Some("text" | "output_text")
                                            )
                                        })
                                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                                        .collect::<String>()
                                })
                            });
                        if let Some(t) = text.filter(|s| !s.trim().is_empty()) {
                            last_agent_message = Some(t);
                        }
                    }
                }
            }
            "turn.completed" => {
                saw_turn_completed = true;
                if let Some(tid) = v
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    turn_id = Some(tid.to_string());
                }
            }
            "turn.failed" => {
                saw_turn_failed = true;
                if let Some(msg) = v.get("error").and_then(|e| {
                    e.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| e.as_str())
                }) {
                    diag.push('\n');
                    diag.push_str(msg);
                }
            }
            "error" => {
                if let Some(msg) = v.get("message").and_then(Value::as_str) {
                    diag.push('\n');
                    diag.push_str(msg);
                }
            }
            _ => {}
        }
    }

    if session_conflict {
        return CliParseOutcome::Failed {
            reason_code: "native_session_conflict",
            summary: "Codex 输出包含冲突的 thread_id，已拒绝串写".into(),
            native_session_id: None,
            not_started: false,
        };
    }

    if exit_code != Some(0) || saw_turn_failed {
        let (code, summary, not_started) = classify_internal_failure(
            "codex",
            kind,
            exit_code,
            &diag,
            last_agent_message.is_some(),
        );
        return CliParseOutcome::Failed {
            reason_code: code,
            summary,
            native_session_id: None,
            not_started,
        };
    }

    let sid = match check_session_binding("codex", kind, expected_session_id, thread_id.as_deref())
    {
        Ok(id) => id,
        Err((code, summary)) => {
            return CliParseOutcome::Failed {
                reason_code: code,
                summary,
                native_session_id: None,
                not_started: false,
            };
        }
    };

    if !saw_turn_completed {
        return CliParseOutcome::Failed {
            reason_code: "cli_incomplete_turn",
            summary: "Codex 进程退出但未收到 turn.completed 终态信号".into(),
            native_session_id: Some(sid),
            not_started: false,
        };
    }

    let Some(content) = last_agent_message else {
        return CliParseOutcome::Failed {
            reason_code: "empty_cli_result",
            summary: "Codex 已结束但未返回任何公开文本结果".into(),
            native_session_id: Some(sid),
            not_started: false,
        };
    };

    CliParseOutcome::Completed {
        native_session_id: sid,
        native_turn_id: turn_id,
        content,
    }
}

fn extract_pi_assistant_text(msg: &Value) -> Option<String> {
    if msg.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let content = msg.get("content")?;
    if let Some(s) = content.as_str() {
        return (!s.trim().is_empty()).then(|| s.to_string());
    }
    let parts = content.as_array()?;
    let mut joined = String::new();
    for part in parts {
        if part.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(t) = part.get("text").and_then(Value::as_str) {
                joined.push_str(t);
            }
        }
    }
    (!joined.trim().is_empty()).then_some(joined)
}

pub(super) fn parse_pi_output(
    kind: &str,
    expected_session_id: Option<&str>,
    expected_work_dir: &Path,
    exit_code: Option<i32>,
    stdout: &str,
    stderr_internal: &str,
) -> CliParseOutcome {
    let mut session_id: Option<String> = None;
    let mut session_cwd: Option<String> = None;
    let mut session_conflict = false;
    let mut last_assistant_text: Option<String> = None;
    let mut assistant_error = false;
    let mut aborted = false;
    let mut saw_agent_end = false;
    let mut last_will_retry = false;
    let mut saw_agent_settled = false;
    let mut settled_aborted = false;
    let mut turn_diag = String::new();

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(ev_type) = v.get("type").and_then(Value::as_str) else {
            continue;
        };
        match ev_type {
            "turn_start" | "agent_start" => {
                assistant_error = false;
                aborted = false;
                settled_aborted = false;
                last_will_retry = false;
                turn_diag.clear();
            }
            "session" => {
                if let Some(id) = v
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if let Some(ref prev) = session_id {
                        if prev != id {
                            session_conflict = true;
                        }
                    } else {
                        session_id = Some(id.to_string());
                    }
                }
                if session_cwd.is_none() {
                    session_cwd = v
                        .get("cwd")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
            }
            "message_end" => {
                if let Some(msg) = v.get("message") {
                    if msg.get("role").and_then(Value::as_str) == Some("assistant") {
                        if let Some(t) = extract_pi_assistant_text(msg) {
                            last_assistant_text = Some(t);
                        }
                        match msg.get("stopReason").and_then(Value::as_str) {
                            Some("aborted") => aborted = true,
                            Some("error") => {
                                assistant_error = true;
                                if let Some(em) = msg.get("errorMessage").and_then(Value::as_str) {
                                    turn_diag.push('\n');
                                    turn_diag.push_str(em);
                                }
                            }
                            Some("stop" | "length" | "toolUse") | None => {
                                assistant_error = false;
                                aborted = false;
                            }
                            _ => {}
                        }
                    }
                }
            }
            "agent_end" => {
                saw_agent_end = true;
                last_will_retry = v.get("willRetry").and_then(Value::as_bool).unwrap_or(false);
                if v.get("aborted").and_then(Value::as_bool) == Some(true)
                    || v.get("stopReason").and_then(Value::as_str) == Some("aborted")
                {
                    aborted = true;
                }
                if last_assistant_text.is_none() {
                    if let Some(msgs) = v.get("messages").and_then(Value::as_array) {
                        for m in msgs.iter().rev() {
                            if let Some(t) = extract_pi_assistant_text(m) {
                                last_assistant_text = Some(t);
                                break;
                            }
                        }
                    }
                }
            }
            "agent_settled" => {
                saw_agent_settled = true;
                if v.get("aborted").and_then(Value::as_bool) == Some(true) {
                    settled_aborted = true;
                }
            }
            "error" => {
                assistant_error = true;
                if let Some(em) = v
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| v.get("error").and_then(Value::as_str))
                {
                    turn_diag.push('\n');
                    turn_diag.push_str(em);
                }
            }
            _ => {}
        }
    }

    if session_conflict {
        return CliParseOutcome::Failed {
            reason_code: "native_session_conflict",
            summary: "Pi 输出包含冲突的 session id，已拒绝串写".into(),
            native_session_id: None,
            not_started: false,
        };
    }

    if let Some(ref cwd) = session_cwd {
        if !paths_match_work_dir(cwd, expected_work_dir) {
            return CliParseOutcome::Failed {
                reason_code: "native_session_ownership_conflict",
                summary: "Pi 会话归属目录与当前任务工作目录不一致，已拒绝写入".into(),
                native_session_id: None,
                not_started: false,
            };
        }
    }

    let diag = format!("{stderr_internal}\n{turn_diag}");

    if exit_code != Some(0) {
        let (code, summary, not_started) =
            classify_internal_failure("pi", kind, exit_code, &diag, last_assistant_text.is_some());
        return CliParseOutcome::Failed {
            reason_code: code,
            summary,
            native_session_id: None,
            not_started,
        };
    }

    let sid = match check_session_binding("pi", kind, expected_session_id, session_id.as_deref()) {
        Ok(id) => id,
        Err((code, summary)) => {
            return CliParseOutcome::Failed {
                reason_code: code,
                summary,
                native_session_id: None,
                not_started: false,
            };
        }
    };

    if aborted || settled_aborted {
        return CliParseOutcome::Failed {
            reason_code: "cli_turn_aborted",
            summary: "Pi 执行已中止（aborted）".into(),
            native_session_id: Some(sid),
            not_started: false,
        };
    }

    if assistant_error {
        let (code, summary, not_started) =
            classify_internal_failure("pi", kind, exit_code, &diag, last_assistant_text.is_some());
        return CliParseOutcome::Failed {
            reason_code: code,
            summary,
            native_session_id: Some(sid),
            not_started,
        };
    }

    if last_will_retry || (!saw_agent_end && !saw_agent_settled) {
        return CliParseOutcome::Failed {
            reason_code: "cli_incomplete_turn",
            summary: "Pi 进程退出但未进入完成终态（willRetry 或缺少结束事件）".into(),
            native_session_id: Some(sid),
            not_started: false,
        };
    }

    let Some(content) = last_assistant_text else {
        return CliParseOutcome::Failed {
            reason_code: "empty_cli_result",
            summary: "Pi 已结束但未返回任何公开文本结果".into(),
            native_session_id: Some(sid),
            not_started: false,
        };
    };

    CliParseOutcome::Completed {
        native_session_id: sid,
        native_turn_id: None,
        content,
    }
}

pub(super) fn parse_deepseek_output(
    kind: &str,
    expected_session_id: Option<&str>,
    exit_code: Option<i32>,
    stdout: &str,
    stderr_internal: &str,
) -> CliParseOutcome {
    let mut header_session_id: Option<String> = None;
    let mut final_session_id: Option<String> = None;
    let mut session_conflict = false;
    let mut saw_final = false;
    let mut final_reason_kind: Option<String> = None;
    let mut final_text: Option<String> = None;
    let mut turn_id: Option<String> = None;
    let mut diag = String::from(stderr_internal);

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(ev_type) = v.get("type").and_then(Value::as_str) else {
            continue;
        };
        match ev_type {
            "session" => {
                if let Some(sid) = v
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if let Some(ref prev) = header_session_id {
                        if prev != sid {
                            session_conflict = true;
                        }
                    } else {
                        header_session_id = Some(sid.to_string());
                    }
                }
            }
            "final" => {
                saw_final = true;
                if let Some(sid) = v
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if let Some(ref hdr) = header_session_id {
                        if hdr != sid {
                            session_conflict = true;
                        }
                    }
                    final_session_id = Some(sid.to_string());
                }
                final_reason_kind = v
                    .get("reason")
                    .and_then(|r| r.get("kind").and_then(Value::as_str).or_else(|| r.as_str()))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if let Some(err_msg) = v.get("reason").and_then(|r| r.get("error")).and_then(|e| {
                    e.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| e.get("code").and_then(Value::as_str))
                        .or_else(|| e.as_str())
                }) {
                    diag.push('\n');
                    diag.push_str(err_msg);
                }
                if let Some(tid) = v
                    .get("turnId")
                    .and_then(Value::as_str)
                    .or_else(|| v.get("turn_id").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    turn_id = Some(tid.to_string());
                }
                // Check both `text` (dsh 0.4.0-rc.2 actual output) and `answer` (official doc field).
                let text = v
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        v.get("answer")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                    })
                    .map(str::to_string);
                final_text = text;
            }
            "error" => {
                if let Some(msg) = v
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| v.get("error").and_then(Value::as_str))
                {
                    diag.push('\n');
                    diag.push_str(msg);
                }
            }
            _ => {}
        }
    }

    if session_conflict {
        return CliParseOutcome::Failed {
            reason_code: "native_session_conflict",
            summary: "DeepSeek Harness 返回的 sessionId 前后不一致，已拒绝串写".into(),
            native_session_id: None,
            not_started: false,
        };
    }

    let observed_sid = final_session_id.or(header_session_id);

    // Success strictly requires exit code 0 AND final.reason.kind == "completed".
    if exit_code != Some(0) {
        let (code, summary, not_started) =
            classify_internal_failure("deepseek", kind, exit_code, &diag, final_text.is_some());
        return CliParseOutcome::Failed {
            reason_code: code,
            summary,
            native_session_id: None,
            not_started,
        };
    }

    let sid = match check_session_binding(
        "deepseek",
        kind,
        expected_session_id,
        observed_sid.as_deref(),
    ) {
        Ok(id) => id,
        Err((code, summary)) => {
            return CliParseOutcome::Failed {
                reason_code: code,
                summary,
                native_session_id: None,
                not_started: false,
            };
        }
    };

    if !saw_final {
        return CliParseOutcome::Failed {
            reason_code: "cli_incomplete_turn",
            summary: "DeepSeek Harness 未输出 type=final 终态记录".into(),
            native_session_id: Some(sid),
            not_started: false,
        };
    }

    match final_reason_kind.as_deref() {
        Some("completed") => {}
        Some("aborted") => {
            return CliParseOutcome::Failed {
                reason_code: "cli_turn_aborted",
                summary: "DeepSeek Harness 执行已中止（aborted）".into(),
                native_session_id: Some(sid),
                not_started: false,
            };
        }
        Some("approval_required") => {
            return CliParseOutcome::Failed {
                reason_code: "native_approval_required",
                summary: "DeepSeek Harness 操作需要原生审批确认".into(),
                native_session_id: Some(sid),
                not_started: false,
            };
        }
        other => {
            let (code, mut summary, not_started) =
                classify_internal_failure("deepseek", kind, exit_code, &diag, final_text.is_some());
            if code == "cli_turn_failed" {
                if let Some(rk) = other {
                    summary = format!("DeepSeek Harness 未完成本轮执行（reason.kind={rk}）");
                }
            }
            return CliParseOutcome::Failed {
                reason_code: code,
                summary,
                native_session_id: Some(sid),
                not_started,
            };
        }
    }

    let Some(content) = final_text else {
        return CliParseOutcome::Failed {
            reason_code: "empty_cli_result",
            summary: "DeepSeek Harness 已完成但未返回任何公开文本结果".into(),
            native_session_id: Some(sid),
            not_started: false,
        };
    };

    CliParseOutcome::Completed {
        native_session_id: sid,
        native_turn_id: turn_id,
        content,
    }
}

fn parse_claude_json_object(stdout: &str) -> Option<Value> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        if v.is_object() {
            return Some(v);
        }
        if let Some(arr) = v.as_array() {
            if let Some(res) = arr
                .iter()
                .rev()
                .find(|item| item.get("type").and_then(Value::as_str) == Some("result"))
            {
                return Some(res.clone());
            }
        }
    }
    for line in trimmed.lines().rev() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(l) {
            if v.get("type").and_then(Value::as_str) == Some("result") {
                return Some(v);
            }
        }
    }
    // Fallback for a single-line JSON array truncated at the 4 MiB head boundary:
    // scan backward for trailing `"type":"result"` JSON objects inside the preserved tail.
    for (type_idx, _) in trimmed.rmatch_indices("\"type\"").take(32) {
        let after_type = trimmed[type_idx + "\"type\"".len()..].trim_start();
        let Some(after_colon) = after_type.strip_prefix(':') else {
            continue;
        };
        if !after_colon.trim_start().starts_with("\"result\"") {
            continue;
        }
        for (brace_idx, _) in trimmed[..type_idx].rmatch_indices('{').take(512) {
            let mut de =
                serde_json::Deserializer::from_str(&trimmed[brace_idx..]).into_iter::<Value>();
            if let Some(Ok(v)) = de.next() {
                if brace_idx + de.byte_offset() > type_idx
                    && v.get("type").and_then(Value::as_str) == Some("result")
                {
                    return Some(v);
                }
            }
        }
    }
    None
}

pub(super) fn parse_claude_output(
    kind: &str,
    expected_session_id: Option<&str>,
    exit_code: Option<i32>,
    stdout: &str,
    stderr_internal: &str,
) -> CliParseOutcome {
    let parsed = parse_claude_json_object(stdout);
    let mut diag = String::from(stderr_internal);

    let Some(obj) = parsed else {
        let (code, summary, not_started) =
            classify_internal_failure("claude", kind, exit_code, &diag, false);
        let final_code = if exit_code == Some(0) {
            "cli_invalid_output"
        } else {
            code
        };
        let final_summary = if exit_code == Some(0) {
            "Claude Code 未输出有效的 JSON 结果对象".to_string()
        } else {
            summary
        };
        return CliParseOutcome::Failed {
            reason_code: final_code,
            summary: final_summary,
            native_session_id: None,
            not_started,
        };
    };

    let is_result_type = obj.get("type").and_then(Value::as_str) == Some("result");
    let is_error = obj
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let subtype = obj
        .get("subtype")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let result_text = obj
        .get("result")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let session_id = obj
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let has_permission_denials = obj
        .get("permission_denials")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());

    if is_error || exit_code != Some(0) || subtype != "success" || !is_result_type {
        if let Some(ref rt) = result_text {
            diag.push('\n');
            diag.push_str(rt);
        }
        if has_permission_denials {
            diag.push_str("\npermission_denial");
        }
        if let Some(errs) = obj.get("errors").and_then(Value::as_array) {
            for e in errs {
                if let Some(s) = e.as_str() {
                    diag.push('\n');
                    diag.push_str(s);
                }
            }
        }
        let (code, mut summary, not_started) =
            classify_internal_failure("claude", kind, exit_code, &diag, false);
        if code == "cli_turn_failed" && !subtype.is_empty() && subtype != "success" {
            summary = format!("Claude Code 未能完成本轮执行（subtype={subtype}）");
        }
        return CliParseOutcome::Failed {
            reason_code: code,
            summary,
            native_session_id: None,
            not_started,
        };
    }

    let sid = match check_session_binding("claude", kind, expected_session_id, session_id) {
        Ok(id) => id,
        Err((code, summary)) => {
            return CliParseOutcome::Failed {
                reason_code: code,
                summary,
                native_session_id: None,
                not_started: false,
            };
        }
    };

    let Some(content) = result_text else {
        if has_permission_denials {
            return CliParseOutcome::Failed {
                reason_code: "native_approval_required",
                summary: "Claude Code 操作需要原生审批确认，未返回公开结果".into(),
                native_session_id: Some(sid),
                not_started: false,
            };
        }
        return CliParseOutcome::Failed {
            reason_code: "empty_cli_result",
            summary: "Claude Code 已返回 success 但结果为空".into(),
            native_session_id: Some(sid),
            not_started: false,
        };
    };

    CliParseOutcome::Completed {
        native_session_id: sid,
        native_turn_id: None,
        content,
    }
}
