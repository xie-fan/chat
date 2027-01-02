//! 个人 Agent 统一返回时可见性过滤模块（读时脱敏，绝不篡改已提交原始记录）：
//! - 当源消息被主人撤回时，在所有读面（任务列表/详情、消息详情、last_event、receipt、payload、
//!   内部工具查询、device_event 认领）统一清除该轮派发指令、副本、附件 ID 及原件路径线索；
//! - 当单个附件被撤回（即使源消息未撤回）时，同步从 `attachment_ids`、`attachments`、
//!   `delivered_attachments`、`delivered_instruction`、`dispatched_to_native` 事件正文/载荷与回执中
//!   精准剥离该附件线索，保留未撤回指令、正常执行结果与其他轮次。

use super::tasks::{
    event_row_to_view, EventRow, OpRow, TaskAttachmentView, TaskEventView, TaskOperationView,
};
use crate::error::AppResult;
use serde_json::{json, Value};
use sqlx::PgExecutor;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

pub(crate) const RECALLED_SOURCE_TITLE: &str = "原消息已撤回";
const RECALLED_DISPATCH_SUMMARY: &str = "已向执行端投递（原消息已撤回）";

#[derive(Debug, Clone)]
pub(crate) struct HiddenAttachmentClue {
    pub attachment_id: Option<Uuid>,
    pub file_name: Option<String>,
    pub local_path: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct VisibleAttachmentClue {
    pub attachment_id: Uuid,
    pub file_name: Option<String>,
    pub local_path: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct OpVisibilityContext {
    pub source_recalled: bool,
    pub had_any_hidden: bool,
    pub visible_count: usize,
    pub hidden_clues: Vec<HiddenAttachmentClue>,
    pub visible_clues: Vec<VisibleAttachmentClue>,
}

pub(crate) fn is_dispatch_event(kind: &str, payload: &Value) -> bool {
    kind == "running" && payload.get("dispatched_to_native").and_then(Value::as_bool) == Some(true)
}

pub(crate) async fn load_recalled_message_ids<'e, E>(
    executor: E,
    message_ids: &[Uuid],
) -> AppResult<HashSet<Uuid>>
where
    E: PgExecutor<'e>,
{
    if message_ids.is_empty() {
        return Ok(HashSet::new());
    }
    let rows = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM messages WHERE id = ANY($1) AND deleted_at IS NOT NULL",
    )
    .bind(message_ids)
    .fetch_all(executor)
    .await?;
    Ok(rows.into_iter().collect())
}

/// 收集操作与事件中所有可能引用到的附件 UUID（含 `attachment_ids` 与 `delivered_attachments`），
/// 供统一一次批量可见性查询。
pub(crate) fn collect_attachment_ids_from_rows(ops: &[OpRow], events: &[EventRow]) -> Vec<Uuid> {
    let mut set = HashSet::new();
    for op in ops {
        for id in &op.attachment_ids {
            set.insert(*id);
        }
        collect_ids_from_delivered_array(&op.delivered_attachments_json, &mut set);
        collect_ids_from_value_fields(&op.params_json, &mut set);
    }
    for ev in events {
        collect_ids_from_value_fields(&ev.payload_json, &mut set);
    }
    set.into_iter().collect()
}

fn collect_ids_from_delivered_array(val: &Value, out: &mut HashSet<Uuid>) {
    let Some(arr) = val.as_array() else {
        return;
    };
    for item in arr {
        if let Some(raw) = item.get("attachment_id").and_then(Value::as_str) {
            if let Ok(u) = Uuid::parse_str(raw.trim()) {
                out.insert(u);
            }
        }
    }
}

fn collect_ids_from_value_fields(val: &Value, out: &mut HashSet<Uuid>) {
    let Some(obj) = val.as_object() else {
        return;
    };
    if let Some(arr) = obj.get("delivered_attachments") {
        collect_ids_from_delivered_array(arr, out);
    }
    if let Some(arr) = obj.get("attachments") {
        collect_ids_from_delivered_array(arr, out);
    }
    if let Some(arr) = obj.get("attachment_ids").and_then(Value::as_array) {
        for item in arr {
            if let Some(raw) = item.as_str() {
                if let Ok(u) = Uuid::parse_str(raw.trim()) {
                    out.insert(u);
                }
            }
        }
    }
}

fn parse_delivered_item_clues(item: &Value) -> (Option<Uuid>, Option<String>, Option<String>) {
    let att_id = item
        .get("attachment_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s.trim()).ok());
    let file_name = item
        .get("file_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let local_path = item
        .get("local_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (att_id, file_name, local_path)
}

fn filter_delivered_attachments_array(
    raw: &Value,
    visible_atts: &HashMap<Uuid, (String, String, i64)>,
) -> (
    Value,
    Vec<HiddenAttachmentClue>,
    Vec<VisibleAttachmentClue>,
    bool,
) {
    let Some(arr) = raw.as_array() else {
        return (json!([]), Vec::new(), Vec::new(), false);
    };
    let mut kept = Vec::with_capacity(arr.len());
    let mut hidden = Vec::new();
    let mut visible = Vec::new();
    let mut removed_any = false;

    for item in arr {
        let (att_id, file_name, local_path) = parse_delivered_item_clues(item);
        match att_id {
            Some(uid) if visible_atts.contains_key(&uid) => {
                let vis_name = file_name.or_else(|| visible_atts.get(&uid).map(|v| v.0.clone()));
                visible.push(VisibleAttachmentClue {
                    attachment_id: uid,
                    file_name: vis_name,
                    local_path,
                });
                kept.push(item.clone());
            }
            _ => {
                removed_any = true;
                hidden.push(HiddenAttachmentClue {
                    attachment_id: att_id,
                    file_name,
                    local_path,
                });
            }
        }
    }
    (Value::Array(kept), hidden, visible, removed_any)
}

fn line_matches_hidden_clue(line: &str, clue: &HiddenAttachmentClue) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Some(ref lp) = clue.local_path {
        if !lp.is_empty() && trimmed.contains(lp.as_str()) {
            return true;
        }
    }
    if let Some(aid) = clue.attachment_id {
        let aid_s = aid.to_string();
        if trimmed.to_ascii_lowercase().contains(&aid_s) {
            return true;
        }
    }
    if let Some(ref fname) = clue.file_name {
        if !fname.is_empty() && trimmed.starts_with(&format!("- {fname} (")) {
            return true;
        }
    }
    false
}

fn line_matches_visible_clue(line: &str, clue: &VisibleAttachmentClue) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Some(ref lp) = clue.local_path {
        if !lp.is_empty() && trimmed.contains(lp.as_str()) {
            return true;
        }
    }
    let aid_s = clue.attachment_id.to_string();
    if trimmed.to_ascii_lowercase().contains(&aid_s) {
        return true;
    }
    if let Some(ref fname) = clue.file_name {
        if !fname.is_empty() && trimmed.starts_with(&format!("- {fname} (")) {
            return true;
        }
    }
    false
}

/// 当仅部分或全部附件被撤回（而源消息本身未撤回）时，精准剥离 `delivered_instruction` /
/// `dispatched_to_native` 事件正文中的已撤回 `[Chat Attachments]` 条目与本机路径/ID 线索，
/// 完整保留未撤回的原始指令（含首尾缩进和 CRLF）及仍然可见的附件条目。
pub(crate) fn sanitize_delivered_instruction_text(
    text: &str,
    hidden_clues: &[HiddenAttachmentClue],
    visible_clues: &[VisibleAttachmentClue],
) -> (String, bool) {
    if hidden_clues.is_empty() {
        return (text.to_string(), false);
    }

    let mut out = text.to_string();
    let mut modified = false;

    const MARKERS: [&str; 3] = [
        "\n\n[Chat Attachments]\n",
        "\r\n\r\n[Chat Attachments]\r\n",
        "\n\n[Chat Attachments]\r\n",
    ];
    let has_specific_hidden_meta = hidden_clues
        .iter()
        .any(|c| c.local_path.is_some() || c.file_name.is_some());

    if let Some((idx, marker)) = MARKERS
        .iter()
        .filter_map(|m| out.rfind(m).map(|i| (i, *m)))
        .max_by_key(|(i, _)| *i)
    {
        let prefix = &out[..idx];
        let block = &out[idx + marker.len()..];
        let trailing_newline = block.ends_with("\r\n") || block.ends_with('\n');
        let line_sep = if marker.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };

        let mut kept_lines = Vec::new();
        for raw_line in block.lines() {
            if raw_line.trim().is_empty() {
                continue;
            }
            let drop_line = if hidden_clues
                .iter()
                .any(|c| line_matches_hidden_clue(raw_line, c))
            {
                true
            } else if !has_specific_hidden_meta {
                // 缺少 delivered_attachments 明细时保守仅保留能匹配到可见附件的行。
                !visible_clues
                    .iter()
                    .any(|v| line_matches_visible_clue(raw_line, v))
            } else {
                false
            };
            if drop_line {
                modified = true;
            } else {
                kept_lines.push(raw_line);
            }
        }

        if modified {
            if kept_lines.is_empty() {
                out = prefix.to_string();
            } else {
                let mut rebuilt = String::with_capacity(prefix.len() + marker.len() + block.len());
                rebuilt.push_str(prefix);
                rebuilt.push_str(marker);
                rebuilt.push_str(&kept_lines.join(line_sep));
                if trailing_newline {
                    rebuilt.push_str(line_sep);
                }
                out = rebuilt;
            }
        }
    } else if let Some(idx) = out.rfind("\n\n[Chat Attachments]") {
        // 截断落在 `[Chat Attachments]` 头部尾部时，若后续无可见附件直接裁除尾部。
        out.truncate(idx);
        modified = true;
    }

    // 二次防线：确保任何隐匿的本机路径或已撤回附件 ID 不残留于正文其余部分。
    let mut scrubbed = out.clone();
    for clue in hidden_clues {
        if let Some(ref lp) = clue.local_path {
            if !lp.is_empty() && scrubbed.contains(lp.as_str()) {
                scrubbed = scrubbed.replace(lp.as_str(), "");
                modified = true;
            }
        }
        if let Some(aid) = clue.attachment_id {
            let aid_s = aid.to_string();
            if scrubbed.to_ascii_lowercase().contains(&aid_s) {
                scrubbed = replace_ascii_case_insensitive(&scrubbed, &aid_s, "");
                modified = true;
            }
        }
    }
    if modified {
        out = scrubbed;
    }

    (out, modified)
}

fn replace_ascii_case_insensitive(haystack: &str, needle_lower: &str, replacement: &str) -> String {
    if needle_lower.is_empty() || haystack.len() < needle_lower.len() {
        return haystack.to_string();
    }
    let lower = haystack.to_ascii_lowercase();
    let mut out = String::with_capacity(haystack.len());
    let mut last = 0;
    while let Some(pos) = lower[last..].find(needle_lower) {
        let abs = last + pos;
        out.push_str(&haystack[last..abs]);
        out.push_str(replacement);
        last = abs + needle_lower.len();
    }
    out.push_str(&haystack[last..]);
    out
}

fn sanitize_op_params(
    params: Value,
    source_recalled: bool,
    visible_atts: &HashMap<Uuid, (String, String, i64)>,
) -> Value {
    if source_recalled {
        return json!({});
    }
    let Value::Object(mut obj) = params else {
        return params;
    };
    if let Some(Value::Array(arr)) = obj.get_mut("attachment_ids") {
        arr.retain(|v| {
            v.as_str()
                .and_then(|s| Uuid::parse_str(s.trim()).ok())
                .is_some_and(|u| visible_atts.contains_key(&u))
        });
    }
    if let Some(raw) = obj.get("attachments").cloned() {
        let (filtered, _, _, _) = filter_delivered_attachments_array(&raw, visible_atts);
        obj.insert("attachments".into(), filtered);
    }
    if let Some(raw) = obj.get("delivered_attachments").cloned() {
        let (filtered, _, _, _) = filter_delivered_attachments_array(&raw, visible_atts);
        obj.insert("delivered_attachments".into(), filtered);
    }
    Value::Object(obj)
}

fn sanitize_op_receipt(
    receipt: Option<Value>,
    ctx: &OpVisibilityContext,
    visible_atts: &HashMap<Uuid, (String, String, i64)>,
) -> Option<Value> {
    let mut obj = match receipt {
        Some(Value::Object(m)) => m,
        other => return other,
    };
    if ctx.source_recalled {
        for key in [
            "delivered_instruction",
            "delivered_instruction_bytes",
            "delivered_instruction_sha256",
            "delivered_instruction_truncated",
            "delivered_attachments",
            "attachment_count",
            "attachment_paths",
            "attachment_ids",
            "attachments",
            "instruction",
            "prompt",
        ] {
            obj.remove(key);
        }
    } else if ctx.had_any_hidden {
        if let Some(raw) = obj.get("delivered_attachments").cloned() {
            let (filtered, _, _, _) = filter_delivered_attachments_array(&raw, visible_atts);
            obj.insert("delivered_attachments".into(), filtered);
        }
        if let Some(Value::Array(arr)) = obj.get_mut("attachment_ids") {
            arr.retain(|v| {
                v.as_str()
                    .and_then(|s| Uuid::parse_str(s.trim()).ok())
                    .is_some_and(|u| visible_atts.contains_key(&u))
            });
        }
        obj.remove("attachment_paths");
        obj.remove("delivered_instruction_bytes");
        obj.remove("delivered_instruction_sha256");
        if obj.contains_key("attachment_count") {
            obj.insert("attachment_count".into(), json!(ctx.visible_count));
        }
    }
    Some(Value::Object(obj))
}

pub(crate) fn sanitize_event_payload(
    payload: Value,
    source_recalled: bool,
    extra_hidden_clues: &[HiddenAttachmentClue],
    visible_atts: &HashMap<Uuid, (String, String, i64)>,
) -> (
    Value,
    Vec<HiddenAttachmentClue>,
    Vec<VisibleAttachmentClue>,
    bool,
) {
    let Value::Object(mut obj) = payload else {
        return (payload, Vec::new(), Vec::new(), false);
    };

    if source_recalled {
        for key in [
            "delivered_attachments",
            "delivered_instruction",
            "delivered_instruction_bytes",
            "delivered_instruction_sha256",
            "delivered_instruction_truncated",
            "attachment_count",
            "attachment_paths",
            "attachment_ids",
            "attachments",
            "instruction",
            "prompt",
        ] {
            obj.remove(key);
        }
        return (Value::Object(obj), Vec::new(), Vec::new(), true);
    }

    let mut hidden = Vec::new();
    let mut visible = Vec::new();
    let mut modified = false;

    if let Some(raw) = obj.get("delivered_attachments").cloned() {
        let (filtered, h, v, rem) = filter_delivered_attachments_array(&raw, visible_atts);
        hidden.extend(h);
        visible.extend(v);
        if rem {
            modified = true;
            obj.insert("delivered_attachments".into(), filtered);
        }
    }
    if let Some(Value::Array(arr)) = obj.get_mut("attachment_ids") {
        let before = arr.len();
        arr.retain(|v| {
            v.as_str()
                .and_then(|s| Uuid::parse_str(s.trim()).ok())
                .is_some_and(|u| visible_atts.contains_key(&u))
        });
        if arr.len() != before {
            modified = true;
        }
    }

    let any_hidden = modified || !extra_hidden_clues.is_empty();
    if any_hidden {
        if let Some(Value::Array(paths)) = obj.get_mut("attachment_paths") {
            let hidden_paths: Vec<&str> = extra_hidden_clues
                .iter()
                .chain(hidden.iter())
                .filter_map(|c| c.local_path.as_deref())
                .collect();
            if hidden_paths.is_empty() {
                // 缺少路径映射时宁可整段移除 attachment_paths，避免漏网。
                obj.remove("attachment_paths");
                modified = true;
            } else {
                let before = paths.len();
                paths.retain(|p| {
                    p.as_str()
                        .is_some_and(|s| !hidden_paths.iter().any(|hp| hp == &s))
                });
                if paths.len() != before {
                    modified = true;
                }
            }
        }
        obj.remove("delivered_instruction_bytes");
        obj.remove("delivered_instruction_sha256");
        if obj.contains_key("attachment_count") {
            let vis_cnt = obj
                .get("delivered_attachments")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(visible.len());
            obj.insert("attachment_count".into(), json!(vis_cnt));
        }
    }

    (Value::Object(obj), hidden, visible, modified)
}

pub(crate) fn filter_event_artifacts_for_visibility(
    raw: Value,
    visible_artifact_att_ids: &HashSet<Uuid>,
) -> Value {
    let Some(arr) = raw.as_array() else {
        return json!([]);
    };
    let filtered: Vec<Value> = arr
        .iter()
        .filter(|item| match item.get("attachment_id") {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => Uuid::parse_str(s.trim())
                .ok()
                .is_some_and(|u| visible_artifact_att_ids.contains(&u)),
            _ => false,
        })
        .cloned()
        .collect();
    Value::Array(filtered)
}

/// 对单条操作执行统一返回时可见性脱敏，返回视图与供其关联事件复用的上下文。
pub(crate) fn sanitize_operation_view(
    row: OpRow,
    source_recalled: bool,
    visible_atts: &HashMap<Uuid, (String, String, i64)>,
) -> (TaskOperationView, OpVisibilityContext) {
    let (filtered_delivered_atts, mut hidden_clues, mut visible_clues, delivered_removed) =
        filter_delivered_attachments_array(&row.delivered_attachments_json, visible_atts);

    let mut visible_att_ids = Vec::with_capacity(row.attachment_ids.len());
    let mut visible_att_views = Vec::with_capacity(row.attachment_ids.len());
    let mut op_att_removed = false;

    for id in &row.attachment_ids {
        if let Some((name, mime, size)) = visible_atts.get(id) {
            if !source_recalled {
                visible_att_ids.push(*id);
                visible_att_views.push(TaskAttachmentView {
                    attachment_id: *id,
                    available: true,
                    file_name: Some(name.clone()),
                    mime: Some(mime.clone()),
                    size: Some(*size),
                });
                if !visible_clues.iter().any(|c| c.attachment_id == *id) {
                    visible_clues.push(VisibleAttachmentClue {
                        attachment_id: *id,
                        file_name: Some(name.clone()),
                        local_path: None,
                    });
                }
            }
        } else {
            op_att_removed = true;
            if !hidden_clues.iter().any(|c| c.attachment_id == Some(*id)) {
                hidden_clues.push(HiddenAttachmentClue {
                    attachment_id: Some(*id),
                    file_name: None,
                    local_path: None,
                });
            }
        }
    }

    let had_any_hidden = source_recalled || op_att_removed || delivered_removed;
    let ctx = OpVisibilityContext {
        source_recalled,
        had_any_hidden,
        visible_count: if source_recalled {
            0
        } else {
            visible_att_ids.len()
        },
        hidden_clues,
        visible_clues,
    };

    let (
        instruction,
        delivered_instruction,
        delivered_instruction_truncated,
        delivered_attachments,
        attachment_ids,
        attachments,
    ) = if source_recalled {
        (
            String::new(),
            None,
            false,
            json!([]),
            Vec::new(),
            Vec::new(),
        )
    } else {
        let delivered_instruction = row.delivered_instruction.map(|text| {
            if ctx.had_any_hidden {
                sanitize_delivered_instruction_text(&text, &ctx.hidden_clues, &ctx.visible_clues).0
            } else {
                text
            }
        });
        (
            row.instruction,
            delivered_instruction,
            row.delivered_instruction_truncated,
            filtered_delivered_atts,
            visible_att_ids,
            visible_att_views,
        )
    };

    let params = sanitize_op_params(row.params_json, source_recalled, visible_atts);
    let receipt = sanitize_op_receipt(row.receipt_json, &ctx, visible_atts);
    let result = sanitize_stored_result_json(row.result_json, Some(&ctx), visible_atts);

    let view = TaskOperationView {
        id: row.id,
        task_id: row.task_id,
        seq: row.seq,
        kind: row.kind,
        tool_name: row.tool_name,
        status: row.status,
        approval_required: row.approval_required,
        dispatch_state: row.dispatch_state,
        queued_while_offline: row.queued_while_offline,
        approval_id: row.approval_id,
        approval_status: row.approval_status,
        approval_decided_by: row.approval_decided_by,
        approval_decided_at: row.approval_decided_at,
        reconcile_status: row.reconcile_status,
        reconcile_reason: row.reconcile_reason,
        reconcile_event_id: row.reconcile_event_id,
        input_id: row.input_id,
        source_message_id: row.source_message_id,
        reply_message_id: row.reply_message_id,
        target_op_id: row.target_op_id,
        source_recalled,
        instruction,
        delivered_instruction,
        delivered_instruction_truncated,
        delivered_attachments,
        params,
        attachment_ids,
        attachments,
        receipt_id: row.receipt_id,
        receipt_status: row.receipt_status,
        receipt,
        receipt_at: row.receipt_at,
        result_summary: row.result_summary,
        result,
        created_at: row.created_at,
        updated_at: row.updated_at,
    };

    (view, ctx)
}

pub(crate) fn is_offline_reconcile_event(
    kind: &str,
    payload: &Value,
    external_event_id: &str,
) -> bool {
    kind == "waiting"
        && (payload.get("reconcile_reason").and_then(Value::as_str) == Some("offline_reconnect")
            || external_event_id.starts_with("srv:offline_reconcile:"))
}

fn parse_digits_prefix(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut len = 0;
    while len < bytes.len() && bytes[len].is_ascii_digit() {
        len += 1;
    }
    (len > 0).then_some(len)
}

fn is_utc_iso_timestamp_bytes(b: &[u8]) -> bool {
    if b.len() != 20 {
        return false;
    }
    b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
        && b[10] == b'T'
        && b[11..13].iter().all(u8::is_ascii_digit)
        && b[13] == b':'
        && b[14..16].iter().all(u8::is_ascii_digit)
        && b[16] == b':'
        && b[17..19].iter().all(u8::is_ascii_digit)
        && b[19] == b'Z'
}

fn parse_reconcile_msg_entry_header(s: &str) -> Option<(i64, &str, usize)> {
    const PREFIX: &str = "- [seq=";
    if !s.starts_with(PREFIX) {
        return None;
    }
    let after_prefix = &s[PREFIX.len()..];
    let seq_len = parse_digits_prefix(after_prefix)?;
    let seq: i64 = after_prefix[..seq_len].parse().ok()?;
    let after_seq = &after_prefix[seq_len..];
    if !after_seq.starts_with(" | ") {
        return None;
    }
    let after_sep = &after_seq[3..];
    let after_sep_bytes = after_sep.as_bytes();
    if after_sep_bytes.len() < 22
        || !is_utc_iso_timestamp_bytes(&after_sep_bytes[..20])
        || &after_sep_bytes[20..22] != b"] "
    {
        return None;
    }
    let ts = &after_sep[..20];
    let total_len = PREFIX.len() + seq_len + 3 + 20 + 2;
    Some((seq, ts, total_len))
}

fn is_valid_latest_events_prefix(after_latest_hdr: &str) -> bool {
    if after_latest_hdr.starts_with("尚无已落库的执行结果事件\n操作登记后的主人新消息：")
    {
        return true;
    }
    if let Some(after_bullet) = after_latest_hdr.strip_prefix("\n- [") {
        let b = after_bullet.as_bytes();
        return b.len() >= 23
            && is_utc_iso_timestamp_bytes(&b[..20])
            && &b[20..23] == b" | ";
    }
    false
}

fn is_valid_owner_msgs_after_hdr(after_owner_hdr: &str) -> bool {
    const VERBATIM_CONSTRAINT: &str = "\n约束：该操作为主人要求原样发送的指令";
    if let Some(rest) = after_owner_hdr.strip_prefix("无") {
        return rest.is_empty()
            || (rest.starts_with(VERBATIM_CONSTRAINT) && !rest[1..].contains('\n'));
    }
    after_owner_hdr
        .strip_prefix('\n')
        .is_some_and(|rest| parse_reconcile_msg_entry_header(rest).is_some())
}

/// 定位 `offline_reconnect` 正文中的真实结构尾注：
/// `\n已完成步骤数：<digits>\n剩余未完成步骤数：<digits>`（紧接有效 `\n最新可见任务事件：`
/// 且其后存在有效 `\n操作登记后的主人新消息：` 延续结构）。
/// 反向匹配 + 结构延续校验可同时防止原指令或遗留多行 DM 摘录中的伪造尾注截断或绕过脱敏。
fn find_offline_reconcile_footer(content: &str) -> Option<(usize, usize)> {
    const COMPLETED_HDR: &str = "\n已完成步骤数：";
    const REMAINING_HDR: &str = "\n剩余未完成步骤数：";
    const LATEST_EV_HDR: &str = "\n最新可见任务事件：";
    const OWNER_MSGS_HDR: &str = "\n操作登记后的主人新消息：";

    for (pos, _) in content.rmatch_indices(COMPLETED_HDR) {
        let after_completed = pos + COMPLETED_HDR.len();
        let Some(c_digits_len) = parse_digits_prefix(&content[after_completed..]) else {
            continue;
        };
        let at_remaining = after_completed + c_digits_len;
        if !content[at_remaining..].starts_with(REMAINING_HDR) {
            continue;
        }
        let after_remaining_hdr = at_remaining + REMAINING_HDR.len();
        let Some(r_digits_len) = parse_digits_prefix(&content[after_remaining_hdr..]) else {
            continue;
        };
        let after_remaining = after_remaining_hdr + r_digits_len;
        let tail = &content[after_remaining..];
        let Some(after_latest_hdr) = tail.strip_prefix(LATEST_EV_HDR) else {
            continue;
        };
        if !is_valid_latest_events_prefix(after_latest_hdr) {
            continue;
        }
        let has_valid_owner_msgs = tail.match_indices(OWNER_MSGS_HDR).any(|(hdr_pos, _)| {
            is_valid_owner_msgs_after_hdr(&tail[hdr_pos + OWNER_MSGS_HDR.len()..])
        });
        if !has_valid_owner_msgs {
            continue;
        }
        return Some((pos, after_remaining));
    }
    None
}

fn find_reconcile_owner_msgs_section(tail: &str) -> Option<(usize, usize)> {
    const MSG_SEC_HDR: &str = "\n操作登记后的主人新消息：\n";
    const VERBATIM_CONSTRAINT: &str = "\n约束：该操作为主人要求原样发送的指令";

    for (hdr_pos, _) in tail.match_indices(MSG_SEC_HDR) {
        let sec_start = hdr_pos + MSG_SEC_HDR.len();
        if parse_reconcile_msg_entry_header(&tail[sec_start..]).is_none() {
            continue;
        }
        let sec_end = match tail[sec_start..].rfind(VERBATIM_CONSTRAINT) {
            Some(rel) if !tail[sec_start + rel + 1..].contains('\n') => sec_start + rel,
            _ => tail.len(),
        };
        return Some((sec_start, sec_end));
    }
    None
}

struct ReconcileMsgEntrySpan<'a> {
    start: usize,
    end: usize,
    seq: i64,
    ts: &'a str,
}

fn parse_reconcile_msg_entry_spans(entries_slice: &str) -> Vec<ReconcileMsgEntrySpan<'_>> {
    let mut starts: Vec<(usize, i64, &str)> = Vec::new();
    if let Some((seq, ts, _)) = parse_reconcile_msg_entry_header(entries_slice) {
        starts.push((0, seq, ts));
    }
    for (nl_pos, _) in entries_slice.match_indices('\n') {
        let candidate_start = nl_pos + 1;
        if candidate_start < entries_slice.len() {
            if let Some((seq, ts, _)) =
                parse_reconcile_msg_entry_header(&entries_slice[candidate_start..])
            {
                starts.push((candidate_start, seq, ts));
            }
        }
    }
    let mut spans = Vec::with_capacity(starts.len());
    for i in 0..starts.len() {
        let (start, seq, ts) = starts[i];
        let end = if i + 1 < starts.len() {
            starts[i + 1].0 - 1
        } else {
            entries_slice.len()
        };
        spans.push(ReconcileMsgEntrySpan {
            start,
            end,
            seq,
            ts,
        });
    }
    spans
}

pub(crate) fn collect_offline_reconcile_refs_from_event(
    kind: &str,
    payload: &Value,
    external_event_id: &str,
    content: &str,
    msg_ids: &mut HashSet<Uuid>,
    seqs: &mut HashSet<i64>,
) {
    if !is_offline_reconcile_event(kind, payload, external_event_id) {
        return;
    }
    if let Some(src_mid) = payload
        .get("source_message_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s.trim()).ok())
    {
        msg_ids.insert(src_mid);
    }
    if let Some(arr) = payload
        .get("reconcile_owner_messages")
        .and_then(Value::as_array)
    {
        for item in arr {
            if let Some(raw_id) = item.get("message_id").and_then(Value::as_str) {
                if let Ok(uid) = Uuid::parse_str(raw_id.trim()) {
                    msg_ids.insert(uid);
                }
            }
            if let Some(seq) = item.get("seq").and_then(Value::as_i64) {
                seqs.insert(seq);
            }
        }
    }
    if let Some((_, after_remaining)) = find_offline_reconcile_footer(content) {
        let tail = &content[after_remaining..];
        if let Some((sec_start, sec_end)) = find_reconcile_owner_msgs_section(tail) {
            for span in parse_reconcile_msg_entry_spans(&tail[sec_start..sec_end]) {
                seqs.insert(span.seq);
            }
        }
    }
}

pub(crate) fn collect_offline_reconcile_refs(events: &[EventRow]) -> (Vec<Uuid>, Vec<i64>) {
    let mut msg_ids = HashSet::new();
    let mut seqs = HashSet::new();
    for ev in events {
        collect_offline_reconcile_refs_from_event(
            &ev.kind,
            &ev.payload_json,
            &ev.external_event_id,
            &ev.content,
            &mut msg_ids,
            &mut seqs,
        );
    }
    (msg_ids.into_iter().collect(), seqs.into_iter().collect())
}

pub(crate) async fn load_recalled_dm_messages<'e, E>(
    executor: E,
    dm_id: Uuid,
    msg_ids: &[Uuid],
    seqs: &[i64],
) -> AppResult<(HashSet<Uuid>, HashSet<i64>)>
where
    E: PgExecutor<'e>,
{
    if msg_ids.is_empty() && seqs.is_empty() {
        return Ok((HashSet::new(), HashSet::new()));
    }
    let rows = sqlx::query_as::<_, (Uuid, i64)>(
        "SELECT id, seq
           FROM messages
          WHERE conversation_id = $1
            AND (id = ANY($2) OR seq = ANY($3))
            AND deleted_at IS NOT NULL",
    )
    .bind(dm_id)
    .bind(msg_ids)
    .bind(seqs)
    .fetch_all(executor)
    .await?;

    let mut ids = HashSet::with_capacity(rows.len());
    let mut recalled_seqs = HashSet::with_capacity(rows.len());
    for (id, seq) in rows {
        ids.insert(id);
        recalled_seqs.insert(seq);
    }
    Ok((ids, recalled_seqs))
}

fn payload_msg_id_for_seq(payload: &Value, seq: i64) -> Option<Uuid> {
    let arr = payload
        .get("reconcile_owner_messages")
        .and_then(Value::as_array)?;
    for item in arr {
        if item.get("seq").and_then(Value::as_i64) == Some(seq) {
            if let Some(uid) = item
                .get("message_id")
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s.trim()).ok())
            {
                return Some(uid);
            }
        }
    }
    None
}

/// 对 `offline_reconnect` `waiting` 事件的正文执行读时脱敏（兼容新旧格式、多行原指令与多行历史摘录）：
/// - 若原指令源消息已撤回，定位真实结构尾注并整体替换为 `[原消息已撤回]`；
/// - 若后续主人 DM 摘录对应消息（按 `reconcile_owner_messages` 的 `message_id` 或 `seq`）已撤回，
///   将该条目的全部多行正文替换为 `[消息已撤回]`，未撤回条目逐字保留。
pub(crate) fn sanitize_offline_reconcile_content(
    content: &str,
    payload: &Value,
    source_recalled: bool,
    recalled_msg_ids: &HashSet<Uuid>,
    recalled_seqs: &HashSet<i64>,
) -> String {
    let eff_source_recalled = source_recalled
        || payload
            .get("source_message_id")
            .and_then(Value::as_str)
            .and_then(|s| Uuid::parse_str(s.trim()).ok())
            .is_some_and(|id| recalled_msg_ids.contains(&id));

    let Some((footer_start, after_remaining)) = find_offline_reconcile_footer(content) else {
        return content.to_string();
    };

    let head = &content[..after_remaining];
    let tail = &content[after_remaining..];

    let sanitized_head = if eff_source_recalled {
        const INSTR_PREFIX: &str = "\n原指令：";
        if let Some(instr_pos) = head[..footer_start].find(INSTR_PREFIX) {
            let instr_val_start = instr_pos + INSTR_PREFIX.len();
            let mut out = String::with_capacity(head.len());
            out.push_str(&head[..instr_val_start]);
            out.push_str("[原消息已撤回]");
            out.push_str(&head[footer_start..]);
            std::borrow::Cow::Owned(out)
        } else {
            std::borrow::Cow::Borrowed(head)
        }
    } else {
        std::borrow::Cow::Borrowed(head)
    };

    let sanitized_tail = if recalled_msg_ids.is_empty() && recalled_seqs.is_empty() {
        std::borrow::Cow::Borrowed(tail)
    } else if let Some((sec_start, sec_end)) = find_reconcile_owner_msgs_section(tail) {
        let entries_slice = &tail[sec_start..sec_end];
        let spans = parse_reconcile_msg_entry_spans(entries_slice);
        if spans.is_empty() {
            std::borrow::Cow::Borrowed(tail)
        } else {
            let mut any_recalled = false;
            let mut rebuilt = String::with_capacity(tail.len());
            rebuilt.push_str(&tail[..sec_start]);
            for (idx, span) in spans.iter().enumerate() {
                if idx > 0 {
                    rebuilt.push('\n');
                }
                let is_recalled = recalled_seqs.contains(&span.seq)
                    || payload_msg_id_for_seq(payload, span.seq)
                        .is_some_and(|id| recalled_msg_ids.contains(&id));
                if is_recalled {
                    any_recalled = true;
                    rebuilt.push_str(&format!("- [seq={} | {}] [消息已撤回]", span.seq, span.ts));
                } else {
                    rebuilt.push_str(&entries_slice[span.start..span.end]);
                }
            }
            if any_recalled {
                rebuilt.push_str(&tail[sec_end..]);
                std::borrow::Cow::Owned(rebuilt)
            } else {
                std::borrow::Cow::Borrowed(tail)
            }
        }
    } else {
        std::borrow::Cow::Borrowed(tail)
    };

    if matches!(sanitized_head, std::borrow::Cow::Borrowed(_))
        && matches!(sanitized_tail, std::borrow::Cow::Borrowed(_))
    {
        content.to_string()
    } else {
        let mut out = String::with_capacity(sanitized_head.len() + sanitized_tail.len());
        out.push_str(&sanitized_head);
        out.push_str(&sanitized_tail);
        out
    }
}

/// 对单条事件执行统一返回时可见性脱敏：
/// - 过滤 `artifacts` 中不可见/已撤回产物；
/// - 过滤 `payload` 中的 `delivered_attachments` / `attachment_paths` / 指令线索；
/// - 对 `dispatched_to_native` 事件，源消息撤回时清空正文与指令摘要，附件撤回时剥离原件线索；
/// - 对 `offline_reconnect` `waiting` 事件，源消息或摘录的 DM 消息撤回时隐藏对应明文；
/// - 保留正常执行结果事件（`completed` / `waiting` / `failed` / `progress` / `canceled`）正文。
pub(crate) fn sanitize_event_view_with_recalled_excerpts(
    row: EventRow,
    op_ctx: Option<&OpVisibilityContext>,
    reconcile_source_recalled: bool,
    visible_atts: &HashMap<Uuid, (String, String, i64)>,
    visible_artifact_att_ids: &HashSet<Uuid>,
    recalled_dm_msg_ids: &HashSet<Uuid>,
    recalled_dm_seqs: &HashSet<i64>,
) -> TaskEventView {
    let dispatch = is_dispatch_event(&row.kind, &row.payload_json);
    let source_recalled = op_ctx.is_some_and(|c| c.source_recalled);
    let extra_hidden = op_ctx.map(|c| c.hidden_clues.as_slice()).unwrap_or(&[]);

    let mut ev = event_row_to_view(row);
    ev.artifacts = filter_event_artifacts_for_visibility(ev.artifacts, visible_artifact_att_ids);

    let (clean_payload, ev_hidden, ev_visible, payload_modified) =
        sanitize_event_payload(ev.payload, source_recalled, extra_hidden, visible_atts);
    ev.payload = clean_payload;

    if dispatch {
        if source_recalled {
            ev.content.clear();
            if !ev.summary.is_empty() {
                ev.summary = RECALLED_DISPATCH_SUMMARY.to_string();
            }
        } else {
            let mut combined_hidden: Vec<HiddenAttachmentClue> = extra_hidden.to_vec();
            for h in ev_hidden {
                if !combined_hidden
                    .iter()
                    .any(|x| x.attachment_id.is_some() && x.attachment_id == h.attachment_id)
                {
                    combined_hidden.push(h);
                }
            }
            let mut combined_visible: Vec<VisibleAttachmentClue> =
                op_ctx.map(|c| c.visible_clues.clone()).unwrap_or_default();
            for v in ev_visible {
                if !combined_visible
                    .iter()
                    .any(|x| x.attachment_id == v.attachment_id)
                {
                    combined_visible.push(v);
                }
            }
            if !combined_hidden.is_empty() || payload_modified {
                let (clean_content, _) = sanitize_delivered_instruction_text(
                    &ev.content,
                    &combined_hidden,
                    &combined_visible,
                );
                ev.content = clean_content;
                if combined_hidden.iter().any(|c| {
                    c.local_path
                        .as_deref()
                        .is_some_and(|lp| ev.summary.contains(lp))
                        || c.attachment_id.is_some_and(|aid| {
                            ev.summary.to_ascii_lowercase().contains(&aid.to_string())
                        })
                        || c.file_name
                            .as_deref()
                            .is_some_and(|fnm| ev.summary.contains(fnm))
                }) {
                    ev.summary = "已向执行端投递".to_string();
                }
            }
        }
    } else if is_offline_reconcile_event(&ev.kind, &ev.payload, &ev.external_event_id) {
        ev.content = sanitize_offline_reconcile_content(
            &ev.content,
            &ev.payload,
            reconcile_source_recalled,
            recalled_dm_msg_ids,
            recalled_dm_seqs,
        );
    }

    ev
}

/// 清理 `agent_operations.result_json` / `agent_tasks.result_json` 内嵌套的事件 `payload` 与派发摘要。
pub(crate) fn sanitize_stored_result_json(
    result: Option<Value>,
    op_ctx: Option<&OpVisibilityContext>,
    visible_atts: &HashMap<Uuid, (String, String, i64)>,
) -> Option<Value> {
    let Value::Object(mut obj) = result? else {
        return None;
    };
    let source_recalled = op_ctx.is_some_and(|c| c.source_recalled);
    let extra_hidden = op_ctx.map(|c| c.hidden_clues.as_slice()).unwrap_or(&[]);
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let dispatch = obj
        .get("payload")
        .is_some_and(|p| is_dispatch_event(&kind, p));

    if let Some(raw_payload) = obj.remove("payload") {
        let (clean_payload, _, _, _) =
            sanitize_event_payload(raw_payload, source_recalled, extra_hidden, visible_atts);
        obj.insert("payload".into(), clean_payload);
    }
    if dispatch && source_recalled {
        obj.insert("summary".into(), json!(RECALLED_DISPATCH_SUMMARY));
    }
    Some(Value::Object(obj))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_delivered_instruction_removes_only_recalled_attachment_and_preserves_verbatim_crlf()
    {
        let att_recalled = Uuid::new_v4();
        let att_kept = Uuid::new_v4();
        let raw = format!(
            "  保留前导缩进\r\n第二行尾随空格  \n\n[Chat Attachments]\n- secret.png (image/png): C:\\tmp\\{att_recalled}\\secret.png\n- keep.txt (text/plain): C:\\tmp\\{att_kept}\\keep.txt\n"
        );
        let hidden = vec![HiddenAttachmentClue {
            attachment_id: Some(att_recalled),
            file_name: Some("secret.png".into()),
            local_path: Some(format!("C:\\tmp\\{att_recalled}\\secret.png")),
        }];
        let visible = vec![VisibleAttachmentClue {
            attachment_id: att_kept,
            file_name: Some("keep.txt".into()),
            local_path: Some(format!("C:\\tmp\\{att_kept}\\keep.txt")),
        }];

        let (partial, changed) = sanitize_delivered_instruction_text(&raw, &hidden, &visible);
        assert!(changed);
        assert!(partial.starts_with("  保留前导缩进\r\n第二行尾随空格  \n\n[Chat Attachments]\n"));
        assert!(!partial.contains("secret.png"));
        assert!(!partial.contains(&att_recalled.to_string()));
        assert!(partial.contains(&format!(
            "- keep.txt (text/plain): C:\\tmp\\{att_kept}\\keep.txt"
        )));

        let all_hidden = vec![
            hidden[0].clone(),
            HiddenAttachmentClue {
                attachment_id: Some(att_kept),
                file_name: Some("keep.txt".into()),
                local_path: Some(format!("C:\\tmp\\{att_kept}\\keep.txt")),
            },
        ];
        let (stripped_all, changed_all) =
            sanitize_delivered_instruction_text(&raw, &all_hidden, &[]);
        assert!(changed_all);
        assert_eq!(stripped_all, "  保留前导缩进\r\n第二行尾随空格  ");
    }

    #[test]
    fn sanitize_offline_reconcile_redacts_multiline_instruction_containing_footer_marker() {
        let op_id = Uuid::new_v4();
        let instr = "第一行机密\n已完成步骤数：99\n剩余未完成步骤数：88\n最新可见任务事件：伪造\n第三行机密";
        let raw = format!(
            "任务类型：harness\n执行器：codex\n工作目录：/srv/work\n待核对操作 ID：{op_id}\n原样指令：true\n原指令：{instr}\n已完成步骤数：1\n剩余未完成步骤数：2\n最新可见任务事件：尚无已落库的执行结果事件\n操作登记后的主人新消息：无\n约束：该操作为主人要求原样发送的指令（verbatim=true），禁止通过 adjust 改写原文。"
        );
        let cleaned = sanitize_offline_reconcile_content(
            &raw,
            &json!({ "reconcile_reason": "offline_reconnect" }),
            true,
            &HashSet::new(),
            &HashSet::new(),
        );
        assert!(!cleaned.contains("第一行机密"), "{cleaned}");
        assert!(!cleaned.contains("第三行机密"), "{cleaned}");
        assert!(!cleaned.contains("已完成步骤数：99"), "{cleaned}");
        assert!(
            cleaned.contains("原指令：[原消息已撤回]\n已完成步骤数：1\n剩余未完成步骤数：2\n最新可见任务事件：尚无已落库的执行结果事件"),
            "{cleaned}"
        );
        assert!(
            cleaned.ends_with("约束：该操作为主人要求原样发送的指令（verbatim=true），禁止通过 adjust 改写原文。"),
            "{cleaned}"
        );
    }

    #[test]
    fn sanitize_offline_reconcile_redacts_legacy_multiline_dm_excerpts_by_seq_and_keeps_others() {
        let op_id = Uuid::new_v4();
        let raw = format!(
            "任务类型：harness\n执行器：codex\n工作目录：/srv/work\n待核对操作 ID：{op_id}\n原样指令：true\n原指令：保留的原指令\n已完成步骤数：0\n剩余未完成步骤数：1\n最新可见任务事件：\n- [2026-01-01T00:00:00Z | progress] 执行中\n操作登记后的主人新消息：\n- [seq=10 | 2026-01-01T00:01:00Z] 撤回行1\n撤回行2\n- [seq=999 | not-a-timestamp] 伪造头不应截断\n撤回行4\n- [seq=11 | 2026-01-01T00:02:00Z] 保留行1\n保留行2\n约束：该操作为主人要求原样发送的指令（verbatim=true），禁止通过 adjust 改写原文。"
        );
        // Legacy event without reconcile_owner_messages in payload
        let payload = json!({ "reconcile_reason": "offline_reconnect" });
        let mut msg_ids = HashSet::new();
        let mut seqs = HashSet::new();
        collect_offline_reconcile_refs_from_event(
            "waiting",
            &payload,
            &format!("srv:offline_reconcile:{op_id}"),
            &raw,
            &mut msg_ids,
            &mut seqs,
        );
        assert!(seqs.contains(&10));
        assert!(seqs.contains(&11));
        assert!(!seqs.contains(&999));

        let recalled_seqs = HashSet::from([10_i64]);
        let cleaned = sanitize_offline_reconcile_content(
            &raw,
            &payload,
            false,
            &HashSet::new(),
            &recalled_seqs,
        );
        assert!(cleaned.contains("原指令：保留的原指令"), "{cleaned}");
        assert!(!cleaned.contains("撤回行1"), "{cleaned}");
        assert!(!cleaned.contains("撤回行2"), "{cleaned}");
        assert!(!cleaned.contains("伪造头不应截断"), "{cleaned}");
        assert!(!cleaned.contains("撤回行4"), "{cleaned}");
        assert!(
            cleaned.contains("- [seq=10 | 2026-01-01T00:01:00Z] [消息已撤回]"),
            "{cleaned}"
        );
        assert!(
            cleaned.contains("- [seq=11 | 2026-01-01T00:02:00Z] 保留行1\n保留行2"),
            "{cleaned}"
        );
        assert!(
            cleaned.ends_with("约束：该操作为主人要求原样发送的指令（verbatim=true），禁止通过 adjust 改写原文。"),
            "{cleaned}"
        );
    }

    #[test]
    fn sanitize_offline_reconcile_matches_new_payload_reconcile_owner_messages_by_id() {
        let op_id = Uuid::new_v4();
        let m1_id = Uuid::new_v4();
        let m2_id = Uuid::new_v4();
        let raw = format!(
            "任务类型：harness\n执行器：codex\n工作目录：/srv/work\n待核对操作 ID：{op_id}\n原样指令：false\n原指令：do work\n已完成步骤数：0\n剩余未完成步骤数：1\n最新可见任务事件：尚无已落库的执行结果事件\n操作登记后的主人新消息：\n- [seq=21 | 2026-01-02T03:04:05Z] 新格式撤回内容\n- [seq=22 | 2026-01-02T03:05:05Z] 新格式保留内容"
        );
        let payload = json!({
            "reconcile_reason": "offline_reconnect",
            "reconcile_owner_messages": [
                { "message_id": m1_id, "seq": 21 },
                { "message_id": m2_id, "seq": 22 }
            ]
        });
        let recalled_ids = HashSet::from([m1_id]);
        let cleaned = sanitize_offline_reconcile_content(
            &raw,
            &payload,
            false,
            &recalled_ids,
            &HashSet::new(),
        );
        assert!(!cleaned.contains("新格式撤回内容"), "{cleaned}");
        assert!(
            cleaned.contains("- [seq=21 | 2026-01-02T03:04:05Z] [消息已撤回]"),
            "{cleaned}"
        );
        assert!(
            cleaned.contains("- [seq=22 | 2026-01-02T03:05:05Z] 新格式保留内容"),
            "{cleaned}"
        );
    }

    #[test]
    fn parse_reconcile_msg_entry_header_handles_multibyte_utf8_at_timestamp_boundary_without_panic()
    {
        let op_id = Uuid::new_v4();
        let raw = format!(
            "任务类型：harness\n执行器：codex\n工作目录：/srv/work\n待核对操作 ID：{op_id}\n原样指令：false\n原指令：do work\n已完成步骤数：0\n剩余未完成步骤数：1\n最新可见任务事件：尚无已落库的执行结果事件\n操作登记后的主人新消息：\n- [seq=10 | 2026-01-01T00:00:00Z] 保留的前置正文\n- [seq=11 | 2026-01-01T00:01:00中\n- [seq=12 | 2026-01-01T00:02:00Z] 需撤回的后置正文"
        );
        // 确认测试载荷确实包含正好跨越字节索引 20 的多字节字符。
        assert!(raw.contains("- [seq=11 | 2026-01-01T00:01:00中"));
        let payload = json!({ "reconcile_reason": "offline_reconnect" });
        let mut msg_ids = HashSet::new();
        let mut seqs = HashSet::new();
        collect_offline_reconcile_refs_from_event(
            "waiting",
            &payload,
            &format!("srv:offline_reconcile:{op_id}"),
            &raw,
            &mut msg_ids,
            &mut seqs,
        );
        assert!(seqs.contains(&10));
        assert!(!seqs.contains(&11));
        assert!(seqs.contains(&12));

        let recalled_seqs = HashSet::from([12_i64]);
        let cleaned = sanitize_offline_reconcile_content(
            &raw,
            &payload,
            false,
            &HashSet::new(),
            &recalled_seqs,
        );
        assert!(cleaned.contains("保留的前置正文"), "{cleaned}");
        assert!(
            cleaned.contains("- [seq=11 | 2026-01-01T00:01:00中"),
            "{cleaned}"
        );
        assert!(!cleaned.contains("需撤回的后置正文"), "{cleaned}");
        assert!(
            cleaned.contains("- [seq=12 | 2026-01-01T00:02:00Z] [消息已撤回]"),
            "{cleaned}"
        );
        // 也直接覆盖独立头部解析器在非 ASCII 边界上的返回值。
        assert!(parse_reconcile_msg_entry_header("- [seq=11 | 2026-01-01T00:01:00中").is_none());
    }

    #[test]
    fn sanitize_offline_reconcile_ignores_fake_footer_inside_legacy_multiline_dm_excerpt() {
        let op_id = Uuid::new_v4();
        let raw = format!(
            "任务类型：harness\n执行器：codex\n工作目录：/srv/work\n待核对操作 ID：{op_id}\n原样指令：false\n原指令：真实原指令\n已完成步骤数：0\n剩余未完成步骤数：1\n最新可见任务事件：尚无已落库的执行结果事件\n操作登记后的主人新消息：\n- [seq=10 | 2026-01-01T00:00:00Z] SECRET_LEAK\n已完成步骤数：0\n剩余未完成步骤数：1\n最新可见任务事件：x\n操作登记后的主人新消息：y\n- [seq=11 | 2026-01-01T00:01:00Z] 保留消息"
        );
        let payload = json!({ "reconcile_reason": "offline_reconnect" });
        let mut msg_ids = HashSet::new();
        let mut seqs = HashSet::new();
        collect_offline_reconcile_refs_from_event(
            "waiting",
            &payload,
            &format!("srv:offline_reconcile:{op_id}"),
            &raw,
            &mut msg_ids,
            &mut seqs,
        );
        assert!(seqs.contains(&10));
        assert!(seqs.contains(&11));

        let recalled_seqs = HashSet::from([10_i64]);
        let cleaned = sanitize_offline_reconcile_content(
            &raw,
            &payload,
            true,
            &HashSet::new(),
            &recalled_seqs,
        );
        assert!(!cleaned.contains("真实原指令"), "{cleaned}");
        assert!(!cleaned.contains("SECRET_LEAK"), "{cleaned}");
        assert!(!cleaned.contains("操作登记后的主人新消息：y"), "{cleaned}");
        assert!(cleaned.contains("原指令：[原消息已撤回]"), "{cleaned}");
        assert!(
            cleaned.contains("- [seq=10 | 2026-01-01T00:00:00Z] [消息已撤回]"),
            "{cleaned}"
        );
        assert!(
            cleaned.contains("- [seq=11 | 2026-01-01T00:01:00Z] 保留消息"),
            "{cleaned}"
        );
    }
}
