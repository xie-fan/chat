//! Safety guardrails for built-in host agent tools (authorization, target conversation lock,
//! outbound message caps, and schedule limits).

use crate::store::{HostStore, Schedule};
use crate::tools::ToolCallContext;
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub const MAX_MESSAGES_PER_WAKEUP: u32 = 5;
pub const MIN_SCHEDULE_INTERVAL_SECS: i64 = 60;
pub const MAX_SCHEDULE_INTERVAL_SECS: i64 = 30 * 86_400;
pub const MAX_ACTIVE_SCHEDULES: usize = 20;
pub const DEFAULT_SCHEDULE_TTL_DAYS: i64 = 30;
pub const MAX_SCHEDULE_TTL_DAYS: i64 = 90;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WakeupMessageState {
    pub count: u32,
    pub posted_to_source: bool,
}

pub fn require_operator(ctx: &ToolCallContext) -> Result<(), (u16, Value)> {
    if !ctx.can_operate() {
        return Err((
            403,
            json!({ "error": "当前用户缺少主机操作权限（需 operator/owner）" }),
        ));
    }
    Ok(())
}

pub fn load_notify_conv_ids(store: &HostStore) -> Vec<String> {
    let Some(raw) = store.get_kv("remote_supervisor_meta").ok().flatten() else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    val.get("notify_conv_ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub fn validate_target_conversation(
    store: &HostStore,
    ctx: &ToolCallContext,
    target_conv_id: &str,
    tool_name: &str,
) -> Result<(), (u16, Value)> {
    if target_conv_id == ctx.conversation_id {
        return Ok(());
    }
    if ctx.trigger_kind == "chat_message" {
        return Err((
            403,
            json!({
                "error": "forbidden_target_conversation",
                "message": format!("聊天触发的 {tool_name} 仅允许作用于当前会话"),
            }),
        ));
    }
    if ctx.trigger_kind == "cron" {
        let allowed = load_notify_conv_ids(store);
        if allowed.iter().any(|id| id == target_conv_id) {
            return Ok(());
        }
        return Err((
            403,
            json!({
                "error": "forbidden_target_conversation",
                "message": format!("定时任务触发的 {tool_name} 仅允许作用于来源会话或授权通知会话"),
            }),
        ));
    }
    Err((
        403,
        json!({
            "error": "forbidden_target_conversation",
            "message": format!("{tool_name} 目标会话未获授权"),
        }),
    ))
}

pub fn reserve_wakeup_message_slot(
    tracker: &Arc<Mutex<HashMap<String, WakeupMessageState>>>,
    brain_run_id: &str,
    chunks: u32,
) -> Result<(), (u16, Value)> {
    let mut map = tracker.lock().unwrap();
    let st = map.entry(brain_run_id.to_string()).or_default();
    if st.count.saturating_add(chunks) > MAX_MESSAGES_PER_WAKEUP {
        return Err((
            429,
            json!({
                "error": "message_limit_exceeded",
                "message": format!("单次唤醒最多发送 {MAX_MESSAGES_PER_WAKEUP} 条消息"),
            }),
        ));
    }
    Ok(())
}

pub fn commit_wakeup_message_slot(
    tracker: &Arc<Mutex<HashMap<String, WakeupMessageState>>>,
    brain_run_id: &str,
    chunks: u32,
    posted_to_source: bool,
) {
    let mut map = tracker.lock().unwrap();
    let st = map.entry(brain_run_id.to_string()).or_default();
    st.count = st.count.saturating_add(chunks);
    if posted_to_source {
        st.posted_to_source = true;
    }
}

pub fn validate_schedule_bounds(
    store: &HostStore,
    schedule: &mut Schedule,
) -> Result<(), (u16, Value)> {
    let existing = store.list_schedules(None).unwrap_or_default();
    let active_count = existing
        .iter()
        .filter(|s| s.enabled && s.id != schedule.id)
        .count();
    if schedule.enabled && active_count >= MAX_ACTIVE_SCHEDULES {
        return Err((
            400,
            json!({
                "error": format!("最多允许同时启用 {MAX_ACTIVE_SCHEDULES} 个定时巡检任务"),
            }),
        ));
    }
    if schedule.schedule_kind == "interval" {
        let secs = schedule.interval_secs.unwrap_or(MIN_SCHEDULE_INTERVAL_SECS);
        if secs < MIN_SCHEDULE_INTERVAL_SECS || secs > MAX_SCHEDULE_INTERVAL_SECS {
            return Err((
                400,
                json!({
                    "error": format!("间隔时间需在 {MIN_SCHEDULE_INTERVAL_SECS}..={MAX_SCHEDULE_INTERVAL_SECS} 秒之间"),
                }),
            ));
        }
    }
    let now = Utc::now();
    let max_exp = now + Duration::days(MAX_SCHEDULE_TTL_DAYS);
    let default_exp = now + Duration::days(DEFAULT_SCHEDULE_TTL_DAYS);
    let resolved_exp = schedule
        .expires_at
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc).min(max_exp))
        .unwrap_or(default_exp);
    schedule.expires_at = Some(resolved_exp.to_rfc3339());
    Ok(())
}
