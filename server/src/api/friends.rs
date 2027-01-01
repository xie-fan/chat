use super::*;

// ---------- friends ----------

#[derive(sqlx::FromRow)]
pub(super) struct FriendRow {
    id: Uuid,
    username: String,
    display_name: String,
    role: String,
    last_seen_at: Option<DateTime<Utc>>,
    since: DateTime<Utc>,
    avatar_version: i32,
    has_avatar: bool,
    is_bot: bool,
    account_kind: String,
}

pub(super) async fn load_friends_with<'e, E>(executor: E, uid: Uuid) -> AppResult<Vec<FriendView>>
where
    E: sqlx::PgExecutor<'e>,
{
    let rows = sqlx::query_as::<_, FriendRow>(
        "WITH my_friends AS (
             SELECT user_b AS friend_id, created_at AS since
               FROM friendships
              WHERE user_a = $1
             UNION ALL
             SELECT user_a AS friend_id, created_at AS since
               FROM friendships
              WHERE user_b = $1
         )
         SELECT u.id, u.username::text AS username, u.display_name, u.role, u.last_seen_at,
                mf.since, u.avatar_version, u.avatar_path IS NOT NULL AS has_avatar,
                (u.account_kind <> 'human' OR u.bot_owner_id IS NOT NULL) AS is_bot,
                u.account_kind
           FROM my_friends mf
           JOIN users u ON u.id = mf.friend_id
          ORDER BY u.username",
    )
    .bind(uid)
    .fetch_all(executor)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| FriendView {
            user: UserPublic {
                id: r.id,
                username: r.username,
                display_name: r.display_name,
                role: r.role,
                last_seen_at: r.last_seen_at,
                avatar_version: r.avatar_version,
                has_avatar: r.has_avatar,
                is_bot: r.is_bot,
                account_kind: r.account_kind,
            },
            since: r.since,
        })
        .collect())
}

pub(super) async fn load_friends(st: &SharedState, uid: Uuid) -> AppResult<Vec<FriendView>> {
    load_friends_with(&st.pool, uid).await
}

pub(super) async fn list_friends(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<Vec<FriendView>>> {
    let uid = uid_of(&headers, &st).await?;
    Ok(Json(load_friends(&st, uid).await?))
}

pub(super) async fn delete_friend(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(friend_id): Path<Uuid>,
) -> AppResult<StatusCode> {
    let uid = uid_of(&headers, &st).await?;
    if crate::personal_agent::is_personal_agent_pair(&st.pool, uid, friend_id).await? {
        return Err(AppError::forbidden("不能解除与个人 Agent 的好友关系"));
    }
    let (lo, hi) = domain::canonical_pair(uid, friend_id);
    let res = sqlx::query("DELETE FROM friendships WHERE user_a = $1 AND user_b = $2")
        .bind(lo)
        .bind(hi)
        .execute(&st.pool)
        .await?;
    if res.rows_affected() == 0 {
        return Err(AppError::not_found("not friends"));
    }
    notify(&st, &[uid, friend_id], "friends");
    notify(&st, &[uid, friend_id], "conversations");
    Ok(StatusCode::NO_CONTENT)
}

#[derive(sqlx::FromRow)]
pub(super) struct ReqRow {
    id: Uuid,
    message: String,
    created_at: DateTime<Utc>,
    cp_id: Uuid,
    cp_username: String,
    cp_display: String,
    cp_role: String,
    cp_last_seen: Option<DateTime<Utc>>,
    cp_avatar_version: i32,
    cp_has_avatar: bool,
}

fn map_friend_requests(incoming: Vec<ReqRow>, outgoing: Vec<ReqRow>) -> FriendRequestsView {
    let map = |rows: Vec<ReqRow>, dir: &'static str| -> Vec<FriendRequestView> {
        rows.into_iter()
            .map(|r| FriendRequestView {
                id: r.id,
                user: UserPublic {
                    id: r.cp_id,
                    username: r.cp_username,
                    display_name: r.cp_display,
                    role: r.cp_role,
                    last_seen_at: r.cp_last_seen,
                    avatar_version: r.cp_avatar_version,
                    has_avatar: r.cp_has_avatar,
                    is_bot: false,
                    account_kind: "human".to_string(),
                },
                message: r.message,
                direction: dir,
                created_at: r.created_at,
            })
            .collect()
    };
    FriendRequestsView {
        incoming: map(incoming, "in"),
        outgoing: map(outgoing, "out"),
    }
}

const INCOMING_REQUESTS_SQL: &str = "SELECT r.id, r.message, r.created_at,
                u.id AS cp_id, u.username::text AS cp_username, u.display_name AS cp_display,
                u.role AS cp_role, u.last_seen_at AS cp_last_seen,
                u.avatar_version AS cp_avatar_version, u.avatar_path IS NOT NULL AS cp_has_avatar
           FROM friend_requests r JOIN users u ON u.id = r.from_user
          WHERE r.to_user = $1 AND r.status = 'pending'
          ORDER BY r.created_at DESC";

const OUTGOING_REQUESTS_SQL: &str = "SELECT r.id, r.message, r.created_at,
                u.id AS cp_id, u.username::text AS cp_username, u.display_name AS cp_display,
                u.role AS cp_role, u.last_seen_at AS cp_last_seen,
                u.avatar_version AS cp_avatar_version, u.avatar_path IS NOT NULL AS cp_has_avatar
           FROM friend_requests r JOIN users u ON u.id = r.to_user
          WHERE r.from_user = $1 AND r.status = 'pending'
          ORDER BY r.created_at DESC";

pub(super) async fn load_requests_with(
    conn: &mut sqlx::PgConnection,
    uid: Uuid,
) -> AppResult<FriendRequestsView> {
    let incoming = sqlx::query_as::<_, ReqRow>(INCOMING_REQUESTS_SQL)
        .bind(uid)
        .fetch_all(&mut *conn)
        .await?;
    let outgoing = sqlx::query_as::<_, ReqRow>(OUTGOING_REQUESTS_SQL)
        .bind(uid)
        .fetch_all(&mut *conn)
        .await?;
    Ok(map_friend_requests(incoming, outgoing))
}

pub(super) async fn load_requests(
    st: &SharedState,
    uid: Uuid,
) -> AppResult<FriendRequestsView> {
    let incoming_fut = sqlx::query_as::<_, ReqRow>(INCOMING_REQUESTS_SQL)
        .bind(uid)
        .fetch_all(&st.pool);
    let outgoing_fut = sqlx::query_as::<_, ReqRow>(OUTGOING_REQUESTS_SQL)
        .bind(uid)
        .fetch_all(&st.pool);
    let (incoming, outgoing) = tokio::try_join!(incoming_fut, outgoing_fut)?;
    Ok(map_friend_requests(incoming, outgoing))
}

pub(super) async fn list_requests(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<FriendRequestsView>> {
    let uid = uid_of(&headers, &st).await?;
    Ok(Json(load_requests(&st, uid).await?))
}

pub(super) async fn create_request(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<FriendReqCreate>,
) -> AppResult<Json<Value>> {
    let uid = uid_of(&headers, &st).await?;
    let to = sqlx::query_as::<_, UserRow>(
        "SELECT * FROM users WHERE username = $1 AND disabled_at IS NULL AND account_kind = 'human'",
    )
    .bind(req.username.trim())
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("user not found"))?;

    if to.id == uid {
        return Err(AppError::bad_request("cannot add yourself"));
    }
    if domain::is_friend(&st.pool, uid, to.id).await? {
        return Err(AppError::conflict("already friends"));
    }

    // 对方已有向我发的 pending 申请 → 直接互相接受
    let reverse = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM friend_requests
         WHERE from_user = $1 AND to_user = $2 AND status = 'pending'",
    )
    .bind(to.id)
    .bind(uid)
    .fetch_optional(&st.pool)
    .await?;
    if let Some(rid) = reverse {
        accept_internal(&st, rid).await?;
        return Ok(Json(json!({ "status": "accepted" })));
    }

    // 同方向已被拒绝过 → 不再接受重复申请（除非对方重新发起，由上面的 reverse 分支接住）
    let declined = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM friend_requests
         WHERE from_user = $1 AND to_user = $2 AND status = 'declined')",
    )
    .bind(uid)
    .bind(to.id)
    .fetch_one(&st.pool)
    .await?;
    if declined {
        return Err(AppError::conflict("对方已拒绝过你的好友申请"));
    }

    // 字符级截断：按字节切中文会落在 UTF-8 边界中间直接 panic
    let msg: String = req.message.trim().chars().take(200).collect();
    let id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO friend_requests (from_user, to_user, message)
         VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(uid)
    .bind(to.id)
    .bind(&msg)
    .fetch_one(&st.pool)
    .await
    .map_err(|e| {
        if is_unique_violation(&e) {
            AppError::conflict("request already pending")
        } else {
            e.into()
        }
    })?;

    notify(&st, &[to.id], "requests");
    Ok(Json(json!({ "status": "pending", "id": id })))
}

/// 接受申请：置状态 → 建好友关系 → 确保 DM 会话。返回 (from_user, to_user)。
pub(super) async fn accept_internal(st: &SharedState, req_id: Uuid) -> AppResult<(Uuid, Uuid)> {
    let mut tx = st.pool.begin().await?;
    let pair = sqlx::query_as::<_, (Uuid, Uuid)>(
        "UPDATE friend_requests SET status = 'accepted', resolved_at = now()
         WHERE id = $1 AND status = 'pending'
         RETURNING from_user, to_user",
    )
    .bind(req_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("request not found or resolved"))?;

    let (lo, hi) = domain::canonical_pair(pair.0, pair.1);
    sqlx::query("INSERT INTO friendships (user_a, user_b) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind(lo)
        .bind(hi)
        .execute(&mut *tx)
        .await?;
    domain::ensure_dm(&mut tx, pair.0, pair.1).await?;
    tx.commit().await?;

    notify(st, &[pair.0, pair.1], "friends");
    notify(st, &[pair.0, pair.1], "conversations");
    Ok(pair)
}

pub(super) async fn accept_request(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(req_id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    let uid = uid_of(&headers, &st).await?;
    let to_user = sqlx::query_scalar::<_, Uuid>(
        "SELECT to_user FROM friend_requests WHERE id = $1 AND status = 'pending'",
    )
    .bind(req_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("request not found or resolved"))?;
    if to_user != uid {
        return Err(AppError::forbidden("only the recipient can accept"));
    }
    let (a, b) = accept_internal(&st, req_id).await?;
    // 新好友互推当前在线状态（否则要等下一次重连）
    push_presence(&st, a, b).await;
    push_presence(&st, b, a).await;
    Ok(Json(
        json!({ "status": "accepted", "user_a": a, "user_b": b }),
    ))
}

pub(super) async fn decline_request(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(req_id): Path<Uuid>,
) -> AppResult<StatusCode> {
    let uid = uid_of(&headers, &st).await?;
    let from_user = sqlx::query_scalar::<_, Uuid>(
        "UPDATE friend_requests SET status = 'declined', resolved_at = now()
         WHERE id = $1 AND to_user = $2 AND status = 'pending'
         RETURNING from_user",
    )
    .bind(req_id)
    .bind(uid)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("request not found or resolved"))?;
    notify(&st, &[uid, from_user], "requests");
    Ok(StatusCode::NO_CONTENT)
}
