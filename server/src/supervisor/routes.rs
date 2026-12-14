//! Machine Supervisor Agent 精简控制面 REST 路由（ADR-003 Host-First，Axum 0.8 `{param}` 语法）。

use super::*;
use crate::acp::authz::{self, HostRole};
use crate::auth;
use crate::domain;
use crate::error::{is_unique_violation, AppError, AppResult};
use crate::state::SharedState;
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/acp/hosts/{host_id}/supervisor", post(create_supervisor))
        .route(
            "/acp/hosts/{host_id}/local-config",
            get(host_get_local_config).put(host_set_local_config),
        )
        .route(
            "/acp/hosts/{host_id}/direct-api/models",
            post(host_list_direct_api_models),
        )
        .route(
            "/acp/hosts/{host_id}/operations/{op_id}",
            get(host_get_operation),
        )
        .route(
            "/acp/hosts/{host_id}/local-agents",
            get(host_list_local_agents).post(host_upsert_local_agent),
        )
        .route(
            "/acp/hosts/{host_id}/local-agents/{agent_id}",
            delete(host_delete_local_agent),
        )
        .route(
            "/acp/hosts/{host_id}/local-agents/{agent_id}/probe",
            post(host_probe_local_agent),
        )
        .route(
            "/acp/hosts/{host_id}/model-profiles",
            get(host_list_model_profiles).post(host_upsert_model_profile),
        )
        .route(
            "/acp/hosts/{host_id}/model-profiles/{profile_id}",
            delete(host_delete_model_profile),
        )
        .route(
            "/acp/hosts/{host_id}/identities",
            get(host_list_identities).post(host_upsert_identity),
        )
        .route(
            "/acp/hosts/{host_id}/identities/{identity_id}",
            delete(host_delete_identity),
        )
        .route(
            "/acp/hosts/{host_id}/scan-roots",
            get(host_list_scan_roots).post(host_upsert_scan_root),
        )
        .route(
            "/acp/hosts/{host_id}/scan-roots/{root_id}",
            delete(host_delete_scan_root),
        )
        .route(
            "/acp/hosts/{host_id}/projects",
            get(host_list_projects).post(host_upsert_project),
        )
        .route("/acp/hosts/{host_id}/projects/find", get(host_find_projects))
        .route(
            "/acp/hosts/{host_id}/projects/{project_id}",
            delete(host_delete_project),
        )
        .route(
            "/acp/hosts/{host_id}/schedules",
            get(host_list_schedules).post(host_upsert_schedule),
        )
        .route(
            "/acp/hosts/{host_id}/schedules/{schedule_id}",
            delete(host_delete_schedule),
        )
        .route(
            "/acp/hosts/{host_id}/permission-rules",
            get(host_list_permission_rules),
        )
        .route(
            "/acp/hosts/{host_id}/permission-rules/{rule_id}",
            delete(host_delete_permission_rule),
        )
        .route("/supervisors", get(list_supervisors))
        .route(
            "/supervisors/{id}",
            get(get_supervisor)
                .patch(update_supervisor)
                .delete(delete_supervisor),
        )
        .route("/supervisors/{id}/dm", post(open_supervisor_dm))
        .route("/supervisors/{id}/subagents", get(list_subagents))
        .route(
            "/supervisors/{id}/subagents/{run_id}",
            get(get_subagent_detail),
        )
        .route(
            "/supervisors/{id}/subagents/{run_id}/cancel",
            post(cancel_subagent),
        )
        .route(
            "/supervisors/{id}/subagents/{run_id}/followup",
            post(followup_subagent),
        )
        .route(
            "/supervisors/{id}/subagents/{run_id}/worktree/merge",
            post(merge_subagent_worktree),
        )
        .route(
            "/supervisors/{id}/subagents/{run_id}/worktree/cleanup",
            post(cleanup_subagent_worktree),
        )
        .route("/supervisors/{id}/brain", get(get_brain_history))
        .route("/supervisors/{id}/brain/cancel", post(cancel_brain_run))
        .route("/supervisors/{id}/summary", get(get_supervisor_summary))
        .route("/supervisors/{id}/delegations", get(list_delegations))
        .route("/supervisor-approvals/{id}/resolve", post(resolve_approval))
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

fn is_valid_timeout_secs(v: &Value) -> bool {
    v.as_i64().is_some_and(|t| (10..=3600).contains(&t))
}

/// 清理历史库中遗留的非整数/越界 `timeout_secs`（如旧版保存的字符串或 `null`），
/// 避免未提交该字段的无关 PATCH（如改名、改策略、停用）被新校验阻断。
fn strip_legacy_invalid_timeout_secs(cfg: &Value) -> Value {
    let Some(obj) = cfg.as_object() else {
        return cfg.clone();
    };
    if let Some(raw) = obj.get("timeout_secs") {
        if !is_valid_timeout_secs(raw) {
            let mut cleaned = obj.clone();
            cleaned.remove("timeout_secs");
            return Value::Object(cleaned);
        }
    }
    cfg.clone()
}

fn validate_driver_config(driver_kind: &str, cfg: &Value, allow_private: bool) -> AppResult<()> {
    if !cfg.is_object() {
        return Err(AppError::bad_request("driver_config must be a JSON object"));
    }
    if driver_kind == "builtin_api" {
        if let Some(u) = cfg["base_url"].as_str().filter(|s| !s.trim().is_empty()) {
            validate_http_url(u, allow_private)?;
        }
    }
    if let Some(raw_timeout) = cfg.get("timeout_secs") {
        if !is_valid_timeout_secs(raw_timeout) {
            return Err(AppError::bad_request(
                "driver_config.timeout_secs must be an integer in 10..=3600",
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
    billing_mode: Option<String>,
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
    relay::push_supervisor_config_sync(&st, host_id).await;

    let row = load_supervisor_row(&st, bot_user_id).await?;
    Ok((
        StatusCode::CREATED,
        Json(supervisor_view_for(&row, HostRole::Owner, Some(dm_id))),
    ))
}

pub(crate) async fn load_supervisors(
    st: &SharedState,
    uid: Uuid,
) -> AppResult<Vec<SupervisorView>> {
    let rows = sqlx::query(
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
        let sup = supervisor_row_from_pg(st, r);
        let role_s: String = r.get("my_role");
        let role = HostRole::from_str(&role_s).unwrap_or(HostRole::Viewer);
        let dm = dms.get(&sup.bot_user_id).copied();
        out.push(supervisor_view_for(&sup, role, dm));
    }
    Ok(out)
}

async fn list_supervisors(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<Vec<SupervisorView>>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    Ok(Json(load_supervisors(&st, uid).await?))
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
            if !patch.is_object() {
                return Err(AppError::bad_request("driver_config must be a JSON object"));
            }
            let base = strip_legacy_invalid_timeout_secs(&cur.driver_config);
            let merged = merge_driver_config(&base, &patch);
            validate_driver_config(&driver_kind, &merged, allow_private)?;
            merged
        }
        None => {
            let cleaned = strip_legacy_invalid_timeout_secs(&cur.driver_config);
            validate_driver_config(&driver_kind, &cleaned, allow_private)?;
            cleaned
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
    relay::push_supervisor_config_sync(&st, cur.host_id).await;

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

    let _ = host_api::cancel_delegations_for_supervisor(&st, id, "supervisor_deleted").await;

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
    relay::push_supervisor_config_sync(&st, cur.host_id).await;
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
struct ListRunsQuery {
    conversation_id: Option<Uuid>,
    limit: Option<i64>,
}

async fn list_subagents(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<ListRunsQuery>,
) -> AppResult<Json<Value>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let cur = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, cur.host_id, HostRole::Viewer).await?;
    if !st.acp_hosts.contains_key(&cur.host_id) {
        return Ok(Json(json!({ "host_online": false, "runs": [] })));
    }
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    match crate::acp::call_host_rpc(
        &st,
        uid,
        cur.host_id,
        "subagent_list",
        json!({ "conversation_id": q.conversation_id, "limit": limit }),
    )
    .await
    {
        Ok(data) => {
            let runs = data
                .get("runs")
                .cloned()
                .unwrap_or_else(|| if data.is_array() { data } else { json!([]) });
            Ok(Json(json!({ "host_online": true, "runs": runs })))
        }
        Err(AppError::Coded {
            code: "host_offline",
            ..
        }) => Ok(Json(json!({ "host_online": false, "runs": [] }))),
        Err(e) => Err(e),
    }
}

async fn get_subagent_detail(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((id, run_id)): Path<(Uuid, String)>,
) -> AppResult<Json<Value>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let cur = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, cur.host_id, HostRole::Viewer).await?;
    if run_id.trim().is_empty() || run_id.len() > 128 {
        return Err(AppError::bad_request("invalid run_id"));
    }
    let data = crate::acp::call_host_rpc(
        &st,
        uid,
        cur.host_id,
        "subagent_detail",
        json!({ "run_id": run_id }),
    )
    .await?;
    Ok(Json(data))
}

async fn get_brain_history(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<ListRunsQuery>,
) -> AppResult<Json<Value>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let cur = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, cur.host_id, HostRole::Viewer).await?;
    if !st.acp_hosts.contains_key(&cur.host_id) {
        return Ok(Json(json!({ "host_online": false, "runs": [] })));
    }
    let limit = q.limit.unwrap_or(20).clamp(1, 100);
    match crate::acp::call_host_rpc(
        &st,
        uid,
        cur.host_id,
        "brain_history",
        json!({ "conversation_id": q.conversation_id, "limit": limit }),
    )
    .await
    {
        Ok(data) => {
            let runs = data
                .get("runs")
                .cloned()
                .unwrap_or_else(|| if data.is_array() { data } else { json!([]) });
            Ok(Json(json!({ "host_online": true, "runs": runs })))
        }
        Err(AppError::Coded {
            code: "host_offline",
            ..
        }) => Ok(Json(json!({ "host_online": false, "runs": [] }))),
        Err(e) => Err(e),
    }
}

fn offline_summary_json() -> Value {
    json!({
        "host_online": false,
        "identities": [],
        "projects": [],
        "scan_roots_count": 0,
        "schedules": [],
        "permission_rules": [],
        "agent_count": 0,
    })
}

async fn get_supervisor_summary(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let cur = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, cur.host_id, HostRole::Viewer).await?;
    if !st.acp_hosts.contains_key(&cur.host_id) {
        return Ok(Json(offline_summary_json()));
    }
    match crate::acp::call_host_rpc(&st, uid, cur.host_id, "supervisor_summary", json!({})).await {
        Ok(mut data) => {
            if let Some(obj) = data.as_object_mut() {
                obj.insert("host_online".into(), json!(true));
                Ok(Json(data))
            } else {
                Ok(Json(offline_summary_json()))
            }
        }
        Err(AppError::Coded {
            code: "host_offline",
            ..
        }) => Ok(Json(offline_summary_json())),
        Err(e) => Err(e),
    }
}

#[derive(Deserialize)]
struct CancelReq {
    reason: Option<String>,
}

#[derive(Deserialize)]
struct CancelBrainReq {
    #[serde(default)]
    run_id: Option<String>,
    #[serde(default)]
    conversation_id: Option<String>,
    #[serde(default)]
    cancel_subagents: bool,
    #[serde(default)]
    reason: Option<String>,
}

async fn cancel_brain_run(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    body: Option<Json<CancelBrainReq>>,
) -> AppResult<Json<Value>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let cur = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, cur.host_id, HostRole::Operator).await?;
    let req = body.map(|b| b.0).unwrap_or(CancelBrainReq {
        run_id: None,
        conversation_id: None,
        cancel_subagents: false,
        reason: None,
    });
    if let Some(ref rid) = req.run_id {
        if rid.len() > 128 {
            return Err(AppError::bad_request("invalid run_id"));
        }
    }
    let data = crate::acp::call_host_rpc(
        &st,
        uid,
        cur.host_id,
        "brain_cancel",
        json!({
            "run_id": req.run_id,
            "conversation_id": req.conversation_id,
            "cancel_subagents": req.cancel_subagents,
            "reason": req.reason,
            "actor_user_id": uid,
        }),
    )
    .await?;
    Ok(Json(json!({ "ok": true, "data": data })))
}

async fn cancel_subagent(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((id, run_id)): Path<(Uuid, String)>,
    body: Option<Json<CancelReq>>,
) -> AppResult<Json<Value>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let cur = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, cur.host_id, HostRole::Operator).await?;
    if run_id.trim().is_empty() || run_id.len() > 128 {
        return Err(AppError::bad_request("invalid run_id"));
    }
    let data = crate::acp::call_host_rpc(
        &st,
        uid,
        cur.host_id,
        "subagent_cancel",
        json!({
            "run_id": run_id,
            "reason": body.and_then(|b| b.0.reason),
            "actor_user_id": uid,
        }),
    )
    .await?;
    Ok(Json(json!({ "ok": true, "data": data })))
}

#[derive(Deserialize)]
struct FollowupReq {
    prompt: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    thinking_level: Option<String>,
}

async fn followup_subagent(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((id, run_id)): Path<(Uuid, String)>,
    Json(req): Json<FollowupReq>,
) -> AppResult<Json<Value>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let cur = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, cur.host_id, HostRole::Operator).await?;
    let prompt = req.prompt.trim();
    if prompt.is_empty() || prompt.chars().count() > 16_000 {
        return Err(AppError::bad_request("prompt must be 1..=16000 chars"));
    }
    let data = crate::acp::call_host_rpc(
        &st,
        uid,
        cur.host_id,
        "subagent_followup",
        json!({
            "run_id": run_id,
            "prompt": prompt,
            "model": req.model,
            "thinking_level": req.thinking_level,
            "actor_user_id": uid,
        }),
    )
    .await?;
    Ok(Json(json!({ "ok": true, "data": data })))
}

async fn list_delegations(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> AppResult<Json<Vec<SupervisorDelegationView>>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let cur = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, cur.host_id, HostRole::Viewer).await?;
    let rows = sqlx::query(
        "SELECT * FROM supervisor_delegations
          WHERE source_supervisor_id = $1 OR target_supervisor_id = $1
          ORDER BY created_at DESC
          LIMIT 100",
    )
    .bind(id)
    .fetch_all(&st.pool)
    .await?;
    Ok(Json(rows.iter().map(delegation_from_row).collect()))
}

#[derive(Deserialize)]
struct DecisionReq {
    decision: String,
}

async fn resolve_approval(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<DecisionReq>,
) -> AppResult<Response> {
    if !matches!(
        req.decision.as_str(),
        "allow_once" | "allow_always" | "reject_once" | "reject_always"
    ) {
        return Err(AppError::bad_request("invalid decision"));
    }
    let user = auth::require_user(&st, &headers).await?;
    let existing = sqlx::query("SELECT * FROM supervisor_approvals WHERE id = $1")
        .bind(id)
        .fetch_optional(&st.pool)
        .await?
        .ok_or_else(|| AppError::not_found("approval not found"))?;
    let host_id: Uuid = existing.get("host_id");
    let role = authz::require_host_role(&st.pool, user.id, host_id, HostRole::Operator).await?;

    let updated = sqlx::query(
        "UPDATE supervisor_approvals
            SET status = $2,
                decided_by_user_id = $3,
                decided_by_name = $4,
                decided_at = now()
          WHERE id = $1 AND status = 'pending'
          RETURNING *",
    )
    .bind(id)
    .bind(&req.decision)
    .bind(user.id)
    .bind(&user.display_name)
    .fetch_optional(&st.pool)
    .await?;

    let Some(row) = updated else {
        let current = sqlx::query("SELECT * FROM supervisor_approvals WHERE id = $1")
            .bind(id)
            .fetch_optional(&st.pool)
            .await?
            .map(|r| approval_from_row(&r).for_role(Some(role)))
            .unwrap_or_else(|| approval_from_row(&existing).for_role(Some(role)));
        return Ok((
            StatusCode::CONFLICT,
            Json(json!({
                "error": "already_resolved",
                "code": "already_resolved",
                "approval": current,
            })),
        )
            .into_response());
    };

    let appr = approval_from_row(&row);
    if !appr.conversation_id.is_nil() {
        if let Ok(members) = domain::member_ids(&st.pool, appr.conversation_id).await {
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
    relay::notify_host_control_frame(
        &st,
        host_id,
        &json!({
            "type": "approval_resolved",
            "approval_id": appr.id,
            "subagent_run_id": appr.subagent_run_id,
            "status": appr.status,
            "decided_by_user_id": user.id,
            "decided_by_name": user.display_name,
        }),
    );
    Ok((StatusCode::OK, Json(appr.for_role(Some(role)))).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_driver_config_requires_integer_timeout_secs_in_range() {
        // Omitted timeout_secs is allowed (host falls back to 600s default).
        assert!(validate_driver_config("acp_cli", &json!({}), false).is_ok());

        // Valid integer boundary and normal values.
        for valid in [10, 300, 600, 900, 3600] {
            assert!(
                validate_driver_config("acp_cli", &json!({ "timeout_secs": valid }), false).is_ok(),
                "expected {valid} to be accepted"
            );
        }

        // Out-of-range integers must be rejected.
        for oob in [-1, 0, 9, 3601, 99999] {
            assert!(
                validate_driver_config("acp_cli", &json!({ "timeout_secs": oob }), false).is_err(),
                "expected out-of-range {oob} to be rejected"
            );
        }

        // Non-integer JSON values (string, float, bool, null, object, array) must be rejected.
        for bad in [
            json!("300"),
            json!("900"),
            json!(300.5),
            json!(600.0),
            json!(true),
            json!(null),
            json!([]),
            json!({}),
        ] {
            assert!(
                validate_driver_config("acp_cli", &json!({ "timeout_secs": bad }), false).is_err(),
                "expected non-integer {bad} to be rejected"
            );
        }
    }

    #[test]
    fn strip_legacy_invalid_timeout_secs_heals_old_values_without_touching_valid_ones() {
        let legacy_str = json!({ "model": "gpt-4o", "timeout_secs": "300" });
        let cleaned = strip_legacy_invalid_timeout_secs(&legacy_str);
        assert_eq!(cleaned, json!({ "model": "gpt-4o" }));
        assert!(validate_driver_config("acp_cli", &cleaned, false).is_ok());

        let legacy_null = json!({ "model": "gpt-4o", "timeout_secs": null });
        let cleaned_null = strip_legacy_invalid_timeout_secs(&legacy_null);
        assert_eq!(cleaned_null, json!({ "model": "gpt-4o" }));

        let valid = json!({ "model": "gpt-4o", "timeout_secs": 420 });
        assert_eq!(strip_legacy_invalid_timeout_secs(&valid), valid);
    }
}

// ---------------------------------------------------------------------------
// Owner-gated live RPC host control plane (agents / profiles / identities /
// scan-roots / projects / schedules / permission-rules / local-config)
// ---------------------------------------------------------------------------

fn validate_entity_id(id: &str, field: &str) -> AppResult<()> {
    if id.trim().is_empty() || id.len() > 128 {
        return Err(AppError::bad_request(format!("invalid {field}")));
    }
    Ok(())
}

async fn owner_host_rpc(
    st: &SharedState,
    headers: &HeaderMap,
    host_id: Uuid,
    method: &str,
    params: Value,
) -> AppResult<Json<Value>> {
    let uid = auth::require_user(st, headers).await?.id;
    authz::require_host_role(&st.pool, uid, host_id, HostRole::Owner).await?;
    let data = crate::acp::call_host_rpc(st, uid, host_id, method, params).await?;
    Ok(Json(data))
}

async fn owner_host_rpc_list(
    st: &SharedState,
    headers: &HeaderMap,
    host_id: Uuid,
    method: &str,
    params: Value,
    field: &str,
) -> AppResult<Json<Value>> {
    let uid = auth::require_user(st, headers).await?.id;
    authz::require_host_role(&st.pool, uid, host_id, HostRole::Owner).await?;
    let data = crate::acp::call_host_rpc(st, uid, host_id, method, params).await?;
    let list = data
        .get(field)
        .cloned()
        .unwrap_or_else(|| if data.is_array() { data } else { json!([]) });
    Ok(Json(list))
}

async fn host_get_local_config(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    owner_host_rpc(&st, &headers, host_id, "host_get_supervisor_config", json!({})).await
}

async fn host_set_local_config(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    if !body.is_object() {
        return Err(AppError::bad_request("config payload must be a JSON object"));
    }
    owner_host_rpc(&st, &headers, host_id, "host_set_supervisor_config", body).await
}

async fn host_list_direct_api_models(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    owner_host_rpc(
        &st,
        &headers,
        host_id,
        "host_list_direct_api_models",
        json!({}),
    )
    .await
}

async fn host_get_operation(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((host_id, op_id)): Path<(Uuid, String)>,
) -> AppResult<Json<Value>> {
    validate_entity_id(&op_id, "op_id")?;
    owner_host_rpc(
        &st,
        &headers,
        host_id,
        "host_get_operation",
        json!({ "op_id": op_id }),
    )
    .await
}

async fn host_list_local_agents(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    owner_host_rpc_list(
        &st,
        &headers,
        host_id,
        "host_list_agents",
        json!({}),
        "agents",
    )
    .await
}

async fn host_upsert_local_agent(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    if !body.is_object() {
        return Err(AppError::bad_request("agent payload must be a JSON object"));
    }
    owner_host_rpc(&st, &headers, host_id, "host_upsert_agent", body).await
}

async fn host_delete_local_agent(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((host_id, agent_id)): Path<(Uuid, String)>,
) -> AppResult<Json<Value>> {
    validate_entity_id(&agent_id, "agent_id")?;
    owner_host_rpc(
        &st,
        &headers,
        host_id,
        "host_delete_agent",
        json!({ "id": agent_id }),
    )
    .await
}

async fn host_probe_local_agent(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((host_id, agent_id)): Path<(Uuid, String)>,
) -> AppResult<Json<Value>> {
    validate_entity_id(&agent_id, "agent_id")?;
    owner_host_rpc(
        &st,
        &headers,
        host_id,
        "probe_agent",
        json!({ "agent_id": agent_id }),
    )
    .await
}

async fn host_list_model_profiles(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    owner_host_rpc_list(
        &st,
        &headers,
        host_id,
        "host_list_model_profiles",
        json!({}),
        "profiles",
    )
    .await
}

async fn host_upsert_model_profile(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    if !body.is_object() {
        return Err(AppError::bad_request("model profile payload must be a JSON object"));
    }
    owner_host_rpc(&st, &headers, host_id, "host_upsert_model_profile", body).await
}

async fn host_delete_model_profile(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((host_id, profile_id)): Path<(Uuid, String)>,
) -> AppResult<Json<Value>> {
    validate_entity_id(&profile_id, "profile_id")?;
    owner_host_rpc(
        &st,
        &headers,
        host_id,
        "host_delete_model_profile",
        json!({ "id": profile_id }),
    )
    .await
}

async fn host_list_identities(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    owner_host_rpc_list(
        &st,
        &headers,
        host_id,
        "host_list_identities",
        json!({}),
        "identities",
    )
    .await
}

async fn host_upsert_identity(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    if !body.is_object() {
        return Err(AppError::bad_request("identity payload must be a JSON object"));
    }
    owner_host_rpc(&st, &headers, host_id, "host_upsert_identity", body).await
}

async fn host_delete_identity(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((host_id, identity_id)): Path<(Uuid, String)>,
) -> AppResult<Json<Value>> {
    validate_entity_id(&identity_id, "identity_id")?;
    owner_host_rpc(
        &st,
        &headers,
        host_id,
        "host_delete_identity",
        json!({ "id": identity_id }),
    )
    .await
}

async fn host_list_scan_roots(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    owner_host_rpc_list(
        &st,
        &headers,
        host_id,
        "host_list_scan_roots",
        json!({}),
        "roots",
    )
    .await
}

async fn host_upsert_scan_root(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    if !body.is_object() {
        return Err(AppError::bad_request("scan root payload must be a JSON object"));
    }
    owner_host_rpc(&st, &headers, host_id, "host_upsert_scan_root", body).await
}

async fn host_delete_scan_root(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((host_id, root_id)): Path<(Uuid, String)>,
) -> AppResult<Json<Value>> {
    validate_entity_id(&root_id, "root_id")?;
    owner_host_rpc(
        &st,
        &headers,
        host_id,
        "host_delete_scan_root",
        json!({ "id": root_id }),
    )
    .await
}

async fn host_list_projects(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    owner_host_rpc_list(
        &st,
        &headers,
        host_id,
        "host_list_projects",
        json!({}),
        "projects",
    )
    .await
}

async fn host_upsert_project(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    if !body.is_object() {
        return Err(AppError::bad_request("project payload must be a JSON object"));
    }
    owner_host_rpc(&st, &headers, host_id, "host_upsert_project", body).await
}

async fn host_delete_project(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((host_id, project_id)): Path<(Uuid, String)>,
) -> AppResult<Json<Value>> {
    validate_entity_id(&project_id, "project_id")?;
    owner_host_rpc(
        &st,
        &headers,
        host_id,
        "host_delete_project",
        json!({ "id": project_id }),
    )
    .await
}

#[derive(Deserialize)]
struct FindProjectsQuery {
    #[serde(default)]
    q: Option<String>,
}

async fn host_find_projects(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
    Query(query): Query<FindProjectsQuery>,
) -> AppResult<Json<Value>> {
    owner_host_rpc_list(
        &st,
        &headers,
        host_id,
        "host_find_projects",
        json!({ "query": query.q.unwrap_or_default() }),
        "candidates",
    )
    .await
}

async fn host_list_schedules(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    owner_host_rpc_list(
        &st,
        &headers,
        host_id,
        "host_list_schedules",
        json!({}),
        "schedules",
    )
    .await
}

async fn host_upsert_schedule(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    if !body.is_object() {
        return Err(AppError::bad_request("schedule payload must be a JSON object"));
    }
    owner_host_rpc(&st, &headers, host_id, "host_upsert_schedule", body).await
}

async fn host_delete_schedule(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((host_id, schedule_id)): Path<(Uuid, String)>,
) -> AppResult<Json<Value>> {
    validate_entity_id(&schedule_id, "schedule_id")?;
    owner_host_rpc(
        &st,
        &headers,
        host_id,
        "host_delete_schedule",
        json!({ "id": schedule_id }),
    )
    .await
}

async fn host_list_permission_rules(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    owner_host_rpc_list(
        &st,
        &headers,
        host_id,
        "host_list_permission_rules",
        json!({}),
        "rules",
    )
    .await
}

async fn host_delete_permission_rule(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((host_id, rule_id)): Path<(Uuid, String)>,
) -> AppResult<Json<Value>> {
    validate_entity_id(&rule_id, "rule_id")?;
    owner_host_rpc(
        &st,
        &headers,
        host_id,
        "host_delete_permission_rule",
        json!({ "id": rule_id }),
    )
    .await
}

// ---------------------------------------------------------------------------
// Operator-gated worktree merge / cleanup
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct MergeWorktreeReq {
    #[serde(default)]
    target_branch: Option<String>,
    #[serde(default)]
    cleanup: Option<bool>,
}

async fn merge_subagent_worktree(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((id, run_id)): Path<(Uuid, String)>,
    body: Option<Json<MergeWorktreeReq>>,
) -> AppResult<Json<Value>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let cur = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, cur.host_id, HostRole::Operator).await?;
    validate_entity_id(&run_id, "run_id")?;
    let req = body.map(|b| b.0).unwrap_or(MergeWorktreeReq {
        target_branch: None,
        cleanup: None,
    });
    let data = crate::acp::call_host_rpc(
        &st,
        uid,
        cur.host_id,
        "subagent_merge_worktree",
        json!({
            "run_id": run_id,
            "target_branch": req.target_branch,
            "cleanup": req.cleanup.unwrap_or(false),
            "actor_user_id": uid,
        }),
    )
    .await?;
    Ok(Json(data))
}

async fn cleanup_subagent_worktree(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((id, run_id)): Path<(Uuid, String)>,
) -> AppResult<Json<Value>> {
    let uid = auth::require_user(&st, &headers).await?.id;
    let cur = load_supervisor_row(&st, id).await?;
    authz::require_host_role(&st.pool, uid, cur.host_id, HostRole::Operator).await?;
    validate_entity_id(&run_id, "run_id")?;
    let data = crate::acp::call_host_rpc(
        &st,
        uid,
        cur.host_id,
        "subagent_cleanup_worktree",
        json!({
            "run_id": run_id,
            "actor_user_id": uid,
        }),
    )
    .await?;
    Ok(Json(data))
}
