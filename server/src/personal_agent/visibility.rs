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

/// 对单条事件执行统一返回时可见性脱敏：
/// - 过滤 `artifacts` 中不可见/已撤回产物；
/// - 过滤 `payload` 中的 `delivered_attachments` / `attachment_paths` / 指令线索；
/// - 对 `dispatched_to_native` 事件，源消息撤回时清空正文与指令摘要，附件撤回时剥离原件线索；
/// - 保留正常执行结果事件（`completed` / `waiting` / `failed` / `progress` / `canceled`）正文。
pub(crate) fn sanitize_event_view(
    row: EventRow,
    op_ctx: Option<&OpVisibilityContext>,
    visible_atts: &HashMap<Uuid, (String, String, i64)>,
    visible_artifact_att_ids: &HashSet<Uuid>,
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
}
