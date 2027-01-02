#![allow(dead_code)]
use super::authz::{self, HostRole};
use super::{
    agent_from_row, apply_agent_probed_models, base64_encode, broadcast_acp, call_host_rpc,
    delete_acp_attachment_files, derive_workspace_name, host_ws::insert_turn_tx, load_agent_raw,
    load_bootstrap, load_host, load_session_meta, load_settings, load_workspace, preset_defaults,
    resolve_probed_models, sanitize_model_list, turn_from_row, AcpAttachmentView, AcpBootstrapView,
    AcpSettingsView,
};
use crate::api::{
    inline_safe, pct_encode, quota_message, read_upload_for_state, serve_stored, stored_file_path,
    upload_quota, StoredFileGuard,
};
use crate::auth;
use crate::error::{AppError, AppResult};
use crate::model::UserPublic;
use crate::state::{ConnMsg, SharedState};
use axum::{
    extract::{ConnectInfo, Multipart, Path, Query, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::IntoResponse,
    routing::{get, patch, post, put},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::Row;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use uuid::Uuid;

const UPLOAD_BODY_MARGIN: usize = 1024 * 1024;
const INLINE_ATTACHMENT_LIMIT: usize = 4 * 1024 * 1024;
const TOTAL_INLINE_ATTACHMENT_LIMIT: usize = 8 * 1024 * 1024;
const MAX_PROMPT_ATTACHMENTS: usize = 10;
const MAX_PROMPT_FILE_REFS: usize = 20;
const PAIR_CODE_TTL: Duration = Duration::from_secs(300);

pub fn router(_cfg: &crate::config::Config) -> Router<SharedState> {
    Router::new()
        .route("/bootstrap", get(get_bootstrap))
        .route("/hosts/pair-code", post(create_pair_code))
        .route("/hosts/pair", post(exchange_pair_code))
        .route("/hosts/pair-local", post(pair_local))
        .route("/hosts/token", post(host_token_access))
        .route("/hosts/ws-ticket", post(host_ws_ticket))
        .route("/hosts/{id}/rotate-token", post(rotate_host_token))
        .route("/hosts/{id}/grants", get(list_host_grants))
        .route(
            "/hosts/{id}/grants/{user_id}",
            put(upsert_host_grant).delete(delete_host_grant),
        )
        .route("/hosts/{id}", patch(rename_host).delete(delete_host))
}

async fn uid_of(headers: &HeaderMap, st: &SharedState) -> AppResult<Uuid> {
    Ok(auth::require_user(st, headers).await?.id)
}

async fn get_bootstrap(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<BootstrapQuery>,
) -> AppResult<Json<AcpBootstrapView>> {
    let uid = uid_of(&headers, &st).await?;
    Ok(Json(
        load_bootstrap(&st, uid, q.include_turns != Some(0)).await?,
    ))
}

#[derive(Deserialize, Default)]
struct BootstrapQuery {
    include_turns: Option<u8>,
}

#[derive(Deserialize)]
struct PutSettingsReq {
    default_permission: String,
}

#[derive(Deserialize, Default)]
struct TurnsQuery {
    after_seq: Option<i64>,
    before_seq: Option<i64>,
    limit: Option<usize>,
}

async fn get_session_turns(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(session_id): Path<Uuid>,
    Query(q): Query<TurnsQuery>,
) -> AppResult<Json<Value>> {
    let uid = uid_of(&headers, &st).await?;
    let (host_id, _) =
        authz::require_session_role(&st.pool, uid, session_id, HostRole::Viewer).await?;
    let limit = q.limit.unwrap_or(100).clamp(1, 500) as i64;
    let rows = sqlx::query(
        "SELECT id, acp_session_id, seq, role, status, payload, created_at, updated_at
           FROM acp_turns WHERE acp_session_id = $1
             AND ($2::bigint IS NULL OR seq > $2)
             AND ($3::bigint IS NULL OR seq < $3)
          ORDER BY seq ASC LIMIT $4",
    )
    .bind(session_id)
    .bind(q.after_seq)
    .bind(q.before_seq)
    .bind(limit + 1)
    .fetch_all(&st.pool)
    .await?;
    let has_more = rows.len() as i64 > limit;
    let turns = rows
        .into_iter()
        .take(limit as usize)
        .map(|r| turn_from_row(&r))
        .collect::<Vec<_>>();
    let session = load_session_meta(&st.pool, uid, session_id).await?;
    let _ = host_id;
    Ok(Json(
        json!({"session":session,"turns":turns,"has_more":has_more}),
    ))
}

async fn put_settings(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<PutSettingsReq>,
) -> AppResult<Json<AcpSettingsView>> {
    let uid = uid_of(&headers, &st).await?;
    let perm = req.default_permission.trim();
    if !matches!(perm, "ask" | "auto_read" | "allow_all") {
        return Err(AppError::bad_request("invalid default_permission"));
    }
    sqlx::query(
        "INSERT INTO acp_user_settings (user_id, default_permission, updated_at)
         VALUES ($1, $2, now())
         ON CONFLICT (user_id)
         DO UPDATE SET default_permission = EXCLUDED.default_permission, updated_at = now()",
    )
    .bind(uid)
    .bind(perm)
    .execute(&st.pool)
    .await?;
    let view = load_settings(&st.pool, uid).await?;
    broadcast_acp(&st, uid, "settings_updated", json!({ "settings": view }));
    Ok(Json(view))
}

#[derive(Deserialize)]
struct RenameHostReq {
    name: String,
}

async fn rename_host(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
    Json(req): Json<RenameHostReq>,
) -> AppResult<Json<super::AcpHostView>> {
    let uid = uid_of(&headers, &st).await?;
    authz::require_host_role(&st.pool, uid, host_id, HostRole::Owner).await?;
    let name: String = req.name.trim().chars().take(80).collect();
    if name.is_empty() {
        return Err(AppError::bad_request("host name cannot be empty"));
    }
    let affected = sqlx::query("UPDATE acp_hosts SET name = $2 WHERE id = $1")
        .bind(host_id)
        .bind(&name)
        .execute(&st.pool)
        .await?
        .rows_affected();
    if affected == 0 {
        return Err(AppError::not_found("host not found"));
    }
    let host = load_host(&st, uid, host_id).await?;
    broadcast_acp(&st, uid, "host_upserted", json!({ "host": host }));
    Ok(Json(host))
}

async fn create_pair_code(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    let uid = uid_of(&headers, &st).await?;
    crate::api::rate_limit(&st, format!("acp_pair:{uid}"))?;
    st.acp_pair_codes
        .retain(|_, (_, issued)| issued.elapsed() <= PAIR_CODE_TTL);
    let mut buf = [0u8; 8];
    rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut buf);
    let code = format!("ACP-{}", hex::encode(buf).to_uppercase());
    st.acp_pair_codes
        .insert(code.clone(), (uid, Instant::now()));
    Ok(Json(json!({
        "code": code,
        "expires_in": PAIR_CODE_TTL.as_secs(),
    })))
}

#[derive(Deserialize)]
struct ExchangePairReq {
    code: String,
    #[serde(default)]
    host_name: Option<String>,
    #[serde(default)]
    install_id: Option<Uuid>,
    #[serde(default)]
    os: Option<String>,
    #[serde(default)]
    roots: Option<Value>,
}

fn host_label(req: Option<&str>) -> String {
    req.map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("ACP Host")
        .chars()
        .take(80)
        .collect()
}

async fn exchange_pair_code(
    State(st): State<SharedState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<ExchangePairReq>,
) -> AppResult<Json<Value>> {
    let ip = crate::api::client_ip(&st, &headers, addr);
    crate::api::rate_limit(&st, format!("acp_pair_ip:{ip}"))?;
    let code = req.code.trim().to_uppercase();
    let Some((_, (uid, issued))) = st.acp_pair_codes.remove(&code) else {
        return Err(AppError::unauthorized("配对码无效或已使用"));
    };
    if issued.elapsed() > PAIR_CODE_TTL {
        return Err(AppError::unauthorized("配对码已过期"));
    }
    let mut tx = st.pool.begin().await?;
    let row =
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM users WHERE id = $1 AND disabled_at IS NULL")
            .bind(uid)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| AppError::unauthorized("配对账号不存在"))?;
    let install_id = req.install_id.unwrap_or_else(Uuid::new_v4);
    let host_id = sqlx::query_scalar::<_, Uuid>(
        "SELECT h.id FROM acp_hosts h JOIN acp_host_grants g ON g.host_id = h.id
          WHERE h.install_id = $1 AND g.user_id = $2 AND g.role = 'owner' LIMIT 1",
    )
    .bind(install_id)
    .bind(row)
    .fetch_optional(&mut *tx)
    .await?;
    let host_id = if let Some(host_id) = host_id {
        sqlx::query("UPDATE acp_hosts SET name=$2, os=COALESCE(NULLIF($3,''),os), roots_json=COALESCE($4,roots_json), user_id=$5 WHERE id=$1")
            .bind(host_id).bind(host_label(req.host_name.as_deref())).bind(req.os.as_deref().unwrap_or(""))
            .bind(req.roots.clone().unwrap_or_else(|| json!([]))).bind(row).execute(&mut *tx).await?;
        host_id
    } else {
        let host_id = sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO acp_hosts(user_id,install_id,name,os,roots_json) VALUES($1,$2,$3,$4,$5) RETURNING id",
        ).bind(row).bind(install_id).bind(host_label(req.host_name.as_deref())).bind(req.os.unwrap_or_default()).bind(req.roots.unwrap_or_else(|| json!([]))).fetch_one(&mut *tx).await?;
        sqlx::query("INSERT INTO acp_host_grants(host_id,user_id,role) VALUES($1,$2,'owner') ON CONFLICT DO NOTHING")
            .bind(host_id).bind(row).execute(&mut *tx).await?;
        host_id
    };
    let bundle = auth::issue_host_credential(
        &mut tx,
        &st.cfg,
        host_id,
        Some(row),
        &host_label(req.host_name.as_deref()),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!({
        "host_id": bundle.host_id,
        "install_id": install_id,
        "host_token": bundle.host_token,
        "access_token": bundle.access_token,
        "access_expires_in": bundle.access_expires_in,
        "refresh_token": bundle.host_token,
    })))
}

#[derive(Deserialize)]
struct PairLocalReq {
    install_id: Uuid,
    #[serde(default)]
    host_name: Option<String>,
    #[serde(default)]
    os: Option<String>,
    #[serde(default)]
    roots: Option<Value>,
}

async fn pair_local(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<PairLocalReq>,
) -> AppResult<Json<auth::HostTokenBundle>> {
    let uid = uid_of(&headers, &st).await?;
    let mut tx = st.pool.begin().await?;
    let host_id = sqlx::query_scalar::<_, Uuid>(
        "SELECT h.id FROM acp_hosts h JOIN acp_host_grants g ON g.host_id=h.id AND g.user_id=$2 AND g.role='owner' WHERE h.install_id=$1 LIMIT 1",
    ).bind(req.install_id).bind(uid).fetch_optional(&mut *tx).await?;
    let host_id = if let Some(host_id) = host_id {
        sqlx::query("UPDATE acp_hosts SET name=COALESCE(NULLIF($2,''),name), os=COALESCE(NULLIF($3,''),os), roots_json=COALESCE($4,roots_json), user_id=$5 WHERE id=$1")
            .bind(host_id).bind(host_label(req.host_name.as_deref())).bind(req.os.as_deref().unwrap_or(""))
            .bind(req.roots.clone().unwrap_or_else(|| json!([]))).bind(uid).execute(&mut *tx).await?;
        host_id
    } else {
        let host_id = sqlx::query_scalar::<_, Uuid>("INSERT INTO acp_hosts(user_id,install_id,name,os,roots_json) VALUES($1,$2,$3,$4,$5) RETURNING id")
            .bind(uid).bind(req.install_id).bind(host_label(req.host_name.as_deref())).bind(req.os.unwrap_or_default()).bind(req.roots.unwrap_or_else(|| json!([]))).fetch_one(&mut *tx).await?;
        sqlx::query("INSERT INTO acp_host_grants(host_id,user_id,role) VALUES($1,$2,'owner')")
            .bind(host_id)
            .bind(uid)
            .execute(&mut *tx)
            .await?;
        host_id
    };
    let bundle =
        auth::issue_host_credential(&mut tx, &st.cfg, host_id, Some(uid), "pair-local").await?;
    tx.commit().await?;
    Ok(Json(bundle))
}

async fn host_token_access(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    let ctx = auth::require_host_auth(&st, &headers).await?;
    let (access_token, access_expires_in) =
        auth::mint_host_access(ctx.host_id, ctx.token_id, &st.cfg.jwt_secret)?;
    Ok(Json(
        json!({"host_id":ctx.host_id,"access_token":access_token,"access_expires_in":access_expires_in}),
    ))
}

async fn host_ws_ticket(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    let ctx = auth::require_host_auth(&st, &headers).await?;
    Ok(Json(
        json!({"ticket":st.issue_host_ticket(ctx.host_id,ctx.token_id),"expires_in":30,"host_id":ctx.host_id}),
    ))
}

async fn rotate_host_token(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    let uid = uid_of(&headers, &st).await?;
    authz::require_host_role(&st.pool, uid, host_id, HostRole::Owner).await?;
    let mut tx = st.pool.begin().await?;
    sqlx::query(
        "UPDATE acp_host_tokens SET revoked_at=now() WHERE host_id=$1 AND revoked_at IS NULL",
    )
    .bind(host_id)
    .execute(&mut *tx)
    .await?;
    let cleared_owners: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE harness_tokens SET host_id = NULL, host_bound_at = NULL
          WHERE host_id = $1
         RETURNING user_id",
    )
    .bind(host_id)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM agent_host_snapshots WHERE host_id = $1")
        .bind(host_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE agent_events
            SET deferred_reminder_state = 'resolved'
          WHERE host_id = $1 AND deferred_reminder_state = 'pending'",
    )
    .bind(host_id)
    .execute(&mut *tx)
    .await?;
    let grant_owners: Vec<Uuid> =
        sqlx::query_scalar("SELECT user_id FROM acp_host_grants WHERE host_id = $1")
            .bind(host_id)
            .fetch_all(&mut *tx)
            .await?;
    let bundle =
        auth::issue_host_credential(&mut tx, &st.cfg, host_id, Some(uid), "rotated").await?;
    tx.commit().await?;
    let mut affected_owners: Vec<Uuid> = grant_owners;
    affected_owners.extend(cleared_owners);
    affected_owners.sort_unstable();
    affected_owners.dedup();
    if !affected_owners.is_empty() {
        crate::api::notify(&st, &affected_owners, "personal_agent");
    }
    st.kick_acp_hosts_for_host(host_id, "token_rotated", |c| c.token_id.is_some());
    crate::supervisor::relay::push_host_grants_sync(&st, host_id, true).await;
    Ok(Json(
        json!({"host_id":bundle.host_id,"host_token":bundle.host_token,"access_token":bundle.access_token,"access_expires_in":bundle.access_expires_in}),
    ))
}

#[derive(Debug, Serialize)]
struct HostGrantView {
    host_id: Uuid,
    user: UserPublic,
    role: String,
    created_at: chrono::DateTime<chrono::Utc>,
}

async fn query_host_grants_with<'e, E>(exec: E, host_id: Uuid) -> AppResult<Vec<HostGrantView>>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let rows = sqlx::query("SELECT g.host_id,g.role,g.created_at,u.id,u.username,u.display_name,u.role AS user_role,u.last_seen_at,u.avatar_version,u.avatar_path IS NOT NULL AS has_avatar,(u.account_kind <> 'human' OR u.bot_owner_id IS NOT NULL) AS is_bot,u.account_kind FROM acp_host_grants g JOIN users u ON u.id=g.user_id WHERE g.host_id=$1 ORDER BY CASE g.role WHEN 'owner' THEN 3 WHEN 'operator' THEN 2 ELSE 1 END DESC,g.created_at ASC")
        .bind(host_id).fetch_all(exec).await?;
    Ok(rows
        .into_iter()
        .map(|r| HostGrantView {
            host_id: r.get("host_id"),
            role: r.get("role"),
            created_at: r.get("created_at"),
            user: UserPublic {
                id: r.get("id"),
                username: r.get("username"),
                display_name: r.get("display_name"),
                role: r.get("user_role"),
                last_seen_at: r.get("last_seen_at"),
                avatar_version: r.get("avatar_version"),
                has_avatar: r.get("has_avatar"),
                is_bot: r.get("is_bot"),
                account_kind: r.get("account_kind"),
            },
        })
        .collect())
}

fn grant_version_headers(version: Option<i64>) -> HeaderMap {
    let mut resp_headers = HeaderMap::new();
    if let Some(v) = version {
        if let Ok(val) = HeaderValue::from_str(&v.to_string()) {
            resp_headers.insert(HeaderName::from_static("x-grant-version"), val);
        }
    }
    resp_headers
}

async fn list_host_grants(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
) -> AppResult<impl IntoResponse> {
    let uid = uid_of(&headers, &st).await?;
    authz::require_host_role(&st.pool, uid, host_id, HostRole::Viewer).await?;
    let mut tx = st.pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let version: Option<i64> =
        sqlx::query_scalar("SELECT grant_version FROM acp_hosts WHERE id = $1")
            .bind(host_id)
            .fetch_optional(&mut *tx)
            .await?;
    let grants = query_host_grants_with(&mut *tx, host_id).await?;
    tx.commit().await?;
    Ok((grant_version_headers(version), Json(grants)))
}

#[derive(Deserialize)]
struct GrantReq {
    role: String,
}
async fn upsert_host_grant(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((host_id, user_id)): Path<(Uuid, Uuid)>,
    Json(req): Json<GrantReq>,
) -> AppResult<impl IntoResponse> {
    let uid = uid_of(&headers, &st).await?;
    authz::require_host_role(&st.pool, uid, host_id, HostRole::Owner).await?;
    let role =
        HostRole::from_str(req.role.trim()).ok_or_else(|| AppError::bad_request("invalid role"))?;
    let mut tx = st.pool.begin().await?;
    let version = authz::set_grant_tx(&mut tx, host_id, user_id, role).await?;
    if role < HostRole::Operator {
        sqlx::query(
            "UPDATE harness_tokens SET host_id = NULL, host_bound_at = NULL
              WHERE user_id = $1 AND host_id = $2",
        )
        .bind(user_id)
        .bind(host_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM agent_host_snapshots WHERE host_id = $1 AND user_id = $2")
            .bind(host_id)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE agent_events
                SET deferred_reminder_state = 'resolved'
              WHERE owner_id = $1 AND host_id = $2 AND deferred_reminder_state = 'pending'",
        )
        .bind(user_id)
        .bind(host_id)
        .execute(&mut *tx)
        .await?;
    }
    let grants = query_host_grants_with(&mut *tx, host_id).await?;
    tx.commit().await?;
    if role < HostRole::Operator {
        crate::api::notify(&st, &[user_id], "personal_agent");
    }
    let payload = serde_json::to_value(&grants).unwrap_or_else(|_| json!([]));
    authz::broadcast_host_acp(
        &st,
        host_id,
        HostRole::Viewer,
        "host_grants_updated",
        json!({"host_id":host_id,"grants":payload,"version":version}),
    );
    let target = grants
        .into_iter()
        .find(|g| g.user.id == user_id)
        .ok_or_else(|| AppError::not_found("user not found"))?;
    crate::supervisor::relay::push_host_grants_sync(&st, host_id, true).await;
    Ok((grant_version_headers(Some(version)), Json(target)))
}
async fn delete_host_grant(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((host_id, user_id)): Path<(Uuid, Uuid)>,
) -> AppResult<impl IntoResponse> {
    let uid = uid_of(&headers, &st).await?;
    authz::require_host_role(&st.pool, uid, host_id, HostRole::Owner).await?;
    let mut tx = st.pool.begin().await?;
    let version = authz::remove_grant_tx(&mut tx, host_id, user_id).await?;
    sqlx::query(
        "UPDATE harness_tokens SET host_id = NULL, host_bound_at = NULL
          WHERE user_id = $1 AND host_id = $2",
    )
    .bind(user_id)
    .bind(host_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM agent_host_snapshots WHERE host_id = $1 AND user_id = $2")
        .bind(host_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE agent_events
            SET deferred_reminder_state = 'resolved'
          WHERE owner_id = $1 AND host_id = $2 AND deferred_reminder_state = 'pending'",
    )
    .bind(user_id)
    .bind(host_id)
    .execute(&mut *tx)
    .await?;
    let grants = query_host_grants_with(&mut *tx, host_id).await?;
    tx.commit().await?;
    crate::api::notify(&st, &[user_id], "personal_agent");
    let payload = serde_json::to_value(&grants).unwrap_or_else(|_| json!([]));
    st.send_to_user(
        user_id,
        &json!({
            "type": "acp_event",
            "event": "host_deleted",
            "data": { "host_id": host_id, "grant_version": version }
        })
        .to_string(),
    );
    authz::broadcast_host_acp(
        &st,
        host_id,
        HostRole::Viewer,
        "host_grants_updated",
        json!({"host_id":host_id,"grants":payload,"version":version}),
    );
    crate::supervisor::relay::push_host_grants_sync(&st, host_id, true).await;
    Ok((grant_version_headers(Some(version)), StatusCode::NO_CONTENT))
}

fn cancel_sessions_on_hosts(st: &SharedState, _uid: Uuid, sessions: &[(Uuid, Uuid)]) {
    for &(sess_id, host_id) in sessions {
        if let Some(conn) = st.acp_hosts.get(&host_id) {
            let _ = conn.tx.try_send(ConnMsg::Frame(
                json!({ "type": "prompt_cancel", "session_id": sess_id }).to_string(),
            ));
        }
    }
}

async fn delete_host(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
) -> AppResult<StatusCode> {
    let uid = uid_of(&headers, &st).await?;
    authz::require_host_role(&st.pool, uid, host_id, HostRole::Owner).await?;
    let _lifecycle = st.lock_acp_host(host_id).await;
    let mut tx = st.pool.begin().await?;
    let running_sessions: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT s.id, w.acp_host_id
           FROM acp_sessions s
           JOIN acp_workspaces w ON w.id = s.acp_workspace_id
          WHERE w.acp_host_id = $1 AND s.user_id = $2 AND s.running = true",
    )
    .bind(host_id)
    .bind(uid)
    .fetch_all(&mut *tx)
    .await?;

    let att_paths: Vec<String> = sqlx::query_scalar(
        "SELECT att.storage_path
           FROM acp_attachments att
           JOIN acp_sessions s ON s.id = att.acp_session_id
           JOIN acp_workspaces w ON w.id = s.acp_workspace_id
          WHERE w.acp_host_id = $1 AND att.user_id = $2",
    )
    .bind(host_id)
    .bind(uid)
    .fetch_all(&mut *tx)
    .await?;

    let grant_owners: Vec<Uuid> =
        sqlx::query_scalar("SELECT user_id FROM acp_host_grants WHERE host_id = $1")
            .bind(host_id)
            .fetch_all(&mut *tx)
            .await?;

    let unbound_owners: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE harness_tokens SET host_id = NULL, host_bound_at = NULL
          WHERE host_id = $1
         RETURNING user_id",
    )
    .bind(host_id)
    .fetch_all(&mut *tx)
    .await?;

    sqlx::query("DELETE FROM agent_host_snapshots WHERE host_id = $1")
        .bind(host_id)
        .execute(&mut *tx)
        .await?;

    sqlx::query(
        "UPDATE agent_events
            SET deferred_reminder_state = 'resolved'
          WHERE host_id = $1 AND deferred_reminder_state = 'pending'",
    )
    .bind(host_id)
    .execute(&mut *tx)
    .await?;

    let deleted_grant_version: Option<i64> =
        sqlx::query_scalar("DELETE FROM acp_hosts WHERE id = $1 RETURNING grant_version")
            .bind(host_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(deleted_grant_version) = deleted_grant_version else {
        return Err(AppError::not_found("host not found"));
    };
    tx.commit().await?;

    let mut affected_owners: Vec<Uuid> = grant_owners;
    affected_owners.extend(unbound_owners);
    affected_owners.sort_unstable();
    affected_owners.dedup();
    if !affected_owners.is_empty() {
        crate::api::notify(&st, &affected_owners, "personal_agent");
    }

    cancel_sessions_on_hosts(&st, uid, &running_sessions);
    if let Some((_, conn)) = st.acp_hosts.remove(&host_id) {
        conn.push_control(ConnMsg::Shutdown(
            json!({ "type": "force_logout", "reason": "host_removed" }).to_string(),
        ));
    }
    st.fail_acp_host_rpcs(host_id);
    delete_acp_attachment_files(&st.cfg.files_dir, &att_paths).await;
    broadcast_acp(
        &st,
        uid,
        "host_deleted",
        json!({ "host_id": host_id, "grant_version": deleted_grant_version }),
    );
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct DirQuery {
    path: Option<String>,
}

async fn list_host_dirs(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
    Query(q): Query<DirQuery>,
) -> AppResult<Json<Value>> {
    let uid = uid_of(&headers, &st).await?;
    authz::require_host_role(&st.pool, uid, host_id, HostRole::Viewer).await?;
    let data = call_host_rpc(
        &st,
        uid,
        host_id,
        "list_dir",
        json!({ "path": q.path.unwrap_or_default() }),
    )
    .await?;
    Ok(Json(data))
}

#[derive(Deserialize)]
struct HostFileQuery {
    path: String,
    #[serde(default)]
    cwd: Option<String>,
}

async fn read_host_file(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
    Query(q): Query<HostFileQuery>,
) -> AppResult<Json<Value>> {
    let uid = uid_of(&headers, &st).await?;
    authz::require_host_role(&st.pool, uid, host_id, HostRole::Viewer).await?;
    let path = q.path.trim();
    if path.is_empty() || path.len() > 2048 {
        return Err(AppError::bad_request("invalid file path"));
    }
    let cwd = q
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty() && c.len() <= 1024);
    let data = call_host_rpc(
        &st,
        uid,
        host_id,
        "read_file",
        json!({ "path": path, "cwd": cwd }),
    )
    .await?;
    Ok(Json(data))
}

#[derive(Deserialize)]
struct CreateAgentReq {
    host_id: Uuid,
    #[serde(default = "default_custom_preset")]
    preset: String,
    name: String,
    #[serde(default)]
    adapter: Option<String>,
    cmd: String,
    #[serde(default)]
    env: Option<Value>,
    #[serde(default)]
    local_probed: bool,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    default_model: Option<String>,
    #[serde(default)]
    model_options: Option<Vec<String>>,
}

fn default_custom_preset() -> String {
    "custom".to_string()
}

async fn probe_and_resolve_agent(
    st: &SharedState,
    uid: Uuid,
    host_id: Uuid,
    preset: &str,
    cmd: &str,
    env: &Value,
    cur_default: &str,
) -> (&'static str, bool, Option<(String, Vec<String>)>) {
    if !st.acp_hosts.contains_key(&host_id) {
        return ("standby", false, None);
    }
    let rpc_res = call_host_rpc(
        st,
        uid,
        host_id,
        "probe_agent",
        json!({ "cmd": cmd, "preset": preset, "env": env }),
    )
    .await;
    match rpc_res {
        Ok(res) if res["ok"].as_bool() == Some(true) => {
            let probed_default = res["default_model"].as_str();
            let probed_opts: Vec<String> =
                serde_json::from_value(res["model_options"].clone()).unwrap_or_default();
            let resolved = resolve_probed_models(cur_default, probed_default, &probed_opts);
            ("online", false, resolved)
        }
        Ok(res) if res["installable"].as_bool() == Some(true) => ("installing", true, None),
        _ => ("standby", false, None),
    }
}

fn trigger_ensure_agent(
    st: &SharedState,
    uid: Uuid,
    host_id: Uuid,
    agent_id: Uuid,
    preset: &str,
    cmd: &str,
    env: &Value,
) {
    if let Some(conn) = st.acp_hosts.get(&host_id) {
        let _ = uid;
        let _ = conn.tx.try_send(ConnMsg::Frame(
            json!({
                "type": "ensure_agent",
                "agent_id": agent_id,
                "preset": preset,
                "cmd": cmd,
                "env": env,
            })
            .to_string(),
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn trigger_probe_agent_models(
    st: &SharedState,
    uid: Uuid,
    host_id: Uuid,
    agent_id: Uuid,
    session_id: Option<Uuid>,
    cwd: Option<&str>,
    preset: &str,
    cmd: &str,
    env: &Value,
) {
    if let Some(conn) = st.acp_hosts.get(&host_id) {
        let _ = uid;
        let _ = conn.tx.try_send(ConnMsg::Frame(
            json!({
                "type": "probe_agent_models",
                "agent_id": agent_id,
                "session_id": session_id,
                "cwd": cwd,
                "preset": preset,
                "cmd": cmd,
                "env": env,
            })
            .to_string(),
        ));
    }
}

async fn create_agent(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<CreateAgentReq>,
) -> AppResult<Json<super::AcpAgentView>> {
    let uid = uid_of(&headers, &st).await?;
    authz::require_host_role(&st.pool, uid, req.host_id, HostRole::Owner).await?;
    let owns =
        sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM acp_hosts WHERE id = $1)")
            .bind(req.host_id)
            .fetch_one(&st.pool)
            .await?;
    if !owns {
        return Err(AppError::not_found("host not found"));
    }
    let name: String = req.name.trim().chars().take(80).collect();
    let cmd: String = req.cmd.trim().chars().take(500).collect();
    if name.is_empty() || cmd.is_empty() {
        return Err(AppError::bad_request("name and cmd are required"));
    }
    let preset = req.preset.trim();
    let defaults = preset_defaults(preset);
    let adapter = req
        .adapter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(defaults.adapter);
    let env_json = match req.env {
        Some(v) if v.is_object() => v,
        _ => json!({}),
    };

    let (status, should_ensure, probed_models) = if req.local_probed {
        let st_norm = match req.status.as_deref() {
            Some("online") => "online",
            Some("installing") => "installing",
            _ => "standby",
        };
        let resolved = req.model_options.as_deref().and_then(|opts| {
            resolve_probed_models(defaults.default_model, req.default_model.as_deref(), opts)
        });
        (st_norm, false, resolved)
    } else {
        probe_and_resolve_agent(
            &st,
            uid,
            req.host_id,
            preset,
            &cmd,
            &env_json,
            defaults.default_model,
        )
        .await
    };
    let has_probed_models = probed_models.is_some();
    let (init_default_model, init_model_options) = probed_models
        .unwrap_or_else(|| (defaults.default_model.to_string(), defaults.model_options));

    let row = sqlx::query(
        "INSERT INTO acp_agents
             (user_id, acp_host_id, preset, name, adapter, cmd, env_json, short_tag, badge_bg,
              default_model, model_options, permission_override, capabilities, status)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 'inherit', $12, $13)
         RETURNING id, acp_host_id, preset, name, adapter, cmd, env_json, short_tag, badge_bg,
                   default_model, model_options, permission_override, capabilities, status,
                   created_at, updated_at",
    )
    .bind(uid)
    .bind(req.host_id)
    .bind(preset)
    .bind(&name)
    .bind(adapter)
    .bind(&cmd)
    .bind(&env_json)
    .bind(defaults.short_tag)
    .bind(defaults.badge_bg)
    .bind(&init_default_model)
    .bind(json!(init_model_options))
    .bind(json!(defaults.capabilities))
    .bind(status)
    .fetch_one(&st.pool)
    .await?;

    let view = agent_from_row(&row);
    broadcast_acp(&st, uid, "agent_upserted", json!({ "agent": view }));
    if !req.local_probed {
        if should_ensure {
            trigger_ensure_agent(&st, uid, req.host_id, view.id, preset, &cmd, &env_json);
        } else if status == "online" && !has_probed_models {
            trigger_probe_agent_models(
                &st,
                uid,
                req.host_id,
                view.id,
                None,
                None,
                preset,
                &cmd,
                &env_json,
            );
        }
    }
    Ok(Json(view))
}

#[derive(Deserialize)]
struct UpdateAgentReq {
    name: Option<String>,
    cmd: Option<String>,
    env: Option<Value>,
    default_model: Option<String>,
    model_options: Option<Vec<String>>,
    permission_override: Option<String>,
}

async fn update_agent(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(agent_id): Path<Uuid>,
    Json(req): Json<UpdateAgentReq>,
) -> AppResult<Json<super::AcpAgentView>> {
    let uid = uid_of(&headers, &st).await?;
    let _ = authz::require_agent_role(&st.pool, uid, agent_id, HostRole::Owner).await?;
    let cur = load_agent_raw(&st.pool, uid, agent_id).await?;

    let name = match req.name {
        Some(n) => {
            let trimmed: String = n.trim().chars().take(80).collect();
            if trimmed.is_empty() {
                return Err(AppError::bad_request("agent name cannot be empty"));
            }
            trimmed
        }
        None => cur.name,
    };
    let (cmd, cmd_changed) = match req.cmd {
        Some(c) => {
            let trimmed: String = c.trim().chars().take(500).collect();
            if trimmed.is_empty() {
                return Err(AppError::bad_request("agent cmd cannot be empty"));
            }
            let changed = trimmed != cur.cmd;
            (trimmed, changed)
        }
        None => (cur.cmd, false),
    };
    let (next_env, env_changed) = match req.env {
        Some(Value::Object(map)) => {
            let mut merged = serde_json::Map::new();
            let prev_obj = cur.env.as_object();
            for (k, v) in map {
                let s = v.as_str().unwrap_or("");
                if s == "••••••••" {
                    if let Some(prev_val) = prev_obj.and_then(|p| p.get(&k)) {
                        merged.insert(k, prev_val.clone());
                    }
                } else if !s.is_empty() {
                    merged.insert(k, Value::String(s.to_string()));
                }
            }
            let val = Value::Object(merged);
            let changed = val != cur.env;
            (val, changed)
        }
        _ => (cur.env, false),
    };
    let mut model_options = match req.model_options {
        Some(opts) => {
            let cleaned = sanitize_model_list(&opts);
            if cleaned.is_empty() {
                return Err(AppError::bad_request("model_options cannot be empty"));
            }
            cleaned
        }
        None => cur.model_options,
    };
    let mut default_model = match req.default_model {
        Some(m) => {
            let trimmed: String = m.trim().chars().take(120).collect();
            if !trimmed.is_empty() && !model_options.contains(&trimmed) {
                model_options.push(trimmed.clone());
            }
            trimmed
        }
        None => {
            if !model_options.is_empty() && !model_options.contains(&cur.default_model) {
                model_options[0].clone()
            } else {
                cur.default_model
            }
        }
    };
    let permission_override = match req.permission_override {
        Some(p) => {
            let trimmed = p.trim().to_string();
            if !matches!(
                trimmed.as_str(),
                "inherit" | "ask" | "auto_read" | "allow_all"
            ) {
                return Err(AppError::bad_request("invalid permission_override"));
            }
            trimmed
        }
        None => cur.permission_override,
    };

    let (next_status, should_ensure, has_probed_models) = if cmd_changed {
        let (st_str, ens, probed) = probe_and_resolve_agent(
            &st,
            uid,
            cur.host_id,
            &cur.preset,
            &cmd,
            &next_env,
            &default_model,
        )
        .await;
        let has_probed = probed.is_some();
        if let Some((pd, popts)) = probed {
            default_model = pd;
            model_options = popts;
        }
        (st_str.to_string(), ens, has_probed)
    } else {
        (cur.status.clone(), false, false)
    };

    let row = sqlx::query(
        "UPDATE acp_agents
            SET name = $2, cmd = $3, env_json = $4, default_model = $5, model_options = $6,
                permission_override = $7, status = $8, updated_at = now()
          WHERE id = $1 AND user_id = $9
          RETURNING id, acp_host_id, preset, name, adapter, cmd, env_json, short_tag, badge_bg,
                    default_model, model_options, permission_override, capabilities, status,
                    created_at, updated_at",
    )
    .bind(agent_id)
    .bind(&name)
    .bind(&cmd)
    .bind(&next_env)
    .bind(&default_model)
    .bind(json!(model_options))
    .bind(&permission_override)
    .bind(&next_status)
    .bind(uid)
    .fetch_one(&st.pool)
    .await?;

    let view = agent_from_row(&row);
    broadcast_acp(&st, uid, "agent_upserted", json!({ "agent": view }));
    if should_ensure {
        trigger_ensure_agent(
            &st,
            uid,
            cur.host_id,
            agent_id,
            &cur.preset,
            &cmd,
            &next_env,
        );
    } else if (cmd_changed || env_changed) && next_status == "online" && !has_probed_models {
        trigger_probe_agent_models(
            &st,
            uid,
            cur.host_id,
            agent_id,
            None,
            None,
            &cur.preset,
            &cmd,
            &next_env,
        );
    }
    Ok(Json(view))
}

#[derive(Default, Deserialize)]
struct ProbeAgentModelsReq {
    #[serde(default)]
    session_id: Option<Uuid>,
    #[serde(default)]
    wait: bool,
}

async fn probe_agent_models(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(agent_id): Path<Uuid>,
    body: Option<Json<ProbeAgentModelsReq>>,
) -> AppResult<Json<super::AcpAgentView>> {
    let uid = uid_of(&headers, &st).await?;
    let _ = authz::require_agent_role(&st.pool, uid, agent_id, HostRole::Owner).await?;
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let ag = load_agent_raw(&st.pool, uid, agent_id).await?;

    let cwd: Option<String> = if let Some(sid) = req.session_id {
        sqlx::query_scalar(
            "SELECT w.cwd
               FROM acp_sessions s
               JOIN acp_workspaces w ON w.id = s.acp_workspace_id
              WHERE s.id = $1 AND s.acp_agent_id = $3",
        )
        .bind(sid)
        .bind(uid)
        .bind(agent_id)
        .fetch_optional(&st.pool)
        .await?
    } else {
        sqlx::query_scalar(
            "SELECT cwd FROM acp_workspaces
              WHERE user_id = $1 AND acp_host_id = $2
              ORDER BY updated_at DESC LIMIT 1",
        )
        .bind(uid)
        .bind(ag.host_id)
        .fetch_optional(&st.pool)
        .await?
    };

    if req.wait {
        let res = call_host_rpc(
            &st,
            uid,
            ag.host_id,
            "probe_agent_models",
            json!({
                "preset": ag.preset,
                "cmd": ag.cmd,
                "env": ag.env,
                "cwd": cwd,
            }),
        )
        .await?;
        let probed_default = res["default_model"].as_str();
        let probed_options: Vec<String> =
            serde_json::from_value(res["model_options"].clone()).unwrap_or_default();
        let updated = apply_agent_probed_models(
            &st,
            uid,
            agent_id,
            Some(ag.host_id),
            req.session_id,
            probed_default,
            &probed_options,
        )
        .await?;
        Ok(Json(updated))
    } else {
        trigger_probe_agent_models(
            &st,
            uid,
            ag.host_id,
            agent_id,
            req.session_id,
            cwd.as_deref(),
            &ag.preset,
            &ag.cmd,
            &ag.env,
        );
        let mut masked = ag;
        masked.env = super::mask_env_secrets(masked.env);
        Ok(Json(masked))
    }
}

async fn delete_agent(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(agent_id): Path<Uuid>,
) -> AppResult<StatusCode> {
    let uid = uid_of(&headers, &st).await?;
    let _ = authz::require_agent_role(&st.pool, uid, agent_id, HostRole::Owner).await?;
    let running_sessions: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT s.id, w.acp_host_id
           FROM acp_sessions s
           JOIN acp_workspaces w ON w.id = s.acp_workspace_id
          WHERE s.acp_agent_id = $1 AND s.running = true",
    )
    .bind(agent_id)
    .fetch_all(&st.pool)
    .await?;

    let att_paths: Vec<String> = sqlx::query_scalar(
        "SELECT att.storage_path
           FROM acp_attachments att
           JOIN acp_sessions s ON s.id = att.acp_session_id
          WHERE s.acp_agent_id = $1",
    )
    .bind(agent_id)
    .fetch_all(&st.pool)
    .await?;

    let affected = sqlx::query("DELETE FROM acp_agents WHERE id = $1")
        .bind(agent_id)
        .execute(&st.pool)
        .await?
        .rows_affected();
    if affected == 0 {
        return Err(AppError::not_found("agent not found"));
    }
    cancel_sessions_on_hosts(&st, uid, &running_sessions);
    delete_acp_attachment_files(&st.cfg.files_dir, &att_paths).await;
    broadcast_acp(&st, uid, "agent_deleted", json!({ "agent_id": agent_id }));
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct CreateWorkspaceReq {
    host_id: Uuid,
    cwd: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    local_probed: bool,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    branches: Option<Vec<String>>,
}

async fn create_workspace(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<CreateWorkspaceReq>,
) -> AppResult<Json<super::AcpWorkspaceView>> {
    let uid = uid_of(&headers, &st).await?;
    authz::require_host_role(&st.pool, uid, req.host_id, HostRole::Operator).await?;
    let owns =
        sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM acp_hosts WHERE id = $1)")
            .bind(req.host_id)
            .fetch_one(&st.pool)
            .await?;
    if !owns {
        return Err(AppError::not_found("host not found"));
    }
    let mut cwd = req.cwd.trim().to_string();
    if cwd.is_empty() || cwd.len() > 500 {
        return Err(AppError::bad_request("invalid cwd path"));
    }

    let mut branch = req.branch.unwrap_or_default();
    let mut branches: Vec<String> = req.branches.unwrap_or_default();
    if !req.local_probed && st.acp_hosts.contains_key(&req.host_id) {
        let probed = call_host_rpc(
            &st,
            uid,
            req.host_id,
            "probe_workspace",
            json!({ "cwd": cwd }),
        )
        .await?;
        if let Some(canon) = probed["cwd"].as_str().filter(|s| !s.is_empty()) {
            cwd = canon.to_string();
        }
        if let Some(b) = probed["branch"].as_str() {
            branch = b.to_string();
        }
        if let Ok(bs) = serde_json::from_value::<Vec<String>>(probed["branches"].clone()) {
            branches = bs;
        }
    }

    let name = derive_workspace_name(&cwd, req.name.as_deref());
    let ws_id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO acp_workspaces (user_id, acp_host_id, cwd, name, branch, branches)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (acp_host_id, cwd)
         DO UPDATE SET
             name = CASE WHEN $7 THEN EXCLUDED.name ELSE acp_workspaces.name END,
             branch = CASE WHEN EXCLUDED.branch <> '' THEN EXCLUDED.branch ELSE acp_workspaces.branch END,
             branches = CASE WHEN jsonb_array_length(EXCLUDED.branches) > 0 THEN EXCLUDED.branches ELSE acp_workspaces.branches END,
             updated_at = now()
         RETURNING id",
    )
    .bind(uid)
    .bind(req.host_id)
    .bind(&cwd)
    .bind(&name)
    .bind(&branch)
    .bind(json!(branches))
    .bind(req.name.as_deref().is_some_and(|s| !s.trim().is_empty()))
    .fetch_one(&st.pool)
    .await?;

    let view = load_workspace(&st.pool, uid, ws_id).await?;
    broadcast_acp(&st, uid, "workspace_upserted", json!({ "workspace": view }));
    Ok(Json(view))
}

async fn delete_workspace(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(ws_id): Path<Uuid>,
) -> AppResult<StatusCode> {
    let uid = uid_of(&headers, &st).await?;
    let _ = authz::require_workspace_role(&st.pool, uid, ws_id, HostRole::Operator).await?;
    let running_sessions: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT s.id, w.acp_host_id
           FROM acp_sessions s
           JOIN acp_workspaces w ON w.id = s.acp_workspace_id
          WHERE w.id = $1 AND s.running = true",
    )
    .bind(ws_id)
    .fetch_all(&st.pool)
    .await?;

    let att_paths: Vec<String> = sqlx::query_scalar(
        "SELECT att.storage_path
           FROM acp_attachments att
           JOIN acp_sessions s ON s.id = att.acp_session_id
          WHERE s.acp_workspace_id = $1",
    )
    .bind(ws_id)
    .fetch_all(&st.pool)
    .await?;

    let affected = sqlx::query("DELETE FROM acp_workspaces WHERE id = $1")
        .bind(ws_id)
        .execute(&st.pool)
        .await?
        .rows_affected();
    if affected == 0 {
        return Err(AppError::not_found("workspace not found"));
    }
    cancel_sessions_on_hosts(&st, uid, &running_sessions);
    delete_acp_attachment_files(&st.cfg.files_dir, &att_paths).await;
    broadcast_acp(
        &st,
        uid,
        "workspace_deleted",
        json!({ "workspace_id": ws_id }),
    );
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct GitCheckoutReq {
    branch: String,
    #[serde(default)]
    local_probed: bool,
    #[serde(default)]
    branches: Option<Vec<String>>,
}

async fn git_checkout(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(ws_id): Path<Uuid>,
    Json(req): Json<GitCheckoutReq>,
) -> AppResult<Json<super::AcpWorkspaceView>> {
    let uid = uid_of(&headers, &st).await?;
    let _ = authz::require_workspace_role(&st.pool, uid, ws_id, HostRole::Operator).await?;
    let ws = load_workspace(&st.pool, uid, ws_id).await?;
    let branch = req.branch.trim();
    if branch.is_empty() {
        return Err(AppError::bad_request("branch cannot be empty"));
    }

    let (next_branch, next_branches) = if req.local_probed {
        let bs = req
            .branches
            .filter(|b| !b.is_empty())
            .unwrap_or(ws.branches);
        (branch.to_string(), bs)
    } else {
        let data = call_host_rpc(
            &st,
            uid,
            ws.host_id,
            "git_checkout",
            json!({ "cwd": ws.cwd, "branch": branch }),
        )
        .await?;
        let nb = data["branch"].as_str().unwrap_or(branch).to_string();
        let nbs: Vec<String> = serde_json::from_value(data["branches"].clone())
            .ok()
            .filter(|b: &Vec<String>| !b.is_empty())
            .unwrap_or(ws.branches);
        (nb, nbs)
    };

    sqlx::query(
        "UPDATE acp_workspaces SET branch = $2, branches = $3, updated_at = now()
          WHERE id = $1 AND user_id = $4",
    )
    .bind(ws_id)
    .bind(&next_branch)
    .bind(json!(next_branches))
    .bind(uid)
    .execute(&st.pool)
    .await?;

    let updated = load_workspace(&st.pool, uid, ws_id).await?;
    broadcast_acp(
        &st,
        uid,
        "workspace_upserted",
        json!({ "workspace": updated }),
    );
    Ok(Json(updated))
}

#[derive(Deserialize)]
struct CreateSessionReq {
    workspace_id: Uuid,
    agent_id: Uuid,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    skip_model_probe: bool,
}

async fn create_session(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<CreateSessionReq>,
) -> AppResult<Json<super::AcpSessionView>> {
    let uid = uid_of(&headers, &st).await?;
    authz::require_workspace_role(&st.pool, uid, req.workspace_id, HostRole::Operator).await?;
    authz::require_agent_role(&st.pool, uid, req.agent_id, HostRole::Operator).await?;
    let ws = load_workspace(&st.pool, uid, req.workspace_id).await?;
    let ag = load_agent_raw(&st.pool, uid, req.agent_id).await?;
    if ws.host_id != ag.host_id {
        return Err(AppError::bad_request(
            "workspace and agent must belong to the same host",
        ));
    }

    let settings = load_settings(&st.pool, uid).await?;
    let perm = if ag.permission_override != "inherit" {
        ag.permission_override.clone()
    } else {
        settings.default_permission
    };
    let title: String = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(160).collect())
        .unwrap_or_else(|| {
            format!("{} · {}", ag.name, ws.name)
                .chars()
                .take(160)
                .collect()
        });

    let row = sqlx::query(
        "INSERT INTO acp_sessions
             (user_id, acp_workspace_id, acp_agent_id, title, selected_model, thinking_level, permission_policy)
         VALUES ($1, $2, $3, $4, $5, '中', $6)
         RETURNING id, acp_workspace_id, acp_agent_id, title, selected_model, thinking_level,
                   permission_policy, acp_session_key, running, run_id, diffs_json, rpc_logs_json,
                   created_at, updated_at",
    )
    .bind(uid)
    .bind(ws.id)
    .bind(ag.id)
    .bind(&title)
    .bind(&ag.default_model)
    .bind(&perm)
    .fetch_one(&st.pool)
    .await?;

    let view = super::session_from_row(&row, Some(Vec::new()));
    broadcast_acp(&st, uid, "session_upserted", json!({ "session": view }));
    if !req.skip_model_probe {
        trigger_probe_agent_models(
            &st,
            uid,
            ws.host_id,
            ag.id,
            Some(view.id),
            Some(&ws.cwd),
            &ag.preset,
            &ag.cmd,
            &ag.env,
        );
    }
    Ok(Json(view))
}

#[derive(Deserialize)]
struct UpdateSessionReq {
    title: Option<String>,
    selected_model: Option<String>,
    thinking_level: Option<String>,
    permission_policy: Option<String>,
}

async fn update_session(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(sess_id): Path<Uuid>,
    Json(req): Json<UpdateSessionReq>,
) -> AppResult<Json<super::AcpSessionView>> {
    let uid = uid_of(&headers, &st).await?;
    let _ = authz::require_session_role(&st.pool, uid, sess_id, HostRole::Operator).await?;
    let cur = load_session_meta(&st.pool, uid, sess_id).await?;

    let title = match req.title {
        Some(t) => {
            let trimmed: String = t.trim().chars().take(160).collect();
            if trimmed.is_empty() {
                return Err(AppError::bad_request("title cannot be empty"));
            }
            trimmed
        }
        None => cur.title,
    };
    let selected_model = req
        .selected_model
        .map(|s| s.trim().to_string())
        .unwrap_or(cur.selected_model);
    let thinking_level = match req.thinking_level {
        Some(lv) => {
            if !matches!(lv.as_str(), "关" | "低" | "中" | "高") {
                return Err(AppError::bad_request("invalid thinking_level"));
            }
            lv
        }
        None => cur.thinking_level,
    };
    let permission_policy = match req.permission_policy {
        Some(p) => {
            if !matches!(p.as_str(), "ask" | "auto_read" | "allow_all") {
                return Err(AppError::bad_request("invalid permission_policy"));
            }
            p
        }
        None => cur.permission_policy,
    };

    sqlx::query(
        "UPDATE acp_sessions
            SET title = $2, selected_model = $3, thinking_level = $4,
                permission_policy = $5, updated_at = now()
          WHERE id = $1",
    )
    .bind(sess_id)
    .bind(&title)
    .bind(&selected_model)
    .bind(&thinking_level)
    .bind(&permission_policy)
    .execute(&st.pool)
    .await?;

    let updated = load_session_meta(&st.pool, uid, sess_id).await?;
    broadcast_acp(&st, uid, "session_upserted", json!({ "session": updated }));
    Ok(Json(updated))
}

async fn delete_session(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(sess_id): Path<Uuid>,
) -> AppResult<StatusCode> {
    let uid = uid_of(&headers, &st).await?;
    let _ = authz::require_session_role(&st.pool, uid, sess_id, HostRole::Operator).await?;
    let running_sessions: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT s.id, w.acp_host_id
           FROM acp_sessions s
           JOIN acp_workspaces w ON w.id = s.acp_workspace_id
          WHERE s.id = $1 AND s.running = true",
    )
    .bind(sess_id)
    .fetch_all(&st.pool)
    .await?;

    let att_paths: Vec<String> =
        sqlx::query_scalar("SELECT storage_path FROM acp_attachments WHERE acp_session_id = $1")
            .bind(sess_id)
            .fetch_all(&st.pool)
            .await?;

    let affected = sqlx::query("DELETE FROM acp_sessions WHERE id = $1")
        .bind(sess_id)
        .execute(&st.pool)
        .await?
        .rows_affected();
    if affected == 0 {
        return Err(AppError::not_found("session not found"));
    }
    cancel_sessions_on_hosts(&st, uid, &running_sessions);
    delete_acp_attachment_files(&st.cfg.files_dir, &att_paths).await;
    broadcast_acp(
        &st,
        uid,
        "session_deleted",
        json!({ "session_id": sess_id }),
    );
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct SendPromptReq {
    text: String,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    attachment_ids: Vec<Uuid>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    thinking_level: Option<String>,
    #[serde(default)]
    permission_policy: Option<String>,
}

async fn send_prompt(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(sess_id): Path<Uuid>,
    Json(req): Json<SendPromptReq>,
) -> AppResult<Json<super::AcpTurnView>> {
    let uid = uid_of(&headers, &st).await?;
    let _ = authz::require_session_role(&st.pool, uid, sess_id, HostRole::Operator).await?;
    if req.attachment_ids.len() > MAX_PROMPT_ATTACHMENTS {
        return Err(AppError::bad_request(format!(
            "一次最多附带 {MAX_PROMPT_ATTACHMENTS} 个附件"
        )));
    }
    if req.files.len() > MAX_PROMPT_FILE_REFS {
        return Err(AppError::bad_request(format!(
            "一次最多引用 {MAX_PROMPT_FILE_REFS} 个文件路径"
        )));
    }

    let sess = load_session_meta(&st.pool, uid, sess_id).await?;
    let ws = load_workspace(&st.pool, uid, sess.workspace_id).await?;
    let _lifecycle = st.lock_acp_host(ws.host_id).await;
    let sess = load_session_meta(&st.pool, uid, sess_id).await?;
    let ag = load_agent_raw(&st.pool, uid, sess.agent_id).await?;

    let text: String = req.text.trim().chars().take(16_384).collect();
    if text.is_empty() && req.files.is_empty() && req.attachment_ids.is_empty() {
        return Err(AppError::bad_request("prompt cannot be empty"));
    }

    let model: String = req
        .model
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(sess.selected_model)
        .chars()
        .take(120)
        .collect();
    let thinking_level = req
        .thinking_level
        .filter(|lv| matches!(lv.as_str(), "关" | "低" | "中" | "高"))
        .unwrap_or(sess.thinking_level);
    let permission_policy = req
        .permission_policy
        .filter(|p| matches!(p.as_str(), "ask" | "auto_read" | "allow_all"))
        .unwrap_or(sess.permission_policy);

    let host_tx = {
        let Some(conn) = st.acp_hosts.get(&ws.host_id) else {
            return Err(AppError::coded(
                StatusCode::SERVICE_UNAVAILABLE,
                "host_offline",
                "工作目录所在的机器节点当前离线",
            ));
        };
        conn.tx.clone()
    };

    // 在单个事务里原子抢占会话执行权（running: false -> true），关联附件并顺带分配 seq
    let run_id = Uuid::new_v4();
    let mut tx = st.pool.begin().await?;
    let claimed = sqlx::query(
        "UPDATE acp_sessions
            SET running = true,
                run_id = $5,
                selected_model = $2,
                thinking_level = $3,
                permission_policy = $4,
                updated_at = now()
          WHERE id = $1 AND running = false",
    )
    .bind(sess_id)
    .bind(&model)
    .bind(&thinking_level)
    .bind(&permission_policy)
    .bind(run_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if claimed == 0 {
        return Err(AppError::conflict("session is already running"));
    }

    let mut attachments_meta = Vec::new();
    let mut host_attachments = Vec::new();
    let mut total_inline_bytes: usize = 0;
    if !req.attachment_ids.is_empty() {
        let rows = sqlx::query(
            "SELECT id, file_name, mime, size, storage_path
               FROM acp_attachments WHERE user_id = $1 AND id = ANY($2)",
        )
        .bind(uid)
        .bind(&req.attachment_ids)
        .fetch_all(&mut *tx)
        .await?;
        for r in rows {
            let att_id: Uuid = r.get("id");
            let file_name: String = r.get("file_name");
            let mime: String = r.get("mime");
            let size: i64 = r.get("size");
            let stored: String = r.get("storage_path");
            attachments_meta.push(json!({
                "id": att_id,
                "file_name": file_name,
                "mime": mime,
                "size": size,
            }));
            let mut inline_b64: Option<String> = None;
            let sz = size.max(0) as usize;
            if sz <= INLINE_ATTACHMENT_LIMIT
                && total_inline_bytes.saturating_add(sz) <= TOTAL_INLINE_ATTACHMENT_LIMIT
            {
                let p = stored_file_path(&st.cfg.files_dir, &stored);
                if let Ok(bytes) = tokio::fs::read(p).await {
                    if bytes.len() <= INLINE_ATTACHMENT_LIMIT
                        && total_inline_bytes.saturating_add(bytes.len())
                            <= TOTAL_INLINE_ATTACHMENT_LIMIT
                    {
                        total_inline_bytes = total_inline_bytes.saturating_add(bytes.len());
                        inline_b64 = Some(base64_encode(&bytes));
                    }
                }
            }
            host_attachments.push(json!({
                "id": att_id,
                "file_name": file_name,
                "mime": mime,
                "size": size,
                "data_base64": inline_b64,
            }));
        }
        sqlx::query(
            "UPDATE acp_attachments SET acp_session_id = $2
              WHERE user_id = $1 AND id = ANY($3) AND acp_session_id IS NULL",
        )
        .bind(uid)
        .bind(sess_id)
        .bind(&req.attachment_ids)
        .execute(&mut *tx)
        .await?;
    }

    let user_payload = json!({
        "text": text,
        "run_id": run_id,
        "files": req.files,
        "attachments": attachments_meta,
    });
    let turn_row = insert_turn_tx(&mut *tx, sess_id, uid, "user", "done", &user_payload).await?;
    tx.commit().await?;
    let turn_view = turn_from_row(&turn_row);

    broadcast_acp(
        &st,
        uid,
        "turn_upserted",
        json!({ "session_id": sess_id, "turn": turn_view }),
    );
    if let Ok(updated_sess) = load_session_meta(&st.pool, uid, sess_id).await {
        broadcast_acp(
            &st,
            uid,
            "session_upserted",
            json!({ "session": updated_sess }),
        );
    }

    let start_frame = json!({
        "type": "prompt_start",
        "session_id": sess_id,
        "run_id": run_id,
        "acp_session_key": sess.acp_session_key,
        "cwd": ws.cwd,
        "agent": {
            "id": ag.id,
            "preset": ag.preset,
            "name": ag.name,
            "cmd": ag.cmd,
            "env": ag.env,
        },
        "model": model,
        "thinking_level": thinking_level,
        "permission_policy": permission_policy,
        "text": text,
        "files": req.files,
        "attachments": host_attachments,
    })
    .to_string();

    if host_tx.try_send(ConnMsg::Frame(start_frame)).is_err() {
        let _ = sqlx::query(
            "UPDATE acp_sessions SET running = false, run_id = NULL, updated_at = now()
              WHERE id = $1 AND run_id = $2",
        )
        .bind(sess_id)
        .bind(run_id)
        .execute(&st.pool)
        .await;
        if let Ok(updated_sess) = load_session_meta(&st.pool, uid, sess_id).await {
            broadcast_acp(
                &st,
                uid,
                "session_upserted",
                json!({ "session": updated_sess }),
            );
        }
        return Err(AppError::coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "host_offline",
            "无法送达指令到机器节点",
        ));
    }

    Ok(Json(turn_view))
}

#[derive(Deserialize)]
struct CancelPromptQuery {
    run_id: Option<Uuid>,
}

async fn cancel_prompt(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(sess_id): Path<Uuid>,
    Query(query): Query<CancelPromptQuery>,
) -> AppResult<Json<super::AcpSessionView>> {
    let uid = uid_of(&headers, &st).await?;
    let _ = authz::require_session_role(&st.pool, uid, sess_id, HostRole::Operator).await?;
    let sess = load_session_meta(&st.pool, uid, sess_id).await?;
    let ws = load_workspace(&st.pool, uid, sess.workspace_id).await?;
    let _lifecycle = st.lock_acp_host(ws.host_id).await;
    let sess = load_session_meta(&st.pool, uid, sess_id).await?;
    if !sess.running || query.run_id.is_some_and(|id| Some(id) != sess.run_id) {
        return Ok(Json(sess));
    }

    if let Some(conn) = st.acp_hosts.get(&ws.host_id) {
        conn.tx
            .try_send(ConnMsg::Frame(
                json!({
                    "type": "prompt_cancel",
                    "session_id": sess_id,
                    "run_id": sess.run_id,
                })
                .to_string(),
            ))
            .map_err(|_| {
                AppError::coded(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "host_offline",
                    "无法送达停止请求到机器节点",
                )
            })?;
        if !conn.run_ids {
            // An untagged completion is safe only while this remains the sole run.
            // Legacy hosts release the session when they finish or disconnect.
            broadcast_acp(
                &st,
                uid,
                "session_activity",
                json!({ "session_id": sess_id, "phase": "connecting", "detail": "等待宿主停止…" }),
            );
            return Ok(Json(sess));
        }
    }

    let mut tx = st.pool.begin().await?;
    sqlx::query(
        "UPDATE acp_sessions SET running = false, run_id = NULL, updated_at = now() WHERE id = $1",
    )
    .bind(sess_id)
    .execute(&mut *tx)
    .await?;
    let settled_turns = sqlx::query(
        "UPDATE acp_turns
            SET status = CASE role
                    WHEN 'permission' THEN 'rejected'
                    WHEN 'tool_call' THEN 'failed'
                    ELSE 'done'
                END,
                payload = CASE role
                    WHEN 'permission' THEN payload || jsonb_build_object('chosen_option', 'cancelled')
                    WHEN 'tool_call' THEN payload || jsonb_build_object('is_error', true)
                    ELSE payload
                END,
                updated_at = now()
          WHERE acp_session_id = $1 AND (
              (role IN ('agent_text', 'agent_thought') AND status = 'streaming')
              OR (role = 'permission' AND status = 'pending')
              OR (role = 'tool_call' AND status IN ('pending', 'in_progress'))
          )
          RETURNING id, acp_session_id, seq, role, status, payload, created_at, updated_at",
    )
    .bind(sess_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    st.clear_host_seq_for_session(sess_id);
    for r in &settled_turns {
        let tv = turn_from_row(r);
        broadcast_acp(
            &st,
            uid,
            "turn_upserted",
            json!({ "session_id": sess_id, "turn": tv }),
        );
    }

    let updated = load_session_meta(&st.pool, uid, sess_id).await?;
    broadcast_acp(&st, uid, "session_upserted", json!({ "session": updated }));
    broadcast_acp(
        &st,
        uid,
        "session_activity",
        json!({ "session_id": sess_id, "phase": "idle", "detail": "" }),
    );
    Ok(Json(updated))
}

#[derive(Deserialize)]
struct PermissionReplyReq {
    option_id: String,
}

async fn reply_permission(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(turn_id): Path<Uuid>,
    Json(req): Json<PermissionReplyReq>,
) -> AppResult<Json<super::AcpTurnView>> {
    let uid = uid_of(&headers, &st).await?;
    let _ = authz::require_turn_role(&st.pool, uid, turn_id, HostRole::Operator).await?;
    let option_id = req.option_id.trim();
    if !matches!(
        option_id,
        "allow_once" | "allow_always" | "reject_once" | "reject_always"
    ) {
        return Err(AppError::bad_request("invalid option_id"));
    }

    let host_id = sqlx::query_scalar::<_, Uuid>(
        "SELECT w.acp_host_id FROM acp_turns t
           JOIN acp_sessions s ON s.id = t.acp_session_id
           JOIN acp_workspaces w ON w.id = s.acp_workspace_id
          WHERE t.id = $1",
    )
    .bind(turn_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("permission request not found"))?;
    authz::require_host_role(&st.pool, uid, host_id, HostRole::Operator).await?;
    let _lifecycle = st.lock_acp_host(host_id).await;
    let row = sqlx::query(
        "SELECT t.id, t.acp_session_id, t.role, t.status, t.payload, s.running, s.run_id, s.task_id
           FROM acp_turns t
           JOIN acp_sessions s ON s.id = t.acp_session_id
           JOIN acp_workspaces w ON w.id = s.acp_workspace_id
          WHERE t.id = $1",
    )
    .bind(turn_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("permission request not found"))?;

    let role: String = row.get("role");
    let status: String = row.get("status");
    let sess_id: Uuid = row.get("acp_session_id");
    let running: bool = row.get("running");
    let run_id: Option<Uuid> = row.get("run_id");
    let task_id: Option<Uuid> = row.try_get("task_id").ok().flatten();
    let mut payload: Value = row.get("payload");
    if role != "permission" {
        return Err(AppError::bad_request("turn is not a permission request"));
    }
    if !running || status != "pending" || payload["run_id"] != json!(run_id) {
        return Err(AppError::conflict("permission already resolved"));
    }
    if let Some(exp_s) = payload["expires_at"].as_str() {
        if let Ok(exp) = chrono::DateTime::parse_from_rfc3339(exp_s) {
            if exp.with_timezone(&chrono::Utc) <= chrono::Utc::now() {
                let _ = sqlx::query(
                    "UPDATE acp_turns
                        SET status = 'rejected',
                            payload = payload || jsonb_build_object('chosen_option', 'expired'),
                            updated_at = now()
                      WHERE id = $1 AND status = 'pending'",
                )
                .bind(turn_id)
                .execute(&st.pool)
                .await;
                return Err(AppError::coded(
                    StatusCode::GONE,
                    "approval_expired",
                    "permission request expired",
                ));
            }
        }
    }

    let req_id = payload["req_id"].as_str().unwrap_or("").to_string();
    let new_status = if option_id.starts_with("allow") {
        "approved"
    } else {
        "rejected"
    };
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("chosen_option".to_string(), json!(option_id));
    }

    let updated_row = sqlx::query(
        "UPDATE acp_turns SET status = $2, payload = $3, updated_at = now()
          WHERE id = $1
          RETURNING id, acp_session_id, seq, role, status, payload, created_at, updated_at",
    )
    .bind(turn_id)
    .bind(new_status)
    .bind(&payload)
    .fetch_one(&st.pool)
    .await?;
    let turn_view = turn_from_row(&updated_row);
    broadcast_acp(
        &st,
        uid,
        "turn_upserted",
        json!({ "session_id": sess_id, "turn": turn_view }),
    );

    if let Some(conn) = st.acp_hosts.get(&host_id) {
        conn.push_control(ConnMsg::Frame(
            json!({
                "type": "permission_reply",
                "session_id": sess_id,
                "run_id": run_id,
                "req_id": req_id,
                "option_id": option_id,
            })
            .to_string(),
        ));
    }

    if let Some(tid) = task_id {
        let still_pending: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM acp_turns
              WHERE acp_session_id = $1 AND role = 'permission' AND status = 'pending'",
        )
        .bind(sess_id)
        .fetch_one(&st.pool)
        .await
        .unwrap_or(0);
        if still_pending == 0 {
            let _ = tid;
        }
    }

    Ok(Json(turn_view))
}

async fn upload_acp_file(
    State(st): State<SharedState>,
    headers: HeaderMap,
    mut mp: Multipart,
) -> AppResult<Json<AcpAttachmentView>> {
    use std::sync::atomic::Ordering;

    let uid = uid_of(&headers, &st).await?;
    let start_epoch = st.restore_epoch.load(Ordering::Acquire);
    let quota_owner_id: Uuid =
        sqlx::query_scalar("SELECT COALESCE(bot_owner_id, id) FROM users WHERE id = $1")
            .bind(uid)
            .fetch_one(&st.pool)
            .await?;
    let (quota_mb, quota_bytes, used_bytes) = upload_quota(&st, uid).await?;
    let rd = read_upload_for_state(
        &st,
        &mut mp,
        st.cfg.upload_max_bytes,
        quota_bytes,
        used_bytes,
        &["session_id"],
    )
    .await?;
    if !rd.over_quota && !rd.has_file() {
        return Err(AppError::bad_request("missing file"));
    }

    let sess_id = match rd.fields.get("session_id") {
        Some(raw) if !raw.trim().is_empty() => {
            let parsed = Uuid::parse_str(raw.trim())
                .map_err(|_| AppError::bad_request("invalid session_id"))?;
            let _ = authz::require_session_role(&st.pool, uid, parsed, HostRole::Operator).await?;
            Some(parsed)
        }
        _ => None,
    };

    store_acp_upload(
        &st,
        uid,
        quota_owner_id,
        start_epoch,
        quota_mb,
        used_bytes,
        sess_id,
        Uuid::new_v4(),
        &rd,
    )
    .await
    .map(Json)
}

#[allow(clippy::too_many_arguments)]
async fn store_acp_upload(
    st: &SharedState,
    uid: Uuid,
    quota_owner_id: Uuid,
    start_epoch: u64,
    quota_mb: i64,
    used_bytes: i64,
    sess_id: Option<Uuid>,
    id: Uuid,
    rd: &crate::api::UploadRead,
) -> AppResult<AcpAttachmentView> {
    use std::sync::atomic::Ordering;

    let mut tx = st.pool.begin().await?;
    sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(quota_owner_id)
        .fetch_one(&mut *tx)
        .await?;

    let auth_settings = crate::settings::load(&mut *tx).await?;
    let auth_quota_bytes =
        (auth_settings.storage_quota_mb > 0).then(|| auth_settings.storage_quota_mb * 1024 * 1024);
    let auth_used = match auth_quota_bytes {
        Some(_) => crate::domain::storage_used_with(&mut *tx, quota_owner_id).await?,
        None => 0,
    };
    if rd.over_quota {
        let msg = match auth_quota_bytes {
            Some(_) => quota_message(auth_used, auth_settings.storage_quota_mb),
            None => quota_message(used_bytes, quota_mb),
        };
        return Err(AppError::payload_too_large(msg));
    }
    let Some(file) = rd.file.as_ref().filter(|_| rd.has_file()) else {
        return Err(AppError::bad_request("missing file"));
    };
    let size = file.size as i64;
    if let Some(qb) = auth_quota_bytes {
        if auth_used.saturating_add(size) > qb {
            return Err(AppError::payload_too_large(quota_message(
                auth_used,
                auth_settings.storage_quota_mb,
            )));
        }
    }
    if st.maintenance.load(Ordering::Acquire)
        || st.restore_epoch.load(Ordering::Acquire) != start_epoch
    {
        return Err(AppError::coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "maintenance",
            "服务维护中，请稍后",
        ));
    }

    // A retry may supply the same attachment ID. Give its file a unique
    // pathname so a rejected insert cannot overwrite the previous upload.
    let stored = format!("acp-{}", Uuid::new_v4());
    let dest = stored_file_path(&st.cfg.files_dir, &stored);
    tokio::fs::rename(&file.path, &dest)
        .await
        .map_err(|e| AppError::internal(format!("store acp file: {e}")))?;
    let mut stored_guard = StoredFileGuard::new(vec![dest]);

    sqlx::query(
        "INSERT INTO acp_attachments (id, user_id, acp_session_id, file_name, mime, size, storage_path)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(id)
    .bind(uid)
    .bind(sess_id)
    .bind(&rd.file_name)
    .bind(&rd.mime)
    .bind(size)
    .bind(&stored)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    stored_guard.disarm();

    Ok(AcpAttachmentView {
        id,
        file_name: rd.file_name.clone(),
        mime: rd.mime.clone(),
        size,
    })
}

#[derive(Deserialize)]
struct AcpFileQuery {
    dl: Option<u8>,
}

async fn download_acp_file(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<AcpFileQuery>,
    req: axum::extract::Request,
) -> AppResult<axum::response::Response> {
    let uid = uid_of(&headers, &st).await?;
    let (att_uid, att_sess, file_name, mime, stored) =
        sqlx::query_as::<_, (Uuid, Option<Uuid>, String, String, String)>(
            "SELECT user_id, acp_session_id, file_name, mime, storage_path
               FROM acp_attachments WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&st.pool)
        .await?
        .ok_or_else(|| AppError::not_found("file not found"))?;
    if let Some(sid) = att_sess {
        let _ = authz::require_session_role(&st.pool, uid, sid, HostRole::Viewer).await?;
    } else if att_uid != uid {
        return Err(AppError::not_found("file not found"));
    }

    let mode = if q.dl != Some(1) && inline_safe(&mime) {
        "inline"
    } else {
        "attachment"
    };
    let dispo = format!("{mode}; filename*=UTF-8''{}", pct_encode(&file_name));
    serve_stored(
        stored_file_path(&st.cfg.files_dir, &stored),
        req,
        &mime,
        &dispo,
        "private, no-store",
    )
    .await
}
