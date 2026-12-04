//! Machine Supervisor Agent 控制面 REST 路由（ADR-002 P3/P5/P6）。

use super::*;
use crate::acp::authz::{self, HostRole};
use crate::auth;
use crate::domain;
use crate::error::{is_unique_violation, AppError, AppResult};
use crate::state::SharedState;
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, patch, post},
    Json, Router,
};
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use std::collections::HashMap;
use uuid::Uuid;

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/acp/hosts/{host_id}/supervisor", post(create_supervisor))
        .route("/supervisors", get(list_supervisors))
        .route(
            "/supervisors/{id}",
            get(get_supervisor)
                .patch(update_supervisor)
                .delete(delete_supervisor),
        )
        .route("/supervisors/{id}/dm", post(open_supervisor_dm))
        .route("/supervisors/{id}/tasks", get(list_supervisor_tasks))
        .route("/supervisor-tasks", get(list_all_supervisor_tasks))
        .route("/supervisor-tasks/{id}", get(get_supervisor_task))
        .route("/supervisor-tasks/{id}/cancel", post(cancel_supervisor_task))
        .route(
            "/supervisors/{id}/schedules",
            get(list_schedules).post(create_schedule),
        )
        .route(
            "/supervisors/{id}/schedules/{sched_id}",
            patch(update_schedule).delete(delete_schedule),
        )
        .route(
            "/supervisors/{id}/memory-proposals",
            get(list_memory_proposals),
        )
        .route(
            "/supervisors/{id}/memory-proposals/{event_id}/decide",
            post(decide_memory_proposal),
        )
        .route("/supervisors/{id}/events", post(emit_external_event))
}

fn valid_username(s: &str) -> bool {
    let n = s.len();
    (3..=20).contains(&n) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn normalize_display_name(raw: &str) -> AppResult<String> {
    let s = raw.trim();
    let n = s.chars().count();
    if n == 0 || n > 50 {
        return Err(AppError::bad_request("display_name must be 1-50 chars"));
    }
    Ok(s.to_string())
}

fn validate_driver_config(driver_kind: &str, cfg: &Value, allow_private: bool) -> AppResult<()> {
    if !cfg.is_object() {
        return Err(AppError::bad_request("driver_config must be a JSON object"));
    }
    match driver_kind {
        "builtin_api" => {
            if let Some(u) = cfg["base_url"].as_str().filter(|s| !s.trim().is_empty()) {
                validate_http_url(u, allow_private)?;
            }
        }
        "custom_http" => {
            if let Some(u) = cfg["endpoint_url"].as_str().filter(|s| !s.trim().is_empty()) {
                validate_http_url(u, allow_private)?;
            }
        }
        _ => {}
    }
    if let Some(t) = cfg.get("timeout_secs").and_then(Value::as_i64) {
        if !(10..=600).contains(&t) {
            return Err(AppError::bad_request(
                "driver_config.timeout_secs must be 10..=600",
            ));
        }
    }
    Ok(())
}

async fn ensure_agent_on_host(pool: &PgPool, host_id: Uuid, agent_id: Uuid) -> AppResult<()> {
    let ok = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM acp_agents WHERE id = $1 AND acp_host_id = $2)",
    )
    .bind(agent_id)
    .bind(host_id)
    .fetch_one(pool)
    .await?;
    if !ok {
        return Err(AppError::bad_request(
            "driver_agent_id does not belong to this host",
        ));
    }
    Ok(())
}

async fn batch_dm_convs(pool: &PgPool, viewer_uid: Uuid, bot_ids: &[Uuid]) -> HashMap<Uuid, Uuid> {
    if bot_ids.is_empty() {
        return HashMap::new();
    }
    let keys: Vec<String> = bot_ids
        .iter()
        .map(|&b| {
            let (lo, hi) = domain::canonical_pair(viewer_uid, b);
            format!("{lo}:{hi}")
        })
        .collect();
    let key_to_bot: HashMap<String, Uuid> = keys
        .iter()
        .cloned()
        .zip(bot_ids.iter().copied())
        .collect();
    let rows = sqlx::query_as::<_, (String, Uuid)>(
        "SELECT dm_key, id FROM conversations WHERE dm_key = ANY($1)",
    )
    .bind(&keys)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut out = HashMap::with_capacity(rows.len());
    for (k, cid) in rows {
        if let Some(&bid) = key_to_bot.get(&k) {
            out.insert(bid, cid);
        }
    }
    out
}

#[derive(Deserialize)]
struct CreateSupervisorReq {
    username: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    driver_kind: Option<String>,
    #[serde(default)]
    driver_agent_id: Option<Uuid>,
    #[serde(default)]
    driver_config: Option<Value>,
    #[serde(default)]
    trigger_policy: Option<String>,
    #[serde(default)]
    profile_md: Option<String>,
    #[serde(default)]
    billing_mode: Option<String>, // "me" | "team"
}

async fn create_supervisor(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
    Json(req): Json<CreateSupervisorReq>,
) -> AppResult<(StatusCode, Json<SupervisorView>)> {
    let uid = auth::require_user(&st, &headers).await?.id;
    authz::require_host_role(&st.pool, uid, host_id, HostRole::Owner).await?;

    let username = req.username.trim();
    if !valid_username(username) {
        return Err(AppError::bad_request(
            "username must be 3-20 chars of [a-zA-Z0-9_]",
        ));
    }
    let display_name = normalize_display_name(req.display_name.as_deref().unwrap_or(username))?;
    let driver_kind = req
        .driver_kind
        .as_deref()
        .unwrap_or("acp_cli")
        .trim()
        .to_string();
    if !is_valid_driver_kind(&driver_kind) {
        return Err(AppError::bad_request("invalid driver_kind"));
    }
    if let Some(aid) = req.driver_agent_id {
        ensure_agent_on_host(&st.pool, host_id, aid).await?;
    }
    let driver_config = req.driver_config.unwrap_or_else(|| json!({}));
    let allow_private = st
        .allow_private_driver_urls
        .load(std::sync::atomic::Ordering::Relaxed);
    validate_driver_config(&driver_kind, &driver_config, allow_private)?;
    let trigger_policy = req
        .trigger_policy
        .as_deref()
        .unwrap_or("owner_only")
        .trim()
        .to_string();
    if !is_valid_trigger_policy(&trigger_policy) {
        return Err(AppError::bad_request("invalid trigger_policy"));
    }
    let profile_md = req.profile_md.unwrap_or_default();
    if profile_md.chars().count() > 16_000 {
        return Err(AppError::bad_request("profile_md exceeds 16000 chars"));
    }
    let billing_user_id = match req.billing_mode.as_deref().unwrap_or("me") {
        "me" => Some(uid),
        "team" => None,
        _ => return Err(AppError::bad_request("billing_mode must be 'me' or 'team'")),
    };

    let mut tx = st.pool.begin().await?;
    let existing_host_sup = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM supervisors WHERE host_id = $1)",
    )
    .bind(host_id)
    .fetch_one(&mut *tx)
    .await?;
    if existing_host_sup {
        return Err(AppError::conflict("host already has a supervisor"));
    }

    let bot_user_id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO users (username, display_name, password_hash, account_kind)
         VALUES ($1, $2, '!', 'supervisor')
         RETURNING id",
    )
    .bind(username)
    .bind(&display_name)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| {
        if is_unique_violation(&e) {
            AppError::conflict("username taken")
        } else {
            e.into()
        }
    })?;

    sqlx::query(
        "INSERT INTO supervisors
            (bot_user_id, host_id, created_by_user_id, billing_user_id,
             driver_kind, driver_agent_id, driver_config, trigger_policy, profile_md)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(bot_user_id)
    .bind(host_id)
    .bind(uid)
    .bind(billing_user_id)
    .bind(&driver_kind)
    .bind(req.driver_agent_id)
    .bind(&driver_config)
    .bind(&trigger_policy)
    .bind(&profile_md)
    .execute(&mut *tx)
    .await
    .map_err(|e| {
        if is_unique_violation(&e) {
            AppError::conflict("host already has a supervisor")
        } else {
            e.into()
        }
    })?;

    let (lo, hi) = domain::canonical_pair(uid, bot_user_id);
    sqlx::query(
        "INSERT INTO friendships (user_a, user_b) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(lo)
    .bind(hi)
    .execute(&mut *tx)
    .await?;
    let dm_id = domain::ensure_dm(&mut tx, uid, bot_user_id).await?;
    tx.commit().await?;

    crate::api::notify(&st, &[uid], "friends");
    crate::api::notify(&st, &[uid], "conversations");
    broadcast_supervisor_upserted(&st, bot_user_id).await;
    if st.acp_hosts.contains_key(&host_id) {
        broadcast_supervisor_presence(&st, host_id, true).await;
    }

    let row = load_supervisor_row(&st, bot_user_id).await?;
    Ok((
        StatusCode::CREATED,
        Json(supervisor_view_for(&row, HostRole::Owner, Some(dm_id))),
    ))
}

async fn list_supervisors(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<Vec<SupervisorView>>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let rows = sqlx::query(
        "SELECT s.bot_user_id, u.username::text AS username, u.display_name,
                (u.avatar_path IS NOT NULL) AS has_avatar, u.avatar_version,
                s.host_id, h.name AS host_name, h.online AS host_online,
                s.created_by_user_id, s.billing_user_id, s.driver_kind, s.driver_agent_id,
                s.driver_config, s.trigger_policy, s.allowed_sender_ids, s.notify_conv_ids,
                s.profile_md, s.profile_version, s.max_parallel_workers, s.max_hop_depth,
                COALESCE(s.disabled_at, u.disabled_at) AS disabled_at,
                s.created_at, s.updated_at, g.role AS my_role
           FROM supervisors s
           JOIN users u ON u.id = s.bot_user_id
           JOIN acp_hosts h ON h.id = s.host_id
           JOIN acp_host_grants g ON g.host_id = s.host_id AND g.user_id = $1
          ORDER BY s.created_at ASC",
    )
    .bind(uid)
    .fetch_all(&st.pool)
    .await?;

    let bot_ids: Vec<Uuid> = rows.iter().map(|r| r.get("bot_user_id")).collect();
    let dms = batch_dm_convs(&st.pool, uid, &bot_ids).await;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        let sup = supervisor_row_from_pg(&st, r);
        let role_s: String = r.get("my_role");
        let role = HostRole::from_str(&role_s).unwrap_or(HostRole::Viewer);
        let dm = dms.get(&sup.bot_user_id).copied();
        out.push(supervisor_view_for(&sup, role, dm));
    }
    Ok(Json(out))
}

async fn get_supervisor(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> AppResult<Json<SupervisorView>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    Ok(Json(load_supervisor_view(&st, uid, id).await?))
}

#[derive(Deserialize)]
struct UpdateSupervisorReq {
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    driver_kind: Option<String>,
    #[serde(default)]
    driver_agent_id: Option<Option<Uuid>>,
    #[serde(default)]
    driver_config: Option<Value>,
    #[serde(default)]
    trigger_policy: Option<String>,
    #[serde(default)]
    allowed_sender_ids: Option<Vec<Uuid>>,
    #[serde(default)]
    notify_conv_ids: Option<Vec<Uuid>>,
    #[serde(default)]
    profile_md: Option<String>,
    #[serde(default)]
    expected_profile_version: Option<i32>,
    #[serde(default)]
    max_parallel_workers: Option<i32>,
    #[serde(default)]
    max_hop_depth: Option<i32>,
    #[serde(default)]
    disabled: Option<bool>,
}

async fn update_supervisor(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<UpdateSupervisorReq>,
) -> AppResult<Json<SupervisorView>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let cur = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, cur.host_id, HostRole::Owner).await?;

    let display_name = match req.display_name {
        Some(n) => Some(normalize_display_name(&n)?),
        None => None,
    };
    let driver_kind = match req.driver_kind {
        Some(k) => {
            let k = k.trim().to_string();
            if !is_valid_driver_kind(&k) {
                return Err(AppError::bad_request("invalid driver_kind"));
            }
            k
        }
        None => cur.driver_kind.clone(),
    };
    let driver_agent_id = match req.driver_agent_id {
        Some(Some(aid)) => {
            ensure_agent_on_host(&st.pool, cur.host_id, aid).await?;
            Some(aid)
        }
        Some(None) => None,
        None => cur.driver_agent_id,
    };
    let allow_private = st
        .allow_private_driver_urls
        .load(std::sync::atomic::Ordering::Relaxed);
    let driver_config = match req.driver_config {
        Some(patch) => {
            let merged = merge_driver_config(&cur.driver_config, &patch);
            validate_driver_config(&driver_kind, &merged, allow_private)?;
            merged
        }
        None => {
            validate_driver_config(&driver_kind, &cur.driver_config, allow_private)?;
            cur.driver_config.clone()
        }
    };
    let trigger_policy = match req.trigger_policy {
        Some(p) => {
            let p = p.trim().to_string();
            if !is_valid_trigger_policy(&p) {
                return Err(AppError::bad_request("invalid trigger_policy"));
            }
            p
        }
        None => cur.trigger_policy.clone(),
    };
    let allowed_sender_ids = req
        .allowed_sender_ids
        .unwrap_or_else(|| cur.allowed_sender_ids.clone());
    if allowed_sender_ids.len() > 200 {
        return Err(AppError::bad_request("too many allowed_sender_ids"));
    }
    let notify_conv_ids = match req.notify_conv_ids {
        Some(ids) => {
            if ids.len() > 50 {
                return Err(AppError::bad_request("too many notify_conv_ids"));
            }
            if !ids.is_empty() {
                let valid_count: i64 = sqlx::query_scalar(
                    "SELECT count(DISTINCT conversation_id)
                       FROM memberships
                      WHERE conversation_id = ANY($1)
                        AND user_id IN ($2, $3)",
                )
                .bind(&ids)
                .bind(uid)
                .bind(cur.bot_user_id)
                .fetch_one(&st.pool)
                .await?;
                let unique: HashSet<Uuid> = ids.iter().copied().collect();
                if valid_count as usize != unique.len() {
                    return Err(AppError::forbidden(
                        "notify_conv_ids contains a conversation without membership",
                    ));
                }
            }
            ids
        }
        None => cur.notify_conv_ids.clone(),
    };
    let max_parallel_workers = req.max_parallel_workers.unwrap_or(cur.max_parallel_workers);
    if !(1..=8).contains(&max_parallel_workers) {
        return Err(AppError::bad_request("max_parallel_workers must be 1..=8"));
    }
    let max_hop_depth = req.max_hop_depth.unwrap_or(cur.max_hop_depth);
    if !(1..=8).contains(&max_hop_depth) {
        return Err(AppError::bad_request("max_hop_depth must be 1..=8"));
    }

    let profile_changed = req
        .profile_md
        .as_ref()
        .is_some_and(|p| p != &cur.profile_md);
    if let Some(p) = &req.profile_md {
        if p.chars().count() > 16_000 {
            return Err(AppError::bad_request("profile_md exceeds 16000 chars"));
        }
    }
    if let Some(exp) = req.expected_profile_version {
        if exp != cur.profile_version {
            return Err(AppError::coded(
                StatusCode::CONFLICT,
                "profile_version_conflict",
                format!(
                    "HOST.md 版本冲突：当前为 v{}，请刷新后重试",
                    cur.profile_version
                ),
            ));
        }
    }

    let next_profile = req.profile_md.unwrap_or_else(|| cur.profile_md.clone());
    let next_version = if profile_changed {
        cur.profile_version + 1
    } else {
        cur.profile_version
    };
    let next_disabled_at = match req.disabled {
        Some(true) => Some(cur.disabled_at.unwrap_or_else(Utc::now)),
        Some(false) => None,
        None => cur.disabled_at,
    };

    let mut tx = st.pool.begin().await?;
    let res = sqlx::query(
        "UPDATE supervisors
            SET driver_kind = $2,
                driver_agent_id = $3,
                driver_config = $4,
                trigger_policy = $5,
                allowed_sender_ids = $6,
                notify_conv_ids = $7,
                profile_md = $8,
                profile_version = $9,
                max_parallel_workers = $10,
                max_hop_depth = $11,
                disabled_at = $12,
                updated_at = now()
          WHERE bot_user_id = $1
            AND ($13::int IS NULL OR profile_version = $13)",
    )
    .bind(id)
    .bind(&driver_kind)
    .bind(driver_agent_id)
    .bind(&driver_config)
    .bind(&trigger_policy)
    .bind(json!(allowed_sender_ids))
    .bind(json!(notify_conv_ids))
    .bind(&next_profile)
    .bind(next_version)
    .bind(max_parallel_workers)
    .bind(max_hop_depth)
    .bind(next_disabled_at)
    .bind(req.expected_profile_version)
    .execute(&mut *tx)
    .await?;

    if res.rows_affected() == 0 {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "profile_version_conflict",
            "HOST.md 版本冲突，请刷新后重试",
        ));
    }

    if let Some(name) = display_name {
        sqlx::query("UPDATE users SET display_name = $2 WHERE id = $1")
            .bind(id)
            .bind(&name)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;

    broadcast_supervisor_upserted(&st, id).await;
    if req.disabled.is_some() && st.acp_hosts.contains_key(&cur.host_id) {
        let online = next_disabled_at.is_none();
        let watchers = st.watchers(id).await.unwrap_or_default();
        let frame = serde_json::to_string(&WsOut::Presence {
            user_id: id,
            online,
            last_seen_at: (!online).then(Utc::now),
        })
        .unwrap_or_default();
        st.send_to_users(&watchers, &frame);
    }

    Ok(Json(load_supervisor_view(&st, uid, id).await?))
}

async fn delete_supervisor(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> AppResult<StatusCode> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let cur = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, cur.host_id, HostRole::Owner).await?;

    let active_task_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM supervisor_tasks
          WHERE supervisor_bot_id = $1
            AND state IN ('pending','planning','running','waiting_permission','waiting_delegation')",
    )
    .bind(id)
    .fetch_all(&st.pool)
    .await?;
    for tid in active_task_ids {
        let _ = cancel_task_cascade(&st, tid, "supervisor_deleted").await;
    }

    let watchers = st.watchers(id).await.unwrap_or_default();
    let granted = authz::host_grant_users(&st.pool, cur.host_id, HostRole::Viewer)
        .await
        .unwrap_or_default();

    sqlx::query("DELETE FROM users WHERE id = $1 AND account_kind = 'supervisor'")
        .bind(id)
        .execute(&st.pool)
        .await?;

    let payload = json!({
        "type": "acp_event",
        "event": "supervisor_deleted",
        "data": { "bot_user_id": id, "host_id": cur.host_id },
    })
    .to_string();
    st.send_to_users(&granted, &payload);
    crate::api::notify(&st, &watchers, "friends");
    crate::api::notify(&st, &watchers, "conversations");
    Ok(StatusCode::NO_CONTENT)
}

async fn open_supervisor_dm(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let cur = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, cur.host_id, HostRole::Viewer).await?;

    let mut tx = st.pool.begin().await?;
    let (lo, hi) = domain::canonical_pair(uid, id);
    sqlx::query(
        "INSERT INTO friendships (user_a, user_b) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(lo)
    .bind(hi)
    .execute(&mut *tx)
    .await?;
    let conv_id = domain::ensure_dm(&mut tx, uid, id).await?;
    tx.commit().await?;

    crate::api::notify(&st, &[uid], "friends");
    crate::api::notify(&st, &[uid], "conversations");
    Ok(Json(json!({ "conversation_id": conv_id })))
}

#[derive(Deserialize)]
struct ListTasksQuery {
    conversation_id: Option<Uuid>,
    state: Option<String>,
    limit: Option<i64>,
}

async fn list_supervisor_tasks(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<ListTasksQuery>,
) -> AppResult<Json<Vec<SupervisorTaskView>>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let cur = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, cur.host_id, HostRole::Viewer).await?;
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let sql = format!(
        "{TASK_SELECT_SQL}
          WHERE t.supervisor_bot_id = $1
            AND ($2::uuid IS NULL OR t.conversation_id = $2)
            AND ($3::text IS NULL OR t.state = $3)
          ORDER BY t.updated_at DESC
          LIMIT $4"
    );
    let rows = sqlx::query(&sql)
        .bind(id)
        .bind(q.conversation_id)
        .bind(q.state.as_deref())
        .bind(limit)
        .fetch_all(&st.pool)
        .await?;
    Ok(Json(rows.iter().map(task_view_from_row).collect()))
}

async fn list_all_supervisor_tasks(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<ListTasksQuery>,
) -> AppResult<Json<Vec<SupervisorTaskView>>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let sql = format!(
        "{TASK_SELECT_SQL}
          JOIN acp_host_grants g ON g.host_id = t.host_id AND g.user_id = $1
          WHERE ($2::uuid IS NULL OR t.conversation_id = $2)
            AND ($3::text IS NULL OR t.state = $3)
          ORDER BY t.updated_at DESC
          LIMIT $4"
    );
    let rows = sqlx::query(&sql)
        .bind(uid)
        .bind(q.conversation_id)
        .bind(q.state.as_deref())
        .bind(limit)
        .fetch_all(&st.pool)
        .await?;
    Ok(Json(rows.iter().map(task_view_from_row).collect()))
}

async fn get_supervisor_task(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(task_id): Path<Uuid>,
) -> AppResult<Json<SupervisorTaskView>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let tv = load_task_view(&st.pool, task_id).await?;
    authz::require_host_role(&st.pool, uid, tv.host_id, HostRole::Viewer).await?;
    Ok(Json(tv))
}

#[derive(Deserialize, Default)]
struct CancelTaskReq {
    #[serde(default)]
    reason: Option<String>,
}

async fn cancel_supervisor_task(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(task_id): Path<Uuid>,
    body: Option<Json<CancelTaskReq>>,
) -> AppResult<Json<SupervisorTaskView>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let tv = load_task_view(&st.pool, task_id).await?;
    authz::require_host_role(&st.pool, uid, tv.host_id, HostRole::Operator).await?;
    let reason = body
        .and_then(|b| b.0.reason)
        .unwrap_or_else(|| "cancelled_by_user".to_string());
    let updated = cancel_task_cascade(&st, task_id, &reason).await?;
    Ok(Json(updated))
}

fn schedule_from_row(r: &sqlx::postgres::PgRow) -> SupervisorScheduleView {
    SupervisorScheduleView {
        id: r.get("id"),
        supervisor_bot_id: r.get("supervisor_bot_id"),
        conversation_id: r.get("conversation_id"),
        name: r.get("name"),
        schedule_kind: r.get("schedule_kind"),
        interval_secs: r.get("interval_secs"),
        cron_expr: r.get("cron_expr"),
        prompt: r.get("prompt"),
        enabled: r.get("enabled"),
        max_runs: r.get("max_runs"),
        run_count: r.get("run_count"),
        next_run_at: r.get("next_run_at"),
        last_run_at: r.get("last_run_at"),
        expires_at: r.get("expires_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

pub(crate) fn compute_next_run(
    kind: &str,
    interval_secs: Option<i32>,
    cron_expr: Option<&str>,
    run_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> AppResult<(Option<i32>, Option<String>, DateTime<Utc>)> {
    match kind {
        "once" => {
            let at = run_at.ok_or_else(|| AppError::bad_request("once schedule requires run_at"))?;
            Ok((None, None, at))
        }
        "interval" => {
            let secs = interval_secs
                .ok_or_else(|| AppError::bad_request("interval schedule requires interval_secs"))?;
            if secs < 60 {
                return Err(AppError::bad_request("interval_secs must be >= 60"));
            }
            Ok((Some(secs), None, now + Duration::seconds(secs as i64)))
        }
        "cron" => {
            let expr = cron_expr
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::bad_request("cron schedule requires cron_expr"))?;
            let next = cron::next_cron_after(expr, now).map_err(AppError::bad_request)?;
            Ok((None, Some(expr.to_string()), next))
        }
        _ => Err(AppError::bad_request(
            "schedule_kind must be 'once', 'interval', or 'cron'",
        )),
    }
}

async fn list_schedules(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> AppResult<Json<Vec<SupervisorScheduleView>>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let cur = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, cur.host_id, HostRole::Viewer).await?;
    let rows = sqlx::query(
        "SELECT id, supervisor_bot_id, conversation_id, name, schedule_kind,
                interval_secs, cron_expr, prompt, enabled, max_runs, run_count,
                next_run_at, last_run_at, expires_at, created_at, updated_at
           FROM supervisor_schedules
          WHERE supervisor_bot_id = $1
          ORDER BY created_at DESC",
    )
    .bind(id)
    .fetch_all(&st.pool)
    .await?;
    Ok(Json(rows.iter().map(schedule_from_row).collect()))
}

#[derive(Deserialize)]
struct CreateScheduleReq {
    conversation_id: Uuid,
    name: String,
    schedule_kind: String,
    #[serde(default)]
    interval_secs: Option<i32>,
    #[serde(default)]
    cron_expr: Option<String>,
    #[serde(default)]
    run_at: Option<DateTime<Utc>>,
    prompt: String,
    #[serde(default)]
    max_runs: Option<i32>,
    #[serde(default)]
    expires_at: Option<DateTime<Utc>>,
}

async fn create_schedule(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<CreateScheduleReq>,
) -> AppResult<(StatusCode, Json<SupervisorScheduleView>)> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let cur = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, cur.host_id, HostRole::Owner).await?;

    let name = req.name.trim();
    if name.is_empty() || name.chars().count() > 80 {
        return Err(AppError::bad_request("name must be 1-80 chars"));
    }
    let prompt = req.prompt.trim();
    if prompt.is_empty() || prompt.chars().count() > 2000 {
        return Err(AppError::bad_request("prompt must be 1-2000 chars"));
    }
    if req.max_runs.is_some_and(|m| m < 1) {
        return Err(AppError::bad_request("max_runs must be >= 1"));
    }
    let is_member = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM memberships WHERE conversation_id = $1 AND user_id = $2)",
    )
    .bind(req.conversation_id)
    .bind(id)
    .fetch_one(&st.pool)
    .await?;
    if !is_member {
        return Err(AppError::bad_request(
            "supervisor is not a member of target conversation",
        ));
    }

    let (interval_secs, cron_expr, next_run_at) = compute_next_run(
        req.schedule_kind.trim(),
        req.interval_secs,
        req.cron_expr.as_deref(),
        req.run_at,
        Utc::now(),
    )?;

    let mut tx = st.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 2))")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let active_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM supervisor_schedules WHERE supervisor_bot_id = $1 AND enabled = true",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if active_count >= MAX_ACTIVE_SCHEDULES_PER_SUPERVISOR {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "schedule_limit",
            format!("active schedules capped at {MAX_ACTIVE_SCHEDULES_PER_SUPERVISOR}"),
        ));
    }

    let row = sqlx::query(
        "INSERT INTO supervisor_schedules
            (supervisor_bot_id, conversation_id, name, schedule_kind, interval_secs,
             cron_expr, prompt, max_runs, next_run_at, expires_at, created_by_user_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
         RETURNING id, supervisor_bot_id, conversation_id, name, schedule_kind,
                   interval_secs, cron_expr, prompt, enabled, max_runs, run_count,
                   next_run_at, last_run_at, expires_at, created_at, updated_at",
    )
    .bind(id)
    .bind(req.conversation_id)
    .bind(name)
    .bind(req.schedule_kind.trim())
    .bind(interval_secs)
    .bind(cron_expr)
    .bind(prompt)
    .bind(req.max_runs)
    .bind(next_run_at)
    .bind(req.expires_at)
    .bind(uid)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    let view = schedule_from_row(&row);
    authz::broadcast_host_acp(
        &st,
        cur.host_id,
        HostRole::Viewer,
        "supervisor_schedule_updated",
        json!({ "supervisor_bot_id": id, "schedule": view }),
    );
    Ok((StatusCode::CREATED, Json(view)))
}

#[derive(Deserialize)]
struct UpdateScheduleReq {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    interval_secs: Option<i32>,
    #[serde(default)]
    cron_expr: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    max_runs: Option<Option<i32>>,
}

async fn update_schedule(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((id, sched_id)): Path<(Uuid, Uuid)>,
    Json(req): Json<UpdateScheduleReq>,
) -> AppResult<Json<SupervisorScheduleView>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let sup = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, sup.host_id, HostRole::Owner).await?;

    let mut tx = st.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 2))")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let existing = sqlx::query(
        "SELECT id, supervisor_bot_id, conversation_id, name, schedule_kind,
                interval_secs, cron_expr, prompt, enabled, max_runs, run_count,
                next_run_at, last_run_at, expires_at, created_at, updated_at
           FROM supervisor_schedules
          WHERE id = $1 AND supervisor_bot_id = $2
          FOR UPDATE",
    )
    .bind(sched_id)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("schedule not found"))?;
    let cur = schedule_from_row(&existing);

    let name = match req.name {
        Some(n) => {
            let t = n.trim();
            if t.is_empty() || t.chars().count() > 80 {
                return Err(AppError::bad_request("name must be 1-80 chars"));
            }
            t.to_string()
        }
        None => cur.name.clone(),
    };
    let prompt = match req.prompt {
        Some(p) => {
            let t = p.trim();
            if t.is_empty() || t.chars().count() > 2000 {
                return Err(AppError::bad_request("prompt must be 1-2000 chars"));
            }
            t.to_string()
        }
        None => cur.prompt.clone(),
    };
    let enabled = req.enabled.unwrap_or(cur.enabled);
    if !cur.enabled && enabled {
        let active_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM supervisor_schedules WHERE supervisor_bot_id = $1 AND enabled = true",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if active_count >= MAX_ACTIVE_SCHEDULES_PER_SUPERVISOR {
            return Err(AppError::coded(
                StatusCode::CONFLICT,
                "schedule_limit",
                format!("active schedules capped at {MAX_ACTIVE_SCHEDULES_PER_SUPERVISOR}"),
            ));
        }
    }
    let max_runs = match req.max_runs {
        Some(Some(m)) if m < 1 => return Err(AppError::bad_request("max_runs must be >= 1")),
        Some(v) => v,
        None => cur.max_runs,
    };

    let (interval_secs, cron_expr, next_run_at) =
        if req.interval_secs.is_some() || req.cron_expr.is_some() {
            compute_next_run(
                &cur.schedule_kind,
                req.interval_secs.or(cur.interval_secs),
                req.cron_expr.as_deref().or(cur.cron_expr.as_deref()),
                Some(cur.next_run_at),
                Utc::now(),
            )?
        } else {
            (cur.interval_secs, cur.cron_expr.clone(), cur.next_run_at)
        };

    let row = sqlx::query(
        "UPDATE supervisor_schedules
            SET name = $3, enabled = $4, interval_secs = $5, cron_expr = $6,
                prompt = $7, max_runs = $8, next_run_at = $9, updated_at = now()
          WHERE id = $1 AND supervisor_bot_id = $2
          RETURNING id, supervisor_bot_id, conversation_id, name, schedule_kind,
                    interval_secs, cron_expr, prompt, enabled, max_runs, run_count,
                    next_run_at, last_run_at, expires_at, created_at, updated_at",
    )
    .bind(sched_id)
    .bind(id)
    .bind(&name)
    .bind(enabled)
    .bind(interval_secs)
    .bind(&cron_expr)
    .bind(&prompt)
    .bind(max_runs)
    .bind(next_run_at)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    let view = schedule_from_row(&row);
    authz::broadcast_host_acp(
        &st,
        sup.host_id,
        HostRole::Viewer,
        "supervisor_schedule_updated",
        json!({ "supervisor_bot_id": id, "schedule": view }),
    );
    Ok(Json(view))
}

async fn delete_schedule(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((id, sched_id)): Path<(Uuid, Uuid)>,
) -> AppResult<StatusCode> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let sup = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, sup.host_id, HostRole::Owner).await?;
    let affected = sqlx::query(
        "DELETE FROM supervisor_schedules WHERE id = $1 AND supervisor_bot_id = $2",
    )
    .bind(sched_id)
    .bind(id)
    .execute(&st.pool)
    .await?
    .rows_affected();
    if affected == 0 {
        return Err(AppError::not_found("schedule not found"));
    }
    authz::broadcast_host_acp(
        &st,
        sup.host_id,
        HostRole::Viewer,
        "supervisor_schedule_updated",
        json!({ "supervisor_bot_id": id, "deleted_id": sched_id }),
    );
    Ok(StatusCode::NO_CONTENT)
}

async fn list_memory_proposals(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> AppResult<Json<Vec<MemoryProposalView>>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let sup = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, sup.host_id, HostRole::Viewer).await?;
    let rows = sqlx::query(
        "SELECT id, supervisor_bot_id, task_id, payload, created_at
           FROM supervisor_events
          WHERE supervisor_bot_id = $1 AND event_type = 'memory_proposal'
          ORDER BY created_at DESC
          LIMIT 100",
    )
    .bind(id)
    .fetch_all(&st.pool)
    .await?;
    let out = rows
        .into_iter()
        .map(|r| {
            let p: Value = r.get("payload");
            MemoryProposalView {
                event_id: r.get("id"),
                supervisor_bot_id: r.get("supervisor_bot_id"),
                task_id: r.get("task_id"),
                proposed_append: p["proposed_append"].as_str().unwrap_or("").to_string(),
                reason: p["reason"].as_str().unwrap_or("").to_string(),
                status: p["status"].as_str().unwrap_or("pending").to_string(),
                created_at: r.get("created_at"),
            }
        })
        .collect();
    Ok(Json(out))
}

#[derive(Deserialize)]
struct DecideMemoryReq {
    approve: bool,
}

async fn decide_memory_proposal(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((id, event_id)): Path<(Uuid, Uuid)>,
    Json(req): Json<DecideMemoryReq>,
) -> AppResult<Json<SupervisorView>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let sup = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, sup.host_id, HostRole::Owner).await?;

    let mut tx = st.pool.begin().await?;
    let ev = sqlx::query(
        "SELECT payload FROM supervisor_events
          WHERE id = $1 AND supervisor_bot_id = $2 AND event_type = 'memory_proposal'
          FOR UPDATE",
    )
    .bind(event_id)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("memory proposal not found"))?;
    let payload: Value = ev.get("payload");
    let cur_status = payload["status"].as_str().unwrap_or("pending");
    if cur_status != "pending" {
        return Err(AppError::conflict("memory proposal already decided"));
    }
    let next_status = if req.approve { "approved" } else { "rejected" };
    if req.approve {
        let append = payload["proposed_append"].as_str().unwrap_or("").trim();
        let (cur_md, cur_ver): (String, i32) = sqlx::query_as(
            "SELECT profile_md, profile_version FROM supervisors WHERE bot_user_id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        let next_md = if cur_md.trim().is_empty() {
            append.to_string()
        } else {
            format!("{}\n\n{}", cur_md.trim_end(), append)
        };
        if next_md.chars().count() > 16_000 {
            return Err(AppError::bad_request(
                "approving proposal exceeds 16000-char HOST.md limit",
            ));
        }
        sqlx::query(
            "UPDATE supervisors
                SET profile_md = $2, profile_version = $3, updated_at = now()
              WHERE bot_user_id = $1",
        )
        .bind(id)
        .bind(&next_md)
        .bind(cur_ver + 1)
        .execute(&mut *tx)
        .await?;
    }

    sqlx::query(
        "UPDATE supervisor_events
            SET payload = jsonb_set(payload, '{status}', to_jsonb($2::text)),
                acked_at = COALESCE(acked_at, now())
          WHERE id = $1",
    )
    .bind(event_id)
    .bind(next_status)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    broadcast_supervisor_upserted(&st, id).await;
    Ok(Json(load_supervisor_view(&st, uid, id).await?))
}

#[derive(Deserialize)]
struct EmitEventReq {
    title: String,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    conversation_id: Option<Uuid>,
    #[serde(default)]
    dedupe_key: Option<String>,
}

async fn emit_external_event(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<EmitEventReq>,
) -> AppResult<Json<Value>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let sup = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, sup.host_id, HostRole::Operator).await?;
    if sup.disabled_at.is_some() {
        return Err(AppError::conflict("supervisor is disabled"));
    }
    let title = req.title.trim();
    if title.is_empty() || title.chars().count() > 200 {
        return Err(AppError::bad_request("title must be 1-200 chars"));
    }
    let detail: String = req
        .detail
        .unwrap_or_default()
        .trim()
        .chars()
        .take(4000)
        .collect();

    let conv_id = match req.conversation_id {
        Some(c) => {
            if !tools::is_allowed_background_conv(&st.pool, &sup, c).await? {
                return Err(AppError::forbidden(
                    "target conversation is not in notify_conv_ids or owner DM",
                ));
            }
            c
        }
        None => {
            if let Some(&first) = sup.notify_conv_ids.first() {
                first
            } else if let Some(dm) = find_dm_conv(&st.pool, uid, id).await {
                if !tools::is_allowed_background_conv(&st.pool, &sup, dm).await? {
                    return Err(AppError::bad_request(
                        "configure notify_conv_ids or pass an allowed conversation_id",
                    ));
                }
                dm
            } else {
                return Err(AppError::bad_request(
                    "no notify_conv_ids or owner DM available for external event",
                ));
            }
        }
    };

    let dedupe_key = match req.dedupe_key.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        Some(k) => format!("ext:{id}:{}", context::truncate_chars(&k, 100)),
        None => format!("ext:{id}:{}", Uuid::new_v4()),
    };

    let inserted = dispatcher::enqueue_event(
        &st.pool,
        id,
        conv_id,
        None,
        None,
        "external_event",
        json!({
            "source_kind": "background",
            "title": title,
            "detail": detail,
            "emitted_by": uid,
        }),
        &dedupe_key,
        true,
    )
    .await?;

    if let Some(eid) = inserted {
        st.supervisor_wake.notify_waiters();
        Ok(Json(json!({ "event_id": eid, "queued": true })))
    } else {
        let existing_id = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM supervisor_events WHERE dedupe_key = $1",
        )
        .bind(&dedupe_key)
        .fetch_optional(&st.pool)
        .await?
        .unwrap_or_else(Uuid::nil);
        Ok(Json(json!({ "event_id": existing_id, "queued": false })))
    }
}
