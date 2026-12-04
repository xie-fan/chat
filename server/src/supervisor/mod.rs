//! Machine Supervisor Agent 控制面（ADR-002 P3-P6）。

pub mod context;
pub mod cron;
pub mod dispatcher;
pub mod drivers;
pub mod routes;
pub mod tools;

use crate::acp::authz::{self, HostRole};
use crate::error::{AppError, AppResult};
use crate::model::{MessageView, WsOut};
use crate::state::{ConnMsg, SharedState};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

pub const MAX_POST_MESSAGES_PER_WAKEUP: usize = 5;
pub const MAX_ACTIVE_SCHEDULES_PER_SUPERVISOR: i64 = 20;
pub const MAX_FOLLOWUP_QUEUE_LEN: usize = 10;
pub const MAX_PROGRESS_ENTRIES: usize = 50;
pub const WRITE_LEASE_MINS: i64 = 30;
pub const RUN_SURVIVAL_GRACE_SECS: i64 = 90;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisorBrief {
    pub bot_user_id: Uuid,
    pub username: String,
    pub display_name: String,
    pub driver_kind: String,
    pub disabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisorCardView {
    pub task_id: Uuid,
    pub supervisor_bot_id: Uuid,
    pub supervisor_name: String,
    pub host_id: Uuid,
    pub host_name: String,
    pub title: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delegated_to_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acp_session_id: Option<Uuid>,
    pub can_drill_down: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisorView {
    pub bot_user_id: Uuid,
    pub username: String,
    pub display_name: String,
    pub has_avatar: bool,
    pub avatar_version: i32,
    pub host_id: Uuid,
    pub host_name: String,
    pub host_online: bool,
    pub my_role: String,
    pub created_by_user_id: Option<Uuid>,
    pub billing_user_id: Option<Uuid>,
    pub driver_kind: String,
    pub driver_agent_id: Option<Uuid>,
    pub driver_config: Value,
    pub trigger_policy: String,
    pub allowed_sender_ids: Vec<Uuid>,
    pub notify_conv_ids: Vec<Uuid>,
    pub profile_md: String,
    pub profile_version: i32,
    pub max_parallel_workers: i32,
    pub max_hop_depth: i32,
    pub disabled_at: Option<DateTime<Utc>>,
    pub dm_conversation_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisorTaskBudget {
    pub max_wakeups: i64,
    pub used_wakeups: i64,
    pub max_workers: i64,
    pub used_workers: i64,
}

impl Default for SupervisorTaskBudget {
    fn default() -> Self {
        Self {
            max_wakeups: 12,
            used_wakeups: 0,
            max_workers: 4,
            used_workers: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisorTaskView {
    pub id: Uuid,
    pub parent_task_id: Option<Uuid>,
    pub root_task_id: Uuid,
    pub hop_depth: i32,
    pub supervisor_bot_id: Uuid,
    pub supervisor_username: String,
    pub supervisor_name: String,
    pub host_id: Uuid,
    pub host_name: String,
    pub conversation_id: Uuid,
    pub source_msg_seq: Option<i64>,
    pub requester_user_id: Option<Uuid>,
    pub title: String,
    pub origin_prompt: String,
    pub plan: Value,
    pub state: String,
    pub hard_deadline_at: Option<DateTime<Utc>>,
    pub idle_timeout_secs: i32,
    pub last_activity_at: DateTime<Utc>,
    pub approval_timeout_secs: i32,
    pub approval_waiting_since: Option<DateTime<Utc>>,
    pub budget: SupervisorTaskBudget,
    pub cancel_reason: Option<String>,
    pub acp_workspace_id: Option<Uuid>,
    pub acp_agent_id: Option<Uuid>,
    pub agent_name: Option<String>,
    pub acp_session_id: Option<Uuid>,
    pub brain_session_id: Option<Uuid>,
    pub worktree_branch: Option<String>,
    pub run_id: Option<Uuid>,
    pub resumed_state: Option<String>,
    pub handover: Option<Value>,
    pub progress: Value,
    pub correlation_id: Uuid,
    pub visited_hosts: Vec<Uuid>,
    pub card_message_id: Option<Uuid>,
    pub child_count: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisorScheduleView {
    pub id: Uuid,
    pub supervisor_bot_id: Uuid,
    pub conversation_id: Uuid,
    pub name: String,
    pub schedule_kind: String,
    pub interval_secs: Option<i32>,
    pub cron_expr: Option<String>,
    pub prompt: String,
    pub enabled: bool,
    pub max_runs: Option<i32>,
    pub run_count: i32,
    pub next_run_at: DateTime<Utc>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryProposalView {
    pub event_id: Uuid,
    pub supervisor_bot_id: Uuid,
    pub task_id: Option<Uuid>,
    pub proposed_append: String,
    pub reason: String,
    pub status: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WakeupPacket {
    pub wakeup_id: Uuid,
    pub supervisor_bot_id: Uuid,
    pub host_id: Uuid,
    pub conversation_id: Uuid,
    pub source_kind: String,
    pub root_task_id: Option<Uuid>,
    pub prompt: String,
    pub covered_seq_from: Option<i64>,
    pub covered_seq_to: Option<i64>,
    pub input_hash: String,
    pub events: Vec<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WakeupOutcome {
    pub status: String, // "ok" | "error" | "policy_violation"
    pub final_text: String,
    pub error: Option<String>,
    pub brain_session_id: Option<Uuid>,
}

#[derive(Debug, Clone)]
pub struct SupervisorRow {
    pub bot_user_id: Uuid,
    pub username: String,
    pub display_name: String,
    pub has_avatar: bool,
    pub avatar_version: i32,
    pub host_id: Uuid,
    pub host_name: String,
    pub host_online: bool,
    pub created_by_user_id: Option<Uuid>,
    pub billing_user_id: Option<Uuid>,
    pub driver_kind: String,
    pub driver_agent_id: Option<Uuid>,
    pub driver_config: Value,
    pub trigger_policy: String,
    pub allowed_sender_ids: Vec<Uuid>,
    pub notify_conv_ids: Vec<Uuid>,
    pub profile_md: String,
    pub profile_version: i32,
    pub max_parallel_workers: i32,
    pub max_hop_depth: i32,
    pub disabled_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// 绝不向前端回显明文密钥；改为 `has_api_key` / `has_auth_token` 布尔提示。
pub fn mask_driver_config(raw: &Value, is_owner: bool) -> Value {
    let Some(obj) = raw.as_object() else {
        return json!({});
    };
    let mut out = serde_json::Map::new();
    for (k, v) in obj {
        if matches!(k.as_str(), "api_key" | "auth_token" | "secret" | "webhook_secret") {
            let present = v.as_str().is_some_and(|s| !s.trim().is_empty());
            if is_owner && present {
                out.insert(format!("has_{k}"), json!(true));
            }
            continue;
        }
        if is_owner || matches!(k.as_str(), "model" | "timeout_secs") {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

/// PATCH 时合并 `driver_config`：新请求省略或传空串的密钥字段沿用旧值。
pub fn merge_driver_config(existing: &Value, incoming: &Value) -> Value {
    let mut base = existing.as_object().cloned().unwrap_or_default();
    if let Some(patch) = incoming.as_object() {
        for (k, v) in patch {
            if k.starts_with("has_") {
                continue;
            }
            if matches!(k.as_str(), "api_key" | "auth_token" | "secret" | "webhook_secret") {
                if v.as_str().is_some_and(|s| !s.trim().is_empty()) {
                    base.insert(k.clone(), v.clone());
                }
                continue;
            }
            base.insert(k.clone(), v.clone());
        }
    }
    Value::Object(base)
}

pub fn is_valid_driver_kind(k: &str) -> bool {
    matches!(k, "acp_cli" | "builtin_api" | "custom_http")
}

pub fn is_valid_trigger_policy(p: &str) -> bool {
    matches!(p, "owner_only" | "allowlist" | "group_any")
}

pub fn is_active_task_state(state: &str) -> bool {
    matches!(
        state,
        "pending" | "planning" | "running" | "waiting_permission" | "waiting_delegation"
    )
}

/// 判断 IP 是否属于 loopback、RFC1918 私网、link-local/云 metadata、CGNAT、未指定、组播或 IPv6 ULA。
pub fn is_private_or_reserved_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local() // 含 169.254.169.254 云 metadata
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_documentation()
                || (a == 100 && (64..=127).contains(&b)) // RFC 6598 CGNAT
                || a == 0
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_private_or_reserved_ip(std::net::IpAddr::V4(mapped));
            }
            let seg0 = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00 // RFC 4193 ULA (含 fd00:ec2::254)
                || (seg0 & 0xffc0) == 0xfe80 // link-local
        }
    }
}

/// 校验主管外部驱动 URL（`builtin_api` / `custom_http`），默认拒绝 loopback/私网/metadata 防 SSRF。
pub fn validate_http_url(raw: &str, allow_private: bool) -> AppResult<String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 512 || s.chars().any(char::is_whitespace) {
        return Err(AppError::bad_request("invalid driver http(s) url"));
    }
    let parsed = reqwest::Url::parse(s)
        .map_err(|_| AppError::bad_request("invalid driver http(s) url"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AppError::bad_request("driver url must use http or https"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::bad_request(
            "driver url must not contain embedded credentials",
        ));
    }
    let Some(host) = parsed.host_str() else {
        return Err(AppError::bad_request("driver url missing host"));
    };
    let host_lc = host.trim_end_matches('.').to_ascii_lowercase();
    if matches!(
        host_lc.as_str(),
        "metadata.google.internal" | "metadata.goog" | "instance-data"
    ) {
        return Err(AppError::bad_request(
            "driver url cannot target cloud metadata host",
        ));
    }
    if !allow_private {
        if host_lc == "localhost"
            || host_lc.ends_with(".localhost")
            || host_lc.ends_with(".local")
            || host_lc.ends_with(".internal")
        {
            return Err(AppError::bad_request(
                "driver url cannot target local/private host (set SUPERVISOR_ALLOW_PRIVATE_URLS=true to opt in)",
            ));
        }
        let unbracketed = host_lc.trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = unbracketed.parse::<std::net::IpAddr>() {
            if is_private_or_reserved_ip(ip) {
                return Err(AppError::bad_request(
                    "driver url cannot target loopback, private, or metadata IP",
                ));
            }
        }
    }
    Ok(s.trim_end_matches('/').to_string())
}

pub fn json_uuid_vec(v: &Value) -> Vec<Uuid> {
    v.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().and_then(|s| Uuid::parse_str(s).ok()))
                .collect()
        })
        .unwrap_or_default()
}

pub async fn load_supervisor_row(st: &SharedState, bot_user_id: Uuid) -> AppResult<SupervisorRow> {
    let row = sqlx::query(
        "SELECT s.bot_user_id, u.username::text AS username, u.display_name,
                (u.avatar_path IS NOT NULL) AS has_avatar, u.avatar_version,
                s.host_id, h.name AS host_name, h.online AS host_online,
                s.created_by_user_id, s.billing_user_id, s.driver_kind, s.driver_agent_id,
                s.driver_config, s.trigger_policy, s.allowed_sender_ids, s.notify_conv_ids,
                s.profile_md, s.profile_version, s.max_parallel_workers, s.max_hop_depth,
                COALESCE(s.disabled_at, u.disabled_at) AS disabled_at,
                s.created_at, s.updated_at
           FROM supervisors s
           JOIN users u ON u.id = s.bot_user_id
           JOIN acp_hosts h ON h.id = s.host_id
          WHERE s.bot_user_id = $1",
    )
    .bind(bot_user_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("supervisor not found"))?;
    Ok(supervisor_row_from_pg(st, &row))
}

fn supervisor_row_from_pg(st: &SharedState, r: &sqlx::postgres::PgRow) -> SupervisorRow {
    let host_id: Uuid = r.get("host_id");
    let host_online = st.acp_hosts.contains_key(&host_id) || r.get::<bool, _>("host_online");
    SupervisorRow {
        bot_user_id: r.get("bot_user_id"),
        username: r.get("username"),
        display_name: r.get("display_name"),
        has_avatar: r.get("has_avatar"),
        avatar_version: r.get("avatar_version"),
        host_id,
        host_name: r.get("host_name"),
        host_online,
        created_by_user_id: r.get("created_by_user_id"),
        billing_user_id: r.get("billing_user_id"),
        driver_kind: r.get("driver_kind"),
        driver_agent_id: r.get("driver_agent_id"),
        driver_config: r.get("driver_config"),
        trigger_policy: r.get("trigger_policy"),
        allowed_sender_ids: json_uuid_vec(&r.get::<Value, _>("allowed_sender_ids")),
        notify_conv_ids: json_uuid_vec(&r.get::<Value, _>("notify_conv_ids")),
        profile_md: r.get("profile_md"),
        profile_version: r.get("profile_version"),
        max_parallel_workers: r.get("max_parallel_workers"),
        max_hop_depth: r.get("max_hop_depth"),
        disabled_at: r.get("disabled_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

pub async fn find_dm_conv(pool: &PgPool, a: Uuid, b: Uuid) -> Option<Uuid> {
    let (lo, hi) = crate::domain::canonical_pair(a, b);
    let key = format!("{lo}:{hi}");
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM conversations WHERE dm_key = $1")
        .bind(key)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
}

pub fn supervisor_view_for(
    row: &SupervisorRow,
    role: HostRole,
    dm_conversation_id: Option<Uuid>,
) -> SupervisorView {
    let is_owner = role >= HostRole::Owner;
    SupervisorView {
        bot_user_id: row.bot_user_id,
        username: row.username.clone(),
        display_name: row.display_name.clone(),
        has_avatar: row.has_avatar,
        avatar_version: row.avatar_version,
        host_id: row.host_id,
        host_name: row.host_name.clone(),
        host_online: row.host_online,
        my_role: role.as_str().to_string(),
        created_by_user_id: row.created_by_user_id,
        billing_user_id: row.billing_user_id,
        driver_kind: row.driver_kind.clone(),
        driver_agent_id: row.driver_agent_id,
        driver_config: mask_driver_config(&row.driver_config, is_owner),
        trigger_policy: row.trigger_policy.clone(),
        allowed_sender_ids: if is_owner { row.allowed_sender_ids.clone() } else { Vec::new() },
        notify_conv_ids: if is_owner { row.notify_conv_ids.clone() } else { Vec::new() },
        profile_md: if is_owner { row.profile_md.clone() } else { String::new() },
        profile_version: row.profile_version,
        max_parallel_workers: row.max_parallel_workers,
        max_hop_depth: row.max_hop_depth,
        disabled_at: row.disabled_at,
        dm_conversation_id,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

pub async fn load_supervisor_view(
    st: &SharedState,
    viewer_uid: Uuid,
    bot_user_id: Uuid,
) -> AppResult<SupervisorView> {
    let row = load_supervisor_row(st, bot_user_id).await?;
    let role = authz::require_host_role(&st.pool, viewer_uid, row.host_id, HostRole::Viewer).await?;
    let dm = find_dm_conv(&st.pool, viewer_uid, row.bot_user_id).await;
    Ok(supervisor_view_for(&row, role, dm))
}

pub async fn broadcast_supervisor_upserted(st: &SharedState, bot_user_id: Uuid) {
    let Ok(row) = load_supervisor_row(st, bot_user_id).await else {
        return;
    };
    let rows = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT g.user_id, g.role FROM acp_host_grants g JOIN users u ON u.id = g.user_id
          WHERE g.host_id = $1 AND u.disabled_at IS NULL",
    )
    .bind(row.host_id)
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();
    for (uid, role_s) in rows {
        let role = HostRole::from_str(&role_s).unwrap_or(HostRole::Viewer);
        let dm = find_dm_conv(&st.pool, uid, row.bot_user_id).await;
        let view = supervisor_view_for(&row, role, dm);
        let payload = json!({
            "type": "acp_event",
            "event": "supervisor_upserted",
            "data": { "supervisor": view },
        })
        .to_string();
        st.send_to_user(uid, &payload);
    }
}

pub fn task_view_from_row(r: &sqlx::postgres::PgRow) -> SupervisorTaskView {
    let budget: SupervisorTaskBudget =
        serde_json::from_value(r.get::<Value, _>("budget_json")).unwrap_or_default();
    SupervisorTaskView {
        id: r.get("id"),
        parent_task_id: r.get("parent_task_id"),
        root_task_id: r.get("root_task_id"),
        hop_depth: r.get("hop_depth"),
        supervisor_bot_id: r.get("supervisor_bot_id"),
        supervisor_username: r.get("supervisor_username"),
        supervisor_name: r.get("supervisor_name"),
        host_id: r.get("host_id"),
        host_name: r.get("host_name"),
        conversation_id: r.get("conversation_id"),
        source_msg_seq: r.get("source_msg_seq"),
        requester_user_id: r.get("requester_user_id"),
        title: r.get("title"),
        origin_prompt: r.get("origin_prompt"),
        plan: r.get("plan_json"),
        state: r.get("state"),
        hard_deadline_at: r.get("hard_deadline_at"),
        idle_timeout_secs: r.get("idle_timeout_secs"),
        last_activity_at: r.get("last_activity_at"),
        approval_timeout_secs: r.get("approval_timeout_secs"),
        approval_waiting_since: r.get("approval_waiting_since"),
        budget,
        cancel_reason: r.get("cancel_reason"),
        acp_workspace_id: r.get("acp_workspace_id"),
        acp_agent_id: r.get("acp_agent_id"),
        agent_name: r.get("agent_name"),
        acp_session_id: r.get("acp_session_id"),
        brain_session_id: r.get("brain_session_id"),
        worktree_branch: r.get("worktree_branch"),
        run_id: r.get("run_id"),
        resumed_state: r.get("resumed_state"),
        handover: r.get("handover_json"),
        progress: r.get("progress_json"),
        correlation_id: r.get("correlation_id"),
        visited_hosts: json_uuid_vec(&r.get::<Value, _>("visited_hosts")),
        card_message_id: r.get("card_message_id"),
        child_count: r.get("child_count"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

pub const TASK_SELECT_SQL: &str = "\
    SELECT t.id, t.parent_task_id, t.root_task_id, t.hop_depth,
           t.supervisor_bot_id, u.username::text AS supervisor_username, u.display_name AS supervisor_name,
           t.host_id, h.name AS host_name, t.conversation_id, t.source_msg_seq, t.requester_user_id,
           t.title, t.origin_prompt, t.plan_json, t.state, t.hard_deadline_at,
           t.idle_timeout_secs, t.last_activity_at, t.approval_timeout_secs, t.approval_waiting_since,
           t.budget_json, t.cancel_reason, t.acp_workspace_id, t.acp_agent_id,
           ag.name AS agent_name, t.acp_session_id, t.brain_session_id,
           t.worktree_branch, t.run_id, t.resumed_state, t.handover_json, t.progress_json,
           t.correlation_id, t.visited_hosts, t.card_message_id,
           (SELECT count(*) FROM supervisor_tasks c WHERE c.parent_task_id = t.id)::bigint AS child_count,
           t.created_at, t.updated_at
      FROM supervisor_tasks t
      JOIN users u ON u.id = t.supervisor_bot_id
      JOIN acp_hosts h ON h.id = t.host_id
      LEFT JOIN acp_agents ag ON ag.id = t.acp_agent_id";

pub async fn load_task_view(pool: &PgPool, task_id: Uuid) -> AppResult<SupervisorTaskView> {
    let sql = format!("{TASK_SELECT_SQL} WHERE t.id = $1");
    let row = sqlx::query(&sql)
        .bind(task_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AppError::not_found("supervisor task not found"))?;
    Ok(task_view_from_row(&row))
}

pub fn broadcast_task_upserted(st: &SharedState, task: &SupervisorTaskView) {
    authz::broadcast_host_acp(
        st,
        task.host_id,
        HostRole::Viewer,
        "supervisor_task_upserted",
        json!({ "task": task }),
    );
}

fn derive_progress_label(plan: &Value, progress: &Value) -> Option<String> {
    if let Some(arr) = progress.as_array().filter(|a| !a.is_empty()) {
        if let Some(last) = arr.last().and_then(|x| x["summary"].as_str()) {
            let trimmed = last.trim();
            if !trimmed.is_empty() {
                return Some(context::truncate_chars(trimmed, 80));
            }
        }
    }
    if let Some(arr) = plan.as_array().filter(|a| !a.is_empty()) {
        let done = arr.iter().filter(|x| x["state"] == "done").count();
        return Some(format!("步骤 {done}/{}", arr.len()));
    }
    None
}

/// 批量为 `kind == 'supervisor_card'` 消息填充严格按观看者脱敏的 `SupervisorCardView`（零 N+1）。
pub async fn hydrate_supervisor_cards(
    pool: &PgPool,
    viewer_uid: Uuid,
    messages: &mut [MessageView],
) {
    let card_msg_ids: Vec<Uuid> = messages
        .iter()
        .filter(|m| m.kind == "supervisor_card" && m.deleted_at.is_none())
        .map(|m| m.id)
        .collect();
    if card_msg_ids.is_empty() {
        return;
    }

    let rows = match sqlx::query(
        "SELECT t.card_message_id, t.id AS task_id, t.supervisor_bot_id,
                u.display_name AS supervisor_name, t.host_id, h.name AS host_name,
                t.title, t.state, t.plan_json, t.progress_json,
                ag.name AS agent_name,
                (SELECT cu.display_name
                   FROM supervisor_tasks ct
                   JOIN users cu ON cu.id = ct.supervisor_bot_id
                  WHERE ct.parent_task_id = t.id
                  ORDER BY ct.created_at DESC
                  LIMIT 1) AS delegated_to_name,
                t.acp_session_id, t.created_at, t.updated_at,
                EXISTS(
                    SELECT 1 FROM acp_host_grants g
                     WHERE g.host_id = t.host_id AND g.user_id = $2
                ) AS can_drill_down
           FROM supervisor_tasks t
           JOIN users u ON u.id = t.supervisor_bot_id
           JOIN acp_hosts h ON h.id = t.host_id
           LEFT JOIN acp_agents ag ON ag.id = t.acp_agent_id
          WHERE t.card_message_id = ANY($1)",
    )
    .bind(&card_msg_ids)
    .bind(viewer_uid)
    .fetch_all(pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "failed to hydrate supervisor cards");
            return;
        }
    };

    let now = Utc::now();
    let mut map: HashMap<Uuid, SupervisorCardView> = HashMap::with_capacity(rows.len());
    for r in rows {
        let Some(mid): Option<Uuid> = r.get("card_message_id") else {
            continue;
        };
        let state: String = r.get("state");
        let created_at: DateTime<Utc> = r.get("created_at");
        let updated_at: DateTime<Utc> = r.get("updated_at");
        let end = if is_active_task_state(&state) {
            now
        } else {
            updated_at
        };
        let elapsed_ms = (end - created_at).num_milliseconds().max(0);
        let can_drill: bool = r.get("can_drill_down");
        let plan: Value = r.get("plan_json");
        let progress: Value = r.get("progress_json");
        let raw_sess: Option<Uuid> = r.get("acp_session_id");
        map.insert(
            mid,
            SupervisorCardView {
                task_id: r.get("task_id"),
                supervisor_bot_id: r.get("supervisor_bot_id"),
                supervisor_name: r.get("supervisor_name"),
                host_id: r.get("host_id"),
                host_name: r.get("host_name"),
                title: r.get("title"),
                state,
                progress_label: derive_progress_label(&plan, &progress),
                agent_name: r.get("agent_name"),
                delegated_to_name: r.get("delegated_to_name"),
                elapsed_ms: Some(elapsed_ms),
                // 非授权群成员绝不暴露 acp_session_id
                acp_session_id: if can_drill { raw_sess } else { None },
                can_drill_down: can_drill,
            },
        );
    }

    for m in messages.iter_mut() {
        if m.kind == "supervisor_card" && m.deleted_at.is_none() {
            m.supervisor_card = map.get(&m.id).cloned();
        }
    }
}

/// 按接收者权限分别脱敏广播 `supervisor_card` 的 `message` / `message_updated` 帧。
pub async fn broadcast_card_frame(
    st: &SharedState,
    member_ids: &[Uuid],
    host_id: Uuid,
    base_msg: &MessageView,
    full_card: SupervisorCardView,
    is_update: bool,
) {
    let granted: HashSet<Uuid> = authz::host_grant_users(&st.pool, host_id, HostRole::Viewer)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();

    let mut msg_auth = base_msg.clone();
    msg_auth.supervisor_card = Some(SupervisorCardView {
        can_drill_down: true,
        ..full_card.clone()
    });
    let mut msg_redacted = base_msg.clone();
    msg_redacted.supervisor_card = Some(SupervisorCardView {
        acp_session_id: None,
        can_drill_down: false,
        ..full_card
    });

    let frame_auth = serde_json::to_string(&if is_update {
        WsOut::MessageUpdated {
            conversation_id: msg_auth.conversation_id,
            edit_version: msg_auth.edit_version,
            message: msg_auth,
        }
    } else {
        WsOut::Message {
            message: msg_auth,
            client_msg_id: None,
        }
    })
    .unwrap_or_default();
    let frame_redacted = serde_json::to_string(&if is_update {
        WsOut::MessageUpdated {
            conversation_id: msg_redacted.conversation_id,
            edit_version: msg_redacted.edit_version,
            message: msg_redacted,
        }
    } else {
        WsOut::Message {
            message: msg_redacted,
            client_msg_id: None,
        }
    })
    .unwrap_or_default();

    for &uid in member_ids {
        if granted.contains(&uid) {
            st.send_to_user(uid, &frame_auth);
        } else {
            st.send_to_user(uid, &frame_redacted);
        }
    }
}

/// 创建或刷新任务在聊天中的 `supervisor_card` 消息并按观看者脱敏广播。
pub async fn sync_task_card(st: &SharedState, task: &SupervisorTaskView) -> AppResult<Option<Uuid>> {
    let delegated_to_name: Option<String> = sqlx::query_scalar(
        "SELECT cu.display_name
           FROM supervisor_tasks ct
           JOIN users cu ON cu.id = ct.supervisor_bot_id
          WHERE ct.parent_task_id = $1
          ORDER BY ct.created_at DESC
          LIMIT 1",
    )
    .bind(task.id)
    .fetch_optional(&st.pool)
    .await?;

    let end = if is_active_task_state(&task.state) {
        Utc::now()
    } else {
        task.updated_at
    };
    let full_card = SupervisorCardView {
        task_id: task.id,
        supervisor_bot_id: task.supervisor_bot_id,
        supervisor_name: task.supervisor_name.clone(),
        host_id: task.host_id,
        host_name: task.host_name.clone(),
        title: task.title.clone(),
        state: task.state.clone(),
        progress_label: derive_progress_label(&task.plan, &task.progress),
        agent_name: task.agent_name.clone(),
        delegated_to_name,
        elapsed_ms: Some((end - task.created_at).num_milliseconds().max(0)),
        acp_session_id: task.acp_session_id,
        can_drill_down: true,
    };

    let fallback_text = format!("[主管任务] {}", task.title);

    if let Some(mid) = task.card_message_id {
        let updated = sqlx::query(
            "UPDATE messages
                SET content = $2, edit_version = edit_version + 1
              WHERE id = $1 AND deleted_at IS NULL",
        )
        .bind(mid)
        .bind(&fallback_text)
        .execute(&st.pool)
        .await?;
        if updated.rows_affected() > 0 {
            let member_ids: Vec<Uuid> = sqlx::query_scalar(
                "SELECT user_id FROM memberships WHERE conversation_id = $1",
            )
            .bind(task.conversation_id)
            .fetch_all(&st.pool)
            .await?;
            let msgs = crate::domain::messages_by_ids(
                &st.pool,
                task.conversation_id,
                task.supervisor_bot_id,
                &[mid],
            )
            .await?;
            if let Some(m) = msgs.into_iter().next() {
                broadcast_card_frame(st, &member_ids, task.host_id, &m, full_card, true).await;
            }
        }
        return Ok(Some(mid));
    }

    // 确认主管是该会话成员后插入新卡片消息
    let is_member = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM memberships WHERE conversation_id = $1 AND user_id = $2)",
    )
    .bind(task.conversation_id)
    .bind(task.supervisor_bot_id)
    .fetch_one(&st.pool)
    .await?;
    if !is_member {
        return Ok(None);
    }

    let mut post = crate::domain::PostMessage::text(
        task.conversation_id,
        task.supervisor_bot_id,
        &fallback_text,
    );
    post.supervisor_card = true;
    post.no_mentions = true;
    let client_key = format!("supcard:{}", task.id);
    post.client_msg_id = Some(&client_key);

    let posted = match crate::domain::post_message(&st.pool, post).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = ?e, task_id = %task.id, "failed to insert supervisor card");
            return Ok(None);
        }
    };
    let mid = posted.message.id;
    sqlx::query("UPDATE supervisor_tasks SET card_message_id = $2 WHERE id = $1 AND card_message_id IS NULL")
        .bind(task.id)
        .bind(mid)
        .execute(&st.pool)
        .await?;
    broadcast_card_frame(
        st,
        &posted.member_ids,
        task.host_id,
        &posted.message,
        full_card,
        false,
    )
    .await;
    Ok(Some(mid))
}

/// 宿主上线/下线时向相关好友与共群成员广播机器主管的 Presence。
pub async fn broadcast_supervisor_presence(st: &SharedState, host_id: Uuid, online: bool) {
    let row = sqlx::query_as::<_, (Uuid, Option<DateTime<Utc>>)>(
        "SELECT s.bot_user_id, u.disabled_at
           FROM supervisors s
           JOIN users u ON u.id = s.bot_user_id
          WHERE s.host_id = $1 AND s.disabled_at IS NULL",
    )
    .bind(host_id)
    .fetch_optional(&st.pool)
    .await
    .ok()
    .flatten();
    let Some((bot_id, None)) = row else {
        return;
    };
    let last_seen_at = if !online {
        let now = Utc::now();
        let _ = sqlx::query("UPDATE users SET last_seen_at = $2 WHERE id = $1")
            .bind(bot_id)
            .bind(now)
            .execute(&st.pool)
            .await;
        Some(now)
    } else {
        None
    };
    let mut watchers = st.watchers(bot_id).await.unwrap_or_default();
    if let Ok(granted) = authz::host_grant_users(&st.pool, host_id, HostRole::Viewer).await {
        for u in granted {
            if !watchers.contains(&u) {
                watchers.push(u);
            }
        }
    }
    let frame = serde_json::to_string(&WsOut::Presence {
        user_id: bot_id,
        online,
        last_seen_at,
    })
    .unwrap_or_default();
    st.send_to_users(&watchers, &frame);
}

/// 释放某任务持有的工作区写租约。
pub async fn release_workspace_lease(pool: &PgPool, task_id: Uuid) {
    let _ = sqlx::query(
        "UPDATE acp_workspaces
            SET write_lease_task_id = NULL, write_lease_until = NULL, updated_at = now()
          WHERE write_lease_task_id = $1",
    )
    .bind(task_id)
    .execute(pool)
    .await;
}

/// 递归取消任务及其全部未结束子委派任务，并向对应宿主下发 `prompt_cancel`。
pub async fn cancel_task_cascade(
    st: &SharedState,
    task_id: Uuid,
    reason: &str,
) -> AppResult<SupervisorTaskView> {
    let rows = sqlx::query_as::<_, (Uuid, Uuid, Option<Uuid>, Option<Uuid>, Option<Uuid>)>(
        "WITH RECURSIVE tree AS (
             SELECT id FROM supervisor_tasks WHERE id = $1
             UNION ALL
             SELECT c.id FROM supervisor_tasks c JOIN tree ON c.parent_task_id = tree.id
         )
         UPDATE supervisor_tasks t
            SET state = 'cancelled',
                cancel_reason = COALESCE(NULLIF($2, ''), 'cancelled'),
                approval_waiting_since = NULL,
                updated_at = now()
           FROM tree
          WHERE t.id = tree.id
            AND t.state IN ('pending','planning','running','waiting_permission','waiting_delegation')
         RETURNING t.id, t.host_id, t.acp_session_id, t.run_id, t.parent_task_id",
    )
    .bind(task_id)
    .bind(reason)
    .fetch_all(&st.pool)
    .await?;

    for (tid, hid, sess_opt, run_opt, _parent_opt) in &rows {
        release_workspace_lease(&st.pool, *tid).await;
        if let Some(sid) = sess_opt {
            st.clear_host_seq_for_session(*sid);
            let _ = sqlx::query(
                "UPDATE acp_sessions
                    SET running = false, run_id = NULL, followup_queue = '[]'::jsonb,
                        disconnect_grace_until = NULL, updated_at = now()
                  WHERE id = $1",
            )
            .bind(sid)
            .execute(&st.pool)
            .await;
            let _ = sqlx::query(
                "UPDATE acp_turns
                    SET status = 'rejected',
                        payload = payload || jsonb_build_object('chosen_option', 'cancelled'),
                        updated_at = now()
                  WHERE acp_session_id = $1 AND role = 'permission' AND status = 'pending'",
            )
            .bind(sid)
            .execute(&st.pool)
            .await;
            if let Some(conn) = st.acp_hosts.get(hid) {
                let _ = conn.tx.try_send(ConnMsg::Frame(
                    json!({
                        "type": "prompt_cancel",
                        "session_id": sid,
                        "run_id": run_opt,
                    })
                    .to_string(),
                ));
            }
        }
        if let Ok(tv) = load_task_view(&st.pool, *tid).await {
            broadcast_task_upserted(st, &tv);
            let _ = sync_task_card(st, &tv).await;
        }
    }

    let root_view = load_task_view(&st.pool, task_id).await?;
    // 若被取消的是跨机子任务且父任务仍在 waiting_delegation，通知父主管
    if let Some(parent_id) = root_view.parent_task_id {
        let _ = notify_parent_delegation_settled(st, parent_id, &root_view).await;
    }
    Ok(root_view)
}

pub async fn notify_parent_delegation_settled(
    st: &SharedState,
    parent_task_id: Uuid,
    child: &SupervisorTaskView,
) -> AppResult<()> {
    let parent = sqlx::query_as::<_, (Uuid, Uuid, Uuid, String)>(
        "SELECT supervisor_bot_id, conversation_id, root_task_id, state
           FROM supervisor_tasks WHERE id = $1",
    )
    .bind(parent_task_id)
    .fetch_optional(&st.pool)
    .await?;
    let Some((parent_sup, parent_conv, root_task_id, parent_state)) = parent else {
        return Ok(());
    };
    if !is_active_task_state(&parent_state) {
        return Ok(());
    }
    let sanitized_handover = child.handover.clone().unwrap_or_else(|| json!({}));
    let dedupe = format!("deleg_done:{}:{}", child.id, child.state);
    let _ = dispatcher::enqueue_event(
        &st.pool,
        parent_sup,
        parent_conv,
        Some(root_task_id),
        Some(parent_task_id),
        "delegation_completed",
        json!({
            "child_task_id": child.id,
            "child_supervisor": child.supervisor_username,
            "child_host_name": child.host_name,
            "state": child.state,
            "cancel_reason": child.cancel_reason,
            "handover": sanitized_handover,
        }),
        &dedupe,
        true,
    )
    .await?;
    st.supervisor_wake.notify_waiters();
    Ok(())
}

/// 原子检查并扣减根任务预算（`used_wakeups` 或 `used_workers`）。
pub async fn consume_root_budget(
    pool: &PgPool,
    root_task_id: Uuid,
    field: &str,
) -> AppResult<bool> {
    let (used_k, max_k) = match field {
        "wakeups" => ("used_wakeups", "max_wakeups"),
        "workers" => ("used_workers", "max_workers"),
        _ => return Err(AppError::bad_request("invalid budget field")),
    };
    let sql = format!(
        "UPDATE supervisor_tasks
            SET budget_json = jsonb_set(
                    budget_json,
                    '{{{used_k}}}',
                    to_jsonb(COALESCE((budget_json->>'{used_k}')::int, 0) + 1)
                ),
                updated_at = now()
          WHERE id = $1
            AND COALESCE((budget_json->>'{used_k}')::int, 0) < COALESCE((budget_json->>'{max_k}')::int, 1)"
    );
    let res = sqlx::query(&sql).bind(root_task_id).execute(pool).await?;
    Ok(res.rows_affected() == 1)
}

/// 批量加载每个 `host_id` 对应的 `SupervisorBrief`（用于 `load_bootstrap` / `load_host`，零 N+1）。
pub async fn load_briefs_for_hosts(
    pool: &PgPool,
    host_ids: &[Uuid],
) -> HashMap<Uuid, SupervisorBrief> {
    if host_ids.is_empty() {
        return HashMap::new();
    }
    let rows = sqlx::query(
        "SELECT s.host_id, s.bot_user_id, u.username::text AS username, u.display_name,
                s.driver_kind, (s.disabled_at IS NOT NULL OR u.disabled_at IS NOT NULL) AS disabled
           FROM supervisors s
           JOIN users u ON u.id = s.bot_user_id
          WHERE s.host_id = ANY($1)",
    )
    .bind(host_ids)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut map = HashMap::with_capacity(rows.len());
    for r in rows {
        map.insert(
            r.get("host_id"),
            SupervisorBrief {
                bot_user_id: r.get("bot_user_id"),
                username: r.get("username"),
                display_name: r.get("display_name"),
                driver_kind: r.get("driver_kind"),
                disabled: r.get("disabled"),
            },
        );
    }
    map
}

/// 解析主管工具 API 基础 URL（优先测试/运行时覆盖，其次后台 `public_url`，兜底本机监听地址）。
pub async fn resolve_tool_base_url(st: &SharedState) -> String {
    if let Some(url) = st.supervisor_tool_base_url.read().await.clone() {
        let trimmed = url.trim().trim_end_matches('/').to_string();
        if !trimmed.is_empty() {
            return trimmed;
        }
    }
    if let Ok(s) = crate::settings::load(&st.pool).await {
        let pu = s.public_url.trim().trim_end_matches('/').to_string();
        if pu.starts_with("http://") || pu.starts_with("https://") {
            return pu;
        }
    }
    let host = if st.cfg.bind == "0.0.0.0" || st.cfg.bind == "::" {
        "127.0.0.1"
    } else {
        st.cfg.bind.as_str()
    };
    format!("http://{host}:{}", st.cfg.port)
}

/// 返回宿主的首个未禁用 owner（用于填充内部 `acp_sessions.user_id`），兜底返回 `fallback`。
pub async fn primary_host_owner(pool: &PgPool, host_id: Uuid, fallback: Uuid) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT g.user_id
           FROM acp_host_grants g
           JOIN users u ON u.id = g.user_id
          WHERE g.host_id = $1 AND g.role = 'owner' AND u.disabled_at IS NULL
          ORDER BY g.created_at ASC
          LIMIT 1",
    )
    .bind(host_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .unwrap_or(fallback)
}

/// 确保主管拥有唯一一条隐藏的 `supervisor_brain` 会话，供内部推理抽屉按需懒加载。
/// 使用宿主级事务顾问锁串行化创建，防止多会话并发唤醒生成重复 brain session。
pub async fn ensure_brain_session(
    st: &SharedState,
    sup: &SupervisorRow,
    agent_id_hint: Option<Uuid>,
) -> AppResult<Option<Uuid>> {
    let mut tx = st.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 4))")
        .bind(sup.host_id)
        .execute(&mut *tx)
        .await?;

    if let Some(existing) = sqlx::query_scalar::<_, Uuid>(
        "SELECT s.id
           FROM acp_sessions s
           JOIN acp_workspaces w ON w.id = s.acp_workspace_id
          WHERE w.acp_host_id = $1 AND s.origin = 'supervisor_brain'
          ORDER BY s.created_at ASC
          LIMIT 1",
    )
    .bind(sup.host_id)
    .fetch_optional(&mut *tx)
    .await?
    {
        tx.commit().await?;
        return Ok(Some(existing));
    }

    let agent_id = match agent_id_hint.or(sup.driver_agent_id) {
        Some(id) => Some(id),
        None => {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT id FROM acp_agents WHERE acp_host_id = $1 ORDER BY created_at ASC LIMIT 1",
            )
            .bind(sup.host_id)
            .fetch_optional(&mut *tx)
            .await?
        }
    };
    let Some(agent_id) = agent_id else {
        tx.commit().await?;
        return Ok(None);
    };

    let owner_uid = primary_host_owner(&st.pool, sup.host_id, sup.bot_user_id).await;
    let ws_id = match sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM acp_workspaces WHERE acp_host_id = $1 ORDER BY created_at ASC LIMIT 1",
    )
    .bind(sup.host_id)
    .fetch_optional(&mut *tx)
    .await?
    {
        Some(id) => id,
        None => {
            sqlx::query_scalar::<_, Uuid>(
                "INSERT INTO acp_workspaces (user_id, acp_host_id, cwd, name, branch, branches)
                 VALUES ($1, $2, '__supervisor_brain__', 'Supervisor Brain', '', '[]'::jsonb)
                 ON CONFLICT (acp_host_id, cwd) DO UPDATE SET updated_at = now()
                 RETURNING id",
            )
            .bind(owner_uid)
            .bind(sup.host_id)
            .fetch_one(&mut *tx)
            .await?
        }
    };

    let sess_id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO acp_sessions
            (user_id, acp_workspace_id, acp_agent_id, title, selected_model,
             thinking_level, permission_policy, origin)
         VALUES ($1, $2, $3, $4, 'Default Model', '中', 'ask', 'supervisor_brain')
         RETURNING id",
    )
    .bind(owner_uid)
    .bind(ws_id)
    .bind(agent_id)
    .bind(format!("{} Brain", sup.display_name))
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(Some(sess_id))
}

/// 将主管内部推理文本原子写入 `supervisor_brain` 会话的 `acp_turns`（永不写入 `messages`）。
/// 通过 `acp_sessions FOR UPDATE` 串行分配 `seq`，避免并发唤醒撞唯一索引丢记录。
pub async fn record_brain_turn(
    st: &SharedState,
    brain_session_id: Uuid,
    owner_uid: Uuid,
    role: &str,
    status: &str,
    payload: Value,
) {
    let res: Result<(), sqlx::Error> = async {
        let mut tx = st.pool.begin().await?;
        let exists = sqlx::query_scalar::<_, bool>(
            "SELECT true FROM acp_sessions WHERE id = $1 FOR UPDATE",
        )
        .bind(brain_session_id)
        .fetch_optional(&mut *tx)
        .await?
        .unwrap_or(false);
        if !exists {
            return Ok(());
        }
        let seq: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM acp_turns WHERE acp_session_id = $1",
        )
        .bind(brain_session_id)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO acp_turns (acp_session_id, user_id, seq, role, status, payload)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(brain_session_id)
        .bind(owner_uid)
        .bind(seq)
        .bind(role)
        .bind(status)
        .bind(payload)
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    }
    .await;
    if let Err(e) = res {
        tracing::warn!(error = %e, brain_session_id = %brain_session_id, "failed to record supervisor brain turn");
    }
}

/// 查询当前在线的机器主管 bot_user_id 列表（用于 WS `PresenceInit`）。
pub async fn online_supervisor_ids(st: &SharedState, candidate_ids: &[Uuid]) -> Vec<Uuid> {
    if candidate_ids.is_empty() || st.acp_hosts.is_empty() {
        return Vec::new();
    }
    let online_hosts: Vec<Uuid> = st.acp_hosts.iter().map(|e| *e.key()).collect();
    sqlx::query_scalar::<_, Uuid>(
        "SELECT s.bot_user_id
           FROM supervisors s
           JOIN users u ON u.id = s.bot_user_id
          WHERE s.bot_user_id = ANY($1)
            AND s.host_id = ANY($2)
            AND s.disabled_at IS NULL
            AND u.disabled_at IS NULL",
    )
    .bind(candidate_ids)
    .bind(&online_hosts)
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default()
}
