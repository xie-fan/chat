use crate::domain::{self, ReactionChange};
use crate::error::AppResult;
use crate::model::{UserPublic, WsIn, WsOut, WsTicketQuery};
use crate::state::{ConnMsg, SharedState};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    response::Response,
};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use uuid::Uuid;

pub async fn ws_handler(
    State(st): State<SharedState>,
    Query(q): Query<WsTicketQuery>,
    ws: WebSocketUpgrade,
) -> AppResult<Response> {
    let grant = st
        .tickets
        .remove(&q.ticket)
        .map(|(_, v)| v)
        .ok_or_else(|| crate::error::AppError::unauthorized("invalid ticket"))?;
    if grant.issued.elapsed() > Duration::from_secs(30) {
        return Err(crate::error::AppError::unauthorized("ticket expired"));
    }
    // ticket 签发后被禁用/改密/移出设备的缝隙：升级前再确认一次（禁用、凭据版本、登录会话都要仍有效）
    let Some(uid) = grant.uid else {
        if q.role.as_deref() != Some("host") {
            return Err(crate::error::AppError::forbidden(
                "host ticket requires role=host",
            ));
        }
        let host_id = grant
            .host_id
            .ok_or_else(|| crate::error::AppError::unauthorized("invalid host ticket"))?;
        let token_id = grant
            .host_token_id
            .ok_or_else(|| crate::error::AppError::unauthorized("invalid host ticket"))?;
        let valid = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM acp_host_tokens WHERE id = $1 AND host_id = $2 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now()))",
        )
        .bind(token_id)
        .bind(host_id)
        .fetch_one(&st.pool)
        .await?;
        if !valid || !crate::auth::host_has_active_owner(&st.pool, host_id).await {
            return Err(crate::error::AppError::unauthorized("host token revoked"));
        }
        return Ok(ws
            .max_message_size(8 * 1024 * 1024)
            .max_frame_size(8 * 1024 * 1024)
            .on_upgrade(move |socket| async move {
                let _ =
                    crate::acp::host_ws::host_session_scoped(socket, st, host_id, token_id).await;
            }));
    };
    if !crate::auth::grant_valid(&st.pool, uid, grant.session_version, grant.sid).await {
        return Err(crate::error::AppError::unauthorized(
            "session expired, please login again",
        ));
    }
    let access = crate::auth::AccessGrant {
        uid,
        session_version: grant.session_version,
        sid: grant.sid,
    };
    let is_host = q.role.as_deref() == Some("host");
    Ok(ws
        .max_message_size(8 * 1024 * 1024)
        .max_frame_size(8 * 1024 * 1024)
        .on_upgrade(move |socket| async move {
            if is_host {
                let _ = crate::acp::host_ws::host_session(socket, st, access).await;
            } else {
                handle_session(socket, st, access).await;
            }
        }))
}

/// 单连接入站上限：INBOUND_WINDOW 内最多这么多帧
const INBOUND_MAX_FRAMES: u32 = 300;
const INBOUND_WINDOW: Duration = Duration::from_secs(10);

fn frame(out: &WsOut) -> String {
    serde_json::to_string(out).unwrap()
}

/// Stalled-aware direct reply helper mirroring `Conn::push`:
/// if the outbound queue is full or closed, mark the connection stalled so
/// the session loop closes the socket and lets the client reconnect cleanly.
fn try_send_direct(tx: &mpsc::Sender<ConnMsg>, stalled: &AtomicBool, out: &WsOut) -> bool {
    if tx.try_send(ConnMsg::Frame(frame(out))).is_err() {
        stalled.store(true, Ordering::Relaxed);
        return false;
    }
    true
}

/// Process an upgraded socket using the grant validated at the HTTP boundary.
pub async fn handle_session(
    mut socket: WebSocket,
    st: SharedState,
    grant: crate::auth::AccessGrant,
) {
    let uid = grant.uid;
    let conn_id = Uuid::new_v4();
    let (tx, mut rx) = mpsc::channel::<ConnMsg>(crate::state::CONN_QUEUE);
    let stalled = Arc::new(AtomicBool::new(false));

    let online_epoch = st.register_conn(uid, conn_id, tx.clone(), grant.sid, stalled.clone());

    let watchers = st.watchers(uid).await.unwrap_or_default();
    if !connection_valid(&st, uid, conn_id, grant.session_version, grant.sid).await {
        st.unregister_conn(uid, conn_id);
        let _ = socket.send(Message::Close(None)).await;
        return;
    }
    if let Some(epoch) = online_epoch {
        if st.epoch_is(uid, epoch) && st.is_online(uid) {
            let p = frame(&WsOut::Presence {
                user_id: uid,
                online: true,
                last_seen_at: None,
            });
            st.send_to_users(&watchers, &p);
        }
    }
    // 告知本连接：我的观察者中谁在线（含宿主在线的机器主管）
    let mut online: Vec<Uuid> = watchers
        .iter()
        .copied()
        .filter(|w| st.is_online(*w))
        .collect();
    for sup_id in crate::supervisor::online_supervisor_ids(&st, &watchers).await {
        if !online.contains(&sup_id) {
            online.push(sup_id);
        }
    }
    try_send_direct(&tx, &stalled, &WsOut::PresenceInit { online });

    let (mut sink, mut stream) = socket.split();
    // V2 P3-3：心跳超时——任何入站帧（含 Pong）都刷新 last_inbound；
    // 静默超时说明对端已死（手机断网常见），主动断开走正常断开清理。
    // 周期/超时在 AppState 上可调，测试用 spawn_named_state 后改小。
    let ping_every = Duration::from_millis(st.ws_ping_interval_ms.load(Ordering::Relaxed).max(10));
    let idle_timeout = Duration::from_millis(st.ws_idle_timeout_ms.load(Ordering::Relaxed).max(1));
    let mut ping = tokio::time::interval(ping_every);
    ping.tick().await; // 跳过立即触发
    let mut last_inbound = Instant::now();
    // 入站限速：每帧都要查库，刷帧的连接直接断开（客户端重连后照常）。
    // 窗口放宽到 10 秒，重连后批量补发已读这类正常突发不会误伤。
    let mut window_start = Instant::now();
    let mut window_frames = 0u32;

    // 每次写都限时 idle_timeout：对端收不下（死连接把发送缓冲塞满）就断开，
    // 否则一次写卡住会饿死同一 select 里的心跳超时与踢下线
    let t = idle_timeout;
    loop {
        // 出站队列满：广播方已丢帧，断开让客户端重连补齐
        if stalled.load(Ordering::Relaxed) {
            tracing::warn!(%conn_id, "ws outbound queue stalled, closing");
            break;
        }
        tokio::select! {
            out = rx.recv() => {
                match out {
                    Some(ConnMsg::Frame(payload)) => {
                        if !send_timed(&mut sink, Message::Text(payload.into()), t).await {
                            tracing::warn!(%conn_id, "ws outbound frame send failed or timed out");
                            break;
                        }
                    }
                    // 被踢下线：先把 force_logout 帧送到客户端，再主动关闭 socket
                    Some(ConnMsg::Shutdown(payload)) => {
                        if send_timed(&mut sink, Message::Text(payload.into()), t).await {
                            send_timed(&mut sink, Message::Close(None), t).await;
                        }
                        break;
                    }
                    None => break,
                }
            }
            _ = ping.tick() => {
                if last_inbound.elapsed() > idle_timeout {
                    tracing::warn!(
                        %conn_id,
                        idle_ms = last_inbound.elapsed().as_millis() as u64,
                        "ws idle timeout, closing"
                    );
                    send_timed(&mut sink, Message::Close(None), t).await;
                    break;
                }
                if !send_timed(&mut sink, Message::Ping(Vec::new().into()), t).await {
                    tracing::warn!(%conn_id, "ws ping send failed or timed out");
                    break;
                }
            }
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(msg)) => {
                        last_inbound = Instant::now();
                        if window_start.elapsed() > INBOUND_WINDOW {
                            window_start = last_inbound;
                            window_frames = 0;
                        }
                        window_frames += 1;
                        if window_frames > INBOUND_MAX_FRAMES {
                            tracing::warn!(user_id = %uid, "WS 入站帧过多，断开");
                            send_timed(&mut sink, Message::Close(None), t).await;
                            break;
                        }
                        match msg {
                            Message::Text(text) => {
                                let Some(_storage) = crate::backup::storage_operation(&st) else {
                                    continue;
                                };
                                if !on_text(
                                    &st,
                                    uid,
                                    conn_id,
                                    grant.session_version,
                                    grant.sid,
                                    &tx,
                                    &stalled,
                                    &text,
                                )
                                .await
                                {
                                    send_timed(&mut sink, Message::Close(None), t).await;
                                    break;
                                }
                            }
                            Message::Close(_) => break,
                            // Ping/Pong/Binary 等其余帧只算活跃，不进业务分发
                            _ => {}
                        }
                    }
                    Some(Err(e)) => {
                        tracing::warn!(%conn_id, error = %e, "ws inbound error, closing");
                        break;
                    }
                    None => break,
                }
            }
        }
    }

    crate::api::harness::unbind(&st, uid, conn_id).await;
    for (host_id, run_id) in st.clear_subagent_subscriptions(conn_id) {
        crate::supervisor::relay::notify_host_frame(
            &st,
            host_id,
            &serde_json::json!({
                "type": "subagent_unsubscribe",
                "run_id": run_id,
            }),
        );
    }
    if let Some(epoch) = st.unregister_conn(uid, conn_id) {
        publish_offline(&st, uid, epoch).await;
    }
}

async fn send_timed<S>(sink: &mut S, m: Message, limit: Duration) -> bool
where
    S: futures_util::Sink<Message> + Unpin,
{
    matches!(tokio::time::timeout(limit, sink.send(m)).await, Ok(Ok(())))
}

/// 最后一个连接断开或被踢下线后广播离线。epoch 已经变了就放弃，避免盖住刚连上的设备。
pub async fn publish_offline(st: &SharedState, uid: Uuid, epoch: u64) {
    let Some(_storage) = crate::backup::storage_operation(st) else {
        return;
    };
    if !st.epoch_is(uid, epoch) || st.is_online(uid) {
        return;
    }
    let now = Utc::now();
    let _ = sqlx::query("UPDATE users SET last_seen_at = now() WHERE id = $1")
        .bind(uid)
        .execute(&st.pool)
        .await;
    if !st.epoch_is(uid, epoch) || st.is_online(uid) {
        return;
    }
    let watchers = st.watchers(uid).await.unwrap_or_default();
    if !st.epoch_is(uid, epoch) || st.is_online(uid) {
        return;
    }
    let p = frame(&WsOut::Presence {
        user_id: uid,
        online: false,
        last_seen_at: Some(now),
    });
    st.send_to_users(&watchers, &p);
}

fn ws_err(code: &'static str, message: impl Into<String>) -> (&'static str, String) {
    (code, message.into())
}

// ---------- 生命周期广播（api/ REST 路径复用） ----------

/// 编辑广播：reactions 含 reacted_by_me，必须逐成员分别序列化。
pub async fn broadcast_message_updated(st: &SharedState, ed: &domain::Edited) {
    let pa_owner = sqlx::query_scalar::<_, Uuid>(
        "SELECT owner_id FROM personal_agents WHERE dm_id = $1",
    )
    .bind(ed.conversation_id)
    .fetch_optional(&st.pool)
    .await
    .ok()
    .flatten();
    for m in &ed.member_ids {
        let mut view = ed.row.clone().into_view(*m);
        if pa_owner == Some(*m) && view.deleted_at.is_none() {
            crate::personal_agent::hydrate_message_statuses(
                &st.pool,
                *m,
                std::slice::from_mut(&mut view),
            )
            .await;
        }
        st.send_to_user(
            *m,
            &frame(&WsOut::MessageUpdated {
                conversation_id: ed.conversation_id,
                message: view,
                edit_version: ed.edit_version,
            }),
        );
    }
}

/// 撤回广播：完整墓碑视图逐成员成帧（撤回后 reactions 已清空，各成员等价，
/// 但统一走 into_view 保持协议形状一致）。帧类型保持 message_deleted，旧客户端无感。
pub fn broadcast_message_deleted(st: &SharedState, d: &domain::Recalled) {
    for m in &d.member_ids {
        let view = d.row.clone().into_view(*m);
        st.send_to_user(
            *m,
            &frame(&WsOut::MessageDeleted {
                conversation_id: d.conversation_id,
                edit_version: view.edit_version,
                message: view,
            }),
        );
    }
}

/// reaction 变更广播：完整视图逐成员成帧（reactions.reacted_by_me 按接收者计算）。
/// 携带整视图是关键——部分字段帧的全局版本会吞掉反序到达的完整编辑。
pub async fn broadcast_reaction_update(st: &SharedState, ch: &ReactionChange) {
    let pa_owner = sqlx::query_scalar::<_, Uuid>(
        "SELECT owner_id FROM personal_agents WHERE dm_id = $1",
    )
    .bind(ch.conversation_id)
    .fetch_optional(&st.pool)
    .await
    .ok()
    .flatten();
    for m in &ch.member_ids {
        let mut view = ch.row.clone().into_view(*m);
        if pa_owner == Some(*m) && view.deleted_at.is_none() {
            crate::personal_agent::hydrate_message_statuses(
                &st.pool,
                *m,
                std::slice::from_mut(&mut view),
            )
            .await;
        }
        st.send_to_user(
            *m,
            &frame(&WsOut::ReactionUpdate {
                conversation_id: ch.conversation_id,
                edit_version: view.edit_version,
                message: view,
            }),
        );
    }
}

/// 普通新消息的统一入口：落库后立即 broadcast_posted（推送、解归档、bot 回调都挂在那里）。
/// 投票创建、转发由 domain 组装结果，在 api 层逐条 broadcast_posted。
pub async fn post_and_broadcast(
    st: &SharedState,
    msg: domain::PostMessage<'_>,
) -> Result<domain::Posted, domain::PostError> {
    let conv = msg.conversation_id;
    let client_msg_id = msg.client_msg_id;
    let posted = domain::post_message(&st.pool, msg).await?;
    broadcast_posted_inner(st, conv, &posted, true, client_msg_id).await;
    Ok(posted)
}

/// 新消息广播：成员各连一帧 + 被 @ 解归档成员的个人偏好帧。
/// WS send_message / REST create_poll / REST forward 三处共用
/// （第 3 阶段离线推送也挂在它上面，所有新消息必须经过这里）。
pub async fn broadcast_posted(st: &SharedState, conv: Uuid, posted: &domain::Posted) {
    broadcast_posted_push(st, conv, posted, true).await
}

/// with_push=false 时只发 WS 帧/已读同步，不触发离线推送——逐条批量转发里
/// 除每目标末条外的消息都走这个（每目标一次请求至多一条推送，摘要用末条的）。
pub async fn broadcast_posted_push(
    st: &SharedState,
    conv: Uuid,
    posted: &domain::Posted,
    with_push: bool,
) {
    broadcast_posted_inner(st, conv, posted, with_push, None).await;
}

async fn broadcast_posted_inner(
    st: &SharedState,
    conv: Uuid,
    posted: &domain::Posted,
    with_push: bool,
    client_msg_id: Option<&str>,
) {
    if posted.inserted {
        // 个人 Agent 私聊新消息广播时顺带水合轻量状态标志与可重试输入 ID（不含长正文/长指令/本机路径）。
        let pa_owner_status = if posted.message.deleted_at.is_none() {
            if let Ok(Some(owner_id)) = sqlx::query_scalar::<_, Uuid>(
                "SELECT owner_id FROM personal_agents WHERE dm_id = $1",
            )
            .bind(conv)
            .fetch_optional(&st.pool)
            .await
            {
                let mut probe = vec![posted.message.clone()];
                crate::personal_agent::hydrate_message_statuses(&st.pool, owner_id, &mut probe)
                    .await;
                probe
                    .into_iter()
                    .next()
                    .filter(|m| {
                        m.personal_agent_task.is_some()
                            || m.personal_agent_retry_input_id.is_some()
                    })
                    .map(|m| (owner_id, m.personal_agent_task, m.personal_agent_retry_input_id))
            } else {
                None
            }
        } else {
            None
        };
        let message_frame = |uid, key: Option<&str>| {
            let mut message = posted.message_for(uid);
            if let Some((owner_id, ref status, retry_input_id)) = pa_owner_status {
                if uid == owner_id {
                    message.personal_agent_task = status.clone();
                    message.personal_agent_retry_input_id = retry_input_id;
                }
            }
            frame(&WsOut::Message {
                message,
                client_msg_id: key.map(str::to_owned),
            })
        };
        // 各组只序列化一次；client_msg_id 仍仅发送者本人的设备可见。
        let mut visible = None;
        let mut redacted = None;
        for &uid in &posted.member_ids {
            if (uid == posted.message.sender_id && client_msg_id.is_some())
                || pa_owner_status
                    .as_ref()
                    .is_some_and(|(oid, _, _)| *oid == uid)
            {
                st.send_to_user(
                    uid,
                    &message_frame(
                        uid,
                        (uid == posted.message.sender_id)
                            .then_some(client_msg_id)
                            .flatten(),
                    ),
                );
                continue;
            }
            let payload = if posted.reply_for(uid).is_some() {
                &mut visible
            } else {
                &mut redacted
            };
            st.send_to_user(uid, payload.get_or_insert_with(|| message_frame(uid, None)));
        }
        // 发送者已读位置在事务内推进到这条：同步给他的其他设备清角标。
        st.send_to_user(
            posted.message.sender_id,
            &frame(&WsOut::ReadSync {
                conversation_id: conv,
                seq: posted.message.seq,
            }),
        );
        // V2 P3-3：离线推送（ntfy）——判定与发送全在 spawned 任务里，不拖慢广播
        if with_push {
            crate::push::schedule(st, conv, posted);
            crate::fcm::schedule(st, &posted.message);
        }
        crate::api::dispatch_bots(st, conv, posted);
    }
    // 新 @本人消息已在事务内解除其归档：偏好帧只发给本人全部连接（其他成员不可见）
    for target in &posted.unarchived {
        if let Ok(preference) = domain::pref_of(&st.pool, conv, *target).await {
            st.send_to_user(
                *target,
                &frame(&WsOut::PreferenceUpdated {
                    conversation_id: conv,
                    preference,
                }),
            );
        }
    }
}

/// 每帧复核：账号未禁用、凭据版本未变、所属登录会话未撤销（老连接无 sid 不查 session）
async fn connection_valid(
    st: &SharedState,
    uid: Uuid,
    conn_id: Uuid,
    session_version: i64,
    sid: Option<Uuid>,
) -> bool {
    crate::auth::grant_valid(&st.pool, uid, session_version, sid).await
        && st.conn_alive(uid, conn_id)
}

#[derive(Default)]
struct ErrorCtx {
    client_msg_id: Option<String>,
    request_id: Option<String>,
    conversation_id: Option<Uuid>,
}

#[allow(clippy::too_many_arguments)]
async fn on_text(
    st: &SharedState,
    uid: Uuid,
    conn_id: Uuid,
    session_version: i64,
    sid: Option<Uuid>,
    tx: &mpsc::Sender<ConnMsg>,
    stalled: &AtomicBool,
    text: &str,
) -> bool {
    if !connection_valid(st, uid, conn_id, session_version, sid).await {
        return false;
    }
    let parsed: Result<WsIn, _> = serde_json::from_str(text);
    let (res, err_ctx) = match parsed {
        Ok(WsIn::Ping) => {
            try_send_direct(tx, stalled, &WsOut::Pong);
            (Ok(()), ErrorCtx::default())
        }
        Ok(WsIn::HarnessBind { token_id }) => {
            crate::api::harness::bind(st, uid, conn_id, token_id).await;
            (Ok(()), ErrorCtx::default())
        }
        Ok(WsIn::HarnessUnbind) => {
            crate::api::harness::unbind(st, uid, conn_id).await;
            (Ok(()), ErrorCtx::default())
        }
        Ok(WsIn::AcpSubscribe { session_id }) => {
            let allowed = crate::acp::authz::require_session_role(
                &st.pool,
                uid,
                session_id,
                crate::acp::authz::HostRole::Viewer,
            )
            .await
            .is_ok();
            if allowed {
                st.subscribe_acp(conn_id, session_id);
                (Ok(()), ErrorCtx::default())
            } else {
                (
                    Err(ws_err("forbidden", "session not found")),
                    ErrorCtx::default(),
                )
            }
        }
        Ok(WsIn::AcpUnsubscribe { session_id }) => {
            st.unsubscribe_acp(conn_id, session_id);
            (Ok(()), ErrorCtx::default())
        }
        Ok(WsIn::SubagentSubscribe {
            host_id,
            run_id,
            after_seq,
        }) => {
            if crate::acp::authz::require_host_role(
                &st.pool,
                uid,
                host_id,
                crate::acp::authz::HostRole::Viewer,
            )
            .await
            .is_ok()
            {
                st.subagent_subscribe(host_id, &run_id, uid, conn_id);
                crate::supervisor::relay::notify_host_frame(
                    st,
                    host_id,
                    &serde_json::json!({
                        "type": "subagent_subscribe",
                        "run_id": run_id,
                        "after_seq": after_seq,
                    }),
                );
                (Ok(()), ErrorCtx::default())
            } else {
                (
                    Err(ws_err("forbidden", "host not found")),
                    ErrorCtx::default(),
                )
            }
        }
        Ok(WsIn::SubagentUnsubscribe { host_id, run_id }) => {
            st.subagent_unsubscribe(host_id, &run_id, uid, conn_id);
            let empty = st
                .subagent_subs
                .get(&(host_id, run_id.clone()))
                .is_none_or(|s| s.is_empty());
            if empty {
                crate::supervisor::relay::notify_host_frame(
                    st,
                    host_id,
                    &serde_json::json!({
                        "type": "subagent_unsubscribe",
                        "run_id": run_id,
                    }),
                );
            }
            (Ok(()), ErrorCtx::default())
        }
        Ok(WsIn::SendMessage {
            conversation_id,
            client_msg_id,
            request_id,
            content,
            kind,
            attachment_id,
            reuse_attachment_id,
            reply_to_id,
            ai_context,
            ..
        }) => {
            let meeting = kind.as_deref() == Some("meeting");
            let res = send_message(
                st,
                uid,
                tx,
                stalled,
                conversation_id,
                client_msg_id.clone(),
                request_id.clone(),
                &content,
                attachment_id,
                reuse_attachment_id,
                reply_to_id,
                meeting,
                ai_context.and_then(|c| c.sanitize()),
            )
            .await;
            (
                res,
                ErrorCtx {
                    client_msg_id,
                    request_id,
                    conversation_id: None,
                },
            )
        }
        // 旧客户端仍会上报前台状态；推送已不再看它，收下即可
        Ok(WsIn::ClientState { .. }) => (Ok(()), ErrorCtx::default()),
        Ok(WsIn::Typing { conversation_id }) => {
            (typing(st, uid, conversation_id).await, ErrorCtx::default())
        }
        Ok(WsIn::Read {
            conversation_id,
            seq,
        }) => (
            mark_read(st, uid, conversation_id, seq).await,
            ErrorCtx::default(),
        ),
        Ok(WsIn::Sync {
            conversation_id,
            last_seq,
            request_id,
        }) => {
            let res = sync(
                st,
                uid,
                tx,
                stalled,
                conversation_id,
                last_seq,
                request_id.clone(),
            )
            .await;
            (
                res,
                ErrorCtx {
                    client_msg_id: None,
                    request_id,
                    conversation_id: Some(conversation_id),
                },
            )
        }
        // 绑定是可选的客户端提示。缺失或格式错误的机器 ID 也应保留原绑定。
        Err(_) if serde_json::from_str::<serde_json::Value>(text)
            .is_ok_and(|frame| frame["type"] == "harness_bind") =>
        {
            return true;
        }
        Err(_) => (
            Err(ws_err("bad_frame", "unrecognized frame")),
            ErrorCtx::default(),
        ),
    };
    if let Err((code, message)) = res {
        try_send_direct(
            tx,
            stalled,
            &WsOut::Error {
                code,
                message,
                client_msg_id: err_ctx.client_msg_id,
                request_id: err_ctx.request_id,
                conversation_id: err_ctx.conversation_id,
            },
        );
    }
    true
}

type WsResult = Result<(), (&'static str, String)>;

#[allow(clippy::too_many_arguments)]
async fn send_message(
    st: &SharedState,
    uid: Uuid,
    tx: &mpsc::Sender<ConnMsg>,
    stalled: &AtomicBool,
    conv: Uuid,
    client_msg_id: Option<String>,
    request_id: Option<String>,
    content: &str,
    attachment_id: Option<Uuid>,
    reuse_attachment_id: Option<Uuid>,
    reply_to_id: Option<Uuid>,
    meeting: bool,
    ai_context: Option<crate::model::AiContext>,
) -> WsResult {
    // 投票、转发字段保持 text() 的空值；meeting 仅当 WS kind=meeting 时打开
    let posted = post_and_broadcast(
        st,
        domain::PostMessage {
            client_msg_id: client_msg_id.as_deref(),
            attachment_id,
            reuse_attachment_id,
            recall_attachment_ttl_secs: st.cfg.recall_attachment_ttl_secs,
            reply_to_id,
            meeting,
            ai_context,
            ..domain::PostMessage::text(conv, uid, content)
        },
    )
    .await
    .map_err(domain::PostError::into_ws)?;
    // ack 只回发起连接：携带 client_msg_id 完成乐观替换
    try_send_direct(
        tx,
        stalled,
        &WsOut::MessageAck {
            client_msg_id,
            request_id,
            message: posted.message,
        },
    );
    Ok(())
}

async fn typing(st: &SharedState, uid: Uuid, conv: Uuid) -> WsResult {
    // self 会话不广播 typing（唯一成员即本人；显式短路，省得查成员再空转）
    if matches!(
        domain::conv_kind(&st.pool, conv)
            .await
            .map_err(|_| ws_err("internal", "db error"))?
            .as_deref(),
        Some("self")
    ) {
        return Ok(());
    }
    domain::membership(&st.pool, conv, uid)
        .await
        .map_err(|_| ws_err("internal", "db error"))?
        .ok_or_else(|| ws_err("forbidden", "not a member"))?;
    let user = user_public(st, uid).await?;
    let members = domain::member_ids(&st.pool, conv)
        .await
        .map_err(|_| ws_err("internal", "db error"))?;
    let p = frame(&WsOut::Typing {
        conversation_id: conv,
        user,
    });
    for m in members.into_iter().filter(|m| *m != uid) {
        st.send_to_user(m, &p);
    }
    Ok(())
}

async fn mark_read(st: &SharedState, uid: Uuid, conv: Uuid, seq: i64) -> WsResult {
    domain::membership(&st.pool, conv, uid)
        .await
        .map_err(|_| ws_err("internal", "db error"))?
        .ok_or_else(|| ws_err("forbidden", "not a member"))?;
    // 只推进不回退；回显实际生效的 seq（可能因 last_seq 上限被收敛），无变化则不广播
    let applied = sqlx::query_scalar::<_, i64>(
        "UPDATE memberships SET last_read_seq = LEAST($3, (SELECT last_seq FROM conversations WHERE id = $1))
         WHERE conversation_id = $1 AND user_id = $2 AND last_read_seq < $3
         RETURNING last_read_seq",
    )
    .bind(conv)
    .bind(uid)
    .bind(seq)
    .fetch_optional(&st.pool)
    .await
    .map_err(|_| ws_err("internal", "db error"))?;
    if let Some(applied) = applied {
        // 读过了：清掉手机上这个会话的推送通知
        crate::push::clear(st, uid, conv);
        // 同步到我的其他设备（清除未读角标）
        st.send_to_user(
            uid,
            &frame(&WsOut::ReadSync {
                conversation_id: conv,
                seq: applied,
            }),
        );
    }
    Ok(())
}

/// sync 单页上限；缺口更大时 has_more=true，客户端按新水位续拉
const SYNC_PAGE: i64 = 500;

async fn sync(
    st: &SharedState,
    uid: Uuid,
    tx: &mpsc::Sender<ConnMsg>,
    stalled: &AtomicBool,
    conv: Uuid,
    last_seq: i64,
    request_id: Option<String>,
) -> WsResult {
    domain::membership(&st.pool, conv, uid)
        .await
        .map_err(|_| ws_err("internal", "db error"))?
        .ok_or_else(|| ws_err("forbidden", "not a member"))?;
    // 多取一条探测是否还有后续页
    let mut messages = domain::messages_after(&st.pool, conv, uid, last_seq, SYNC_PAGE + 1)
        .await
        .map_err(|e| {
            tracing::error!(error = ?e, "sync failed");
            ws_err("internal", "db error")
        })?;
    let has_more = messages.len() as i64 > SYNC_PAGE;
    messages.truncate(SYNC_PAGE as usize);
    try_send_direct(
        tx,
        stalled,
        &WsOut::SyncMessages {
            conversation_id: conv,
            request_id,
            messages,
            has_more,
        },
    );
    Ok(())
}

async fn user_public(st: &SharedState, uid: Uuid) -> Result<UserPublic, (&'static str, String)> {
    sqlx::query_as::<_, (String, String, String, Option<chrono::DateTime<Utc>>, i32, bool)>(
        "SELECT username::text, display_name, role, last_seen_at, avatar_version, avatar_path IS NOT NULL
           FROM users WHERE id = $1",
    )
    .bind(uid)
    .fetch_one(&st.pool)
    .await
    .map(
        |(username, display_name, role, last_seen_at, avatar_version, has_avatar)| UserPublic {
            id: uid,
            username,
            display_name,
            role,
            last_seen_at,
            avatar_version,
            has_avatar,
            is_bot: false,
            account_kind: "human".to_string(),
        },
    )
    .map_err(|_| ws_err("internal", "db error"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MessageView;

    fn sample_message(conv: Uuid) -> MessageView {
        MessageView {
            id: Uuid::new_v4(),
            conversation_id: conv,
            seq: 1,
            sender_id: Uuid::new_v4(),
            sender_username: "alice".to_string(),
            sender_name: "Alice".to_string(),
            sender_avatar_version: 0,
            sender_has_avatar: false,
            content: "hi".to_string(),
            kind: "text".to_string(),
            attachment: None,
            mentions: vec![],
            reply_to_id: None,
            reply_to_preview: None,
            edited_at: None,
            edit_version: 0,
            deleted_at: None,
            recalled: false,
            recalled_by: None,
            recalled_by_name: None,
            recalled_attachment_id: None,
            reactions: vec![],
            poll: None,
            forwarded_from: None,
            record_preview: None,
            subagent_refs: None,
            supervisor_approval: None,
            supervisor_card: None,
            ai_context: None,
            notify_silent: false,
            personal_agent_task: None,
            personal_agent_retry_input_id: None,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn try_send_direct_marks_stalled_when_queue_full_for_all_control_replies() {
        let conv = Uuid::new_v4();
        let replies = vec![
            WsOut::PresenceInit { online: vec![] },
            WsOut::Pong,
            WsOut::Error {
                code: "internal",
                message: "db error".to_string(),
                client_msg_id: Some("cm-1".to_string()),
                request_id: Some("req-err".to_string()),
                conversation_id: Some(conv),
            },
            WsOut::MessageAck {
                client_msg_id: Some("cm-1".to_string()),
                request_id: Some("req-ack".to_string()),
                message: sample_message(conv),
            },
            WsOut::SyncMessages {
                conversation_id: conv,
                request_id: Some("req-sync".to_string()),
                messages: vec![],
                has_more: false,
            },
        ];

        for reply in &replies {
            // Queue has capacity: succeeds and keeps stalled=false
            let (tx, mut rx) = mpsc::channel::<ConnMsg>(1);
            let stalled = AtomicBool::new(false);
            assert!(try_send_direct(&tx, &stalled, reply));
            assert!(!stalled.load(Ordering::Relaxed));
            assert!(rx.try_recv().is_ok());

            // Queue is full: fails and sets stalled=true
            let (tx_full, _rx_full) = mpsc::channel::<ConnMsg>(1);
            tx_full
                .try_send(ConnMsg::Frame("occupied".to_string()))
                .unwrap();
            let stalled_full = AtomicBool::new(false);
            assert!(!try_send_direct(&tx_full, &stalled_full, reply));
            assert!(stalled_full.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn ws_in_and_out_request_id_optional_backward_compatible() {
        let conv = Uuid::new_v4();

        // WsIn::Sync with and without request_id
        let sync_with: WsIn = serde_json::from_value(serde_json::json!({
            "type": "sync",
            "conversation_id": conv,
            "last_seq": 42,
            "request_id": "req-sync-1"
        }))
        .unwrap();
        match sync_with {
            WsIn::Sync {
                conversation_id,
                last_seq,
                request_id,
            } => {
                assert_eq!(conversation_id, conv);
                assert_eq!(last_seq, 42);
                assert_eq!(request_id.as_deref(), Some("req-sync-1"));
            }
            _ => panic!("expected WsIn::Sync"),
        }

        let sync_without: WsIn = serde_json::from_value(serde_json::json!({
            "type": "sync",
            "conversation_id": conv,
            "last_seq": 42
        }))
        .unwrap();
        match sync_without {
            WsIn::Sync { request_id, .. } => assert!(request_id.is_none()),
            _ => panic!("expected WsIn::Sync"),
        }

        // WsIn::SendMessage with and without request_id
        let send_with: WsIn = serde_json::from_value(serde_json::json!({
            "type": "send_message",
            "conversation_id": conv,
            "client_msg_id": "cm-1",
            "request_id": "req-send-1",
            "content": "hello"
        }))
        .unwrap();
        match send_with {
            WsIn::SendMessage { request_id, .. } => {
                assert_eq!(request_id.as_deref(), Some("req-send-1"));
            }
            _ => panic!("expected WsIn::SendMessage"),
        }

        let send_without: WsIn = serde_json::from_value(serde_json::json!({
            "type": "send_message",
            "conversation_id": conv,
            "content": "hello"
        }))
        .unwrap();
        match send_without {
            WsIn::SendMessage { request_id, .. } => assert!(request_id.is_none()),
            _ => panic!("expected WsIn::SendMessage"),
        }

        // WsOut::SyncMessages omits request_id when None, includes when Some
        let out_none: serde_json::Value = serde_json::to_value(WsOut::SyncMessages {
            conversation_id: conv,
            request_id: None,
            messages: vec![],
            has_more: false,
        })
        .unwrap();
        assert!(out_none.get("request_id").is_none());

        let out_some: serde_json::Value = serde_json::to_value(WsOut::SyncMessages {
            conversation_id: conv,
            request_id: Some("req-1".to_string()),
            messages: vec![],
            has_more: false,
        })
        .unwrap();
        assert_eq!(out_some["request_id"], "req-1");

        // WsOut::Error echoes request_id and conversation_id when Some, omits when None
        let err_sync: serde_json::Value = serde_json::to_value(WsOut::Error {
            code: "forbidden",
            message: "not a member".to_string(),
            client_msg_id: None,
            request_id: Some("req-2".to_string()),
            conversation_id: Some(conv),
        })
        .unwrap();
        assert_eq!(err_sync["request_id"], "req-2");
        assert_eq!(err_sync["conversation_id"], conv.to_string());

        let err_plain: serde_json::Value = serde_json::to_value(WsOut::Error {
            code: "bad_frame",
            message: "bad".to_string(),
            client_msg_id: None,
            request_id: None,
            conversation_id: None,
        })
        .unwrap();
        assert!(err_plain.get("request_id").is_none());
        assert!(err_plain.get("conversation_id").is_none());
    }
}
