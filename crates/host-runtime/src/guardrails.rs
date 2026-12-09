use crate::store::{HostStore, Schedule, SubagentRun};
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

/// RAII guard for an atomic per-wakeup `post_message` chunk reservation.
/// Releases any unused reserved slots on explicit `settle()` or `Drop`.
pub struct PostMessageQuotaGuard {
    states: Arc<Mutex<HashMap<String, WakeupMessageState>>>,
    brain_run_id: String,
    reserved: u32,
    enqueued: u32,
    is_source_conv: bool,
    settled: bool,
}

impl PostMessageQuotaGuard {
    pub fn record_enqueued(&mut self) {
        self.enqueued = self.enqueued.saturating_add(1).min(self.reserved);
    }

    pub fn settle(mut self) {
        self.settle_inner();
    }

    fn settle_inner(&mut self) {
        if self.settled {
            return;
        }
        self.settled = true;
        if let Ok(mut map) = self.states.lock() {
            let entry = map.entry(self.brain_run_id.clone()).or_default();
            let unused = self.reserved.saturating_sub(self.enqueued);
            entry.count = entry.count.saturating_sub(unused);
            if self.is_source_conv && self.enqueued > 0 {
                entry.posted_to_source = true;
            }
        }
    }
}

impl Drop for PostMessageQuotaGuard {
    fn drop(&mut self) {
        self.settle_inner();
    }
}

/// Atomically reserve `requested_chunks` message slots for `brain_run_id`.
/// Returns HTTP 429 if `current + requested_chunks > MAX_MESSAGES_PER_WAKEUP`.
pub fn reserve_post_message_quota(
    states: Arc<Mutex<HashMap<String, WakeupMessageState>>>,
    brain_run_id: &str,
    requested_chunks: u32,
    is_source_conv: bool,
) -> Result<PostMessageQuotaGuard, (u16, Value)> {
    {
        let mut map = states
            .lock()
            .map_err(|_| (500, json!({ "error": "message quota lock poisoned" })))?;
        let entry = map.entry(brain_run_id.to_string()).or_default();
        if entry.count.saturating_add(requested_chunks) > MAX_MESSAGES_PER_WAKEUP {
            return Err((
                429,
                json!({
                    "error": "max_messages_per_wakeup_exceeded",
                    "message": format!(
                        "单次唤醒最多发送 {} 条消息（当前已用/预留 {}，本次需要 {}）",
                        MAX_MESSAGES_PER_WAKEUP, entry.count, requested_chunks
                    ),
                }),
            ));
        }
        entry.count = entry.count.saturating_add(requested_chunks);
    }
    Ok(PostMessageQuotaGuard {
        states,
        brain_run_id: brain_run_id.to_string(),
        reserved: requested_chunks,
        enqueued: 0,
        is_source_conv,
        settled: false,
    })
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

/// Validate and normalize schedule fields for desktop/local `upsert_schedule` entrypoints.
/// Returns `(normalized_interval_secs, normalized_cron_expr, next_run_at_rfc3339)`.
pub fn normalize_desktop_schedule(
    schedule_kind: &str,
    interval_secs: Option<i64>,
    cron_expr: Option<&str>,
    next_run_at: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(Option<i64>, Option<String>, String), String> {
    match schedule_kind {
        "cron" => {
            let expr = cron_expr
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "cron 模式需要 cron_expr".to_string())?;
            let next = crate::cron::CronExpr::parse(expr)?
                .next_after(now)
                .ok_or_else(|| "无法计算下次触发时间".to_string())?
                .to_rfc3339();
            Ok((None, Some(expr.to_string()), next))
        }
        "interval" => {
            let raw_secs = interval_secs.unwrap_or(300);
            let secs = validate_schedule_interval_secs(raw_secs).map_err(|(_, v)| {
                v.get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("interval_secs 无效")
                    .to_string()
            })?;
            let next = (now + Duration::seconds(secs)).to_rfc3339();
            Ok((Some(secs), None, next))
        }
        "once" => {
            let next = next_run_at
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| (now + Duration::minutes(5)).to_rfc3339());
            Ok((None, None, next))
        }
        _ => Err("schedule_kind 仅支持 once / interval / cron".to_string()),
    }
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

    let resolved_exp = if let Some(raw_exp) = body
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
        parsed.min(max_exp)
    } else if let Some(ttl_secs) = body.get("ttl_secs").and_then(Value::as_i64) {
        if ttl_secs <= 0 {
            return Err((400, json!({ "error": "ttl_secs 必须大于 0" })));
        }
        let max_ttl_secs = MAX_SCHEDULE_TTL_DAYS * 86_400;
        let bounded = ttl_secs.min(max_ttl_secs);
        now + Duration::seconds(bounded)
    } else {
        default_exp
    };

    if resolved_exp <= next_run_at {
        return Err((
            400,
            json!({ "error": "expires_at 必须晚于首次触发时间 next_run_at（且不超过最大有效期上限）" }),
        ));
    }

    Ok(resolved_exp.to_rfc3339())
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
            attachments: Vec::new(),
            ai_context: None,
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

        // expires_at <= next_run_at rejected with 400
        let before_next = (now + Duration::minutes(2)).to_rfc3339();
        assert_eq!(
            resolve_schedule_expires_at(&json!({ "expires_at": before_next }), now, next)
                .unwrap_err()
                .0,
            400
        );
        assert_eq!(
            resolve_schedule_expires_at(&json!({ "expires_at": next.to_rfc3339() }), now, next)
                .unwrap_err()
                .0,
            400
        );

        // ttl_secs shorter than initial delay rejected with 400
        assert_eq!(
            resolve_schedule_expires_at(&json!({ "ttl_secs": 120 }), now, next)
                .unwrap_err()
                .0,
            400
        );

        // once schedule whose next_run_at exceeds MAX_SCHEDULE_TTL_DAYS rejected with 400
        let beyond_max = now + Duration::days(MAX_SCHEDULE_TTL_DAYS + 1);
        assert_eq!(
            resolve_schedule_expires_at(&json!({}), now, beyond_max)
                .unwrap_err()
                .0,
            400
        );
    }

    #[test]
    fn post_message_quota_reserves_atomically_by_chunks_and_settles_unused() {
        let states: Arc<Mutex<HashMap<String, WakeupMessageState>>> =
            Arc::new(Mutex::new(HashMap::new()));

        // Reserve 3 chunks -> in-flight count is immediately 3
        let mut g1 = reserve_post_message_quota(Arc::clone(&states), "br-1", 3, true).unwrap();
        assert_eq!(states.lock().unwrap().get("br-1").unwrap().count, 3);
        assert!(!states.lock().unwrap().get("br-1").unwrap().posted_to_source);

        // Concurrent call requesting 3 chunks fails with 429 (3 + 3 > 5)
        let err = reserve_post_message_quota(Arc::clone(&states), "br-1", 3, true)
            .err()
            .expect("should reject over-quota concurrent reservation");
        assert_eq!(err.0, 429);

        // Concurrent call requesting 2 chunks succeeds (3 + 2 == 5)
        let mut g2 = reserve_post_message_quota(Arc::clone(&states), "br-1", 2, false).unwrap();
        assert_eq!(states.lock().unwrap().get("br-1").unwrap().count, 5);

        // g1 only enqueued 1 of 3 before failing -> releases 2 unused slots on drop/settle
        g1.record_enqueued();
        g1.settle();
        let st = *states.lock().unwrap().get("br-1").unwrap();
        assert_eq!(st.count, 3); // 1 committed from g1 + 2 reserved from g2
        assert!(st.posted_to_source);

        // g2 enqueues both and settles
        g2.record_enqueued();
        g2.record_enqueued();
        g2.settle();
        assert_eq!(states.lock().unwrap().get("br-1").unwrap().count, 3);

        // Remaining capacity is 2; requesting 2 succeeds, 3 fails
        assert!(reserve_post_message_quota(Arc::clone(&states), "br-1", 3, true).is_err());
        let g3 = reserve_post_message_quota(Arc::clone(&states), "br-1", 2, true).unwrap();
        // Dropping g3 without enqueueing releases all 2 slots
        drop(g3);
        assert_eq!(states.lock().unwrap().get("br-1").unwrap().count, 3);
    }

    #[test]
    fn normalize_desktop_schedule_enforces_min_60s_and_bounds() {
        let now = Utc::now();

        // 30-59s interval schedules must be rejected (no silent 30s acceptance)
        for bad in [0, 29, 30, 45, 59, MAX_SCHEDULE_INTERVAL_SECS + 1] {
            let err = normalize_desktop_schedule("interval", Some(bad), None, None, now)
                .expect_err("out-of-range interval_secs should be rejected");
            assert!(err.contains("60"), "error should mention min 60s: {err}");
        }

        // Valid 60s and default None (300s) succeed and persist normalized interval_secs
        let (secs60, cron60, next60) =
            normalize_desktop_schedule("interval", Some(60), None, None, now).unwrap();
        assert_eq!(secs60, Some(60));
        assert!(cron60.is_none());
        let dt60 = DateTime::parse_from_rfc3339(&next60).unwrap().with_timezone(&Utc);
        assert!((dt60 - now).num_seconds() >= 59);

        let (secs_def, _, _) =
            normalize_desktop_schedule("interval", None, None, None, now).unwrap();
        assert_eq!(secs_def, Some(300));

        // Non-interval schedules clear interval_secs
        let (secs_cron, expr, _) =
            normalize_desktop_schedule("cron", Some(45), Some("*/5 * * * *"), None, now).unwrap();
        assert!(secs_cron.is_none());
        assert_eq!(expr.as_deref(), Some("*/5 * * * *"));

        let (secs_once, expr_once, _) =
            normalize_desktop_schedule("once", Some(45), None, None, now).unwrap();
        assert!(secs_once.is_none());
        assert!(expr_once.is_none());
    }
}
