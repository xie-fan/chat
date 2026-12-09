use crate::error::{AppError, AppResult};
use crate::state::SharedState;
use axum::http::StatusCode;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum HostRole {
    Viewer = 1,
    Operator = 2,
    Owner = 3,
}

impl HostRole {
    pub fn from_str(value: &str) -> Option<Self> {
        match value {
            "viewer" => Some(Self::Viewer),
            "operator" => Some(Self::Operator),
            "owner" => Some(Self::Owner),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Operator => "operator",
            Self::Owner => "owner",
        }
    }
}

pub async fn require_host_role(
    pool: &PgPool,
    uid: Uuid,
    host_id: Uuid,
    min_role: HostRole,
) -> AppResult<HostRole> {
    let role = sqlx::query_scalar::<_, String>(
        "SELECT g.role
           FROM acp_host_grants g
           JOIN users u ON u.id = g.user_id
          WHERE g.host_id = $1 AND g.user_id = $2 AND u.disabled_at IS NULL",
    )
    .bind(host_id)
    .bind(uid)
    .fetch_optional(pool)
    .await?
    .and_then(|role| HostRole::from_str(&role))
    .ok_or_else(|| AppError::not_found("host not found"))?;
    if role < min_role {
        return Err(AppError::forbidden("insufficient host role"));
    }
    Ok(role)
}

pub async fn require_agent_role(
    pool: &PgPool,
    uid: Uuid,
    agent_id: Uuid,
    min_role: HostRole,
) -> AppResult<(Uuid, HostRole)> {
    let host_id = sqlx::query_scalar::<_, Uuid>(
        "SELECT acp_host_id FROM acp_agents WHERE id = $1",
    )
    .bind(agent_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::not_found("agent not found"))?;
    Ok((host_id, require_host_role(pool, uid, host_id, min_role).await?))
}

pub async fn require_workspace_role(
    pool: &PgPool,
    uid: Uuid,
    workspace_id: Uuid,
    min_role: HostRole,
) -> AppResult<(Uuid, HostRole)> {
    let host_id = sqlx::query_scalar::<_, Uuid>(
        "SELECT acp_host_id FROM acp_workspaces WHERE id = $1",
    )
    .bind(workspace_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::not_found("workspace not found"))?;
    Ok((host_id, require_host_role(pool, uid, host_id, min_role).await?))
}

pub async fn require_session_role(
    pool: &PgPool,
    uid: Uuid,
    session_id: Uuid,
    min_role: HostRole,
) -> AppResult<(Uuid, HostRole)> {
    let host_id = sqlx::query_scalar::<_, Uuid>(
        "SELECT w.acp_host_id
           FROM acp_sessions s
           JOIN acp_workspaces w ON w.id = s.acp_workspace_id
          WHERE s.id = $1",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::not_found("session not found"))?;
    Ok((host_id, require_host_role(pool, uid, host_id, min_role).await?))
}

pub async fn require_turn_role(
    pool: &PgPool,
    uid: Uuid,
    turn_id: Uuid,
    min_role: HostRole,
) -> AppResult<(Uuid, HostRole)> {
    let host_id = sqlx::query_scalar::<_, Uuid>(
        "SELECT w.acp_host_id FROM acp_turns t
           JOIN acp_sessions s ON s.id = t.acp_session_id
           JOIN acp_workspaces w ON w.id = s.acp_workspace_id
          WHERE t.id = $1",
    )
    .bind(turn_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::not_found("turn not found"))?;
    Ok((host_id, require_host_role(pool, uid, host_id, min_role).await?))
}

pub async fn require_attachment_role(
    pool: &PgPool,
    uid: Uuid,
    attachment_id: Uuid,
    min_role: HostRole,
) -> AppResult<(Option<Uuid>, HostRole)> {
    let row = sqlx::query(
        "SELECT a.user_id, s.id AS session_id, w.acp_host_id
           FROM acp_attachments a
           LEFT JOIN acp_sessions s ON s.id = a.acp_session_id
           LEFT JOIN acp_workspaces w ON w.id = s.acp_workspace_id
          WHERE a.id = $1",
    )
    .bind(attachment_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::not_found("file not found"))?;
    let owner: Uuid = row.get("user_id");
    let host_id: Option<Uuid> = row.try_get("acp_host_id")?;
    match host_id {
        Some(host_id) => Ok((Some(host_id), require_host_role(pool, uid, host_id, min_role).await?)),
        None if owner == uid => Ok((None, HostRole::Owner)),
        None => Err(AppError::not_found("file not found")),
    }
}

pub async fn host_grant_users(pool: &PgPool, host_id: Uuid, min_role: HostRole) -> AppResult<Vec<Uuid>> {
    let roles = match min_role {
        HostRole::Viewer => "('viewer','operator','owner')",
        HostRole::Operator => "('operator','owner')",
        HostRole::Owner => "('owner')",
    };
    let sql = format!(
        "SELECT g.user_id FROM acp_host_grants g JOIN users u ON u.id = g.user_id WHERE g.host_id = $1 AND g.role IN {roles} AND u.disabled_at IS NULL ORDER BY g.created_at ASC"
    );
    Ok(sqlx::query_scalar::<_, Uuid>(&sql)
        .bind(host_id)
        .fetch_all(pool)
        .await?)
}

pub async fn host_has_active_owner(pool: &PgPool, host_id: Uuid) -> AppResult<bool> {
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1 FROM acp_host_grants g JOIN users u ON u.id = g.user_id
              WHERE g.host_id = $1 AND g.role = 'owner' AND u.disabled_at IS NULL
         )",
    )
    .bind(host_id)
    .fetch_one(pool)
    .await?)
}

pub async fn set_grant_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    host_id: Uuid,
    user_id: Uuid,
    role: HostRole,
) -> AppResult<i64> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))")
        .bind(host_id)
        .execute(&mut **tx)
        .await?;
    let exists = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM users WHERE id = $1 AND account_kind = 'human')",
    )
    .bind(user_id)
    .fetch_one(&mut **tx)
    .await?;
    if !exists {
        return Err(AppError::bad_request("bots cannot receive host grants"));
    }
    let current = sqlx::query_scalar::<_, String>(
        "SELECT role FROM acp_host_grants WHERE host_id = $1 AND user_id = $2",
    )
    .bind(host_id)
    .bind(user_id)
    .fetch_optional(&mut **tx)
    .await?;
    if current.as_deref() == Some("owner") && role != HostRole::Owner {
        let owners = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM acp_host_grants g JOIN users u ON u.id = g.user_id WHERE g.host_id = $1 AND g.role = 'owner' AND u.disabled_at IS NULL",
        )
        .bind(host_id)
        .fetch_one(&mut **tx)
        .await?;
        if owners <= 1 {
            return Err(AppError::coded(StatusCode::CONFLICT, "last_owner", "cannot remove the last owner"));
        }
    }
    sqlx::query(
        "INSERT INTO acp_host_grants(host_id,user_id,role) VALUES($1,$2,$3)
         ON CONFLICT(host_id,user_id) DO UPDATE SET role=EXCLUDED.role",
    )
    .bind(host_id)
    .bind(user_id)
    .bind(role.as_str())
    .execute(&mut **tx)
    .await?;
    let grant_version: i64 = sqlx::query_scalar(
        "UPDATE acp_hosts SET grant_version = grant_version + 1 WHERE id = $1 RETURNING grant_version",
    )
    .bind(host_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(grant_version)
}

pub async fn set_grant(
    pool: &PgPool,
    host_id: Uuid,
    user_id: Uuid,
    role: HostRole,
) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    set_grant_tx(&mut tx, host_id, user_id, role).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn remove_grant_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    host_id: Uuid,
    user_id: Uuid,
) -> AppResult<i64> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))")
        .bind(host_id)
        .execute(&mut **tx)
        .await?;
    let role = sqlx::query_scalar::<_, String>(
        "SELECT role FROM acp_host_grants WHERE host_id = $1 AND user_id = $2",
    )
    .bind(host_id)
    .bind(user_id)
    .fetch_optional(&mut **tx)
    .await?;
    if role.as_deref() == Some("owner") {
        let owners = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM acp_host_grants g JOIN users u ON u.id = g.user_id WHERE g.host_id = $1 AND g.role = 'owner' AND u.disabled_at IS NULL",
        )
        .bind(host_id)
        .fetch_one(&mut **tx)
        .await?;
        if owners <= 1 {
            return Err(AppError::coded(axum::http::StatusCode::CONFLICT, "last_owner", "cannot remove the last owner"));
        }
    }
    sqlx::query("DELETE FROM acp_host_grants WHERE host_id = $1 AND user_id = $2")
        .bind(host_id)
        .bind(user_id)
        .execute(&mut **tx)
        .await?;
    let grant_version: i64 = sqlx::query_scalar(
        "UPDATE acp_hosts SET grant_version = grant_version + 1 WHERE id = $1 RETURNING grant_version",
    )
    .bind(host_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(grant_version)
}

pub async fn remove_grant(pool: &PgPool, host_id: Uuid, user_id: Uuid) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    remove_grant_tx(&mut tx, host_id, user_id).await?;
    tx.commit().await?;
    Ok(())
}

pub fn broadcast_host_acp(st: &SharedState, host_id: Uuid, min_role: HostRole, event: &str, data: Value) {
    let st = st.clone();
    let event = event.to_owned();
    tokio::spawn(async move {
        let users = host_grant_users(&st.pool, host_id, min_role).await.unwrap_or_default();
        let payload = json!({ "type": "acp_event", "event": event, "data": data }).to_string();
        st.send_to_users(&users, &payload);
    });
}

pub fn broadcast_session_acp(st: &SharedState, host_id: Uuid, session_id: Uuid, event: &str, data: Value) {
    let st = st.clone();
    let event = event.to_owned();
    tokio::spawn(async move {
        let users = host_grant_users(&st.pool, host_id, HostRole::Viewer).await.unwrap_or_default();
        let payload = json!({ "type": "acp_event", "event": event, "data": data }).to_string();
        for uid in users {
            st.send_acp_to_user_session(uid, session_id, &payload);
        }
    });
}
