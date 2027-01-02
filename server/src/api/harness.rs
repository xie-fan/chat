//! 每台机器共享一个只读通知频道。预检和正式发送使用同一套在场规则，
//! 正式发送在用户锁内重新读取策略和在场机器，跳过时不创建频道。

use super::*;
use rand_core::{OsRng, RngCore};
use sqlx::{PgConnection, PgPool};
use std::sync::atomic::Ordering;
use std::time::Duration;

const MAX_TOKENS_PER_USER: i64 = 50;
const MAX_CONTENT_CHARS: usize = 16_000;
const MAX_NATIVE_ID_CHARS: usize = 256;
const MAX_NATIVE_TURN_ID_CHARS: usize = 128;
const MAX_NATIVE_PATH_CHARS: usize = 512;
const MAX_NATIVE_WORKSPACE_PATHS: usize = 16;
const MAX_NATIVE_FULL_TEXT_CHARS: usize = 64_000;

#[derive(Serialize, sqlx::FromRow)]
pub(super) struct HarnessMachineView {
    id: Uuid,
    name: String,
    send_policy: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    host_id: Option<Uuid>,
    #[sqlx(skip)]
    online: bool,
    is_present: bool,
    last_used_at: Option<DateTime<Utc>>,
    last_message_at: Option<DateTime<Utc>>,
    last_message_preview: String,
    last_message_kind: Option<String>,
    unread_count: i64,
    message_count: i64,
    created_at: DateTime<Utc>,
}

#[derive(Serialize, Deserialize, sqlx::FromRow)]
pub(super) struct HarnessAttachmentView {
    id: Uuid,
    file_name: String,
    mime: String,
    size: i64,
}

#[derive(Serialize, sqlx::FromRow)]
pub(super) struct HarnessMessageView {
    id: Uuid,
    machine_id: Uuid,
    seq: i64,
    kind: String,
    harness_name: String,
    project_name: String,
    task_title: String,
    content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    attachment: Option<sqlx::types::Json<HarnessAttachmentView>>,
    created_at: DateTime<Utc>,
}

#[derive(Serialize, sqlx::FromRow)]
pub(super) struct Presence {
    present_token_id: Option<Uuid>,
    present_updated_at: Option<DateTime<Utc>>,
}

#[derive(Serialize, sqlx::FromRow)]
pub(super) struct HarnessSettingsView {
    auto_cleanup_days: i32,
    #[sqlx(flatten)]
    #[serde(flatten)]
    presence: Presence,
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

fn broadcast_machine(st: &SharedState, uid: Uuid, machine: &HarnessMachineView) {
    broadcast_harness_event(st, uid, "machine_upserted", json!({ "machine": machine }));
}

fn broadcast_presence(st: &SharedState, uid: Uuid, presence: &Presence) {
    broadcast_harness_event(st, uid, "presence_updated", json!(presence));
}

async fn settings_for(db: &mut PgConnection, uid: Uuid) -> AppResult<HarnessSettingsView> {
    Ok(sqlx::query_as(
        "SELECT COALESCE(s.auto_cleanup_days, 7) AS auto_cleanup_days,
                s.present_token_id, s.present_updated_at
           FROM users u LEFT JOIN harness_settings s ON s.user_id = u.id
          WHERE u.id = $1",
    )
    .bind(uid)
    .fetch_one(db)
    .await?)
}

// 清空或过期后仍保留序号高水位，未读数和最后一条消息只看尚存的行。
async fn machines(
    st: &SharedState,
    db: &mut PgConnection,
    uid: Uuid,
    id: Option<Uuid>,
) -> AppResult<Vec<HarnessMachineView>> {
    let mut rows = sqlx::query_as::<_, HarnessMachineView>(
        "SELECT t.id, t.name, t.send_policy, t.created_at, t.last_used_at,
                CASE WHEN t.host_id IS NOT NULL
                      AND EXISTS (
                          SELECT 1 FROM acp_host_grants g
                           WHERE g.host_id = t.host_id
                             AND g.user_id = t.user_id
                             AND g.role IN ('owner', 'operator')
                      )
                      AND EXISTS (
                          SELECT 1 FROM acp_host_grants og
                            JOIN users ou ON ou.id = og.user_id
                           WHERE og.host_id = t.host_id
                             AND og.role = 'owner'
                             AND ou.disabled_at IS NULL
                      )
                      AND EXISTS (
                          SELECT 1 FROM acp_host_tokens ht
                           WHERE ht.host_id = t.host_id
                             AND ht.revoked_at IS NULL
                             AND (ht.expires_at IS NULL OR ht.expires_at > now())
                      )
                     THEN t.host_id
                     ELSE NULL
                END AS host_id,
                COALESCE(cfg.present_token_id = t.id, false) AS is_present,
                latest.created_at AS last_message_at, latest.kind AS last_message_kind,
                COALESCE(s.last_message_preview, '') AS last_message_preview,
                counts.message_count, counts.unread_count
           FROM harness_tokens t
           LEFT JOIN harness_settings cfg ON cfg.user_id = t.user_id
           LEFT JOIN harness_sessions s ON s.user_id = t.user_id
                AND s.token_id = t.id AND s.is_machine_channel
           LEFT JOIN LATERAL (
               SELECT m.created_at, m.kind FROM harness_messages m
                WHERE m.session_id = s.id ORDER BY m.seq DESC LIMIT 1
           ) latest ON true
           CROSS JOIN LATERAL (
               SELECT count(*) AS message_count,
                      count(*) FILTER (WHERE m.seq > s.user_read_seq) AS unread_count
                 FROM harness_messages m WHERE m.session_id = s.id
           ) counts
          WHERE t.user_id = $1 AND ($2::uuid IS NULL OR t.id = $2)
          ORDER BY last_message_at DESC NULLS LAST, t.created_at DESC",
    )
    .bind(uid)
    .bind(id)
    .fetch_all(db)
    .await?;
    for row in &mut rows {
        row.online = st.harness_machine_conns.contains_key(&row.id);
    }
    Ok(rows)
}

async fn machine(
    st: &SharedState,
    db: &mut PgConnection,
    uid: Uuid,
    id: Uuid,
) -> AppResult<HarnessMachineView> {
    machines(st, db, uid, Some(id))
        .await?
        .pop()
        .ok_or_else(|| AppError::not_found("机器不存在"))
}

async fn owns_machine(db: &mut PgConnection, uid: Uuid, id: Uuid) -> AppResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM harness_tokens WHERE user_id = $1 AND id = $2)",
    )
    .bind(uid)
    .bind(id)
    .fetch_one(db)
    .await?)
}

#[derive(Serialize)]
pub(super) struct MachineList {
    #[serde(flatten)]
    settings: HarnessSettingsView,
    machines: Vec<HarnessMachineView>,
}

pub(super) async fn list_machines(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<MachineList>> {
    let uid = uid_of(&headers, &st).await?;
    let _guard = st.lock_harness(uid).await;
    let mut db = st.pool.acquire().await?;
    Ok(Json(MachineList {
        settings: settings_for(&mut db, uid).await?,
        machines: machines(&st, &mut db, uid, None).await?,
    }))
}

#[derive(Deserialize)]
pub(super) struct CreateMachineReq {
    name: String,
}

pub(super) async fn create_machine(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<CreateMachineReq>,
) -> AppResult<(StatusCode, Json<Value>)> {
    let uid = uid_of(&headers, &st).await?;
    let name = sanitize_label(&req.name, "机器名称", 60, true)?;
    let _guard = st.lock_harness(uid).await;
    let mut tx = st.pool.begin().await?;
    let token = new_harness_token();
    let id = sqlx::query_scalar(
        "INSERT INTO harness_tokens (user_id, name, token)
         SELECT $1, $2, $3 WHERE (SELECT count(*) FROM harness_tokens WHERE user_id = $1) < $4
         RETURNING id",
    )
    .bind(uid)
    .bind(name)
    .bind(&token)
    .bind(MAX_TOKENS_PER_USER)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::bad_request(format!("最多注册 {MAX_TOKENS_PER_USER} 台机器")))?;
    let view = machine(&st, &mut tx, uid, id).await?;
    tx.commit().await?;
    broadcast_machine(&st, uid, &view);
    Ok((
        StatusCode::CREATED,
        Json(json!({ "machine": view, "token": token })),
    ))
}

#[derive(Deserialize)]
pub(super) struct PatchMachineReq {
    name: Option<String>,
    send_policy: Option<String>,
}

pub(super) async fn patch_machine(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<PatchMachineReq>,
) -> AppResult<Json<HarnessMachineView>> {
    let uid = uid_of(&headers, &st).await?;
    let name = req
        .name
        .as_deref()
        .map(|n| sanitize_label(n, "机器名称", 60, true))
        .transpose()?;
    if !matches!(
        req.send_policy.as_deref(),
        None | Some("auto" | "always" | "muted")
    ) {
        return Err(AppError::bad_request(
            "send_policy 仅支持 auto / always / muted",
        ));
    }
    let _guard = st.lock_harness(uid).await;
    let mut tx = st.pool.begin().await?;
    sqlx::query(
        "UPDATE harness_tokens SET name = COALESCE($3, name), send_policy = COALESCE($4, send_policy)
          WHERE user_id = $1 AND id = $2 RETURNING id",
    )
    .bind(uid)
    .bind(id)
    .bind(&name)
    .bind(req.send_policy)
    .fetch_one(&mut *tx)
    .await?;
    if let Some(name) = name {
        sqlx::query(
            "UPDATE harness_sessions SET machine_name = $3, updated_at = now()
              WHERE user_id = $1 AND token_id = $2 AND is_machine_channel",
        )
        .bind(uid)
        .bind(id)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    }
    let view = machine(&st, &mut tx, uid, id).await?;
    tx.commit().await?;
    broadcast_machine(&st, uid, &view);
    Ok(Json(view))
}

pub(super) async fn get_settings(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<HarnessSettingsView>> {
    let uid = uid_of(&headers, &st).await?;
    let mut db = st.pool.acquire().await?;
    Ok(Json(settings_for(&mut db, uid).await?))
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
    let row = sqlx::query_as(
        "INSERT INTO harness_settings (user_id, auto_cleanup_days) VALUES ($1, $2)
         ON CONFLICT (user_id) DO UPDATE SET auto_cleanup_days = $2, updated_at = now()
         RETURNING auto_cleanup_days, present_token_id, present_updated_at",
    )
    .bind(uid)
    .bind(req.auto_cleanup_days)
    .fetch_one(&st.pool)
    .await?;
    Ok(Json(row))
}

#[derive(Deserialize)]
pub(super) struct PresenceReq {
    token_id: Option<Uuid>,
}

pub(super) async fn put_presence(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<PresenceReq>,
) -> AppResult<Json<Presence>> {
    let uid = uid_of(&headers, &st).await?;
    let _guard = st.lock_harness(uid).await;
    let mut tx = st.pool.begin().await?;
    if let Some(id) = req.token_id {
        if !owns_machine(&mut tx, uid, id).await? {
            return Err(AppError::not_found("机器不存在"));
        }
    }
    let prev_present_token_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT present_token_id FROM harness_settings WHERE user_id = $1 FOR UPDATE",
    )
    .bind(uid)
    .fetch_optional(&mut *tx)
    .await?
    .flatten();
    let presence = sqlx::query_as(
        "INSERT INTO harness_settings (user_id, present_token_id, present_updated_at)
         VALUES ($1, $2, now())
         ON CONFLICT (user_id) DO UPDATE
            SET present_token_id = $2, present_updated_at = now(), updated_at = now()
         RETURNING present_token_id, present_updated_at",
    )
    .bind(uid)
    .bind(req.token_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    broadcast_presence(&st, uid, &presence);
    drop(_guard);
    if let Some(left_id) = prev_present_token_id.filter(|&prev| Some(prev) != req.token_id) {
        crate::personal_agent::dispatch_deferred_approval_reminders(&st, uid, left_id).await;
    }
    Ok(Json(presence))
}

async fn cas_away(db: &mut PgConnection, uid: Uuid, id: Uuid) -> AppResult<Option<Presence>> {
    Ok(sqlx::query_as(
        "UPDATE harness_settings
            SET present_token_id = NULL, present_updated_at = now(), updated_at = now()
          WHERE user_id = $1 AND present_token_id = $2
          RETURNING present_token_id, present_updated_at",
    )
    .bind(uid)
    .bind(id)
    .fetch_optional(db)
    .await?)
}

#[derive(Deserialize)]
pub(super) struct AwayReq {
    token_id: Uuid,
}

#[derive(Serialize)]
pub(super) struct AwayResult {
    cleared: bool,
    #[serde(flatten)]
    presence: Presence,
}

async fn away(st: &SharedState, uid: Uuid, id: Uuid) -> AppResult<Json<AwayResult>> {
    let _guard = st.lock_harness(uid).await;
    let mut db = st.pool.acquire().await?;
    let changed = cas_away(&mut db, uid, id).await?;
    let cleared = changed.is_some();
    let presence = match changed {
        Some(presence) => {
            broadcast_presence(st, uid, &presence);
            presence
        }
        None => settings_for(&mut db, uid).await?.presence,
    };
    drop(db);
    drop(_guard);
    if cleared {
        crate::personal_agent::dispatch_deferred_approval_reminders(st, uid, id).await;
    }
    Ok(Json(AwayResult { cleared, presence }))
}

pub(super) async fn presence_away(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<AwayReq>,
) -> AppResult<Json<AwayResult>> {
    let uid = uid_of(&headers, &st).await?;
    away(&st, uid, req.token_id).await
}

// 用户读取通知及清理频道

#[derive(Deserialize)]
pub(super) struct ListMessagesQuery {
    before_seq: Option<i64>,
    after_seq: Option<i64>,
    limit: Option<i64>,
}

pub(super) async fn list_messages(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<ListMessagesQuery>,
) -> AppResult<Json<Vec<HarnessMessageView>>> {
    let uid = uid_of(&headers, &st).await?;
    let mut db = st.pool.acquire().await?;
    if !owns_machine(&mut db, uid, id).await? {
        return Err(AppError::not_found("机器不存在"));
    }
    let order = if q.after_seq.is_some() { "ASC" } else { "DESC" };
    let mut rows = sqlx::query_as::<_, HarnessMessageView>(&format!(
        "SELECT m.id, s.token_id AS machine_id, m.seq, m.kind, m.harness_name,
                m.project_name, m.task_title, m.content, m.created_at,
                CASE WHEN a.id IS NOT NULL THEN jsonb_build_object(
                    'id', a.id, 'file_name', a.file_name, 'mime', a.mime, 'size', a.size)
                END AS attachment
           FROM harness_sessions s JOIN harness_messages m ON m.session_id = s.id
           LEFT JOIN harness_attachments a ON a.id = m.attachment_id AND a.session_id = s.id
          WHERE s.user_id = $1 AND s.token_id = $2 AND s.is_machine_channel
            AND ($3::bigint IS NULL OR m.seq < $3)
            AND ($4::bigint IS NULL OR m.seq > $4)
          ORDER BY m.seq {order} LIMIT $5"
    ))
    .bind(uid)
    .bind(id)
    .bind(q.before_seq)
    .bind(q.after_seq)
    .bind(q.limit.unwrap_or(100).clamp(1, 200))
    .fetch_all(&mut *db)
    .await?;
    if q.after_seq.is_none() {
        rows.reverse();
    }
    Ok(Json(rows))
}

pub(super) async fn mark_read(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> AppResult<Json<HarnessMachineView>> {
    let uid = uid_of(&headers, &st).await?;
    let _guard = st.lock_harness(uid).await;
    let mut tx = st.pool.begin().await?;
    sqlx::query(
        "UPDATE harness_sessions SET user_read_seq = last_seq, updated_at = now()
          WHERE user_id = $1 AND token_id = $2 AND is_machine_channel",
    )
    .bind(uid)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    let view = machine(&st, &mut tx, uid, id).await?;
    tx.commit().await?;
    crate::push::clear_harness(&st, uid, id);
    broadcast_machine(&st, uid, &view);
    Ok(Json(view))
}

async fn remove_files(files_dir: &str, paths: Vec<String>) {
    for path in paths {
        if let Err(e) = tokio::fs::remove_file(stored_file_path(files_dir, &path)).await {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(error = %e, "failed to delete harness file");
            }
        }
    }
}

async fn clear_channel(db: &mut PgConnection, uid: Uuid, id: Uuid) -> AppResult<Vec<String>> {
    let channel: Option<Uuid> = sqlx::query_scalar(
        "UPDATE harness_sessions
            SET user_read_seq = last_seq, last_message_preview = '', updated_at = now()
          WHERE user_id = $1 AND token_id = $2 AND is_machine_channel
          RETURNING id",
    )
    .bind(uid)
    .bind(id)
    .fetch_optional(&mut *db)
    .await?;
    let Some(channel) = channel else {
        return Ok(Vec::new());
    };
    sqlx::query("DELETE FROM harness_messages WHERE session_id = $1")
        .bind(channel)
        .execute(&mut *db)
        .await?;
    Ok(sqlx::query_scalar(
        "DELETE FROM harness_attachments WHERE session_id = $1 RETURNING storage_path",
    )
    .bind(channel)
    .fetch_all(db)
    .await?)
}

pub(super) async fn clear_messages(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> AppResult<Json<HarnessMachineView>> {
    let uid = uid_of(&headers, &st).await?;
    let _guard = st.lock_harness(uid).await;
    let mut tx = st.pool.begin().await?;
    let paths = clear_channel(&mut tx, uid, id).await?;
    let view = machine(&st, &mut tx, uid, id).await?;
    tx.commit().await?;
    crate::push::clear_harness(&st, uid, id);
    broadcast_harness_event(&st, uid, "machine_cleared", json!({ "machine_id": id }));
    broadcast_machine(&st, uid, &view);
    drop(_guard);
    remove_files(&st.cfg.files_dir, paths).await;
    Ok(Json(view))
}

pub(super) async fn delete_machine(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> AppResult<StatusCode> {
    let uid = uid_of(&headers, &st).await?;
    let _guard = st.lock_harness(uid).await;
    let mut tx = st.pool.begin().await?;
    let paths = clear_channel(&mut tx, uid, id).await?;
    sqlx::query(
        "DELETE FROM harness_sessions WHERE user_id = $1 AND token_id = $2 AND is_machine_channel",
    )
    .bind(uid)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    // 必须先做 CAS；外键的 ON DELETE SET NULL 无法更新在场时间。
    let presence = cas_away(&mut tx, uid, id).await?;
    crate::personal_agent::resolve_machine_reminders_in_tx(&mut tx, uid, id).await?;
    sqlx::query("DELETE FROM harness_tokens WHERE user_id = $1 AND id = $2 RETURNING id")
        .bind(uid)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;

    st.harness_disconnects.remove(&id);
    if let Some((_, conns)) = st.harness_machine_conns.remove(&id) {
        for conn in conns {
            st.harness_conn_machine.remove(&conn);
        }
    }
    crate::push::clear_harness(&st, uid, id);
    broadcast_harness_event(&st, uid, "machine_deleted", json!({ "machine_id": id }));
    if let Some(presence) = presence {
        broadcast_presence(&st, uid, &presence);
    }
    drop(_guard);
    remove_files(&st.cfg.files_dir, paths).await;
    Ok(StatusCode::NO_CONTENT)
}

// 桌面端内部接口。鉴权和预检只读，成功发送才刷新 last_used_at。

#[derive(sqlx::FromRow)]
struct Client {
    user_id: Uuid,
    token_id: Uuid,
}

async fn require_client(st: &SharedState, headers: &HeaderMap) -> AppResult<Client> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| s.starts_with("ch_harn_"))
        .ok_or_else(|| AppError::unauthorized("缺少 Harness 机器令牌"))?;
    let (user_id, token_id, disabled): (Uuid, Uuid, bool) = sqlx::query_as(
        "SELECT t.user_id, t.id, u.disabled_at IS NOT NULL
           FROM harness_tokens t JOIN users u ON u.id = t.user_id WHERE t.token = $1",
    )
    .bind(token)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::unauthorized("无效的 Harness 机器令牌"))?;
    if disabled {
        return Err(AppError::forbidden("账号已禁用"));
    }
    Ok(Client { user_id, token_id })
}

#[derive(sqlx::FromRow, Serialize)]
struct ClientState {
    machine_id: Uuid,
    name: String,
    send_policy: String,
    present_token_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    host_id: Option<Uuid>,
    #[serde(skip)]
    present_machine: Option<String>,
}

impl Client {
    async fn state(&self, db: &mut PgConnection) -> AppResult<ClientState> {
        sqlx::query_as(
            "SELECT t.id AS machine_id, t.name, t.send_policy, cfg.present_token_id,
                    CASE WHEN t.host_id IS NOT NULL
                          AND EXISTS (
                              SELECT 1 FROM acp_host_grants g
                               WHERE g.host_id = t.host_id
                                 AND g.user_id = t.user_id
                                 AND g.role IN ('owner', 'operator')
                          )
                          AND EXISTS (
                              SELECT 1 FROM acp_host_grants og
                                JOIN users ou ON ou.id = og.user_id
                               WHERE og.host_id = t.host_id
                                 AND og.role = 'owner'
                                 AND ou.disabled_at IS NULL
                          )
                          AND EXISTS (
                              SELECT 1 FROM acp_host_tokens ht
                               WHERE ht.host_id = t.host_id
                                 AND ht.revoked_at IS NULL
                                 AND (ht.expires_at IS NULL OR ht.expires_at > now())
                          )
                         THEN t.host_id
                         ELSE NULL
                    END AS host_id,
                    p.name AS present_machine
               FROM harness_tokens t
               LEFT JOIN harness_settings cfg ON cfg.user_id = t.user_id
               LEFT JOIN harness_tokens p ON p.id = cfg.present_token_id AND p.user_id = t.user_id
              WHERE t.user_id = $1 AND t.id = $2",
        )
        .bind(self.user_id)
        .bind(self.token_id)
        .fetch_optional(db)
        .await?
        .ok_or_else(|| AppError::unauthorized("机器已删除"))
    }

    async fn channel(&self, db: &mut PgConnection, name: &str) -> AppResult<(Uuid, i64)> {
        sqlx::query(
            "INSERT INTO harness_sessions
                 (user_id, token_id, machine_name, project_name, session_name, is_machine_channel)
             VALUES ($1, $2, $3, '', '', true)
             ON CONFLICT (user_id, token_id) WHERE is_machine_channel AND token_id IS NOT NULL
             DO NOTHING",
        )
        .bind(self.user_id)
        .bind(self.token_id)
        .bind(name)
        .execute(&mut *db)
        .await?;
        Ok(sqlx::query_as(
            "SELECT id, last_seq FROM harness_sessions
              WHERE user_id = $1 AND token_id = $2 AND is_machine_channel FOR UPDATE",
        )
        .bind(self.user_id)
        .bind(self.token_id)
        .fetch_one(db)
        .await?)
    }
}

pub(super) async fn whoami(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    let client = require_client(&st, &headers).await?;
    let mut db = st.pool.acquire().await?;
    Ok(Json(json!(client.state(&mut db).await?)))
}

pub(super) async fn client_away(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<AwayResult>> {
    let client = require_client(&st, &headers).await?;
    away(&st, client.user_id, client.token_id).await
}

#[derive(Deserialize)]
pub(super) struct NotificationOptions {
    kind: Option<String>,
    #[serde(default)]
    force: bool,
}

struct Decision {
    allowed: bool,
    reason: &'static str,
}

impl NotificationOptions {
    fn kind(&self) -> &str {
        self.kind.as_deref().unwrap_or("done")
    }

    fn decide(&self, state: &ClientState) -> AppResult<Decision> {
        if !matches!(self.kind(), "done" | "question" | "approval") {
            return Err(AppError::bad_request(
                "kind 仅支持 done / question / approval",
            ));
        }
        let (allowed, reason) = match state.send_policy.as_str() {
            _ if self.force => (true, "force"),
            _ if self.kind() == "approval" => (true, "approval"),
            "always" => (true, "policy_always"),
            "muted" => (false, "machine_muted"),
            _ if state.present_token_id == Some(state.machine_id) => {
                (false, "user_present_on_machine")
            }
            _ => (true, "user_away_from_machine"),
        };
        Ok(Decision { allowed, reason })
    }
}

#[derive(Deserialize)]
pub(super) struct PreflightReq {
    #[serde(default)]
    harness: Option<String>,
    #[serde(flatten)]
    options: NotificationOptions,
}

pub(super) async fn preflight(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<PreflightReq>,
) -> AppResult<Json<Value>> {
    let client = require_client(&st, &headers).await?;
    let mut db = st.pool.acquire().await?;
    let state = client.state(&mut db).await?;
    let decision = req.options.decide(&state)?;
    drop(db);
    if let Some(host_id) = state.host_id {
        if crate::personal_agent::check_harness_preflight_route(
            &st,
            client.user_id,
            host_id,
            req.harness.as_deref(),
        )
        .await?
        {
            return Ok(Json(json!({
                "allowed": true,
                "reason": "personal_agent_active",
                "route": "personal_agent",
                "notify_allowed": decision.allowed,
                "notify_reason": decision.reason,
                "machine": state.name,
                "present_machine": state.present_machine,
            })));
        }
    }
    Ok(Json(json!({
        "allowed": decision.allowed, "reason": decision.reason,
        "machine": state.name, "present_machine": state.present_machine,
    })))
}

// 预检和发送之间可能切换机器。只回收本机未引用的上传，重试不能删掉已发送的文件。
async fn discard_upload(
    db: &mut PgConnection,
    client: &Client,
    attachment: Uuid,
) -> AppResult<Option<String>> {
    let deleted: Option<(Uuid, String)> = sqlx::query_as(
        "DELETE FROM harness_attachments a USING harness_sessions s
          WHERE a.id = $3 AND a.user_id = $1 AND s.id = a.session_id
            AND s.user_id = $1 AND s.token_id = $2 AND s.is_machine_channel
            AND NOT EXISTS (SELECT 1 FROM harness_messages m WHERE m.attachment_id = a.id)
          RETURNING a.session_id, a.storage_path",
    )
    .bind(client.user_id)
    .bind(client.token_id)
    .bind(attachment)
    .fetch_optional(&mut *db)
    .await?;
    let Some((channel, path)) = deleted else {
        return Ok(None);
    };
    sqlx::query(
        "DELETE FROM harness_sessions s WHERE s.id = $1 AND s.last_seq = 0
            AND NOT EXISTS (SELECT 1 FROM harness_attachments WHERE session_id = s.id)",
    )
    .bind(channel)
    .execute(db)
    .await?;
    Ok(Some(path))
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NativeTextStatus {
    Truncated,
    SummaryOnly,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct NativeMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) root_conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) workspace_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) approval_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) full_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) text_status: Option<NativeTextStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source_runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) failed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) managed_task_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) managed_op_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) presented_on_native: Option<bool>,
}

fn clean_native_token(raw: Option<String>, field: &str, max: usize) -> AppResult<Option<String>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let s = raw.trim();
    if s.is_empty() {
        return Ok(None);
    }
    if s.chars().any(char::is_control) || s.chars().count() > max {
        return Err(AppError::bad_request(format!("{field} 无效或超过 {max} 字符")));
    }
    Ok(Some(s.to_owned()))
}

impl NativeMeta {
    pub(crate) fn normalize(mut self) -> AppResult<Option<Self>> {
        for (slot, field) in [
            (&mut self.root_conversation_id, "native.root_conversation_id"),
            (&mut self.conversation_id, "native.conversation_id"),
            (&mut self.project_id, "native.project_id"),
            (&mut self.event_id, "native.event_id"),
            (&mut self.approval_id, "native.approval_id"),
        ] {
            *slot = clean_native_token(slot.take(), field, MAX_NATIVE_ID_CHARS)?;
        }
        self.turn_id =
            clean_native_token(self.turn_id.take(), "native.turn_id", MAX_NATIVE_TURN_ID_CHARS)?;
        self.cwd = clean_native_token(self.cwd.take(), "native.cwd", MAX_NATIVE_PATH_CHARS)?;
        if self.workspace_paths.len() > MAX_NATIVE_WORKSPACE_PATHS {
            return Err(AppError::bad_request(format!(
                "native.workspace_paths 不能超过 {MAX_NATIVE_WORKSPACE_PATHS} 项"
            )));
        }
        let mut paths = Vec::with_capacity(self.workspace_paths.len());
        for raw in self.workspace_paths.drain(..) {
            if let Some(p) = clean_native_token(Some(raw), "native.workspace_paths", MAX_NATIVE_PATH_CHARS)? {
                if !paths.contains(&p) {
                    paths.push(p);
                }
            }
        }
        self.workspace_paths = paths;
        self.full_text = match self.full_text.take() {
            Some(t) if t.trim().is_empty() => None,
            Some(t) if t.chars().count() > MAX_NATIVE_FULL_TEXT_CHARS => {
                return Err(AppError::bad_request(format!(
                    "native.full_text 不能超过 {MAX_NATIVE_FULL_TEXT_CHARS} 字符"
                )));
            }
            other => other,
        };
        if matches!(self.text_status, Some(NativeTextStatus::SummaryOnly)) && self.full_text.is_some()
            || matches!(self.text_status, Some(NativeTextStatus::Truncated)) && self.full_text.is_none()
        {
            return Err(AppError::bad_request("native.text_status 与 native.full_text 冲突"));
        }
        self.source_runtime = match self.source_runtime.take() {
            Some(raw) => {
                let s = raw.trim();
                if s.is_empty() {
                    None
                } else if matches!(s, "antigravity_desktop" | "antigravity_cli") {
                    Some(s.to_owned())
                } else {
                    return Err(AppError::bad_request("native.source_runtime 无效"));
                }
            }
            None => None,
        };
        let empty = self.root_conversation_id.is_none()
            && self.conversation_id.is_none()
            && self.project_id.is_none()
            && self.workspace_paths.is_empty()
            && self.cwd.is_none()
            && self.turn_id.is_none()
            && self.event_id.is_none()
            && self.approval_id.is_none()
            && self.full_text.is_none()
            && self.text_status.is_none()
            && self.source_runtime.is_none()
            && self.failed.is_none()
            && self.managed_task_id.is_none()
            && self.managed_op_id.is_none()
            && self.presented_on_native.is_none();
        Ok((!empty).then_some(self))
    }

    fn into_pa_hook_meta(self) -> crate::personal_agent::HookNativeMeta {
        crate::personal_agent::HookNativeMeta {
            root_conversation_id: self.root_conversation_id,
            conversation_id: self.conversation_id,
            project_id: self.project_id,
            workspace_paths: self.workspace_paths,
            cwd: self.cwd,
            turn_id: self.turn_id,
            event_id: self.event_id,
            approval_id: self.approval_id,
            full_text: self.full_text,
            text_status: self.text_status.map(|s| match s {
                NativeTextStatus::Truncated => "truncated".to_string(),
                NativeTextStatus::SummaryOnly => "summary_only".to_string(),
            }),
            source_runtime: self.source_runtime,
            failed: self.failed,
            managed_task_id: self.managed_task_id,
            managed_op_id: self.managed_op_id,
            presented_on_native: self.presented_on_native,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct NotifyReq {
    project: String,
    title: String,
    content: String,
    harness: Option<String>,
    attachment_id: Option<Uuid>,
    #[serde(default)]
    native: Option<NativeMeta>,
    #[serde(flatten)]
    options: NotificationOptions,
}

pub(super) async fn notify(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<NotifyReq>,
) -> AppResult<Json<Value>> {
    let client = require_client(&st, &headers).await?;
    let uid = client.user_id;
    let id = client.token_id;
    let normalized_native = req
        .native
        .map(NativeMeta::normalize)
        .transpose()?
        .flatten();
    let state = {
        let _guard = st.lock_harness(uid).await;
        let mut db = st.pool.acquire().await?;
        client.state(&mut db).await?
    };
    let decision = req.options.decide(&state)?;
    let kind = req.options.kind().to_owned();
    let _ = decision;

    // 已配对宿主在落库旧机器频道前先裁决是否归属个人 Agent：
    // 命中个人 Agent 时直接登记任务事件或来源提示，绝不再写入旧 harness_messages 或触发旧频道推送。
    // 若宿主的授权/令牌/绑定已被撤销（state.host_id == None），但 Hook 携带了可定位受控任务的原生标识，
    // 仍先尝试仅对已有在途 PA 操作收尾释放或幂等重放，绝不把停用/撤权后仍在途收尾的载荷泄漏到旧频道。
    let has_pa_locator = normalized_native.as_ref().is_some_and(|n| {
        n.root_conversation_id.is_some()
            || n.conversation_id.is_some()
            || n.managed_task_id.is_some()
    });
    if state.host_id.is_some() || has_pa_locator {
        let project_label: String = req.project.trim().chars().take(80).collect();
        let title_label: String = req.title.trim().chars().take(120).collect();
        let harness_label: String = req
            .harness
            .as_deref()
            .unwrap_or("")
            .trim()
            .chars()
            .take(60)
            .collect();
        // 短 Hook 未携带 native.full_text 时必须保留原始前后空格与 CRLF（仅全空白判空，摘要才 trim）。
        let content_raw: String = if req.content.trim().is_empty() {
            String::new()
        } else {
            req.content.chars().take(MAX_CONTENT_CHARS).collect()
        };
        let hook_in = crate::personal_agent::HarnessNotifyIn {
            owner_id: uid,
            host_id: state.host_id.unwrap_or_else(Uuid::nil),
            token_id: id,
            machine_name: state.name.clone(),
            send_policy: state.send_policy.clone(),
            is_present_on_machine: state.present_token_id == Some(state.machine_id),
            kind: kind.clone(),
            force: req.options.force,
            harness_name: harness_label,
            project_label,
            title: title_label,
            content: content_raw,
            attachment_id: req.attachment_id,
            native: normalized_native.map(NativeMeta::into_pa_hook_meta),
        };
        let pa_outcome = if state.host_id.is_some() {
            crate::personal_agent::ingest_harness_notify(&st, hook_in).await?
        } else {
            crate::personal_agent::try_settle_revoked_pa_hook_without_host_binding(&st, hook_in)
                .await?
        };

        match pa_outcome {
            crate::personal_agent::HarnessNotifyRouteOutcome::ControlledTask {
                task_id,
                event_id,
                operation_id,
                duplicate,
                created_task,
                notify_decision,
            } => {
                let _ = sqlx::query("UPDATE harness_tokens SET last_used_at = now() WHERE id = $1")
                    .bind(id)
                    .execute(&st.pool)
                    .await;
                return Ok(Json(json!({
                    "skipped": notify_decision.silent,
                    "routed": "personal_agent",
                    "notify_silent": notify_decision.silent,
                    "reason": notify_decision.reason,
                    "machine_id": id,
                    "machine": state.name,
                    "task_id": task_id,
                    "event_id": event_id,
                    "operation_id": operation_id,
                    "duplicate": duplicate,
                    "created_task": created_task,
                })));
            }
            crate::personal_agent::HarnessNotifyRouteOutcome::SourceOnlyNotice {
                message_id,
                duplicate,
                notify_decision,
            } => {
                let _ = sqlx::query("UPDATE harness_tokens SET last_used_at = now() WHERE id = $1")
                    .bind(id)
                    .execute(&st.pool)
                    .await;
                return Ok(Json(json!({
                    "skipped": notify_decision.silent,
                    "routed": "personal_agent_notice",
                    "notify_silent": notify_decision.silent,
                    "reason": notify_decision.reason,
                    "machine_id": id,
                    "machine": state.name,
                    "message_id": message_id,
                    "duplicate": duplicate,
                })));
            }
            crate::personal_agent::HarnessNotifyRouteOutcome::FallbackLegacy => {}
        }
    }

    let _guard = st.lock_harness(uid).await;
    let mut tx = st.pool.begin().await?;
    let state = client.state(&mut tx).await?;
    let decision = req.options.decide(&state)?;
    if !decision.allowed {
        let path = match req.attachment_id {
            Some(attachment) => discard_upload(&mut tx, &client, attachment).await?,
            None => None,
        };
        tx.commit().await?;
        drop(_guard);
        if let Some(path) = path {
            remove_files(&st.cfg.files_dir, vec![path]).await;
        }
        let hint = if decision.reason == "machine_muted" {
            "这台机器已静音。"
        } else {
            "用户正在使用这台机器。"
        };
        return Ok(Json(json!({
            "skipped": true, "reason": decision.reason, "machine": state.name, "hint": hint,
        })));
    }

    let project_name = sanitize_label(&req.project, "project", 80, true)?;
    let task_title = sanitize_label(&req.title, "title", 120, true)?;
    let harness_name = sanitize_label(req.harness.as_deref().unwrap_or(""), "harness", 60, false)?;
    let content = sanitize_label(
        &req.content,
        "content",
        MAX_CONTENT_CHARS,
        req.attachment_id.is_none(),
    )?;
    let (channel, last_seq) = client.channel(&mut tx, &state.name).await?;
    let attachment = if let Some(aid) = req.attachment_id {
        let file = sqlx::query_as::<_, HarnessAttachmentView>(
            "SELECT id, file_name, mime, size FROM harness_attachments
              WHERE id = $1 AND user_id = $2 AND session_id = $3",
        )
        .bind(aid)
        .bind(uid)
        .bind(channel)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::bad_request("附件不存在或不属于本机"))?;
        Some(sqlx::types::Json(file))
    } else {
        None
    };
    let seq = last_seq + 1;
    let (message_id, created_at) = sqlx::query_as(
        "INSERT INTO harness_messages
            (session_id, seq, sender, kind, harness_name, project_name, task_title, content, attachment_id)
         VALUES ($1, $2, 'harness', $3, $4, $5, $6, $7, $8)
         RETURNING id, created_at",
    )
    .bind(channel)
    .bind(seq)
    .bind(&kind)
    .bind(&harness_name)
    .bind(&project_name)
    .bind(&task_title)
    .bind(&content)
    .bind(req.attachment_id)
    .fetch_one(&mut *tx)
    .await?;
    let preview = make_preview(&content, attachment.as_ref().map(|a| a.file_name.as_str()));
    sqlx::query(
        "UPDATE harness_sessions
            SET last_seq = $2, last_message_preview = $3, last_message_at = $4, updated_at = now()
          WHERE id = $1",
    )
    .bind(channel)
    .bind(seq)
    .bind(&preview)
    .bind(created_at)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE harness_tokens SET last_used_at = now() WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let view = machine(&st, &mut tx, uid, id).await?;
    tx.commit().await?;
    drop(_guard);

    let message = HarnessMessageView {
        id: message_id,
        machine_id: id,
        seq,
        kind: kind.clone(),
        harness_name,
        project_name,
        task_title,
        content,
        attachment,
        created_at,
    };
    broadcast_harness_event(
        &st,
        uid,
        "message_created",
        json!({ "machine": view, "message": message }),
    );
    crate::push::schedule_harness(
        &st,
        uid,
        id,
        format!(
            "{} · {} · {}",
            state.name, message.project_name, message.task_title
        ),
        preview,
        kind != "done",
    );
    Ok(Json(json!({
        "skipped": false, "machine_id": id, "machine": state.name, "message": message,
    })))
}

pub(super) async fn upload_file(
    State(st): State<SharedState>,
    headers: HeaderMap,
    mut mp: Multipart,
) -> AppResult<Json<HarnessAttachmentView>> {
    let client = require_client(&st, &headers).await?;
    let start_epoch = st.restore_epoch.load(Ordering::Acquire);
    let quota_owner_id: Uuid =
        sqlx::query_scalar("SELECT COALESCE(bot_owner_id, id) FROM users WHERE id = $1")
            .bind(client.user_id)
            .fetch_one(&st.pool)
            .await?;
    let (quota_mb, quota_bytes, used_bytes) = upload_quota(&st, client.user_id).await?;
    let rd = read_upload_for_state(
        &st,
        &mut mp,
        st.cfg.upload_max_bytes,
        quota_bytes,
        used_bytes,
        &[],
    )
    .await?;
    let _guard = st.lock_harness(client.user_id).await;
    let mut tx = st.pool.begin().await?;
    sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(quota_owner_id)
        .fetch_one(&mut *tx)
        .await?;
    let auth_settings = settings::load(&mut *tx).await?;
    let auth_quota_bytes =
        (auth_settings.storage_quota_mb > 0).then(|| auth_settings.storage_quota_mb * 1024 * 1024);
    let auth_used = match auth_quota_bytes {
        Some(_) => domain::storage_used_with(&mut *tx, quota_owner_id).await?,
        None => 0,
    };
    if rd.over_quota {
        let msg = match auth_quota_bytes {
            Some(_) => quota_message(auth_used, auth_settings.storage_quota_mb),
            None => quota_message(used_bytes, quota_mb),
        };
        return Err(AppError::payload_too_large(msg));
    }
    if let Some(qb) = auth_quota_bytes {
        if auth_used.saturating_add(rd.file_size as i64) > qb {
            return Err(AppError::payload_too_large(quota_message(
                auth_used,
                auth_settings.storage_quota_mb,
            )));
        }
    }
    let tmp = rd
        .file
        .filter(|f| f.size > 0)
        .ok_or_else(|| AppError::bad_request("文件不能为空"))?;
    if st.maintenance.load(Ordering::Acquire)
        || st.restore_epoch.load(Ordering::Acquire) != start_epoch
    {
        return Err(AppError::coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "maintenance",
            "服务维护中，请稍后",
        ));
    }
    let state = client.state(&mut tx).await?;
    let (channel, _) = client.channel(&mut tx, &state.name).await?;
    let storage = format!("harn-{}", Uuid::new_v4().simple());
    let view = sqlx::query_as(
        "INSERT INTO harness_attachments (user_id, session_id, file_name, mime, size, storage_path)
         VALUES ($1, $2, $3, $4, $5, $6) RETURNING id, file_name, mime, size",
    )
    .bind(client.user_id)
    .bind(channel)
    .bind(rd.file_name.chars().take(200).collect::<String>())
    .bind(rd.mime.chars().take(120).collect::<String>())
    .bind(tmp.size as i64)
    .bind(&storage)
    .fetch_one(&mut *tx)
    .await?;
    let dest = stored_file_path(&st.cfg.files_dir, &storage);
    tokio::fs::rename(&tmp.path, &dest)
        .await
        .map_err(AppError::internal)?;
    let mut stored_guard = StoredFileGuard::new(vec![dest]);
    tx.commit().await?;
    stored_guard.disarm();
    Ok(Json(view))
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
    let uid = if let Some(ref jwt) = q.token {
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

// 每条用户 WS 至多绑定一台机器；机器最后一条连接离开才启动宽限期。

async fn publish_machine(st: &SharedState, uid: Uuid, id: Uuid) -> AppResult<()> {
    let mut db = st.pool.acquire().await?;
    let view = machine(st, &mut db, uid, id).await?;
    broadcast_machine(st, uid, &view);
    Ok(())
}

fn start_grace(st: &SharedState, uid: Uuid, id: Uuid) {
    let generation = Uuid::new_v4();
    st.harness_disconnects.insert(id, generation);
    let delay = st.harness_disconnect_grace_ms.load(Ordering::Relaxed);
    let weak = std::sync::Arc::downgrade(st);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(delay)).await;
        // 维护期间保留这一代定时器。恢复后先核对重连标记再做 CAS。
        while let Some(st) = weak.upgrade() {
            if !st
                .harness_disconnects
                .get(&id)
                .is_some_and(|g| *g == generation)
            {
                return;
            }
            let Some(_storage) = crate::backup::storage_operation(&st) else {
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            };
            let expired = {
                let _guard = st.lock_harness(uid).await;
                if st
                    .harness_disconnects
                    .remove_if(&id, |_, current| *current == generation)
                    .is_some()
                    && !st.harness_machine_conns.contains_key(&id)
                {
                    match expire_presence(&st, uid, id).await {
                        Ok(cleared) => cleared,
                        Err(e) => {
                            tracing::warn!(error = ?e, %id, "harness presence timeout failed");
                            false
                        }
                    }
                } else {
                    false
                }
            };
            if expired {
                crate::personal_agent::dispatch_deferred_approval_reminders(&st, uid, id).await;
            }
            return;
        }
    });
}

async fn expire_presence(st: &SharedState, uid: Uuid, id: Uuid) -> AppResult<bool> {
    let mut db = st.pool.acquire().await?;
    if let Some(presence) = cas_away(&mut db, uid, id).await? {
        broadcast_presence(st, uid, &presence);
        let view = machine(st, &mut db, uid, id).await?;
        broadcast_machine(st, uid, &view);
        return Ok(true);
    }
    Ok(false)
}

async fn detach(st: &SharedState, uid: Uuid, conn: Uuid) {
    let Some((_, (_, id))) = st.harness_conn_machine.remove(&conn) else {
        return;
    };
    let last = st.harness_machine_conns.remove_if_mut(&id, |_, conns| {
        conns.remove(&conn);
        conns.is_empty()
    });
    if last.is_some() {
        start_grace(st, uid, id);
        let Some(_storage) = crate::backup::storage_operation(st) else {
            return;
        };
        if let Err(e) = publish_machine(st, uid, id).await {
            tracing::warn!(error = ?e, %id, "harness offline event failed");
        }
    }
}

pub(crate) async fn bind(st: &SharedState, uid: Uuid, conn: Uuid, id: Uuid) {
    let _guard = st.lock_harness(uid).await;
    if st
        .harness_conn_machine
        .get(&conn)
        .is_some_and(|entry| entry.1 == id)
    {
        return;
    }
    let view = async {
        let mut db = st.pool.acquire().await?;
        machine(st, &mut db, uid, id).await
    }
    .await;
    let mut view = match view {
        Ok(view) => view,
        Err(AppError::NotFound(_)) => return,
        Err(e) => {
            tracing::warn!(error = ?e, %id, "harness bind failed");
            return;
        }
    };
    detach(st, uid, conn).await;
    st.harness_disconnects.remove(&id);
    st.harness_conn_machine.insert(conn, (uid, id));
    st.harness_machine_conns.entry(id).or_default().insert(conn);
    if !view.online {
        view.online = true;
        broadcast_machine(st, uid, &view);
    }
}

pub(crate) async fn unbind(st: &SharedState, uid: Uuid, conn: Uuid) {
    if st.harness_conn_machine.contains_key(&conn) {
        let _guard = st.lock_harness(uid).await;
        detach(st, uid, conn).await;
    }
}

/// 按消息时间清理机器频道，旧任务按完成或最后活动时间整条回收。0 天表示手动清理。
pub async fn sweep_expired_harness_sessions(
    pool: &PgPool,
    files_dir: &str,
) -> Result<usize, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let channels: Vec<(Uuid, DateTime<Utc>, bool)> = sqlx::query_as(
        "SELECT s.id, c.cutoff,
                NOT s.is_machine_channel AND COALESCE(s.completed_at, s.last_message_at) < c.cutoff
           FROM harness_sessions s
           LEFT JOIN harness_settings cfg ON cfg.user_id = s.user_id
           CROSS JOIN LATERAL (
               SELECT now() - make_interval(days => COALESCE(cfg.auto_cleanup_days, 7)) AS cutoff
           ) c
          WHERE COALESCE(cfg.auto_cleanup_days, 7) > 0 AND (
                (NOT s.is_machine_channel AND COALESCE(s.completed_at, s.last_message_at) < c.cutoff)
             OR EXISTS (SELECT 1 FROM harness_messages m WHERE m.session_id = s.id AND m.created_at < c.cutoff)
             OR EXISTS (SELECT 1 FROM harness_attachments a
                         WHERE a.session_id = s.id AND a.created_at < c.cutoff
                           AND NOT EXISTS (SELECT 1 FROM harness_messages m WHERE m.attachment_id = a.id)))
          LIMIT 500 FOR UPDATE OF s SKIP LOCKED",
    )
    .fetch_all(&mut *tx)
    .await?;
    let mut paths = Vec::new();
    let mut swept = 0;
    for (id, cutoff, legacy_expired) in channels {
        if legacy_expired {
            let files: Vec<String> = sqlx::query_scalar(
                "SELECT storage_path FROM harness_attachments WHERE session_id = $1",
            )
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
            paths.extend(files);
            sqlx::query("DELETE FROM harness_sessions WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            swept += 1;
            continue;
        }

        let removed: Vec<Option<Uuid>> = sqlx::query_scalar(
            "DELETE FROM harness_messages WHERE session_id = $1 AND created_at < $2
             RETURNING attachment_id",
        )
        .bind(id)
        .bind(cutoff)
        .fetch_all(&mut *tx)
        .await?;
        let files: Vec<String> = sqlx::query_scalar(
            "DELETE FROM harness_attachments a WHERE session_id = $1
                AND (created_at < $2 OR id = ANY($3))
                AND NOT EXISTS (SELECT 1 FROM harness_messages m WHERE m.attachment_id = a.id)
              RETURNING storage_path",
        )
        .bind(id)
        .bind(cutoff)
        .bind(&removed)
        .fetch_all(&mut *tx)
        .await?;
        paths.extend(files);
        if removed.is_empty() {
            continue;
        }
        swept += removed.len();
        let latest: Option<(String, Option<String>, DateTime<Utc>)> = sqlx::query_as(
            "SELECT m.content, a.file_name, m.created_at FROM harness_messages m
               LEFT JOIN harness_attachments a ON a.id = m.attachment_id
              WHERE m.session_id = $1 ORDER BY m.seq DESC LIMIT 1",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let (preview, at) = match latest {
            Some((text, file, at)) => (make_preview(&text, file.as_deref()), Some(at)),
            None => (String::new(), None),
        };
        sqlx::query(
            "UPDATE harness_sessions SET last_message_preview = $2,
                    last_message_at = COALESCE($3, last_message_at),
                    user_read_seq = CASE WHEN $3 IS NULL THEN last_seq ELSE user_read_seq END,
                    updated_at = now()
              WHERE id = $1",
        )
        .bind(id)
        .bind(preview)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    remove_files(files_dir, paths).await;
    Ok(swept)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_req_parses_legacy_and_validates_native_meta() {
        let legacy: NotifyReq = serde_json::from_value(json!({
            "project": "chat", "title": "完成", "content": "ok", "harness": "Antigravity"
        }))
        .unwrap();
        assert!(legacy.native.is_none());

        let full_body = format!("{}END", "A".repeat(20_000));
        let modern: NotifyReq = serde_json::from_value(json!({
            "project": "chat", "title": "审批", "content": "A".repeat(MAX_CONTENT_CHARS),
            "kind": "approval",
            "native": {
                "root_conversation_id": "conv-root", "conversation_id": "conv-child",
                "project_id": "ag-proj-1", "workspace_paths": ["C:\\repo\\chat", "C:\\repo\\chat"],
                "cwd": "C:\\repo\\chat\\app", "turn_id": "t1", "event_id": "e1", "approval_id": "a1",
                "full_text": full_body, "future_field": true
            }
        }))
        .unwrap();
        let meta = modern.native.unwrap().normalize().unwrap().unwrap();
        assert_eq!(meta.root_conversation_id.as_deref(), Some("conv-root"));
        assert_eq!(meta.conversation_id.as_deref(), Some("conv-child"));
        assert_eq!(meta.project_id.as_deref(), Some("ag-proj-1"));
        assert_eq!(meta.workspace_paths, vec!["C:\\repo\\chat"]);
        assert!(meta.full_text.as_deref().unwrap().ends_with("END"));

        let no_proj: NativeMeta = serde_json::from_value(json!({
            "root_conversation_id": "conv-a", "text_status": "summary_only"
        }))
        .unwrap();
        let no_proj = no_proj.normalize().unwrap().unwrap();
        assert!(no_proj.project_id.is_none());
        assert_eq!(no_proj.text_status, Some(NativeTextStatus::SummaryOnly));
        assert!(serde_json::from_value::<NativeMeta>(json!({"project_id": " "}))
            .unwrap()
            .normalize()
            .unwrap()
            .is_none());

        let ok_turn: NativeMeta =
            serde_json::from_value(json!({"turn_id": "t".repeat(MAX_NATIVE_TURN_ID_CHARS)}))
                .unwrap();
        assert_eq!(
            ok_turn.normalize().unwrap().unwrap().turn_id.as_deref(),
            Some("t".repeat(MAX_NATIVE_TURN_ID_CHARS).as_str())
        );

        assert!(serde_json::from_value::<NativeMeta>(json!({"text_status": "bogus"})).is_err());
        for bad in [
            json!({"root_conversation_id": "x".repeat(MAX_NATIVE_ID_CHARS + 1)}),
            json!({"turn_id": "t".repeat(MAX_NATIVE_TURN_ID_CHARS + 1)}),
            json!({"project_id": "bad\nid"}),
            json!({"workspace_paths": (0..=MAX_NATIVE_WORKSPACE_PATHS).map(|i| format!("/r/{i}")).collect::<Vec<_>>()}),
            json!({"full_text": "a".repeat(MAX_NATIVE_FULL_TEXT_CHARS + 1)}),
            json!({"text_status": "summary_only", "full_text": "unexpected"}),
            json!({"text_status": "truncated"}),
        ] {
            let meta: NativeMeta = serde_json::from_value(bad.clone()).unwrap();
            assert!(meta.normalize().is_err(), "{bad}");
        }
    }
}
