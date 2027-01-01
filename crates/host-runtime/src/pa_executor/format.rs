//! Compact event/result formatting and legacy outbox normalization for Personal Agent (`personal_agent_v1`).
//!
//! Guarantees that `content` holds the full authorized visible body text while `payload` and
//! `result_json` carry strictly bounded metadata well under the server's 64 KiB JSON cap.

use crate::pa_executor::PaOutboxEvent;
use serde_json::{json, Map, Value};

pub(crate) const MAX_PA_PAYLOAD_BYTES: usize = 32 * 1024;
pub(crate) const MAX_PA_SUMMARY_CHARS: usize = 4_000;
pub(crate) const MAX_PA_CONTENT_CHARS: usize = 180_000;
const MAX_COMPACT_META_STR_CHARS: usize = 1_024;

pub(crate) struct FormattedToolOutcome {
    pub final_status: &'static str,
    pub summary: String,
    pub content: String,
    pub payload: Value,
    pub compact_result: Value,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

pub(crate) struct NormalizedOutboxEvent {
    pub summary: String,
    pub content: String,
    pub artifacts: Value,
    pub payload: Value,
}

fn json_byte_len(v: &Value) -> usize {
    serde_json::to_vec(v).map(|b| b.len()).unwrap_or(usize::MAX)
}

pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> (String, bool) {
    let mut iter = s.char_indices();
    match iter.nth(max_chars) {
        None => (s.to_string(), false),
        Some((byte_idx, _)) => (s[..byte_idx].to_string(), true),
    }
}

fn truncate_summary(s: &str) -> String {
    let (out, truncated) = truncate_chars(s.trim(), MAX_PA_SUMMARY_CHARS.saturating_sub(3));
    if truncated {
        format!("{out}...")
    } else {
        out
    }
}

fn format_dir_entries_content(result: &Value) -> (String, bool) {
    let Some(entries) = result.get("entries").and_then(Value::as_array) else {
        return (String::new(), false);
    };
    let mut out = String::new();
    for entry in entries {
        let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("file");
        let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
        let path = entry.get("path").and_then(Value::as_str).unwrap_or("");
        let size = entry.get("size").and_then(Value::as_u64).unwrap_or(0);
        if !out.is_empty() {
            out.push('\n');
        }
        if kind == "dir" {
            out.push_str("[dir] ");
            out.push_str(name);
            if !path.is_empty() && path != name {
                out.push_str("  ");
                out.push_str(path);
            }
        } else {
            out.push_str("[file] ");
            out.push_str(name);
            out.push_str(&format!(" ({size} B)"));
            if !path.is_empty() && path != name {
                out.push_str("  ");
                out.push_str(path);
            }
        }
    }
    truncate_chars(&out, MAX_PA_CONTENT_CHARS)
}

fn format_run_command_content(result: &Value) -> (String, bool) {
    let stdout = result.get("stdout").and_then(Value::as_str).unwrap_or("");
    let stderr = result.get("stderr").and_then(Value::as_str).unwrap_or("");
    let stdout_trunc = result
        .get("stdout_truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let stderr_trunc = result
        .get("stderr_truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut sections = Vec::new();
    if !stdout.is_empty() || stdout_trunc {
        let mut sec = String::from("stdout:\n");
        sec.push_str(stdout);
        if stdout_trunc {
            sec.push_str("\n[stdout 已截断]");
        }
        sections.push(sec);
    }
    if !stderr.is_empty() || stderr_trunc {
        let mut sec = String::from("stderr:\n");
        sec.push_str(stderr);
        if stderr_trunc {
            sec.push_str("\n[stderr 已截断]");
        }
        sections.push(sec);
    }
    let joined = sections.join("\n\n");
    truncate_chars(&joined, MAX_PA_CONTENT_CHARS)
}

fn compact_scalar_value(v: &Value) -> Option<Value> {
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) => Some(v.clone()),
        Value::String(s) => {
            let (short, truncated) = truncate_chars(s, MAX_COMPACT_META_STR_CHARS);
            if truncated {
                Some(Value::String(format!("{short}...")))
            } else {
                Some(Value::String(short))
            }
        }
        _ => None,
    }
}

pub(crate) fn enforce_compact_json_budget(val: Value, max_bytes: usize) -> Value {
    if json_byte_len(&val) <= max_bytes {
        return val;
    }
    let orig_bytes = json_byte_len(&val);
    let mut compacted = Map::new();
    if let Value::Object(map) = &val {
        for key in [
            "tool",
            "ok",
            "path",
            "cwd",
            "count",
            "total_lines",
            "start_line",
            "end_line",
            "bytes_written",
            "skipped_unchanged",
            "exit_code",
            "timed_out",
            "truncated",
            "stdout_truncated",
            "stderr_truncated",
            "stdout_bytes",
            "stderr_bytes",
            "content_bytes",
            "content_chars",
            "content_truncated",
            "error_code",
            "error",
            "reason_code",
            "not_started",
            "stopped",
            "uncertain",
            "reconcile_required",
            "reconcile_reason",
            "executor",
            "dispatched_to_native",
            "waiting_for_hook",
            "attachment_count",
            "delivered_instruction_bytes",
            "delivered_instruction_sha256",
            "delivered_instruction_truncated",
        ] {
            if let Some(v) = map.get(key).and_then(compact_scalar_value) {
                compacted.insert(key.to_string(), v);
            }
        }
        if let Some(Value::Object(res_map)) = map.get("result") {
            for key in [
                "ok",
                "path",
                "cwd",
                "count",
                "total_lines",
                "start_line",
                "end_line",
                "bytes_written",
                "skipped_unchanged",
                "exit_code",
                "timed_out",
                "truncated",
                "stdout_truncated",
                "stderr_truncated",
                "not_started",
                "reason_code",
            ] {
                if !compacted.contains_key(key) {
                    if let Some(v) = res_map.get(key).and_then(compact_scalar_value) {
                        compacted.insert(key.to_string(), v);
                    }
                }
            }
        }
    }
    compacted.insert("payload_compacted".into(), json!(true));
    compacted.insert("original_payload_bytes".into(), json!(orig_bytes));

    let candidate = Value::Object(compacted);
    if json_byte_len(&candidate) <= max_bytes {
        return candidate;
    }
    json!({
        "payload_compacted": true,
        "truncated": true,
        "original_payload_bytes": orig_bytes,
    })
}

pub(crate) fn compact_result_value_for_status(raw: Option<&str>) -> Value {
    let Some(s) = raw else {
        return Value::Null;
    };
    let Ok(val) = serde_json::from_str::<Value>(s) else {
        return Value::Null;
    };
    if val.is_null() {
        return Value::Null;
    }
    if json_byte_len(&val) <= MAX_PA_PAYLOAD_BYTES && !has_heavy_result_fields(&val) {
        return val;
    }
    enforce_compact_json_budget(val, MAX_PA_PAYLOAD_BYTES)
}

fn has_heavy_result_fields(val: &Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    for key in ["content", "stdout", "stderr", "entries"] {
        if obj.contains_key(key) {
            return true;
        }
    }
    if let Some(inner) = obj.get("result").and_then(Value::as_object) {
        for key in ["content", "stdout", "stderr", "entries"] {
            if inner.contains_key(key) {
                return true;
            }
        }
    }
    false
}

/// Formats a direct local tool execution result into non-duplicated `(summary, content, compact payload)`
/// and accurate terminal status (`run_command` non-zero exit code or timeout -> `failed`).
pub(crate) fn format_local_tool_outcome(executor: &str, result: &Value) -> FormattedToolOutcome {
    match executor {
        "read_file" => {
            let path = result.get("path").and_then(Value::as_str).unwrap_or("");
            let total_lines = result
                .get("total_lines")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let start_line = result
                .get("start_line")
                .and_then(Value::as_u64)
                .unwrap_or(1);
            let end_line = result
                .get("end_line")
                .and_then(Value::as_u64)
                .unwrap_or(total_lines);
            let truncated = result
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let raw_content = result.get("content").and_then(Value::as_str).unwrap_or("");
            let (content, content_truncated) = truncate_chars(raw_content, MAX_PA_CONTENT_CHARS);
            let any_truncated = truncated || content_truncated;
            let summary = truncate_summary(&if any_truncated {
                format!(
                    "已读取文件 {path}（第 {start_line}-{end_line}/{total_lines} 行，内容已截断）"
                )
            } else {
                format!("已读取文件 {path}（第 {start_line}-{end_line}/{total_lines} 行）")
            });
            let meta = enforce_compact_json_budget(
                json!({
                    "tool": "read_file",
                    "path": path,
                    "total_lines": total_lines,
                    "start_line": start_line,
                    "end_line": end_line,
                    "truncated": any_truncated,
                    "content_bytes": content.len(),
                    "content_chars": content.chars().count(),
                }),
                MAX_PA_PAYLOAD_BYTES,
            );
            FormattedToolOutcome {
                final_status: "completed",
                summary,
                content,
                payload: meta.clone(),
                compact_result: meta,
                error_code: None,
                error_message: None,
            }
        }
        "list_dir" => {
            let path = result.get("path").and_then(Value::as_str).unwrap_or("");
            let count = result.get("count").and_then(Value::as_u64).unwrap_or(0);
            let truncated = result
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (content, content_truncated) = format_dir_entries_content(result);
            let any_truncated = truncated || content_truncated;
            let summary = truncate_summary(&if any_truncated {
                format!("已列出目录 {path}（共 {count} 项，已截断）")
            } else {
                format!("已列出目录 {path}（共 {count} 项）")
            });
            let meta = enforce_compact_json_budget(
                json!({
                    "tool": "list_dir",
                    "path": path,
                    "count": count,
                    "truncated": any_truncated,
                    "content_truncated": content_truncated,
                }),
                MAX_PA_PAYLOAD_BYTES,
            );
            FormattedToolOutcome {
                final_status: "completed",
                summary,
                content,
                payload: meta.clone(),
                compact_result: meta,
                error_code: None,
                error_message: None,
            }
        }
        "write_file" => {
            let path = result.get("path").and_then(Value::as_str).unwrap_or("");
            let bytes = result
                .get("bytes_written")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let skipped = result
                .get("skipped_unchanged")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let summary = truncate_summary(&if skipped {
                format!("目标文件 {path} 内容已与授权内容一致，跳过写入（保留原文件时间）")
            } else {
                format!("已写入文件 {path}（{bytes} 字节）")
            });
            let meta = enforce_compact_json_budget(
                json!({
                    "tool": "write_file",
                    "ok": true,
                    "path": path,
                    "bytes_written": bytes,
                    "skipped_unchanged": skipped,
                }),
                MAX_PA_PAYLOAD_BYTES,
            );
            FormattedToolOutcome {
                final_status: "completed",
                summary: summary.clone(),
                content: summary,
                payload: meta.clone(),
                compact_result: meta,
                error_code: None,
                error_message: None,
            }
        }
        "run_command" => {
            let cwd = result.get("cwd").and_then(Value::as_str).unwrap_or("");
            let timed_out = result
                .get("timed_out")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let exit_code = result.get("exit_code").and_then(Value::as_i64);
            let stdout = result.get("stdout").and_then(Value::as_str).unwrap_or("");
            let stderr = result.get("stderr").and_then(Value::as_str).unwrap_or("");
            let stdout_truncated = result
                .get("stdout_truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let stderr_truncated = result
                .get("stderr_truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (content, content_truncated) = format_run_command_content(result);

            let (final_status, error_code, summary) = if timed_out {
                (
                    "failed",
                    Some("command_timed_out".to_string()),
                    "命令执行超时（已终止进程树）".to_string(),
                )
            } else if exit_code != Some(0) {
                let s = match exit_code {
                    Some(c) => format!("命令执行失败（退出码 {c}）"),
                    None => "命令执行异常终止（无退出码）".to_string(),
                };
                ("failed", Some("command_exit_nonzero".to_string()), s)
            } else {
                ("completed", None, "命令执行完成（退出码 0）".to_string())
            };
            let summary = truncate_summary(&summary);
            let error_message = error_code.as_ref().map(|_| summary.clone());

            let mut meta_map = Map::new();
            meta_map.insert("tool".into(), json!("run_command"));
            meta_map.insert("cwd".into(), json!(cwd));
            meta_map.insert("exit_code".into(), json!(exit_code));
            meta_map.insert("timed_out".into(), json!(timed_out));
            meta_map.insert("stdout_truncated".into(), json!(stdout_truncated));
            meta_map.insert("stderr_truncated".into(), json!(stderr_truncated));
            meta_map.insert("stdout_bytes".into(), json!(stdout.len()));
            meta_map.insert("stderr_bytes".into(), json!(stderr.len()));
            if content_truncated {
                meta_map.insert("content_truncated".into(), json!(true));
            }
            if let Some(ref ec) = error_code {
                meta_map.insert("error_code".into(), json!(ec));
                meta_map.insert("error".into(), json!(&summary));
            }
            let meta = enforce_compact_json_budget(Value::Object(meta_map), MAX_PA_PAYLOAD_BYTES);
            FormattedToolOutcome {
                final_status,
                summary,
                content,
                payload: meta.clone(),
                compact_result: meta,
                error_code,
                error_message,
            }
        }
        _ => {
            let summary = truncate_summary(&format!("{executor} 执行完成"));
            let raw_text =
                serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string());
            let (content, content_truncated) = truncate_chars(&raw_text, MAX_PA_CONTENT_CHARS);
            let meta = enforce_compact_json_budget(
                json!({ "tool": executor, "content_truncated": content_truncated }),
                MAX_PA_PAYLOAD_BYTES,
            );
            FormattedToolOutcome {
                final_status: "completed",
                summary,
                content,
                payload: meta.clone(),
                compact_result: meta,
                error_code: None,
                error_message: None,
            }
        }
    }
}

/// Deterministically normalizes a stored outbox event for both WS `pa_task_event` delivery and
/// `pa_op_status` readback so both paths always produce identical `content_hash` values.
///
/// Existing small events are left completely untouched to preserve replay deduplication against
/// already-persisted server rows. Oversized legacy SQLite outbox rows (e.g. > 32 KiB duplicated
/// `payload_json`) are deterministically compacted while keeping the full visible text in `content`.
pub(crate) fn normalize_outbox_event(ev: &PaOutboxEvent) -> NormalizedOutboxEvent {
    let raw_artifacts: Value =
        serde_json::from_str(&ev.artifacts_json).unwrap_or_else(|_| json!([]));
    let raw_payload: Value = serde_json::from_str(&ev.payload_json).unwrap_or_else(|_| json!({}));

    let summary_ok = ev.summary.chars().count() <= MAX_PA_SUMMARY_CHARS;
    let content_ok = ev.content.chars().count() <= MAX_PA_CONTENT_CHARS;
    let artifacts_ok =
        raw_artifacts.is_array() && json_byte_len(&raw_artifacts) <= MAX_PA_PAYLOAD_BYTES;
    let payload_ok = raw_payload.is_object() && json_byte_len(&raw_payload) <= MAX_PA_PAYLOAD_BYTES;

    if summary_ok && content_ok && artifacts_ok && payload_ok {
        return NormalizedOutboxEvent {
            summary: ev.summary.clone(),
            content: ev.content.clone(),
            artifacts: raw_artifacts,
            payload: raw_payload,
        };
    }

    let summary = truncate_summary(&ev.summary);
    let mut content = ev.content.clone();
    if content.is_empty() {
        if let Some(res) = raw_payload.get("result") {
            if let Some(c) = res.get("content").and_then(Value::as_str) {
                content = c.to_string();
            } else if res.get("entries").is_some() {
                content = format_dir_entries_content(res).0;
            } else if res.get("stdout").is_some() || res.get("stderr").is_some() {
                content = format_run_command_content(res).0;
            }
        }
    }
    let (content, _) = truncate_chars(&content, MAX_PA_CONTENT_CHARS);

    let artifacts =
        if raw_artifacts.is_array() && json_byte_len(&raw_artifacts) <= MAX_PA_PAYLOAD_BYTES {
            raw_artifacts
        } else {
            json!([])
        };

    let payload = if raw_payload.is_object() {
        enforce_compact_json_budget(raw_payload, MAX_PA_PAYLOAD_BYTES)
    } else {
        json!({ "payload_compacted": true })
    };

    NormalizedOutboxEvent {
        summary,
        content,
        artifacts,
        payload,
    }
}
