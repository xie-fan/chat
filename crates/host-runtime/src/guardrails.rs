use crate::store::{HostStore, Schedule, SubagentRun};
use crate::tools::ToolCallContext;
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};

pub const MAX_MESSAGES_PER_WAKEUP: u32 = 5;
pub const MIN_SCHEDULE_INTERVAL_SECS: i64 = 60;
pub const MAX_SCHEDULE_INTERVAL_SECS: i64 = 30 * 86_400;
pub const MAX_ACTIVE_SCHEDULES: usize = 20;
pub const DEFAULT_SCHEDULE_TTL_DAYS: i64 = 30;
pub const MAX_SCHEDULE_TTL_DAYS: i64 = 90;

/// Per-`brain_run_id` outbound message tracking state.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WakeupMessageState {
    pub count: u32,
    pub posted_to_source: bool,
}

/// Enforce operator/owner role (or authorized background trigger) before privileged operations.
pub fn require_operator(ctx: &ToolCallContext) -> Result<(), (u16, Value)> {
    if !ctx.can_operate() {
        return Err((
            403,
            json!({ "error": "当前用户缺少主机操作权限（需 operator/owner）" }),
        ));
    }
    Ok(())
}

/// Load read-only `notify_conv_ids` synced from server Postgres via `supervisor_config_sync`.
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

/// Validate target `conversation_id` for outbound/scheduling tools (`post_message`, `schedule_wakeup`).
///
/// - On `chat_message` triggers: locked strictly to `ctx.conversation_id`.
/// - On background triggers (`cron`, `subagent_done`, `approval_resolved`, `delegation`):
///   allowed only if equal to `ctx.conversation_id` or present in `notify_conv_ids`.
/// - On any other trigger kind: defaults to strict `ctx.conversation_id` lock.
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
    let is_background = matches!(
        ctx.trigger_kind.as_str(),
        "cron" | "subagent_done" | "approval_resolved" | "delegation"
    );
    if is_background {
        let allowed = load_notify_conv_ids(store);
        if allowed.iter().any(|id| id == target_conv_id) {
            return Ok(());
        }
        return Err((
            403,
            json!({
                "error": "forbidden_target_conversation",
                "message": format!("后台触发的 {tool_name} 仅允许作用于来源会话或 notify_conv_ids 授权会话"),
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

/// Load a `SubagentRun` only if it belongs to `ctx.conversation_id`.
/// Returns `Ok(None)` if the run does not exist or belongs to a different conversation.
pub fn load_scoped_subagent_run(
    store: &HostStore,
    ctx: &ToolCallContext,
    run_id: &str,
) -> Result<Option<SubagentRun>, String> {
    match store.get_subagent_run(run_id)? {
        Some(run) if run.conversation_id == ctx.conversation_id => Ok(Some(run)),
        Some(_) | None => Ok(None),
    }
}

/// Enforce the per-wakeup `post_message` cap (`MAX_MESSAGES_PER_WAKEUP`).
pub fn check_post_message_quota(state: Option<WakeupMessageState>) -> Result<(), (u16, Value)> {
    let sent = state.map(|s| s.count).unwrap_or(0);
    if sent >= MAX_MESSAGES_PER_WAKEUP {
        return Err((
            429,
            json!({
                "error": "max_messages_per_wakeup_exceeded",
                "message": format!("单次唤醒最多发送 {} 条消息", MAX_MESSAGES_PER_WAKEUP),
            }),
        ));
    }
    Ok(())
}

/// Compare two RFC3339 timestamps (`a <= b`), falling back to lexical comparison if parsing fails.
pub fn rfc3339_lte(a: &str, b: &str) -> bool {
    match (DateTime::parse_from_rfc3339(a), DateTime::parse_from_rfc3339(b)) {
        (Ok(ta), Ok(tb)) => ta.with_timezone(&Utc) <= tb.with_timezone(&Utc),
        _ => a <= b,
    }
}

/// Returns `true` if the schedule has an `expires_at` timestamp at or before `now`.
pub fn is_schedule_expired(schedule: &Schedule, now: DateTime<Utc>) -> bool {
    let Some(exp) = schedule
        .expires_at
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    match DateTime::parse_from_rfc3339(exp) {
        Ok(dt) => dt.with_timezone(&Utc) <= now,
        Err(_) => exp <= now.to_rfc3339().as_str(),
    }
}

/// Enforce the active schedule cap (`MAX_ACTIVE_SCHEDULES`).
pub fn check_active_schedule_cap(
    store: &HostStore,
    now: DateTime<Utc>,
) -> Result<(), (u16, Value)> {
    let schedules = store
        .list_schedules(None)
        .map_err(|e| (500, json!({ "error": e })))?;
    let active_count = schedules
        .iter()
        .filter(|s| s.enabled && !is_schedule_expired(s, now))
        .count();
    if active_count >= MAX_ACTIVE_SCHEDULES {
        return Err((
            429,
            json!({
                "error": "max_active_schedules_reached",
                "message": format!("活跃定时任务数量已达上限 {}", MAX_ACTIVE_SCHEDULES),
            }),
        ));
    }
    Ok(())
}

/// Enforce minimum and maximum schedule interval bounds (`60..=2_592_000` seconds).
pub fn validate_schedule_interval_secs(secs: i64) -> Result<i64, (u16, Value)> {
    if !(MIN_SCHEDULE_INTERVAL_SECS..=MAX_SCHEDULE_INTERVAL_SECS).contains(&secs) {
        return Err((
            400,
            json!({
                "error": format!(
                    "interval_secs 必须在 {}..={} 之间",
                    MIN_SCHEDULE_INTERVAL_SECS, MAX_SCHEDULE_INTERVAL_SECS
                )
            }),
        ));
    }
    Ok(secs)
}

/// Compute a bounded, non-null `expires_at` RFC3339 timestamp for a new schedule.
pub fn resolve_schedule_expires_at(
    body: &Value,
    now: DateTime<Utc>,
    next_run_at: DateTime<Utc>,
) -> Result<String, (u16, Value)> {
    let max_exp = now + Duration::days(MAX_SCHEDULE_TTL_DAYS);
    let default_exp = (now + Duration::days(DEFAULT_SCHEDULE_TTL_DAYS))
        .max(next_run_at + Duration::hours(1))
        .min(max_exp);

    if let Some(raw_exp) = body
        .get("expires_at")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let parsed = DateTime::parse_from_rfc3339(raw_exp)
            .map(|dt| dt.with_timezone(&Utc))
            .map_err(|_| (400, json!({ "error": "expires_at 必须是合法 RFC3339 时间" })))?;
        if parsed <= now {
            return Err((400, json!({ "error": "expires_at 必须晚于当前时间" })));
        }
        return Ok(parsed.min(max_exp).to_rfc3339());
    }

    if let Some(ttl_secs) = body.get("ttl_secs").and_then(Value::as_i64) {
        if ttl_secs <= 0 {
            return Err((400, json!({ "error": "ttl_secs 必须大于 0" })));
        }
        let max_ttl_secs = MAX_SCHEDULE_TTL_DAYS * 86_400;
        let bounded = ttl_secs.min(max_ttl_secs);
        return Ok((now + Duration::seconds(bounded)).to_rfc3339());
    }

    Ok(default_exp.to_rfc3339())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use uuid::Uuid;

    fn temp_store(tag: &str) -> (PathBuf, HostStore) {
        let dir = std::env::temp_dir().join(format!("guardrails-test-{tag}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = HostStore::open(&dir).unwrap();
        (dir, store)
    }

    fn make_ctx(trigger_kind: &str, role: Option<&str>) -> ToolCallContext {
        ToolCallContext {
            brain_run_id: "br-1".into(),
            conversation_id: "conv-src".into(),
            conv_type: "group".into(),
            source_client_msg_id: "cm-1".into(),
            source_server_msg_id: Some("sm-1".into()),
            requester_user_id: "u-1".into(),
            requester_host_role: role.map(str::to_owned),
            trigger_kind: trigger_kind.into(),
            host_id: "host-1".into(),
        }
    }

    #[test]
    fn target_conversation_locked_on_chat_and_allowlisted_on_background() {
        let (dir, store) = temp_store("target-conv");
        store
            .put_kv(
                "remote_supervisor_meta",
                &json!({ "notify_conv_ids": ["conv-notify-1", "conv-notify-2"] }).to_string(),
            )
            .unwrap();

        let chat_ctx = make_ctx("chat_message", Some("owner"));
        assert!(validate_target_conversation(&store, &chat_ctx, "conv-src", "post_message").is_ok());
        // Even if in notify_conv_ids, chat_message triggers must lock to source conversation
        let err =
            validate_target_conversation(&store, &chat_ctx, "conv-notify-1", "post_message")
                .unwrap_err();
        assert_eq!(err.0, 403);

        for trig in ["cron", "subagent_done", "approval_resolved", "delegation"] {
            let bg_ctx = make_ctx(trig, Some("owner"));
            assert!(
                validate_target_conversation(&store, &bg_ctx, "conv-src", "post_message").is_ok()
            );
            assert!(
                validate_target_conversation(&store, &bg_ctx, "conv-notify-1", "post_message")
                    .is_ok()
            );
            let err =
                validate_target_conversation(&store, &bg_ctx, "conv-other", "post_message")
                    .unwrap_err();
            assert_eq!(err.0, 403);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn operator_check_blocks_non_operators_on_chat_triggers() {
        assert_eq!(
            require_operator(&make_ctx("chat_message", None)).unwrap_err().0,
            403
        );
        assert_eq!(
            require_operator(&make_ctx("chat_message", Some("viewer")))
                .unwrap_err()
                .0,
            403
        );
        assert!(require_operator(&make_ctx("chat_message", Some("operator"))).is_ok());
        assert!(require_operator(&make_ctx("chat_message", Some("owner"))).is_ok());
        assert!(require_operator(&make_ctx("cron", None)).is_ok());
    }

    #[test]
    fn post_message_quota_caps_at_five() {
        assert!(check_post_message_quota(None).is_ok());
        assert!(check_post_message_quota(Some(WakeupMessageState {
            count: 4,
            posted_to_source: true,
        }))
        .is_ok());
        let err = check_post_message_quota(Some(WakeupMessageState {
            count: 5,
            posted_to_source: true,
        }))
        .unwrap_err();
        assert_eq!(err.0, 429);
    }

    #[test]
    fn schedule_interval_and_ttl_bounds_enforced() {
        assert_eq!(validate_schedule_interval_secs(59).unwrap_err().0, 400);
        assert_eq!(validate_schedule_interval_secs(60).unwrap(), 60);
        assert_eq!(
            validate_schedule_interval_secs(MAX_SCHEDULE_INTERVAL_SECS + 1)
                .unwrap_err()
                .0,
            400
        );

        let now = Utc::now();
        let next = now + Duration::minutes(5);
        let default_exp = resolve_schedule_expires_at(&json!({}), now, next).unwrap();
        let parsed = DateTime::parse_from_rfc3339(&default_exp)
            .unwrap()
            .with_timezone(&Utc);
        assert!(parsed > now);
        assert!(parsed <= now + Duration::days(MAX_SCHEDULE_TTL_DAYS) + Duration::seconds(1));

        // Past expires_at rejected
        let past = (now - Duration::minutes(1)).to_rfc3339();
        assert_eq!(
            resolve_schedule_expires_at(&json!({ "expires_at": past }), now, next)
                .unwrap_err()
                .0,
            400
        );

        // Overly large expires_at clamped to MAX_SCHEDULE_TTL_DAYS
        let far = (now + Duration::days(365)).to_rfc3339();
        let clamped = resolve_schedule_expires_at(&json!({ "expires_at": far }), now, next).unwrap();
        let clamped_dt = DateTime::parse_from_rfc3339(&clamped)
            .unwrap()
            .with_timezone(&Utc);
        assert!(clamped_dt <= now + Duration::days(MAX_SCHEDULE_TTL_DAYS) + Duration::seconds(1));
    }
}
