//! First-class ephemeral Harness sessions (zero persistent Bot accounts).
//!
//! - Users issue named machine access tokens (`harness_tokens`, prefix `ch_harn_`).
//! - External harnesses call `/v1/harness/ext/*` or `/v1/harness/mcp` to create isolated sessions
//!   tagged with `(machine_name, harness_name, project_name, session_name)`, send progress/files,
//!   and wait on per-session `delivered_seq` cursors with zero cross-talk.
//! - Users reply directly from Desktop / Web / Mobile in the flat reverse-chronological「任务」tab,
//!   immediately waking waiting remote harnesses via `st.harness_wake`, and clean up finished tasks
//!   in one click or automatically via `auto_cleanup_days`.

use super::*;
use rand_core::{OsRng, RngCore};
use sqlx::PgPool;
use std::time::Duration;

const MAX_TOKENS_PER_USER: i64 = 50;
const MAX_SESSIONS_PER_USER: i64 = 200;
const WAIT_MAX_SECS: u64 = 50;
const MAX_CONTENT_CHARS: usize = 16_000;

#[derive(Debug, Clone)]
pub(crate) struct HarnessTokenAuth {
    pub token_id: Uuid,
    pub user_id: Uuid,
    pub machine_name: String,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct HarnessTokenView {
    pub id: Uuid,
    pub name: String,
    pub token: String,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub active_sessions: i64,
    pub waiting_sessions: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarnessSettingsView {
    pub auto_cleanup_days: i32,
    pub done_sessions: i64,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct HarnessSessionView {
    pub id: Uuid,
    pub machine_name: String,
    pub harness_name: String,
    pub project_name: String,
    pub session_name: String,
    pub session_key: Option<String>,
    pub status: String,
    pub last_seq: i64,
    pub user_read_seq: i64,
    pub unread_count: i64,
    pub last_message_preview: String,
    pub last_message_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HarnessAttachmentView {
    pub id: Uuid,
    pub file_name: String,
    pub mime: String,
    pub size: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct HarnessMessageView {
    pub id: Uuid,
    pub session_id: Uuid,
    pub seq: i64,
    pub sender: String, // "harness" | "user"
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment: Option<HarnessAttachmentView>,
    pub created_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct HarnessMessageRow {
    id: Uuid,
    session_id: Uuid,
    seq: i64,
    sender: String,
    content: String,
    created_at: DateTime<Utc>,
    att_id: Option<Uuid>,
    att_name: Option<String>,
    att_mime: Option<String>,
    att_size: Option<i64>,
}

impl HarnessMessageRow {
    fn into_view(self) -> HarnessMessageView {
        let attachment = self.att_id.map(|id| HarnessAttachmentView {
            id,
            file_name: self.att_name.unwrap_or_else(|| "file".into()),
            mime: self
                .att_mime
                .unwrap_or_else(|| "application/octet-stream".into()),
            size: self.att_size.unwrap_or(0),
        });
        HarnessMessageView {
            id: self.id,
            session_id: self.session_id,
            seq: self.seq,
            sender: self.sender,
            content: self.content,
            attachment,
            created_at: self.created_at,
        }
    }
}

fn new_harness_token() -> String {
    let mut buf = [0u8; 24];
    OsRng.fill_bytes(&mut buf);
    format!("ch_harn_{}", hex::encode(buf))
}

fn sanitize_label(raw: &str, field: &str, max_chars: usize, required: bool) -> AppResult<String> {
    let s = raw.trim();
    if s.is_empty() {
        if required {
            return Err(AppError::bad_request(format!("{field} 不能为空")));
        }
        return Ok(String::new());
    }
    if s.chars().count() > max_chars {
        return Err(AppError::bad_request(format!(
            "{field} 不能超过 {max_chars} 字符"
        )));
    }
    Ok(s.to_string())
}

fn make_preview(content: &str, att_name: Option<&str>) -> String {
    let trimmed = content.trim();
    if !trimmed.is_empty() {
        return trimmed.chars().take(120).collect();
    }
    if let Some(name) = att_name {
        return format!("[文件] {name}");
    }
    String::new()
}

fn broadcast_harness_event(st: &SharedState, uid: Uuid, event: &str, data: Value) {
    let payload = json!({
        "type": "harness_event",
        "event": event,
        "data": data,
    })
    .to_string();
    st.send_to_users(&[uid], &payload);
}

pub(crate) async fn require_harness_token(
    st: &SharedState,
    headers: &HeaderMap,
) -> AppResult<HarnessTokenAuth> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::unauthorized("缺少 Harness 访问令牌"))?;

    let row = sqlx::query_as::<_, (Uuid, Uuid, String, Option<DateTime<Utc>>)>(
        "SELECT t.id, t.user_id, t.name, u.disabled_at
           FROM harness_tokens t
           JOIN users u ON u.id = t.user_id
          WHERE t.token = $1",
    )
    .bind(token)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::unauthorized("无效的 Harness 访问令牌"))?;

    if row.3.is_some() {
        return Err(AppError::forbidden("账号已禁用"));
    }

    let _ = sqlx::query("UPDATE harness_tokens SET last_used_at = now() WHERE id = $1")
        .bind(row.0)
        .execute(&st.pool)
        .await;

    Ok(HarnessTokenAuth {
        token_id: row.0,
        user_id: row.1,
        machine_name: row.2,
    })
}

async fn load_session_view(
    pool: &PgPool,
    session_id: Uuid,
    user_id: Uuid,
) -> AppResult<HarnessSessionView> {
    sqlx::query_as::<_, HarnessSessionView>(
        "SELECT id, machine_name, harness_name, project_name, session_name, session_key,
                status, last_seq, user_read_seq,
                GREATEST(0, last_seq - user_read_seq) AS unread_count,
                last_message_preview, last_message_at, completed_at, created_at, updated_at
           FROM harness_sessions
          WHERE id = $1 AND user_id = $2",
    )
    .bind(session_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::not_found("任务会话不存在"))
}

// =========================================================================
// Shared Core Operations (used by both REST /ext/* and MCP /v1/harness/mcp)
// =========================================================================

#[derive(Debug, Deserialize)]
pub(crate) struct CreateSessionReq {
    pub project: String,
    pub name: String,
    #[serde(default)]
    pub harness: Option<String>,
    #[serde(default)]
    pub session_key: Option<String>,
    #[serde(default)]
    pub initial_message: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct CreateSessionRes {
    pub session_id: Uuid,
    pub machine: String,
    pub harness: String,
    pub project: String,
    pub name: String,
    pub status: String,
    pub reused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_message: Option<HarnessMessageView>,
}

pub(crate) async fn create_or_reuse_session(
    st: &SharedState,
    auth: &HarnessTokenAuth,
    req: CreateSessionReq,
) -> AppResult<CreateSessionRes> {
    let project = sanitize_label(&req.project, "project", 80, true)?;
    let name = sanitize_label(&req.name, "name", 120, true)?;
    let harness = sanitize_label(req.harness.as_deref().unwrap_or(""), "harness", 60, false)?;
    let session_key = match req.session_key.as_deref().map(str::trim) {
        Some(s) if !s.is_empty() => Some(sanitize_label(s, "session_key", 120, true)?),
        _ => None,
    };

    let mut reused = false;
    let session_id: Uuid = if let Some(ref sk) = session_key {
        let existing: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM harness_sessions
              WHERE user_id = $1 AND project_name = $2 AND session_key = $3",
        )
        .bind(auth.user_id)
        .bind(&project)
        .bind(sk)
        .fetch_optional(&st.pool)
        .await?;

        if let Some(id) = existing {
            reused = true;
            sqlx::query(
                "UPDATE harness_sessions
                    SET session_name = $2,
                        machine_name = $3,
                        harness_name = CASE WHEN $4 <> '' THEN $4 ELSE harness_name END,
                        token_id = $5,
                        status = CASE WHEN status = 'done' THEN 'running' ELSE status END,
                        completed_at = CASE WHEN status = 'done' THEN NULL ELSE completed_at END,
                        updated_at = now()
                  WHERE id = $1",
            )
            .bind(id)
            .bind(&name)
            .bind(&auth.machine_name)
            .bind(&harness)
            .bind(auth.token_id)
            .execute(&st.pool)
            .await?;
            id
        } else {
            insert_new_session(st, auth, &project, &name, &harness, Some(sk.as_str())).await?
        }
    } else {
        insert_new_session(st, auth, &project, &name, &harness, None).await?
    };

    let mut initial_msg_view = None;
    if let Some(init_text) = req
        .initial_message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (msg, _) = insert_harness_message_tx(
            st,
            auth.user_id,
            session_id,
            "harness",
            init_text,
            None,
            None,
            None,
        )
        .await?;
        initial_msg_view = Some(msg);
    }

    let view = load_session_view(&st.pool, session_id, auth.user_id).await?;
    broadcast_harness_event(st, auth.user_id, "session_upserted", json!({ "session": view }));
    if let Some(ref m) = initial_msg_view {
        broadcast_harness_event(
            st,
            auth.user_id,
            "message_created",
            json!({ "session": view, "message": m }),
        );
        let title = format!("{} · {}", view.machine_name, view.session_name);
        crate::push::schedule_harness(
            st,
            auth.user_id,
            session_id,
            title,
            m.content.clone(),
            false,
        );
    }

    Ok(CreateSessionRes {
        session_id: view.id,
        machine: view.machine_name,
        harness: view.harness_name,
        project: view.project_name,
        name: view.session_name,
        status: view.status,
        reused,
        initial_message: initial_msg_view,
    })
}

async fn insert_new_session(
    st: &SharedState,
    auth: &HarnessTokenAuth,
    project: &str,
    name: &str,
    harness: &str,
    session_key: Option<&str>,
) -> AppResult<Uuid> {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM harness_sessions WHERE user_id = $1")
            .bind(auth.user_id)
            .fetch_one(&st.pool)
            .await?;
    if count >= MAX_SESSIONS_PER_USER {
        return Err(AppError::bad_request(format!(
            "当前任务会话数已达上限（{MAX_SESSIONS_PER_USER}），请先在任务页清理已完成会话"
        )));
    }
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO harness_sessions
            (user_id, token_id, machine_name, harness_name, project_name, session_name, session_key, status)
         VALUES ($1, $2, $3, $4, $5, $6, $7, 'running')
         RETURNING id",
    )
    .bind(auth.user_id)
    .bind(auth.token_id)
    .bind(&auth.machine_name)
    .bind(harness)
    .bind(project)
    .bind(name)
    .bind(session_key)
    .fetch_one(&st.pool)
    .await?;
    Ok(id)
}

#[derive(Debug, Deserialize)]
pub(crate) struct ExtSendMessageReq {
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub attachment_id: Option<Uuid>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub wait_timeout_secs: Option<u64>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ExtSendMessageRes {
    pub session_id: Uuid,
    pub status: String,
    pub message: HarnessMessageView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait: Option<WaitRepliesRes>,
}

pub(crate) async fn send_harness_message(
    st: &SharedState,
    auth: &HarnessTokenAuth,
    session_id: Uuid,
    req: ExtSendMessageReq,
) -> AppResult<ExtSendMessageRes> {
    let content = req.content.trim();
    if content.is_empty() && req.attachment_id.is_none() {
        return Err(AppError::bad_request("content 和 attachment_id 不能同时为空"));
    }
    if content.chars().count() > MAX_CONTENT_CHARS {
        return Err(AppError::bad_request(format!(
            "消息内容不能超过 {MAX_CONTENT_CHARS} 字符"
        )));
    }
    let status_update = match req.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s @ ("running" | "waiting" | "done")) => Some(s),
        Some(_) => return Err(AppError::bad_request("status 仅支持 running / waiting / done")),
        None => None,
    };
    let name_update = match req.name.as_deref() {
        Some(n) if !n.trim().is_empty() => Some(sanitize_label(n, "name", 120, true)?),
        _ => None,
    };

    let (msg, session) = insert_harness_message_tx(
        st,
        auth.user_id,
        session_id,
        "harness",
        content,
        req.attachment_id,
        status_update,
        name_update.as_deref(),
    )
    .await?;

    broadcast_harness_event(
        st,
        auth.user_id,
        "message_created",
        json!({ "session": session, "message": msg }),
    );
    let urgent = session.status == "waiting" || req.wait_timeout_secs.unwrap_or(0) > 0;
    let title = format!("{} · {}", session.machine_name, session.session_name);
    let preview = if !msg.content.is_empty() {
        msg.content.clone()
    } else if let Some(ref a) = msg.attachment {
        format!("[文件] {}", a.file_name)
    } else {
        "新任务消息".into()
    };
    crate::push::schedule_harness(st, auth.user_id, session_id, title, preview, urgent);

    let wait = if let Some(secs) = req.wait_timeout_secs {
        if secs > 0 {
            Some(wait_user_replies(st, auth, session_id, secs, true).await?)
        } else {
            None
        }
    } else {
        None
    };

    let final_session = load_session_view(&st.pool, session_id, auth.user_id).await?;
    Ok(ExtSendMessageRes {
        session_id,
        status: final_session.status,
        message: msg,
        wait,
    })
}

#[allow(clippy::too_many_arguments)]
async fn insert_harness_message_tx(
    st: &SharedState,
    user_id: Uuid,
    session_id: Uuid,
    sender: &str,
    content: &str,
    attachment_id: Option<Uuid>,
    status_override: Option<&str>,
    name_override: Option<&str>,
) -> AppResult<(HarnessMessageView, HarnessSessionView)> {
    let mut tx = st.pool.begin().await?;
    let cur = sqlx::query_as::<_, (i64, String, i64)>(
        "SELECT last_seq, status, user_read_seq
           FROM harness_sessions
          WHERE id = $1 AND user_id = $2
          FOR UPDATE",
    )
    .bind(session_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("任务会话不存在"))?;

    let mut att_view: Option<HarnessAttachmentView> = None;
    if let Some(aid) = attachment_id {
        let arow = sqlx::query_as::<_, (String, String, i64)>(
            "SELECT file_name, mime, size
               FROM harness_attachments
              WHERE id = $1 AND session_id = $2 AND user_id = $3",
        )
        .bind(aid)
        .bind(session_id)
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::bad_request("附件不存在或不属于该会话"))?;
        att_view = Some(HarnessAttachmentView {
            id: aid,
            file_name: arow.0,
            mime: arow.1,
            size: arow.2,
        });
    }

    let next_seq = cur.0 + 1;
    let (msg_id, created_at): (Uuid, DateTime<Utc>) = sqlx::query_as(
        "INSERT INTO harness_messages (session_id, seq, sender, content, attachment_id)
         VALUES ($1, $2, $3, $4, $5)
         RETURNING id, created_at",
    )
    .bind(session_id)
    .bind(next_seq)
    .bind(sender)
    .bind(content)
    .bind(attachment_id)
    .fetch_one(&mut *tx)
    .await?;

    let next_status = match status_override {
        Some(s) => s.to_string(),
        None if sender == "user" && cur.1 == "waiting" => "running".to_string(),
        None if sender == "harness" && cur.1 == "done" => "running".to_string(),
        None => cur.1.clone(),
    };
    let next_read_seq = if sender == "user" { next_seq } else { cur.2 };
    let preview = make_preview(content, att_view.as_ref().map(|a| a.file_name.as_str()));

    sqlx::query(
        "UPDATE harness_sessions
            SET last_seq = $2,
                user_read_seq = $3,
                status = $4,
                session_name = COALESCE($5, session_name),
                last_message_preview = $6,
                last_message_at = $7,
                completed_at = CASE WHEN $4 = 'done' THEN COALESCE(completed_at, now()) ELSE NULL END,
                updated_at = now()
          WHERE id = $1",
    )
    .bind(session_id)
    .bind(next_seq)
    .bind(next_read_seq)
    .bind(&next_status)
    .bind(name_override)
    .bind(&preview)
    .bind(created_at)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    let session = load_session_view(&st.pool, session_id, user_id).await?;
    let msg = HarnessMessageView {
        id: msg_id,
        session_id,
        seq: next_seq,
        sender: sender.to_string(),
        content: content.to_string(),
        attachment: att_view,
        created_at,
    };
    Ok((msg, session))
}

#[derive(Debug, Serialize)]
pub(crate) struct WaitRepliesRes {
    pub status: String, // "messages" | "timeout"
    pub session_id: Uuid,
    pub messages: Vec<HarnessMessageView>,
}

async fn take_pending_user_messages(
    st: &SharedState,
    user_id: Uuid,
    session_id: Uuid,
) -> AppResult<Vec<HarnessMessageView>> {
    let mut tx = st.pool.begin().await?;
    let cur = sqlx::query_as::<_, (i64, String)>(
        "SELECT delivered_seq, status
           FROM harness_sessions
          WHERE id = $1 AND user_id = $2
          FOR UPDATE",
    )
    .bind(session_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("任务会话不存在"))?;

    let rows = sqlx::query_as::<_, HarnessMessageRow>(
        "SELECT m.id, m.session_id, m.seq, m.sender, m.content, m.created_at,
                a.id AS att_id, a.file_name AS att_name, a.mime AS att_mime, a.size AS att_size
           FROM harness_messages m
           LEFT JOIN harness_attachments a ON a.id = m.attachment_id
          WHERE m.session_id = $1 AND m.sender = 'user' AND m.seq > $2
          ORDER BY m.seq ASC
          LIMIT 50",
    )
    .bind(session_id)
    .bind(cur.0)
    .fetch_all(&mut *tx)
    .await?;

    if rows.is_empty() {
        tx.rollback().await?;
        return Ok(Vec::new());
    }
    let max_seq = rows.last().map(|r| r.seq).unwrap_or(cur.0);
    let was_waiting = cur.1 == "waiting";
    sqlx::query(
        "UPDATE harness_sessions
            SET delivered_seq = GREATEST(delivered_seq, $2),
                status = CASE WHEN status = 'waiting' THEN 'running' ELSE status END,
                updated_at = now()
          WHERE id = $1",
    )
    .bind(session_id)
    .bind(max_seq)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    if was_waiting {
        if let Ok(view) = load_session_view(&st.pool, session_id, user_id).await {
            broadcast_harness_event(st, user_id, "session_upserted", json!({ "session": view }));
        }
    }

    Ok(rows.into_iter().map(HarnessMessageRow::into_view).collect())
}

pub(crate) async fn wait_user_replies(
    st: &SharedState,
    auth: &HarnessTokenAuth,
    session_id: Uuid,
    timeout_secs: u64,
    mark_waiting: bool,
) -> AppResult<WaitRepliesRes> {
    let wait_secs = timeout_secs.min(WAIT_MAX_SECS);
    // Verify ownership + check immediate messages first.
    let immediate = take_pending_user_messages(st, auth.user_id, session_id).await?;
    if !immediate.is_empty() || wait_secs == 0 {
        return Ok(WaitRepliesRes {
            status: if immediate.is_empty() {
                "timeout".into()
            } else {
                "messages".into()
            },
            session_id,
            messages: immediate,
        });
    }

    if mark_waiting {
        let updated = sqlx::query(
            "UPDATE harness_sessions
                SET status = 'waiting', completed_at = NULL, updated_at = now()
              WHERE id = $1 AND user_id = $2 AND status <> 'waiting'",
        )
        .bind(session_id)
        .bind(auth.user_id)
        .execute(&st.pool)
        .await?
        .rows_affected();
        if updated > 0 {
            if let Ok(view) = load_session_view(&st.pool, session_id, auth.user_id).await {
                broadcast_harness_event(
                    st,
                    auth.user_id,
                    "session_upserted",
                    json!({ "session": view }),
                );
            }
        }
    }

    let wake = st.harness_wake.entry(session_id).or_default().clone();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_secs);
    let mut restoring = std::pin::pin!(st.maintenance_started.notified());
    loop {
        let notified = wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let msgs = take_pending_user_messages(st, auth.user_id, session_id).await?;
        if !msgs.is_empty() {
            return Ok(WaitRepliesRes {
                status: "messages".into(),
                session_id,
                messages: msgs,
            });
        }
        tokio::select! {
            biased;
            _ = &mut restoring => return Err(AppError::bad_gateway("系统维护中")),
            res = tokio::time::timeout_at(deadline, notified) => {
                if res.is_err() {
                    return Ok(WaitRepliesRes {
                        status: "timeout".into(),
                        session_id,
                        messages: Vec::new(),
                    });
                }
            }
        }
    }
}

// =========================================================================
// User-side JWT Routes (/v1/harness/*)
// =========================================================================

pub(super) async fn list_tokens(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<Vec<HarnessTokenView>>> {
    let uid = uid_of(&headers, &st).await?;
    let rows = sqlx::query_as::<_, HarnessTokenView>(
        "SELECT t.id, t.name, t.token, t.created_at, t.last_used_at,
                (SELECT COUNT(*) FROM harness_sessions s
                  WHERE s.token_id = t.id AND s.status <> 'done') AS active_sessions,
                (SELECT COUNT(*) FROM harness_sessions s
                  WHERE s.token_id = t.id AND s.status = 'waiting') AS waiting_sessions
           FROM harness_tokens t
          WHERE t.user_id = $1
          ORDER BY t.created_at DESC",
    )
    .bind(uid)
    .fetch_all(&st.pool)
    .await?;
    Ok(Json(rows))
}

#[derive(Deserialize)]
pub(super) struct CreateTokenReq {
    name: String,
}

pub(super) async fn create_token(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<CreateTokenReq>,
) -> AppResult<(StatusCode, Json<HarnessTokenView>)> {
    let uid = uid_of(&headers, &st).await?;
    let name = sanitize_label(&req.name, "机器名称", 60, true)?;
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM harness_tokens WHERE user_id = $1")
        .bind(uid)
        .fetch_one(&st.pool)
        .await?;
    if count >= MAX_TOKENS_PER_USER {
        return Err(AppError::bad_request(format!(
            "最多创建 {MAX_TOKENS_PER_USER} 个接入令牌"
        )));
    }
    let token = new_harness_token();
    let row = sqlx::query_as::<_, HarnessTokenView>(
        "INSERT INTO harness_tokens (user_id, name, token)
         VALUES ($1, $2, $3)
         RETURNING id, name, token, created_at, last_used_at,
                   0::bigint AS active_sessions, 0::bigint AS waiting_sessions",
    )
    .bind(uid)
    .bind(&name)
    .bind(&token)
    .fetch_one(&st.pool)
    .await?;
    Ok((StatusCode::CREATED, Json(row)))
}

pub(super) async fn delete_token(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> AppResult<StatusCode> {
    let uid = uid_of(&headers, &st).await?;
    let affected = sqlx::query("DELETE FROM harness_tokens WHERE id = $1 AND user_id = $2")
        .bind(id)
        .bind(uid)
        .execute(&st.pool)
        .await?
        .rows_affected();
    if affected == 0 {
        return Err(AppError::not_found("令牌不存在"));
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn get_settings(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<HarnessSettingsView>> {
    let uid = uid_of(&headers, &st).await?;
    let days: i32 = sqlx::query_scalar(
        "SELECT auto_cleanup_days FROM harness_settings WHERE user_id = $1",
    )
    .bind(uid)
    .fetch_optional(&st.pool)
    .await?
    .unwrap_or(7);
    let done_sessions: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM harness_sessions WHERE user_id = $1 AND status = 'done'",
    )
    .bind(uid)
    .fetch_one(&st.pool)
    .await?;
    Ok(Json(HarnessSettingsView {
        auto_cleanup_days: days,
        done_sessions,
    }))
}

#[derive(Deserialize)]
pub(super) struct PutSettingsReq {
    auto_cleanup_days: i32,
}

pub(super) async fn put_settings(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<PutSettingsReq>,
) -> AppResult<Json<HarnessSettingsView>> {
    let uid = uid_of(&headers, &st).await?;
    if !matches!(req.auto_cleanup_days, 0 | 3 | 7 | 30) {
        return Err(AppError::bad_request(
            "auto_cleanup_days 仅支持 0（手动）/ 3 / 7 / 30",
        ));
    }
    sqlx::query(
        "INSERT INTO harness_settings (user_id, auto_cleanup_days, updated_at)
         VALUES ($1, $2, now())
         ON CONFLICT (user_id) DO UPDATE SET auto_cleanup_days = $2, updated_at = now()",
    )
    .bind(uid)
    .bind(req.auto_cleanup_days)
    .execute(&st.pool)
    .await?;
    let done_sessions: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM harness_sessions WHERE user_id = $1 AND status = 'done'",
    )
    .bind(uid)
    .fetch_one(&st.pool)
    .await?;
    Ok(Json(HarnessSettingsView {
        auto_cleanup_days: req.auto_cleanup_days,
        done_sessions,
    }))
}

pub(super) async fn list_sessions(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<Vec<HarnessSessionView>>> {
    let uid = uid_of(&headers, &st).await?;
    let rows = sqlx::query_as::<_, HarnessSessionView>(
        "SELECT id, machine_name, harness_name, project_name, session_name, session_key,
                status, last_seq, user_read_seq,
                GREATEST(0, last_seq - user_read_seq) AS unread_count,
                last_message_preview, last_message_at, completed_at, created_at, updated_at
           FROM harness_sessions
          WHERE user_id = $1
          ORDER BY last_message_at DESC, created_at DESC
          LIMIT 200",
    )
    .bind(uid)
    .fetch_all(&st.pool)
    .await?;
    Ok(Json(rows))
}

#[derive(Deserialize)]
pub(super) struct ListMessagesQuery {
    before_seq: Option<i64>,
    after_seq: Option<i64>,
    limit: Option<i64>,
}

pub(super) async fn list_session_messages(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<ListMessagesQuery>,
) -> AppResult<Json<Vec<HarnessMessageView>>> {
    let uid = uid_of(&headers, &st).await?;
    let _ = load_session_view(&st.pool, id, uid).await?;
    let limit = q.limit.unwrap_or(100).clamp(1, 200);
    let rows = if let Some(after) = q.after_seq {
        sqlx::query_as::<_, HarnessMessageRow>(
            "SELECT m.id, m.session_id, m.seq, m.sender, m.content, m.created_at,
                    a.id AS att_id, a.file_name AS att_name, a.mime AS att_mime, a.size AS att_size
               FROM harness_messages m
               LEFT JOIN harness_attachments a ON a.id = m.attachment_id
              WHERE m.session_id = $1 AND m.seq > $2
              ORDER BY m.seq ASC
              LIMIT $3",
        )
        .bind(id)
        .bind(after)
        .bind(limit)
        .fetch_all(&st.pool)
        .await?
    } else if let Some(before) = q.before_seq {
        let mut r = sqlx::query_as::<_, HarnessMessageRow>(
            "SELECT m.id, m.session_id, m.seq, m.sender, m.content, m.created_at,
                    a.id AS att_id, a.file_name AS att_name, a.mime AS att_mime, a.size AS att_size
               FROM harness_messages m
               LEFT JOIN harness_attachments a ON a.id = m.attachment_id
              WHERE m.session_id = $1 AND m.seq < $2
              ORDER BY m.seq DESC
              LIMIT $3",
        )
        .bind(id)
        .bind(before)
        .bind(limit)
        .fetch_all(&st.pool)
        .await?;
        r.reverse();
        r
    } else {
        let mut r = sqlx::query_as::<_, HarnessMessageRow>(
            "SELECT m.id, m.session_id, m.seq, m.sender, m.content, m.created_at,
                    a.id AS att_id, a.file_name AS att_name, a.mime AS att_mime, a.size AS att_size
               FROM harness_messages m
               LEFT JOIN harness_attachments a ON a.id = m.attachment_id
              WHERE m.session_id = $1
              ORDER BY m.seq DESC
              LIMIT $2",
        )
        .bind(id)
        .bind(limit)
        .fetch_all(&st.pool)
        .await?;
        r.reverse();
        r
    };
    Ok(Json(
        rows.into_iter().map(HarnessMessageRow::into_view).collect(),
    ))
}

#[derive(Deserialize)]
pub(super) struct UserSendMessageReq {
    #[serde(default)]
    content: String,
    #[serde(default)]
    attachment_id: Option<Uuid>,
}

pub(super) async fn post_user_message(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<UserSendMessageReq>,
) -> AppResult<Json<Value>> {
    let uid = uid_of(&headers, &st).await?;
    let content = req.content.trim();
    if content.is_empty() && req.attachment_id.is_none() {
        return Err(AppError::bad_request("消息内容和附件不能同时为空"));
    }
    if content.chars().count() > MAX_CONTENT_CHARS {
        return Err(AppError::bad_request(format!(
            "消息内容不能超过 {MAX_CONTENT_CHARS} 字符"
        )));
    }
    let (msg, session) =
        insert_harness_message_tx(&st, uid, id, "user", content, req.attachment_id, None, None)
            .await?;

    // Clear phone push notification and wake any waiting remote harness immediately.
    crate::push::clear(&st, uid, id);
    if let Some(w) = st.harness_wake.get(&id) {
        w.notify_waiters();
    }
    broadcast_harness_event(
        &st,
        uid,
        "message_created",
        json!({ "session": session, "message": msg }),
    );
    Ok(Json(json!({ "session": session, "message": msg })))
}

pub(super) async fn mark_session_read(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> AppResult<Json<HarnessSessionView>> {
    let uid = uid_of(&headers, &st).await?;
    let updated = sqlx::query(
        "UPDATE harness_sessions
            SET user_read_seq = last_seq, updated_at = now()
          WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(uid)
    .execute(&st.pool)
    .await?
    .rows_affected();
    if updated == 0 {
        return Err(AppError::not_found("任务会话不存在"));
    }
    crate::push::clear(&st, uid, id);
    let view = load_session_view(&st.pool, id, uid).await?;
    broadcast_harness_event(&st, uid, "session_upserted", json!({ "session": view }));
    Ok(Json(view))
}

#[derive(Deserialize)]
pub(super) struct PatchSessionReq {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    session_name: Option<String>,
}

pub(super) async fn patch_session(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<PatchSessionReq>,
) -> AppResult<Json<HarnessSessionView>> {
    let uid = uid_of(&headers, &st).await?;
    let status = match req.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s @ ("running" | "waiting" | "done")) => Some(s),
        Some(_) => return Err(AppError::bad_request("无效的状态值")),
        None => None,
    };
    let name = match req.session_name.as_deref() {
        Some(n) if !n.trim().is_empty() => Some(sanitize_label(n, "session_name", 120, true)?),
        _ => None,
    };
    let affected = sqlx::query(
        "UPDATE harness_sessions
            SET status = COALESCE($3, status),
                session_name = COALESCE($4, session_name),
                completed_at = CASE
                    WHEN $3 = 'done' THEN COALESCE(completed_at, now())
                    WHEN $3 IS NOT NULL THEN NULL
                    ELSE completed_at
                END,
                user_read_seq = CASE WHEN $3 = 'done' THEN last_seq ELSE user_read_seq END,
                updated_at = now()
          WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(uid)
    .bind(status)
    .bind(name.as_deref())
    .execute(&st.pool)
    .await?
    .rows_affected();
    if affected == 0 {
        return Err(AppError::not_found("任务会话不存在"));
    }
    if status == Some("done") {
        crate::push::clear(&st, uid, id);
    }
    let view = load_session_view(&st.pool, id, uid).await?;
    broadcast_harness_event(&st, uid, "session_upserted", json!({ "session": view }));
    Ok(Json(view))
}

async fn delete_sessions_and_files(
    st: &SharedState,
    user_id: Uuid,
    ids: &[Uuid],
) -> AppResult<Vec<Uuid>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut tx = st.pool.begin().await?;
    let paths: Vec<String> = sqlx::query_scalar(
        "SELECT storage_path FROM harness_attachments WHERE user_id = $1 AND session_id = ANY($2)",
    )
    .bind(user_id)
    .bind(ids)
    .fetch_all(&mut *tx)
    .await?;

    let deleted: Vec<Uuid> = sqlx::query_scalar(
        "DELETE FROM harness_sessions WHERE user_id = $1 AND id = ANY($2) RETURNING id",
    )
    .bind(user_id)
    .bind(ids)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    for p in paths {
        let full = stored_file_path(&st.cfg.files_dir, &p);
        let _ = std::fs::remove_file(full);
    }
    for id in &deleted {
        st.harness_wake.remove(id);
        crate::push::clear(st, user_id, *id);
    }
    Ok(deleted)
}

pub(super) async fn delete_session(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> AppResult<StatusCode> {
    let uid = uid_of(&headers, &st).await?;
    let deleted = delete_sessions_and_files(&st, uid, &[id]).await?;
    if deleted.is_empty() {
        return Err(AppError::not_found("任务会话不存在"));
    }
    broadcast_harness_event(&st, uid, "session_deleted", json!({ "id": id }));
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub(super) struct CleanupReq {
    #[serde(default)]
    scope: Option<String>, // "done" | "ids"
    #[serde(default)]
    ids: Vec<Uuid>,
}

pub(super) async fn cleanup_sessions(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<CleanupReq>,
) -> AppResult<Json<Value>> {
    let uid = uid_of(&headers, &st).await?;
    let target_ids: Vec<Uuid> = match req.scope.as_deref().unwrap_or("done") {
        "ids" => req.ids,
        _ => {
            sqlx::query_scalar(
                "SELECT id FROM harness_sessions WHERE user_id = $1 AND status = 'done'",
            )
            .bind(uid)
            .fetch_all(&st.pool)
            .await?
        }
    };
    let deleted = delete_sessions_and_files(&st, uid, &target_ids).await?;
    if !deleted.is_empty() {
        broadcast_harness_event(
            &st,
            uid,
            "sessions_cleaned",
            json!({ "deleted_ids": deleted }),
        );
    }
    Ok(Json(json!({
        "deleted_count": deleted.len(),
        "deleted_ids": deleted,
    })))
}

// =========================================================================
// External Harness REST Routes (/v1/harness/ext/*)
// =========================================================================

pub(super) async fn ext_create_session(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<CreateSessionReq>,
) -> AppResult<(StatusCode, Json<CreateSessionRes>)> {
    let auth = require_harness_token(&st, &headers).await?;
    let res = create_or_reuse_session(&st, &auth, req).await?;
    let code = if res.reused {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((code, Json(res)))
}

pub(super) async fn ext_send_message(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<ExtSendMessageReq>,
) -> AppResult<Json<ExtSendMessageRes>> {
    let auth = require_harness_token(&st, &headers).await?;
    let res = send_harness_message(&st, &auth, id, req).await?;
    Ok(Json(res))
}

#[derive(Deserialize)]
pub(super) struct ExtWaitQuery {
    #[serde(default)]
    timeout: u64,
    #[serde(default = "default_true")]
    mark_waiting: bool,
}

fn default_true() -> bool {
    true
}

pub(super) async fn ext_wait_replies(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<ExtWaitQuery>,
) -> AppResult<Json<WaitRepliesRes>> {
    let auth = require_harness_token(&st, &headers).await?;
    let res = wait_user_replies(&st, &auth, id, q.timeout, q.mark_waiting).await?;
    Ok(Json(res))
}

// =========================================================================
// Attachments (Shared by User JWT and Harness Token)
// =========================================================================

async fn store_harness_upload(
    st: &SharedState,
    user_id: Uuid,
    mut mp: Multipart,
) -> AppResult<Json<HarnessAttachmentView>> {
    let Some(_storage) = crate::backup::storage_operation(st) else {
        return Err(AppError::bad_gateway("系统维护中"));
    };
    let (quota_mb, quota_bytes, used_bytes) = upload_quota(st, user_id).await?;
    let mut rd = read_upload(
        &st.cfg.files_dir,
        &mut mp,
        st.cfg.upload_max_bytes,
        quota_bytes,
        used_bytes,
        &["session_id"],
    )
    .await?;
    if rd.over_quota {
        return Err(AppError::payload_too_large(quota_message(
            used_bytes, quota_mb,
        )));
    }
    let session_id: Uuid = rd
        .fields
        .get("session_id")
        .and_then(|s| Uuid::parse_str(s.trim()).ok())
        .ok_or_else(|| AppError::bad_request("缺少有效的 session_id"))?;
    let _ = load_session_view(&st.pool, session_id, user_id).await?;

    let tmp = rd
        .file
        .take()
        .filter(|f| f.size > 0)
        .ok_or_else(|| AppError::bad_request("文件不能为空"))?;
    let storage_name = format!("harn-{}", Uuid::new_v4().simple());
    let dest = std::path::Path::new(&st.cfg.files_dir).join(&storage_name);
    tokio::fs::rename(&tmp.path, &dest)
        .await
        .map_err(|e| AppError::internal(format!("save harness file: {e}")))?;
    let size = tmp.size as i64;
    std::mem::forget(tmp);

    let file_name = rd.file_name.chars().take(200).collect::<String>();
    let mime = rd.mime.chars().take(120).collect::<String>();
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO harness_attachments (user_id, session_id, file_name, mime, size, storage_path)
         VALUES ($1, $2, $3, $4, $5, $6)
         RETURNING id",
    )
    .bind(user_id)
    .bind(session_id)
    .bind(&file_name)
    .bind(&mime)
    .bind(size)
    .bind(&storage_name)
    .fetch_one(&st.pool)
    .await?;

    Ok(Json(HarnessAttachmentView {
        id,
        file_name,
        mime,
        size,
    }))
}

pub(super) async fn upload_user_harness_file(
    State(st): State<SharedState>,
    headers: HeaderMap,
    mp: Multipart,
) -> AppResult<Json<HarnessAttachmentView>> {
    let uid = uid_of(&headers, &st).await?;
    store_harness_upload(&st, uid, mp).await
}

pub(super) async fn upload_ext_harness_file(
    State(st): State<SharedState>,
    headers: HeaderMap,
    mp: Multipart,
) -> AppResult<Json<HarnessAttachmentView>> {
    let auth = require_harness_token(&st, &headers).await?;
    store_harness_upload(&st, auth.user_id, mp).await
}

#[derive(Deserialize)]
pub(super) struct HarnessFileQuery {
    dl: Option<u8>,
    token: Option<String>,
}

pub(super) async fn download_harness_file(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<HarnessFileQuery>,
    req: axum::extract::Request,
) -> AppResult<axum::response::Response> {
    let uid = if headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("Bearer ch_harn_"))
    {
        require_harness_token(&st, &headers).await?.user_id
    } else if let Some(ref jwt) = q.token {
        let mut fake = HeaderMap::new();
        if let Ok(val) = header::HeaderValue::from_str(&format!("Bearer {jwt}")) {
            fake.insert(header::AUTHORIZATION, val);
        }
        uid_of(&fake, &st).await?
    } else {
        uid_of(&headers, &st).await?
    };

    let row = sqlx::query_as::<_, (String, String, String)>(
        "SELECT file_name, mime, storage_path
           FROM harness_attachments
          WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(uid)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("附件不存在"))?;

    let path = stored_file_path(&st.cfg.files_dir, &row.2);
    let inline = q.dl != Some(1) && inline_safe(&row.1);
    let dispo = if inline {
        format!("inline; filename*=UTF-8''{}", pct_encode(&row.0))
    } else {
        format!("attachment; filename*=UTF-8''{}", pct_encode(&row.0))
    };
    serve_stored(path, req, &row.1, &dispo, FILE_CACHE_CONTROL).await
}

// =========================================================================
// Background TTL Sweeper
// =========================================================================

/// Clean up completed (`status = 'done'`) Harness sessions older than each user's
/// `harness_settings.auto_cleanup_days` (default 7 days; 0 = manual only).
pub async fn sweep_expired_harness_sessions(
    pool: &PgPool,
    files_dir: &str,
) -> Result<usize, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let expired_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT s.id
           FROM harness_sessions s
           LEFT JOIN harness_settings cfg ON cfg.user_id = s.user_id
          WHERE s.status = 'done'
            AND s.completed_at IS NOT NULL
            AND COALESCE(cfg.auto_cleanup_days, 7) > 0
            AND s.completed_at < now() - make_interval(days => COALESCE(cfg.auto_cleanup_days, 7))
          LIMIT 500",
    )
    .fetch_all(&mut *tx)
    .await?;

    if expired_ids.is_empty() {
        tx.rollback().await?;
        return Ok(0);
    }

    let paths: Vec<String> = sqlx::query_scalar(
        "SELECT storage_path FROM harness_attachments WHERE session_id = ANY($1)",
    )
    .bind(&expired_ids)
    .fetch_all(&mut *tx)
    .await?;

    let deleted = sqlx::query("DELETE FROM harness_sessions WHERE id = ANY($1)")
        .bind(&expired_ids)
        .execute(&mut *tx)
        .await?
        .rows_affected() as usize;
    tx.commit().await?;

    for p in paths {
        let full = stored_file_path(files_dir, &p);
        let _ = std::fs::remove_file(full);
    }
    Ok(deleted)
}
