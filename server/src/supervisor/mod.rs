//! Machine Supervisor Agent 控制面（ADR-003 Host-First 精简中继版）。

pub mod host_api;
pub mod relay;
pub mod routes;

use crate::acp::authz::HostRole;
use crate::error::{AppError, AppResult};
use crate::model::{MessageView, WsOut};
use crate::state::{ConnMsg, SharedState};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{postgres::PgRow, PgPool, Row};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisorBrief {
    pub bot_user_id: Uuid,
    pub username: String,
    pub display_name: String,
    pub driver_kind: String,
    pub disabled: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisorCardView {
    pub task_id: Uuid,
    pub title: String,
    pub state: String,
    pub can_drill_down: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WakeupOutcome {
    pub status: String,
    pub final_text: String,
    pub error: Option<String>,
    pub brain_session_id: Option<Uuid>,
}

fn default_ref_status() -> String {
    "completed".to_string()
}

/// 紧贴主管消息下方的极简子代理小标签（按观看者宿主权限动态脱敏）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentRefView {
    pub run_id: String,
    pub host_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<Uuid>,
    pub identity_name: String,
    pub agent_name: String,
    pub project_name: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_requested: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_actual: Option<String>,
    #[serde(default = "default_ref_status")]
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<i64>,
    #[serde(default)]
    pub can_drill_down: bool,
}

impl SubagentRefView {
    pub fn for_role(&self, role: Option<HostRole>) -> Self {
        let mut out = self.clone();
        if role.is_some() {
            out.can_drill_down = true;
        } else {
            out.identity_name = "子代理".to_string();
            out.agent_name.clear();
            out.project_name.clear();
            out.title = "子代理任务".to_string();
            out.model = None;
            out.thinking_requested = None;
            out.thinking_actual = None;
            out.summary = None;
            out.can_drill_down = false;
        }
        out
    }
}

/// 聊天内紧凑权限审批条（在线由服务端条件更新先到先得仲裁）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisorApprovalView {
    pub id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_bot_id: Option<Uuid>,
    pub conversation_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_run_id: Option<String>,
    pub identity_name: String,
    pub project_name: String,
    pub tool_kind: String,
    pub tool_title: String,
    pub command_preview: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by_user_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by_name: Option<String>,
    #[serde(default)]
    pub can_operate: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<DateTime<Utc>>,
}

impl SupervisorApprovalView {
    pub fn for_role(&self, role: Option<HostRole>) -> Self {
        let mut out = self.clone();
        if let Some(r) = role {
            out.can_operate = r >= HostRole::Operator;
        } else {
            out.identity_name = "子代理".to_string();
            out.project_name.clear();
            out.tool_title = "待授权操作".to_string();
            out.command_preview = "需主机授权方可查看详情".to_string();
            out.subagent_run_id = None;
            out.can_operate = false;
        }
        out
    }
}

/// 服务端权威跨机委派账本视图（`supervisor_delegations`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisorDelegationView {
    pub id: Uuid,
    pub parent_delegation_id: Option<Uuid>,
    pub root_delegation_id: Uuid,
    pub hop_depth: i32,
    pub visited_hosts: Vec<Uuid>,
    pub source_host_id: Uuid,
    pub target_host_id: Uuid,
    pub source_supervisor_id: Uuid,
    pub target_supervisor_id: Uuid,
    pub conversation_id: Option<Uuid>,
    pub title: String,
    pub goal: String,
    pub state: String,
    pub result_summary: Option<String>,
    pub error_text: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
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
    #[serde(default)]
    pub grant_version: i64,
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
    pub grant_version: i64,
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

pub fn approval_from_row(r: &PgRow) -> SupervisorApprovalView {
    SupervisorApprovalView {
        id: r.get("id"),
        host_id: Some(r.get("host_id")),
        supervisor_bot_id: Some(r.get("supervisor_bot_id")),
        conversation_id: r
            .get::<Option<Uuid>, _>("conversation_id")
            .unwrap_or_else(Uuid::nil),
        message_id: r.get("message_id"),
        subagent_run_id: Some(r.get::<String, _>("subagent_run_id")),
        identity_name: r.get("identity_name"),
        project_name: r.get("project_name"),
        tool_kind: r.get("tool_kind"),
        tool_title: r.get("tool_title"),
        command_preview: r.get("command_preview"),
        status: r.get("status"),
        decided_by_user_id: r.get("decided_by_user_id"),
        decided_by_name: r.get("decided_by_name"),
        can_operate: false,
        expires_at: r.get("expires_at"),
        created_at: r.get("created_at"),
        decided_at: r.get("decided_at"),
    }
}

pub fn delegation_from_row(r: &PgRow) -> SupervisorDelegationView {
    SupervisorDelegationView {
        id: r.get("id"),
        parent_delegation_id: r.get("parent_delegation_id"),
        root_delegation_id: r.get("root_delegation_id"),
        hop_depth: r.get("hop_depth"),
        visited_hosts: json_uuid_vec(&r.get::<Value, _>("visited_hosts")),
        source_host_id: r.get("source_host_id"),
        target_host_id: r.get("target_host_id"),
        source_supervisor_id: r.get("source_supervisor_id"),
        target_supervisor_id: r.get("target_supervisor_id"),
        conversation_id: r.get("conversation_id"),
        title: r.get("title"),
        goal: r.get("goal"),
        state: r.get("state"),
        result_summary: r.get("result_summary"),
        error_text: r.get("error_text"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

pub fn mask_driver_config(raw: &Value, is_owner: bool) -> Value {
    let Some(obj) = raw.as_object() else {
        return json!({});
    };
    let mut out = serde_json::Map::new();
    for (k, v) in obj {
        if matches!(
            k.as_str(),
            "api_key" | "auth_token" | "secret" | "webhook_secret"
        ) {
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

pub fn merge_driver_config(existing: &Value, incoming: &Value) -> Value {
    let mut base = existing.as_object().cloned().unwrap_or_default();
    if let Some(patch) = incoming.as_object() {
        for (k, v) in patch {
            if k.starts_with("has_") {
                continue;
            }
            if matches!(
                k.as_str(),
                "api_key" | "auth_token" | "secret" | "webhook_secret"
            ) {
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

/// ADR-003 显式移除 `custom_http` 驱动，仅允许 `acp_cli` 与 `builtin_api`。
pub fn is_valid_driver_kind(k: &str) -> bool {
    matches!(k, "acp_cli" | "builtin_api")
}

pub fn is_valid_trigger_policy(p: &str) -> bool {
    matches!(p, "owner_only" | "allowlist" | "group_any")
}

pub fn is_private_or_reserved_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_documentation()
                || (a == 100 && (64..=127).contains(&b))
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
                || (seg0 & 0xfe00) == 0xfc00
                || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

pub fn validate_http_url(raw: &str, allow_private: bool) -> AppResult<String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 512 || s.chars().any(char::is_whitespace) {
        return Err(AppError::bad_request("invalid driver http(s) url"));
    }
    let parsed =
        reqwest::Url::parse(s).map_err(|_| AppError::bad_request("invalid driver http(s) url"))?;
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
                "driver url cannot target local/private host",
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

pub fn supervisor_row_from_pg(st: &SharedState, r: &PgRow) -> SupervisorRow {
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
        grant_version: r.try_get("grant_version").unwrap_or(0),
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

const SUP_SELECT: &str = "\
    SELECT s.bot_user_id, u.username::text AS username, u.display_name,
           (u.avatar_path IS NOT NULL) AS has_avatar, u.avatar_version,
           s.host_id, h.name AS host_name, h.online AS host_online, h.grant_version,
           s.created_by_user_id, s.billing_user_id, s.driver_kind, s.driver_agent_id,
           s.driver_config, s.trigger_policy, s.allowed_sender_ids, s.notify_conv_ids,
           s.profile_md, s.profile_version, s.max_parallel_workers, s.max_hop_depth,
           COALESCE(s.disabled_at, u.disabled_at) AS disabled_at,
           s.created_at, s.updated_at
      FROM supervisors s
      JOIN users u ON u.id = s.bot_user_id
      JOIN acp_hosts h ON h.id = s.host_id";

pub async fn load_supervisor_row(st: &SharedState, bot_user_id: Uuid) -> AppResult<SupervisorRow> {
    let sql = format!("{SUP_SELECT} WHERE s.bot_user_id = $1");
    let row = sqlx::query(&sql)
        .bind(bot_user_id)
        .fetch_optional(&st.pool)
        .await?
        .ok_or_else(|| AppError::not_found("supervisor not found"))?;
    Ok(supervisor_row_from_pg(st, &row))
}

pub async fn load_supervisor_row_by_host(
    st: &SharedState,
    host_id: Uuid,
) -> AppResult<Option<SupervisorRow>> {
    let sql = format!("{SUP_SELECT} WHERE s.host_id = $1");
    let row = sqlx::query(&sql)
        .bind(host_id)
        .fetch_optional(&st.pool)
        .await?;
    Ok(row.map(|r| supervisor_row_from_pg(st, &r)))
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
        grant_version: row.grant_version,
        created_by_user_id: row.created_by_user_id,
        billing_user_id: row.billing_user_id,
        driver_kind: row.driver_kind.clone(),
        driver_agent_id: row.driver_agent_id,
        driver_config: mask_driver_config(&row.driver_config, is_owner),
        trigger_policy: row.trigger_policy.clone(),
        allowed_sender_ids: if is_owner {
            row.allowed_sender_ids.clone()
        } else {
            Vec::new()
        },
        notify_conv_ids: if is_owner {
            row.notify_conv_ids.clone()
        } else {
            Vec::new()
        },
        profile_md: if is_owner {
            row.profile_md.clone()
        } else {
            String::new()
        },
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
    let row = sqlx::query(
        "SELECT s.bot_user_id, u.username::text AS username, u.display_name,
                (u.avatar_path IS NOT NULL) AS has_avatar, u.avatar_version,
                s.host_id, h.name AS host_name, h.online AS host_online, h.grant_version,
                s.created_by_user_id, s.billing_user_id, s.driver_kind, s.driver_agent_id,
                s.driver_config, s.trigger_policy, s.allowed_sender_ids, s.notify_conv_ids,
                s.profile_md, s.profile_version, s.max_parallel_workers, s.max_hop_depth,
                COALESCE(s.disabled_at, u.disabled_at) AS disabled_at,
                s.created_at, s.updated_at, g.role AS my_role
           FROM supervisors s
           JOIN users u ON u.id = s.bot_user_id
           JOIN acp_hosts h ON h.id = s.host_id
           JOIN acp_host_grants g ON g.host_id = s.host_id AND g.user_id = $2
           JOIN users vu ON vu.id = g.user_id AND vu.disabled_at IS NULL
          WHERE s.bot_user_id = $1",
    )
    .bind(bot_user_id)
    .bind(viewer_uid)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("supervisor not found"))?;
    let sup = supervisor_row_from_pg(st, &row);
    let role_s: String = row.get("my_role");
    let role = HostRole::from_str(&role_s).unwrap_or(HostRole::Viewer);
    let dm = find_dm_conv(&st.pool, viewer_uid, sup.bot_user_id).await;
    Ok(supervisor_view_for(&sup, role, dm))
}

pub async fn broadcast_supervisor_upserted(st: &SharedState, bot_user_id: Uuid) {
    let Ok(mut tx) = st.pool.begin().await else {
        return;
    };
    if sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await
        .is_err()
    {
        return;
    }
    let sql = format!("{SUP_SELECT} WHERE s.bot_user_id = $1");
    let Ok(Some(pg_row)) = sqlx::query(&sql)
        .bind(bot_user_id)
        .fetch_optional(&mut *tx)
        .await
    else {
        return;
    };
    let row = supervisor_row_from_pg(st, &pg_row);
    let rows = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT g.user_id, g.role FROM acp_host_grants g JOIN users u ON u.id = g.user_id
          WHERE g.host_id = $1 AND u.disabled_at IS NULL",
    )
    .bind(row.host_id)
    .fetch_all(&mut *tx)
    .await
    .unwrap_or_default();
    let _ = tx.commit().await;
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

pub async fn broadcast_supervisor_presence(st: &SharedState, host_id: Uuid, online: bool) {
    let Ok(Some(row)) = load_supervisor_row_by_host(st, host_id).await else {
        return;
    };
    let effective_online = online && row.disabled_at.is_none();
    let now = Utc::now();
    if !effective_online {
        let _ = sqlx::query("UPDATE users SET last_seen_at = $2 WHERE id = $1")
            .bind(row.bot_user_id)
            .bind(now)
            .execute(&st.pool)
            .await;
    }
    let watchers = st.watchers(row.bot_user_id).await.unwrap_or_default();
    if !watchers.is_empty() {
        let frame = serde_json::to_string(&WsOut::Presence {
            user_id: row.bot_user_id,
            online: effective_online,
            last_seen_at: (!effective_online).then_some(now),
        })
        .unwrap_or_default();
        st.send_to_users(&watchers, &frame);
    }
    broadcast_supervisor_upserted(st, row.bot_user_id).await;
}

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

pub async fn viewer_host_roles(
    pool: &PgPool,
    viewer_uid: Uuid,
    host_ids: &[Uuid],
) -> HashMap<Uuid, HostRole> {
    if host_ids.is_empty() {
        return HashMap::new();
    }
    let rows = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT g.host_id, g.role
           FROM acp_host_grants g
           JOIN users u ON u.id = g.user_id
          WHERE g.user_id = $1 AND g.host_id = ANY($2) AND u.disabled_at IS NULL",
    )
    .bind(viewer_uid)
    .bind(host_ids)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    rows.into_iter()
        .filter_map(|(hid, r)| HostRole::from_str(&r).map(|role| (hid, role)))
        .collect()
}

pub async fn members_host_roles(
    pool: &PgPool,
    host_id: Uuid,
    user_ids: &[Uuid],
) -> HashMap<Uuid, HostRole> {
    if user_ids.is_empty() {
        return HashMap::new();
    }
    let rows = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT g.user_id, g.role
           FROM acp_host_grants g
           JOIN users u ON u.id = g.user_id
          WHERE g.host_id = $1 AND g.user_id = ANY($2) AND u.disabled_at IS NULL",
    )
    .bind(host_id)
    .bind(user_ids)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    rows.into_iter()
        .filter_map(|(uid, r)| HostRole::from_str(&r).map(|role| (uid, role)))
        .collect()
}

/// 批量按观看者权限脱敏水合 `messages.subagent_refs` 与 `messages.approval_id`（零 N+1）。
pub async fn hydrate_supervisor_cards(
    pool: &PgPool,
    viewer_uid: Uuid,
    messages: &mut [MessageView],
) {
    let msg_ids: Vec<Uuid> = messages
        .iter()
        .filter(|m| m.deleted_at.is_none())
        .map(|m| m.id)
        .collect();
    if msg_ids.is_empty() {
        return;
    }
    let meta_rows = match sqlx::query(
        "SELECT id, subagent_refs, approval_id
           FROM messages
          WHERE id = ANY($1) AND (subagent_refs IS NOT NULL OR approval_id IS NOT NULL)",
    )
    .bind(&msg_ids)
    .fetch_all(pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "failed to hydrate supervisor message metadata");
            return;
        }
    };
    if meta_rows.is_empty() {
        return;
    }

    let mut refs_by_msg: HashMap<Uuid, Vec<SubagentRefView>> = HashMap::new();
    let mut appr_id_by_msg: HashMap<Uuid, Uuid> = HashMap::new();
    let mut host_ids: HashSet<Uuid> = HashSet::new();

    for r in meta_rows {
        let mid: Uuid = r.get("id");
        if let Some(raw_refs) = r.get::<Option<Value>, _>("subagent_refs") {
            if let Ok(parsed) = serde_json::from_value::<Vec<SubagentRefView>>(raw_refs) {
                if !parsed.is_empty() {
                    for item in &parsed {
                        host_ids.insert(item.host_id);
                    }
                    refs_by_msg.insert(mid, parsed);
                }
            }
        }
        if let Some(aid) = r.get::<Option<Uuid>, _>("approval_id") {
            appr_id_by_msg.insert(mid, aid);
        }
    }

    let mut appr_by_id: HashMap<Uuid, SupervisorApprovalView> = HashMap::new();
    if !appr_id_by_msg.is_empty() {
        let aids: Vec<Uuid> = appr_id_by_msg.values().copied().collect();
        if let Ok(rows) = sqlx::query("SELECT * FROM supervisor_approvals WHERE id = ANY($1)")
            .bind(&aids)
            .fetch_all(pool)
            .await
        {
            for r in rows {
                let v = approval_from_row(&r);
                if let Some(hid) = v.host_id {
                    host_ids.insert(hid);
                }
                appr_by_id.insert(v.id, v);
            }
        }
    }

    let host_id_vec: Vec<Uuid> = host_ids.into_iter().collect();
    let roles = viewer_host_roles(pool, viewer_uid, &host_id_vec).await;

    for m in messages.iter_mut() {
        if m.deleted_at.is_some() {
            continue;
        }
        if let Some(raw_refs) = refs_by_msg.get(&m.id) {
            m.subagent_refs = Some(
                raw_refs
                    .iter()
                    .map(|rf| rf.for_role(roles.get(&rf.host_id).copied()))
                    .collect(),
            );
        }
        if let Some(aid) = appr_id_by_msg.get(&m.id) {
            if let Some(appr) = appr_by_id.get(aid) {
                let role = appr.host_id.and_then(|hid| roles.get(&hid).copied());
                m.supervisor_approval = Some(appr.for_role(role));
            }
        }
    }
}

pub async fn broadcast_supervisor_message(
    st: &SharedState,
    member_ids: &[Uuid],
    host_id: Uuid,
    base_msg: &MessageView,
    full_refs: Option<&[SubagentRefView]>,
    full_approval: Option<&SupervisorApprovalView>,
    client_msg_id: Option<&str>,
) {
    let roles = members_host_roles(&st.pool, host_id, member_ids).await;
    for &uid in member_ids {
        let role = roles.get(&uid).copied();
        let mut msg = base_msg.clone();
        if let Some(refs) = full_refs {
            if !refs.is_empty() {
                msg.subagent_refs = Some(refs.iter().map(|r| r.for_role(role)).collect());
            }
        }
        if let Some(appr) = full_approval {
            msg.supervisor_approval = Some(appr.for_role(role));
        }
        let payload = serde_json::to_string(&WsOut::Message {
            message: msg,
            client_msg_id: client_msg_id.map(str::to_owned),
        })
        .unwrap_or_default();
        st.send_to_user(uid, &payload);
    }
}

pub async fn broadcast_approval_updated(
    st: &SharedState,
    member_ids: &[Uuid],
    host_id: Uuid,
    conv_id: Uuid,
    message_id: Option<Uuid>,
    full_approval: &SupervisorApprovalView,
) {
    let roles = members_host_roles(&st.pool, host_id, member_ids).await;
    for &uid in member_ids {
        let role = roles.get(&uid).copied();
        let payload = serde_json::to_string(&WsOut::SupervisorApprovalUpdated {
            conversation_id: conv_id,
            message_id,
            approval: full_approval.for_role(role),
        })
        .unwrap_or_default();
        st.send_to_user(uid, &payload);
    }
}

/// 后台 15s 审批超时清扫协程（ADR-003 服务端唯一保留的主管后台循环）。
pub fn spawn_background_loops(st: SharedState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(15));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let rows = match sqlx::query(
                "UPDATE supervisor_approvals
                    SET status = 'timed_out', decided_at = now()
                  WHERE status = 'pending'
                    AND expires_at IS NOT NULL
                    AND expires_at <= now()
                 RETURNING *",
            )
            .fetch_all(&st.pool)
            .await
            {
                Ok(r) => r,
                Err(_) => continue,
            };
            for r in rows {
                let appr = approval_from_row(&r);
                let Some(host_id) = appr.host_id else {
                    continue;
                };
                if !appr.conversation_id.is_nil() {
                    if let Ok(members) =
                        crate::domain::member_ids(&st.pool, appr.conversation_id).await
                    {
                        broadcast_approval_updated(
                            &st,
                            &members,
                            host_id,
                            appr.conversation_id,
                            appr.message_id,
                            &appr,
                        )
                        .await;
                    }
                }
                if let Some(conn) = st.acp_hosts.get(&host_id) {
                    let _ = conn.tx.try_send(ConnMsg::Frame(
                        json!({
                            "type": "approval_resolved",
                            "approval_id": appr.id,
                            "subagent_run_id": appr.subagent_run_id,
                            "status": "timed_out",
                        })
                        .to_string(),
                    ));
                }
            }
        }
    });
}
