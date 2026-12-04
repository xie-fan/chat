use super::{
    apply_agent_probed_models, broadcast_acp, load_agent, load_host, load_session_meta,
    load_workspace, turn_from_row,
};
use crate::error::AppResult;
use crate::state::{ConnMsg, SharedState};
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use uuid::Uuid;

pub async fn host_session(
    socket: WebSocket,
    st: SharedState,
    grant: crate::auth::AccessGrant,
) -> AppResult<()> {
    host_session_inner(socket, st, Some(grant.uid), None, grant.session_version, grant.sid).await
}

pub async fn host_session_scoped(
    socket: WebSocket,
    st: SharedState,
    host_id: Uuid,
    token_id: Uuid,
) -> AppResult<()> {
    host_session_inner(socket, st, None, Some((host_id, token_id)), 0, None).await
}

async fn host_session_inner(
    mut socket: WebSocket,
    st: SharedState,
    legacy_uid: Option<Uuid>,
    scoped: Option<(Uuid, Uuid)>,
    session_version: i64,
    sid: Option<Uuid>,
) -> AppResult<()> {
    let uid = if let Some(uid) = legacy_uid {
        uid
    } else {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT g.user_id FROM acp_host_grants g JOIN users u ON u.id = g.user_id WHERE g.host_id = $1 AND g.role = 'owner' AND u.disabled_at IS NULL ORDER BY g.created_at LIMIT 1",
        )
        .bind(scoped.map(|(host_id, _)| host_id))
        .fetch_optional(&st.pool)
        .await?
        .ok_or_else(|| crate::error::AppError::forbidden("宿主没有可用 owner"))?
    };

    // 10s 内必须收到合法 host_hello，否则关闭连接
    let hello = match tokio::time::timeout(Duration::from_secs(10), socket.recv()).await {
        Ok(Some(Ok(Message::Text(t)))) => serde_json::from_str::<Value>(&t).ok(),
        _ => None,
    };
    let Some(hello) = hello.filter(|v| v["type"] == "host_hello") else {
        let _ = socket.send(Message::Close(None)).await;
        return Ok(());
    };
    let Some(install_id) = hello["install_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
    else {
        let _ = socket.send(Message::Close(None)).await;
        return Ok(());
    };

    let raw_name: String = hello["name"]
        .as_str()
        .unwrap_or("")
        .trim()
        .chars()
        .take(80)
        .collect();
    let name = if raw_name.is_empty() {
        "Desktop".to_string()
    } else {
        raw_name
    };
    let os: String = hello["os"].as_str().unwrap_or("").chars().take(120).collect();
    let ip: String = hello["ip"].as_str().unwrap_or("").chars().take(120).collect();
    let roots = if hello["roots"].is_array() {
        hello["roots"].clone()
    } else {
        json!([])
    };

    let Some(storage) = crate::backup::storage_operation(&st) else {
        let _ = socket.send(Message::Close(None)).await;
        return Ok(());
    };
    let host_id = if let Some((host_id, _)) = scoped {
        let expected_install = sqlx::query_scalar::<_, Uuid>(
            "SELECT install_id FROM acp_hosts WHERE id = $1",
        )
        .bind(host_id)
        .fetch_optional(&st.pool)
        .await?;
        if expected_install != Some(install_id) || !crate::auth::host_has_active_owner(&st.pool, host_id).await {
            let _ = socket.send(Message::Close(None)).await;
            return Ok(());
        }
        sqlx::query("UPDATE acp_hosts SET name = $2, os = $3, ip = $4, roots_json = $5 WHERE id = $1")
            .bind(host_id).bind(&name).bind(&os).bind(&ip).bind(&roots)
            .execute(&st.pool).await?;
        host_id
    } else {
        let existing = sqlx::query_scalar::<_, Uuid>(
            "SELECT h.id FROM acp_hosts h JOIN acp_host_grants g ON g.host_id = h.id
              WHERE h.install_id = $1 AND g.user_id = $2 AND g.role = 'owner' LIMIT 1",
        )
        .bind(install_id).bind(uid).fetch_optional(&st.pool).await?;
        if let Some(host_id) = existing {
            sqlx::query("UPDATE acp_hosts SET name = $2, os = $3, ip = $4, roots_json = $5 WHERE id = $1")
                .bind(host_id).bind(&name).bind(&os).bind(&ip).bind(&roots).execute(&st.pool).await?;
            host_id
        } else {
            let host_id = sqlx::query_scalar::<_, Uuid>(
                "INSERT INTO acp_hosts (user_id, install_id, name, os, ip, roots_json, online, latency_ms, last_seen) VALUES ($1,$2,$3,$4,$5,$6,false,0,now()) RETURNING id",
            ).bind(uid).bind(install_id).bind(&name).bind(&os).bind(&ip).bind(&roots).fetch_one(&st.pool).await?;
            sqlx::query("INSERT INTO acp_host_grants(host_id,user_id,role) VALUES($1,$2,'owner') ON CONFLICT DO NOTHING")
                .bind(host_id).bind(uid).execute(&st.pool).await?;
            host_id
        }
    };

    let conn_id = Uuid::new_v4();
    let run_ids = hello["run_ids"].as_bool() == Some(true);
    let run_survival = hello["capabilities"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|x| x.as_str() == Some("run_survival")));
    let (tx, mut rx) = mpsc::channel::<ConnMsg>(crate::state::CONN_QUEUE);
    {
        let _lifecycle = st.lock_acp_host(host_id).await;
        if !host_connection_valid(&st, legacy_uid, scoped, session_version, sid).await {
            let _ = socket.send(Message::Close(None)).await;
            return Ok(());
        }
        let online = sqlx::query(
            "UPDATE acp_hosts SET online = true, latency_ms = 0, last_seen = now() WHERE id = $1",
        )
        .bind(host_id)
        .execute(&st.pool)
        .await;
        if !matches!(online, Ok(result) if result.rows_affected() == 1) {
            let _ = socket.send(Message::Close(None)).await;
            return Ok(());
        }
        // Hold the lifecycle lock until old runs are settled (unless host declares run_survival,
        // in which case host_runs_sync immediately reconciles still-alive worker runs).
        if st.register_acp_host_with_caps(
            host_id,
            legacy_uid,
            scoped.map(|(_, token_id)| token_id),
            conn_id,
            sid,
            tx.clone(),
            run_ids,
            run_survival,
        ) {
            st.fail_acp_host_rpcs(host_id);
        }
        if !run_survival {
            settle_host_running_sessions(&st, uid, host_id).await;
        }
        let _ = tx.try_send(ConnMsg::Frame(
            json!({ "type": "host_ready", "host_id": host_id }).to_string(),
        ));
        if let Ok(h) = load_host(&st, uid, host_id).await {
            broadcast_acp(&st, uid, "host_upserted", json!({ "host": h }));
        }
        crate::supervisor::broadcast_supervisor_presence(&st, host_id, true).await;
    }
    drop(storage);

    let (mut sink, mut stream) = socket.split();
    let ping_every = Duration::from_millis(st.ws_ping_interval_ms.load(Ordering::Relaxed).max(10));
    let idle_timeout = Duration::from_millis(st.ws_idle_timeout_ms.load(Ordering::Relaxed).max(1));
    let mut ping = tokio::time::interval(ping_every);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_inbound = Instant::now();
    let mut last_ping_sent: Option<Instant> = None;
    let mut last_latency_reported: Option<i32> = None;

    loop {
        tokio::select! {
            biased;
            msg = rx.recv() => {
                match msg {
                    Some(ConnMsg::Frame(f)) => {
                        if sink.send(Message::Text(f.into())).await.is_err() {
                            break;
                        }
                    }
                    Some(ConnMsg::Shutdown(f)) => {
                        let _ = sink.send(Message::Text(f.into())).await;
                        let _ = sink.send(Message::Close(None)).await;
                        break;
                    }
                    None => break,
                }
            }
            frame = stream.next() => {
                match frame {
                    Some(Ok(Message::Text(txt))) => {
                        last_inbound = Instant::now();
                        let Some(_storage) = crate::backup::storage_operation(&st) else {
                            break;
                        };
                        let _lifecycle = st.lock_acp_host(host_id).await;
                        if !is_current_host(&st, host_id, conn_id) {
                            break;
                        }
                        handle_host_frame(&st, uid, host_id, run_ids, &txt).await;
                    }
                    Some(Ok(Message::Pong(_))) => {
                        last_inbound = Instant::now();
                        if let Some(sent) = last_ping_sent.take() {
                            let Some(_storage) = crate::backup::storage_operation(&st) else {
                                break;
                            };
                            let _lifecycle = st.lock_acp_host(host_id).await;
                            if !is_current_host(&st, host_id, conn_id) {
                                break;
                            }
                            let ms = sent.elapsed().as_millis().min(9999) as i32;
                            let changed = last_latency_reported
                                .map(|prev| (prev - ms).abs() >= 5)
                                .unwrap_or(true);
                            let _ = sqlx::query(
                                "UPDATE acp_hosts SET latency_ms = $2, last_seen = now() WHERE id = $1",
                            )
                            .bind(host_id)
                            .bind(ms)
                            .execute(&st.pool)
                            .await;
                            if changed {
                                last_latency_reported = Some(ms);
                                if let Ok(h) = load_host(&st, uid, host_id).await {
                                    broadcast_acp(&st, uid, "host_upserted", json!({ "host": h }));
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Ping(d))) => {
                        last_inbound = Instant::now();
                        if sink.send(Message::Pong(d)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {
                        last_inbound = Instant::now();
                    }
                }
            }
            _ = ping.tick() => {
                if last_inbound.elapsed() > idle_timeout {
                    break;
                }
                if !host_connection_valid(&st, legacy_uid, scoped, session_version, sid).await {
                    break;
                }
                last_ping_sent = Some(Instant::now());
                if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
        }
    }

    let storage = crate::backup::storage_operation(&st);
    let _lifecycle = st.lock_acp_host(host_id).await;
    if st.unregister_acp_host(host_id, conn_id) {
        st.fail_acp_host_rpcs(host_id);
        let Some(_storage) = storage else {
            // A new connection settles leftover runs after maintenance.
            return Ok(());
        };
        let _ = sqlx::query(
            "UPDATE acp_hosts SET online = false, latency_ms = 0, last_seen = now() WHERE id = $1",
        )
        .bind(host_id)
        .execute(&st.pool)
        .await;

        if run_survival {
            let grace = chrono::Utc::now()
                + chrono::Duration::seconds(crate::supervisor::RUN_SURVIVAL_GRACE_SECS);
            let _ = sqlx::query(
                "UPDATE acp_sessions s
                    SET disconnect_grace_until = $2, updated_at = now()
                   FROM acp_workspaces w
                  WHERE s.acp_workspace_id = w.id AND w.acp_host_id = $1 AND s.running = true",
            )
            .bind(host_id)
            .bind(grace)
            .execute(&st.pool)
            .await;
        } else {
            settle_host_running_sessions(&st, uid, host_id).await;
        }

        if let Ok(h) = load_host(&st, uid, host_id).await {
            broadcast_acp(&st, uid, "host_upserted", json!({ "host": h }));
        }
        crate::supervisor::broadcast_supervisor_presence(&st, host_id, false).await;
    }

    Ok(())
}

async fn host_connection_valid(st: &SharedState, legacy_uid: Option<Uuid>, scoped: Option<(Uuid, Uuid)>, session_version: i64, sid: Option<Uuid>) -> bool {
    if let Some(uid) = legacy_uid {
        crate::auth::grant_valid(&st.pool, uid, session_version, sid).await
    } else if let Some((host_id, token_id)) = scoped {
        let token_ok = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM acp_host_tokens WHERE id = $1 AND host_id = $2 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now()))",
        ).bind(token_id).bind(host_id).fetch_one(&st.pool).await.unwrap_or(false);
        token_ok && crate::auth::host_has_active_owner(&st.pool, host_id).await
    } else { false }
}

fn is_current_host(st: &SharedState, host_id: Uuid, conn_id: Uuid) -> bool {
    st.acp_hosts
        .get(&host_id)
        .is_some_and(|conn| conn.conn_id == conn_id)
}

/// 停止该宿主所有正在进行的会话、拒绝挂起的权限卡片并收敛流式与进行中工具块，防止断连/重连顶替后前端卡在运行态。
async fn settle_host_running_sessions(st: &SharedState, uid: Uuid, host_id: Uuid) {
    let paused_sessions = sqlx::query_scalar::<_, Uuid>(
        "UPDATE acp_sessions s SET running = false, run_id = NULL, updated_at = now()
          FROM acp_workspaces w
         WHERE s.acp_workspace_id = w.id AND w.acp_host_id = $1 AND s.running = true
         RETURNING s.id",
    )
    .bind(host_id)
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();
    st.clear_host_seq_for_sessions(&paused_sessions);

    for sess_id in &paused_sessions {
        if let Ok(s) = load_session_meta(&st.pool, uid, *sess_id).await {
            broadcast_acp(st, uid, "session_upserted", json!({ "session": s }));
        }
    }

    let aborted_turns = sqlx::query(
        "UPDATE acp_turns t
            SET status = 'rejected',
                payload = jsonb_set(t.payload, '{chosen_option}', '\"host_disconnected\"'::jsonb),
                updated_at = now()
           FROM acp_sessions s
           JOIN acp_workspaces w ON w.id = s.acp_workspace_id
          WHERE t.acp_session_id = s.id AND w.acp_host_id = $1
            AND t.role = 'permission' AND t.status = 'pending'
          RETURNING t.id, t.acp_session_id, t.seq, t.role, t.status, t.payload, t.created_at, t.updated_at",
    )
    .bind(host_id)
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();

    for r in &aborted_turns {
        let tv = turn_from_row(r);
        broadcast_acp(
            st,
            uid,
            "turn_upserted",
            json!({ "session_id": tv.session_id, "turn": tv }),
        );
    }

    let settled_streams = sqlx::query(
        "UPDATE acp_turns t
            SET status = 'done', updated_at = now()
           FROM acp_sessions s
           JOIN acp_workspaces w ON w.id = s.acp_workspace_id
          WHERE t.acp_session_id = s.id AND w.acp_host_id = $1
            AND t.role IN ('agent_text', 'agent_thought') AND t.status = 'streaming'
          RETURNING t.id, t.acp_session_id, t.seq, t.role, t.status, t.payload, t.created_at, t.updated_at",
    )
    .bind(host_id)
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();

    for r in &settled_streams {
        let tv = turn_from_row(r);
        broadcast_acp(
            st,
            uid,
            "turn_upserted",
            json!({ "session_id": tv.session_id, "turn": tv }),
        );
    }

    let failed_tools = sqlx::query(
        "UPDATE acp_turns t
            SET status = 'failed',
                payload = jsonb_set(t.payload, '{is_error}', 'true'::jsonb),
                updated_at = now()
           FROM acp_sessions s
           JOIN acp_workspaces w ON w.id = s.acp_workspace_id
          WHERE t.acp_session_id = s.id AND w.acp_host_id = $1
            AND t.role = 'tool_call' AND t.status IN ('pending', 'in_progress')
          RETURNING t.id, t.acp_session_id, t.seq, t.role, t.status, t.payload, t.created_at, t.updated_at",
    )
    .bind(host_id)
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();

    for r in &failed_tools {
        let tv = turn_from_row(r);
        broadcast_acp(
            st,
            uid,
            "turn_upserted",
            json!({ "session_id": tv.session_id, "turn": tv }),
        );
    }

    for sess_id in paused_sessions {
        broadcast_acp(
            st,
            uid,
            "session_activity",
            json!({ "session_id": sess_id, "phase": "idle", "detail": "" }),
        );
    }
}

/// 按给定 session_id 列表收敛已失效的运行中会话（供 `host_runs_sync` 与 90s 断线宽限到期清扫复用）。
pub(crate) async fn settle_specific_sessions(
    st: &SharedState,
    uid: Uuid,
    session_ids: &[Uuid],
    reason: &str,
) -> usize {
    if session_ids.is_empty() {
        return 0;
    }
    let settled = sqlx::query_as::<_, (Uuid, Option<Uuid>)>(
        "UPDATE acp_sessions
            SET running = false, run_id = NULL, disconnect_grace_until = NULL,
                followup_queue = '[]'::jsonb, updated_at = now()
          WHERE id = ANY($1) AND running = true
          RETURNING id, task_id",
    )
    .bind(session_ids)
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();
    if settled.is_empty() {
        return 0;
    }
    let ids: Vec<Uuid> = settled.iter().map(|(id, _)| *id).collect();
    st.clear_host_seq_for_sessions(&ids);
    let _ = sqlx::query(
        "UPDATE acp_turns
            SET status = 'rejected',
                payload = jsonb_set(payload, '{chosen_option}', to_jsonb($2::text)),
                updated_at = now()
          WHERE acp_session_id = ANY($1) AND role = 'permission' AND status = 'pending'",
    )
    .bind(&ids)
    .bind(reason)
    .execute(&st.pool)
    .await;
    let _ = sqlx::query(
        "UPDATE acp_turns
            SET status = 'done', updated_at = now()
          WHERE acp_session_id = ANY($1) AND role IN ('agent_text', 'agent_thought') AND status = 'streaming'",
    )
    .bind(&ids)
    .execute(&st.pool)
    .await;
    let _ = sqlx::query(
        "UPDATE acp_turns
            SET status = 'failed',
                payload = jsonb_set(payload, '{is_error}', 'true'::jsonb),
                updated_at = now()
          WHERE acp_session_id = ANY($1) AND role = 'tool_call' AND status IN ('pending', 'in_progress')",
    )
    .bind(&ids)
    .execute(&st.pool)
    .await;

    for (sid, task_opt) in &settled {
        if !uid.is_nil() {
            if let Ok(s) = load_session_meta(&st.pool, uid, *sid).await {
                broadcast_acp(st, uid, "session_upserted", json!({ "session": s }));
            }
            broadcast_acp(
                st,
                uid,
                "session_activity",
                json!({ "session_id": sid, "phase": "idle", "detail": "" }),
            );
        }
        if let Some(tid) = task_opt {
            let row = sqlx::query_as::<_, (Uuid, Uuid, Uuid)>(
                "UPDATE supervisor_tasks
                    SET state = 'failed', cancel_reason = $2, approval_waiting_since = NULL,
                        updated_at = now()
                  WHERE id = $1
                    AND state IN ('pending','planning','running','waiting_permission')
                  RETURNING supervisor_bot_id, conversation_id, root_task_id",
            )
            .bind(tid)
            .bind(reason)
            .fetch_optional(&st.pool)
            .await
            .ok()
            .flatten();
            if let Some((sup_id, conv_id, root_id)) = row {
                crate::supervisor::release_workspace_lease(&st.pool, *tid).await;
                if let Ok(tv) = crate::supervisor::load_task_view(&st.pool, *tid).await {
                    crate::supervisor::broadcast_task_upserted(st, &tv);
                    let _ = crate::supervisor::sync_task_card(st, &tv).await;
                    if let Some(pid) = tv.parent_task_id {
                        let _ = crate::supervisor::notify_parent_delegation_settled(st, pid, &tv).await;
                    }
                }
                let dedupe = format!("grace:{tid}:{reason}");
                let _ = crate::supervisor::dispatcher::enqueue_event(
                    &st.pool,
                    sup_id,
                    conv_id,
                    Some(root_id),
                    Some(*tid),
                    "worker_failed",
                    json!({ "task_id": tid, "reason": reason }),
                    &dedupe,
                    true,
                )
                .await;
                st.supervisor_wake.notify_waiters();
            }
        }
    }
    settled.len()
}

pub(crate) async fn settle_expired_grace_sessions(
    st: &SharedState,
    uid: Uuid,
    host_id: Uuid,
) -> usize {
    let expired: Vec<Uuid> = sqlx::query_scalar(
        "SELECT s.id
           FROM acp_sessions s
           JOIN acp_workspaces w ON w.id = s.acp_workspace_id
          WHERE w.acp_host_id = $1 AND s.running = true
            AND s.disconnect_grace_until IS NOT NULL
            AND s.disconnect_grace_until <= now()",
    )
    .bind(host_id)
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();
    settle_specific_sessions(st, uid, &expired, "host_disconnected").await
}

async fn handle_host_frame(st: &SharedState, uid: Uuid, host_id: Uuid, run_ids: bool, raw: &str) {
    if raw.len() > 8 * 1024 * 1024 {
        tracing::warn!(host_id = %host_id, bytes = raw.len(), "dropping oversized acp host frame");
        return;
    }
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return;
    };
    let Some(kind) = v["type"].as_str() else {
        return;
    };

    if matches!(kind, "agent_status" | "agent_models")
        && !v["run_id"].is_null()
        && matching_run(st, uid, host_id, run_ids, &v).await.is_none()
    {
        return;
    }

    match kind {
        "rpc_result" => {
            let Some(req_id) = v["req_id"].as_str().and_then(|s| Uuid::parse_str(s).ok()) else {
                return;
            };
            if let Some((_, (_, tx))) = st
                .acp_rpc_wait
                .remove_if(&req_id, |_, (expected_host, _)| *expected_host == host_id)
            {
                if v["ok"].as_bool() == Some(true) {
                    let _ = tx.send(Ok(v["data"].clone()));
                } else {
                    let msg = v["error"]
                        .as_str()
                        .unwrap_or("rpc execution failed")
                        .chars()
                        .take(500)
                        .collect();
                    let _ = tx.send(Err(msg));
                }
            }
        }
        "agent_status" => {
            let Some(agent_id) = v["agent_id"].as_str().and_then(|s| Uuid::parse_str(s).ok()) else {
                return;
            };
            let status = match v["status"].as_str() {
                Some("online") => "online",
                Some("installing") => "installing",
                Some("offline") => "offline",
                _ => "standby",
            };
            let updated = sqlx::query(
                "UPDATE acp_agents SET status = $3, updated_at = now()
                  WHERE id = $1 AND acp_host_id = $2 AND user_id = $4",
            )
            .bind(agent_id)
            .bind(host_id)
            .bind(status)
            .bind(uid)
            .execute(&st.pool)
            .await;
            if updated.is_ok() {
                if let Ok(ag) = load_agent(&st.pool, uid, agent_id).await {
                    broadcast_acp(&st, uid, "agent_upserted", json!({ "agent": ag }));
                }
            }
        }
        "agent_models" => {
            let Some(agent_id) = v["agent_id"].as_str().and_then(|s| Uuid::parse_str(s).ok()) else {
                return;
            };
            let session_id = v["session_id"].as_str().and_then(|s| Uuid::parse_str(s).ok());
            let probed_default = v["default_model"].as_str();
            let probed_options: Vec<String> =
                serde_json::from_value(v["model_options"].clone()).unwrap_or_default();
            let _ = apply_agent_probed_models(
                st,
                uid,
                agent_id,
                Some(host_id),
                session_id,
                probed_default,
                &probed_options,
            )
            .await;
        }
        "host_runs_sync" => {
            let mut alive = std::collections::HashSet::<(Uuid, Option<Uuid>)>::new();
            if let Some(arr) = v["active_runs"].as_array() {
                for item in arr {
                    if let Some(sid) = item["session_id"]
                        .as_str()
                        .and_then(|s| Uuid::parse_str(s).ok())
                    {
                        let rid = item["run_id"]
                            .as_str()
                            .and_then(|s| Uuid::parse_str(s).ok());
                        alive.insert((sid, rid));
                    }
                }
            }
            let running_rows = sqlx::query_as::<_, (Uuid, Option<Uuid>)>(
                "SELECT s.id, s.run_id
                   FROM acp_sessions s
                   JOIN acp_workspaces w ON w.id = s.acp_workspace_id
                  WHERE w.acp_host_id = $1 AND s.running = true",
            )
            .bind(host_id)
            .fetch_all(&st.pool)
            .await
            .unwrap_or_default();
            let mut keep_ids = Vec::new();
            let mut drop_ids = Vec::new();
            for (sid, rid) in running_rows {
                if alive.contains(&(sid, rid)) {
                    keep_ids.push(sid);
                } else {
                    drop_ids.push(sid);
                }
            }
            if !keep_ids.is_empty() {
                let _ = sqlx::query(
                    "UPDATE acp_sessions
                        SET disconnect_grace_until = NULL, updated_at = now()
                      WHERE id = ANY($1)",
                )
                .bind(&keep_ids)
                .execute(&st.pool)
                .await;
            }
            if !drop_ids.is_empty() {
                settle_specific_sessions(st, uid, &drop_ids, "host_restarted").await;
            }
        }
        "wakeup_done" => {
            let Some(wakeup_id) = v["wakeup_id"]
                .as_str()
                .and_then(|s| Uuid::parse_str(s).ok())
            else {
                return;
            };
            let outcome = crate::supervisor::WakeupOutcome {
                status: v["status"].as_str().unwrap_or("ok").to_string(),
                final_text: v["final_text"].as_str().unwrap_or("").to_string(),
                error: v["error"].as_str().map(str::to_string),
                brain_session_id: v["brain_session_id"]
                    .as_str()
                    .and_then(|s| Uuid::parse_str(s).ok()),
            };
            // final_text 绝不写入 messages；仅通过 oneshot 交给 drivers.rs 记入 supervisor_brain 抽屉
            if let Some((_, tx)) = st.wakeup_waiters.remove(&wakeup_id) {
                let _ = tx.send(outcome);
            }
        }
        "session_update" => {
            handle_session_update(st, uid, host_id, run_ids, &v).await;
        }
        _ => {}
    }
}

async fn matching_run(
    st: &SharedState,
    _uid: Uuid,
    host_id: Uuid,
    run_ids: bool,
    v: &Value,
) -> Option<(Uuid, Uuid, Option<Uuid>, String, Option<Uuid>)> {
    let sess_id = v["session_id"].as_str().and_then(|s| Uuid::parse_str(s).ok())?;
    let (ws_id, run_id, origin, task_id) =
        sqlx::query_as::<_, (Uuid, Option<Uuid>, String, Option<Uuid>)>(
            "SELECT s.acp_workspace_id, s.run_id, s.origin, s.task_id
               FROM acp_sessions s
               JOIN acp_workspaces w ON w.id = s.acp_workspace_id
              WHERE s.id = $1 AND w.acp_host_id = $2 AND s.running",
        )
        .bind(sess_id)
        .bind(host_id)
        .fetch_optional(&st.pool)
        .await
        .ok()
        .flatten()?;

    let incoming_run = &v["run_id"];
    if (run_ids || !incoming_run.is_null())
        && incoming_run
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
            .is_none_or(|id| Some(id) != run_id)
    {
        return None;
    }
    Some((sess_id, ws_id, run_id, origin, task_id))
}

async fn handle_session_update(st: &SharedState, uid: Uuid, host_id: Uuid, run_ids: bool, v: &Value) {
    let Some((sess_id, ws_id, run_id, origin, task_id)) =
        matching_run(st, uid, host_id, run_ids, v).await
    else {
        return;
    };
    let Some(kind) = v["kind"].as_str() else {
        return;
    };

    // 仅先检查 host_seq 高水位，绝不在持久化完成前提前推进（防止写库失败后丢弃重连回放）
    let incoming_host_seq = run_id.and_then(|rid| v["host_seq"].as_u64().map(|seq| (rid, seq)));
    if let Some((rid, seq)) = incoming_host_seq {
        if st
            .host_seq_hwm
            .get(&(sess_id, rid))
            .is_some_and(|hwm| seq <= *hwm)
        {
            return;
        }
    }
    let mut persisted = true;

    if origin == "supervisor_worker" && kind != "activity" {
        if let Some(tid) = task_id {
            let _ = sqlx::query(
                "UPDATE supervisor_tasks SET last_activity_at = now() WHERE id = $1",
            )
            .bind(tid)
            .execute(&st.pool)
            .await;
        }
    }

    match kind {
        "session_ready" => {
            let resume_state = v["resume_state"]
                .as_str()
                .filter(|s| matches!(*s, "resumed" | "new"));
            let acp_key = v["acp_session_key"].as_str().map(str::to_string);
            let _ = sqlx::query(
                "UPDATE acp_sessions
                    SET last_resume_state = COALESCE($2, last_resume_state),
                        acp_session_key = COALESCE($3, acp_session_key),
                        updated_at = now()
                  WHERE id = $1",
            )
            .bind(sess_id)
            .bind(resume_state)
            .bind(&acp_key)
            .execute(&st.pool)
            .await;
            if let (Some(tid), Some(rs)) = (task_id, resume_state) {
                let _ = sqlx::query(
                    "UPDATE supervisor_tasks SET resumed_state = $2, updated_at = now() WHERE id = $1",
                )
                .bind(tid)
                .bind(rs)
                .execute(&st.pool)
                .await;
                if let Ok(tv) = crate::supervisor::load_task_view(&st.pool, tid).await {
                    crate::supervisor::broadcast_task_upserted(st, &tv);
                }
            }
            if let Ok(s) = load_session_meta(&st.pool, uid, sess_id).await {
                broadcast_acp(st, uid, "session_upserted", json!({ "session": s }));
            }
        }
        "plan" => {
            let run_key = v["run_key"].as_str().unwrap_or("");
            let steps = v["steps"].clone();
            let payload = json!({ "run_key": run_key, "run_id": run_id, "steps": steps });
            let row = if !run_key.is_empty() {
                sqlx::query(
                    "UPDATE acp_turns SET payload = $3, status = 'done', updated_at = now()
                      WHERE acp_session_id = $1 AND role = 'agent_plan'
                        AND payload->>'run_key' = $2
                        AND payload->>'run_id' IS NOT DISTINCT FROM $4::uuid::text
                      RETURNING id, acp_session_id, seq, role, status, payload, created_at, updated_at",
                )
                .bind(sess_id)
                .bind(run_key)
                .bind(&payload)
                .bind(run_id)
                .fetch_optional(&st.pool)
                .await
                .ok()
                .flatten()
            } else {
                None
            };
            let row = match row {
                Some(r) => Some(r),
                None => insert_turn(st, sess_id, uid, "agent_plan", "done", payload).await,
            };
            if let Some(r) = row {
                let tv = turn_from_row(&r);
                broadcast_acp(
                    st,
                    uid,
                    "turn_upserted",
                    json!({ "session_id": sess_id, "turn": tv }),
                );
            }
        }
        "text_delta" | "text" => {
            upsert_stream_turn(st, sess_id, uid, run_id, "agent_text", kind, v).await;
        }
        "thought_delta" | "thought" => {
            upsert_stream_turn(st, sess_id, uid, run_id, "agent_thought", kind, v).await;
        }
        "tool_call" => {
            handle_tool_call_update(st, sess_id, uid, run_id, v).await;
        }
        "activity" => {
            let phase = truncate_chars(v["phase"].as_str().unwrap_or("").trim(), 40);
            let detail = truncate_chars(v["detail"].as_str().unwrap_or("").trim(), 240);
            let usage = if v["usage"].is_object() {
                v["usage"].clone()
            } else {
                Value::Null
            };
            if !phase.is_empty() || !usage.is_null() {
                broadcast_acp(
                    st,
                    uid,
                    "session_activity",
                    json!({
                        "session_id": sess_id,
                        "phase": phase,
                        "detail": detail,
                        "usage": usage,
                    }),
                );
            }
        }
        "terminal_out" => {
            let cmd_str: String = v["command"].as_str().unwrap_or("").chars().take(1000).collect();
            let output_str: String = v["output"].as_str().unwrap_or("").chars().take(65536).collect();
            let payload = json!({
                "command": cmd_str,
                "output": output_str,
                "exit_code": v["exit_code"].as_i64().unwrap_or(0),
            });
            if let Some(r) = insert_turn(st, sess_id, uid, "terminal_out", "done", payload).await {
                let tv = turn_from_row(&r);
                broadcast_acp(
                    st,
                    uid,
                    "turn_upserted",
                    json!({ "session_id": sess_id, "turn": tv }),
                );
            } else {
                persisted = false;
            }
        }
        "permission_request" => {
            let tool_kind = v["tool_kind"].as_str().unwrap_or("tool");
            let command = v["command"].as_str().unwrap_or("");
            let cwd = v["cwd"].as_str().unwrap_or("");
            let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
            sha2::Digest::update(&mut hasher, format!("{tool_kind}|{command}|{cwd}").as_bytes());
            let params_hash = hex::encode(sha2::Digest::finalize(hasher));
            let timeout_secs: i64 = if let Some(tid) = task_id {
                sqlx::query_scalar::<_, i32>(
                    "SELECT approval_timeout_secs FROM supervisor_tasks WHERE id = $1",
                )
                .bind(tid)
                .fetch_optional(&st.pool)
                .await
                .ok()
                .flatten()
                .unwrap_or(600) as i64
            } else {
                600
            };
            let expires_at = (chrono::Utc::now() + chrono::Duration::seconds(timeout_secs)).to_rfc3339();
            let payload = json!({
                "req_id": v["req_id"].as_str().unwrap_or(""),
                "run_id": run_id,
                "tool_kind": tool_kind,
                "command": command,
                "cwd": cwd,
                "reason": v["reason"].as_str().unwrap_or("请求执行需要确认的工具操作"),
                "params_hash": params_hash,
                "expires_at": expires_at,
                "chosen_option": "",
            });
            if let Some(r) = insert_turn(st, sess_id, uid, "permission", "pending", payload).await {
                let tv = turn_from_row(&r);
                broadcast_acp(
                    st,
                    uid,
                    "turn_upserted",
                    json!({ "session_id": sess_id, "turn": tv }),
                );
                if origin == "supervisor_worker" {
                    if let Some(tid) = task_id {
                        let row = sqlx::query_as::<_, (Uuid, Uuid, Uuid)>(
                            "UPDATE supervisor_tasks
                                SET state = 'waiting_permission',
                                    approval_waiting_since = COALESCE(approval_waiting_since, now()),
                                    last_activity_at = now(),
                                    updated_at = now()
                              WHERE id = $1
                                AND state IN ('pending','planning','running','waiting_permission')
                              RETURNING supervisor_bot_id, conversation_id, root_task_id",
                        )
                        .bind(tid)
                        .fetch_optional(&st.pool)
                        .await
                        .ok()
                        .flatten();
                        if let Some((sup_id, conv_id, root_id)) = row {
                            if let Ok(task_v) = crate::supervisor::load_task_view(&st.pool, tid).await {
                                crate::supervisor::broadcast_task_upserted(st, &task_v);
                                let _ = crate::supervisor::sync_task_card(st, &task_v).await;
                            }
                            let dedupe = format!("perm:{}:{}", tid, tv.id);
                            let _ = crate::supervisor::dispatcher::enqueue_event(
                                &st.pool,
                                sup_id,
                                conv_id,
                                Some(root_id),
                                Some(tid),
                                "permission_requested",
                                json!({
                                    "task_id": tid,
                                    "turn_id": tv.id,
                                    "tool_kind": tool_kind,
                                    "command": truncate_chars(command, 300),
                                    "cwd": cwd,
                                    "expires_at": expires_at,
                                }),
                                &dedupe,
                                true,
                            )
                            .await;
                            st.supervisor_wake.notify_waiters();
                        }
                    }
                }
            }
        }
        "diffs" => {
            let diffs = v["diffs"].clone();
            let ok = sqlx::query(
                "UPDATE acp_sessions SET diffs_json = $2, updated_at = now() WHERE id = $1",
            )
            .bind(sess_id)
            .bind(&diffs)
            .execute(&st.pool)
            .await
            .is_ok();
            if !ok {
                persisted = false;
            }
            if let Ok(s) = load_session_meta(&st.pool, uid, sess_id).await {
                broadcast_acp(st, uid, "session_upserted", json!({ "session": s }));
            }
        }
        "rpc_log" => {
            if let Ok(mut current) = sqlx::query_scalar::<_, Value>(
                "SELECT rpc_logs_json FROM acp_sessions WHERE id = $1",
            )
            .bind(sess_id)
            .fetch_one(&st.pool)
            .await
            {
                let arr = current.as_array_mut();
                if let Some(list) = arr {
                    list.push(v["entry"].clone());
                    if list.len() > 50 {
                        let drop_n = list.len() - 50;
                        list.drain(0..drop_n);
                    }
                    let _ = sqlx::query(
                        "UPDATE acp_sessions SET rpc_logs_json = $2, updated_at = now() WHERE id = $1",
                    )
                    .bind(sess_id)
                    .bind(&current)
                    .execute(&st.pool)
                    .await;
                }
                if let Ok(s) = load_session_meta(&st.pool, uid, sess_id).await {
                    broadcast_acp(st, uid, "session_upserted", json!({ "session": s }));
                }
            }
        }
        "prompt_done" => {
            let acp_session_key = v["acp_session_key"].as_str().map(str::to_string);
            let settled = sqlx::query(
                "UPDATE acp_sessions
                    SET running = false,
                        run_id = NULL,
                        disconnect_grace_until = NULL,
                        acp_session_key = COALESCE($2, acp_session_key),
                        updated_at = now()
                  WHERE id = $1 AND run_id IS NOT DISTINCT FROM $3",
            )
            .bind(sess_id)
            .bind(&acp_session_key)
            .bind(run_id)
            .execute(&st.pool)
            .await;
            // A newer run may have claimed this session after the event was
            // matched. Never settle its turns or overwrite its cancel state.
            if settled.map(|result| result.rows_affected()).unwrap_or(0) == 0 {
                return;
            }
            if let Some(rid) = run_id {
                st.host_seq_hwm.remove(&(sess_id, rid));
            }

            // 将残留的流式正文与思考块收敛为 done
            let settled_streams = sqlx::query(
                "UPDATE acp_turns SET status = 'done', updated_at = now()
                  WHERE acp_session_id = $1
                    AND role IN ('agent_text', 'agent_thought')
                    AND status = 'streaming'
                  RETURNING id, acp_session_id, seq, role, status, payload, created_at, updated_at",
            )
            .bind(sess_id)
            .fetch_all(&st.pool)
            .await
            .unwrap_or_default();
            for r in &settled_streams {
                let tv = turn_from_row(r);
                broadcast_acp(
                    st,
                    uid,
                    "turn_upserted",
                    json!({ "session_id": sess_id, "turn": tv }),
                );
            }

            let expired_permissions = sqlx::query(
                "UPDATE acp_turns SET status = 'rejected',
                        payload = payload || jsonb_build_object('chosen_option', 'cancelled'),
                        updated_at = now()
                  WHERE acp_session_id = $1 AND role = 'permission' AND status = 'pending'
                  RETURNING id, acp_session_id, seq, role, status, payload, created_at, updated_at",
            )
            .bind(sess_id)
            .fetch_all(&st.pool)
            .await
            .unwrap_or_default();
            for r in &expired_permissions {
                let tv = turn_from_row(r);
                broadcast_acp(
                    st,
                    uid,
                    "turn_upserted",
                    json!({ "session_id": sess_id, "turn": tv }),
                );
            }

            let err_msg_opt = v["error"].as_str().map(str::trim).filter(|s| !s.is_empty());
            let settled_tools = if err_msg_opt.is_some() {
                sqlx::query(
                    "UPDATE acp_turns
                        SET status = 'failed',
                            payload = jsonb_set(payload, '{is_error}', 'true'::jsonb),
                            updated_at = now()
                      WHERE acp_session_id = $1
                        AND role = 'tool_call'
                        AND status IN ('pending', 'in_progress')
                      RETURNING id, acp_session_id, seq, role, status, payload, created_at, updated_at",
                )
                .bind(sess_id)
                .fetch_all(&st.pool)
                .await
                .unwrap_or_default()
            } else {
                sqlx::query(
                    "UPDATE acp_turns
                        SET status = 'completed',
                            updated_at = now()
                      WHERE acp_session_id = $1
                        AND role = 'tool_call'
                        AND status IN ('pending', 'in_progress')
                      RETURNING id, acp_session_id, seq, role, status, payload, created_at, updated_at",
                )
                .bind(sess_id)
                .fetch_all(&st.pool)
                .await
                .unwrap_or_default()
            };
            for r in &settled_tools {
                let tv = turn_from_row(r);
                broadcast_acp(
                    st,
                    uid,
                    "turn_upserted",
                    json!({ "session_id": sess_id, "turn": tv }),
                );
            }

            if let Some(err_msg) = err_msg_opt {
                if let Some(r) = insert_turn(
                    st,
                    sess_id,
                    uid,
                    "agent_text",
                    "error",
                    json!({ "text": format!("执行中断：{err_msg}") }),
                )
                .await
                {
                    let tv = turn_from_row(&r);
                    broadcast_acp(
                        st,
                        uid,
                        "turn_upserted",
                        json!({ "session_id": sess_id, "turn": tv }),
                    );
                }
            }

            if v["branch"].is_string() || v["branches"].is_array() {
                let branch = v["branch"].as_str().unwrap_or("");
                let branches = if v["branches"].is_array() {
                    v["branches"].clone()
                } else {
                    json!([])
                };
                let _ = sqlx::query(
                    "UPDATE acp_workspaces
                        SET branch = CASE WHEN $2 <> '' THEN $2 ELSE branch END,
                            branches = CASE WHEN jsonb_array_length($3) > 0 THEN $3 ELSE branches END,
                            updated_at = now()
                      WHERE id = $1",
                )
                .bind(ws_id)
                .bind(branch)
                .bind(&branches)
                .execute(&st.pool)
                .await;
                if let Ok(ws) = load_workspace(&st.pool, uid, ws_id).await {
                    broadcast_acp(st, uid, "workspace_upserted", json!({ "workspace": ws }));
                }
            }

            if origin == "supervisor_worker" {
                if let Some(tid) = task_id {
                    let facts = v.get("handover_facts").filter(|x| x.is_object()).cloned();
                    let wt_path = v["worktree_path"].as_str().map(str::to_string);
                    let wt_branch = v["worktree_branch"].as_str().map(str::to_string);
                    let _ = sqlx::query(
                        "UPDATE supervisor_tasks
                            SET handover_json = CASE
                                    WHEN $2::jsonb IS NOT NULL
                                    THEN COALESCE(handover_json, '{}'::jsonb) || jsonb_build_object('facts', $2::jsonb)
                                    ELSE handover_json
                                END,
                                worktree_path = COALESCE($3, worktree_path),
                                worktree_branch = COALESCE($4, worktree_branch),
                                approval_waiting_since = NULL,
                                last_activity_at = now(),
                                updated_at = now()
                          WHERE id = $1",
                    )
                    .bind(tid)
                    .bind(&facts)
                    .bind(&wt_path)
                    .bind(&wt_branch)
                    .execute(&st.pool)
                    .await;

                    // 若队列中有等待追问，立即自动 drain 而不把任务标记为空闲/完成
                    let policy_violation = v["policy_violation"].as_bool() == Some(true);
                    if err_msg_opt.is_none()
                        && !policy_violation
                        && crate::supervisor::dispatcher::drain_followup_queue(st, host_id, sess_id)
                            .await
                    {
                        if let Ok(s) = load_session_meta(&st.pool, uid, sess_id).await {
                            broadcast_acp(st, uid, "session_upserted", json!({ "session": s }));
                        }
                        return;
                    }

                    if let Ok(task_v) = crate::supervisor::load_task_view(&st.pool, tid).await {
                        crate::supervisor::broadcast_task_upserted(st, &task_v);
                        let _ = crate::supervisor::sync_task_card(st, &task_v).await;
                        if crate::supervisor::is_active_task_state(&task_v.state) {
                            let ev_type = if err_msg_opt.is_some() || policy_violation {
                                "worker_failed"
                            } else {
                                "worker_completed"
                            };
                            let dedupe = format!(
                                "wdone:{}:{}",
                                tid,
                                run_id.map(|r| r.to_string()).unwrap_or_else(|| "none".into())
                            );
                            let _ = crate::supervisor::dispatcher::enqueue_event(
                                &st.pool,
                                task_v.supervisor_bot_id,
                                task_v.conversation_id,
                                Some(task_v.root_task_id),
                                Some(tid),
                                ev_type,
                                json!({
                                    "task_id": tid,
                                    "session_id": sess_id,
                                    "run_id": run_id,
                                    "error": err_msg_opt,
                                    "policy_violation": policy_violation,
                                    "handover_facts": facts,
                                }),
                                &dedupe,
                                true,
                            )
                            .await;
                            st.supervisor_wake.notify_waiters();
                        }
                    }
                }
            }

            if let Ok(s) = load_session_meta(&st.pool, uid, sess_id).await {
                broadcast_acp(st, uid, "session_upserted", json!({ "session": s }));
            }
            broadcast_acp(
                st,
                uid,
                "session_activity",
                json!({ "session_id": sess_id, "phase": "idle", "detail": "" }),
            );
        }
        _ => {}
    }

    // 仅在持久化成功后推进 host_seq 高水位（prompt_done 已清理该 run 条目）
    if persisted && kind != "prompt_done" {
        if let Some((rid, seq)) = incoming_host_seq {
            let mut hwm = st.host_seq_hwm.entry((sess_id, rid)).or_insert(0);
            if seq > *hwm {
                *hwm = seq;
            }
        }
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn normalize_tool_status(raw: Option<&str>) -> Option<&'static str> {
    match raw.map(str::trim) {
        Some("pending") => Some("pending"),
        Some("in_progress") => Some("in_progress"),
        Some("completed") => Some("completed"),
        Some("failed") => Some("failed"),
        _ => None,
    }
}

pub(crate) fn merge_tool_call_payload(
    existing: Option<&Value>,
    incoming: &Value,
    tool_call_id: &str,
) -> Value {
    let name = incoming["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, 120))
        .unwrap_or_else(|| {
            existing
                .and_then(|e| e["name"].as_str())
                .unwrap_or("")
                .to_string()
        });

    let kind = incoming["tool_kind"]
        .as_str()
        .or_else(|| incoming["kind"].as_str().filter(|s| *s != "tool_call"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, 40))
        .unwrap_or_else(|| {
            existing
                .and_then(|e| e["kind"].as_str())
                .unwrap_or("other")
                .to_string()
        });

    let title = incoming["title"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, 300))
        .unwrap_or_else(|| {
            existing
                .and_then(|e| e["title"].as_str())
                .unwrap_or("")
                .to_string()
        });

    let input = match &incoming["input"] {
        Value::String(s) if !s.is_empty() => truncate_chars(s, 16_384),
        Value::Object(_) | Value::Array(_) => {
            let s = serde_json::to_string_pretty(&incoming["input"]).unwrap_or_default();
            if s.is_empty() {
                existing
                    .and_then(|e| e["input"].as_str())
                    .unwrap_or("")
                    .to_string()
            } else {
                truncate_chars(&s, 16_384)
            }
        }
        _ => existing
            .and_then(|e| e["input"].as_str())
            .unwrap_or("")
            .to_string(),
    };

    let prev_output = existing.and_then(|e| e["output"].as_str()).unwrap_or("");
    let output = if let Some(s) = incoming["output"].as_str().filter(|s| !s.is_empty()) {
        truncate_chars(s, 65_536)
    } else if let Some(delta) = incoming["output_delta"].as_str().filter(|d| !d.is_empty()) {
        let mut combined = String::with_capacity(
            prev_output
                .len()
                .saturating_add(delta.len())
                .min(65_536 * 4),
        );
        combined.push_str(prev_output);
        combined.push_str(delta);
        truncate_chars(&combined, 65_536)
    } else {
        prev_output.to_string()
    };

    let locations: Vec<String> = incoming["locations"]
        .as_array()
        .filter(|arr| !arr.is_empty())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::trim).filter(|s| !s.is_empty()))
                .take(20)
                .map(|s| truncate_chars(s, 300))
                .collect()
        })
        .unwrap_or_else(|| {
            existing
                .and_then(|e| serde_json::from_value::<Vec<String>>(e["locations"].clone()).ok())
                .unwrap_or_default()
        });

    let diffs: Vec<Value> = incoming["diffs"]
        .as_array()
        .filter(|arr| !arr.is_empty())
        .map(|arr| {
            arr.iter()
                .filter_map(|d| {
                    let path = d["path"].as_str()?.trim();
                    if path.is_empty() {
                        return None;
                    }
                    let old_text = d["old_text"].as_str().map(|s| truncate_chars(s, 32_768));
                    let new_text = truncate_chars(d["new_text"].as_str().unwrap_or(""), 32_768);
                    Some(json!({
                        "path": truncate_chars(path, 300),
                        "old_text": old_text,
                        "new_text": new_text,
                    }))
                })
                .take(10)
                .collect()
        })
        .unwrap_or_else(|| {
            existing
                .and_then(|e| e["diffs"].as_array().cloned())
                .unwrap_or_default()
        });

    let duration_ms = incoming["duration_ms"]
        .as_u64()
        .or_else(|| existing.and_then(|e| e["duration_ms"].as_u64()));

    let status_norm = normalize_tool_status(incoming["status"].as_str());
    let is_error = incoming["is_error"].as_bool().unwrap_or_else(|| {
        if status_norm == Some("failed") {
            true
        } else if status_norm == Some("completed") {
            false
        } else {
            existing
                .and_then(|e| e["is_error"].as_bool())
                .unwrap_or(false)
        }
    });

    let mut out = json!({
        "tool_call_id": tool_call_id,
        "name": name,
        "kind": kind,
        "title": title,
        "input": input,
        "output": output,
        "locations": locations,
        "diffs": diffs,
        "is_error": is_error,
    });
    if let Some(ms) = duration_ms {
        out["duration_ms"] = json!(ms);
    }
    out
}

async fn upsert_stream_turn(
    st: &SharedState,
    sess_id: Uuid,
    uid: Uuid,
    run_id: Option<Uuid>,
    role: &str,
    kind: &str,
    v: &Value,
) {
    let turn_key = truncate_chars(v["turn_key"].as_str().unwrap_or(""), 120);
    let delta = truncate_chars(v["delta"].as_str().unwrap_or(""), 65_536);
    let full_text: Option<String> = v["text"].as_str().map(|s| truncate_chars(s, 262_144));
    let done = v["done"]
        .as_bool()
        .unwrap_or(kind == "text" || kind == "thought");
    let duration_ms: Option<i64> = v["duration_ms"]
        .as_u64()
        .and_then(|n| i64::try_from(n).ok());
    let status = if done { "done" } else { "streaming" };

    let mut tx = match st.pool.begin().await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(session_id = %sess_id, role, error = %e, "stream_turn begin tx failed");
            return;
        }
    };
    let locked = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM acp_sessions WHERE id = $1 AND user_id = $2 FOR UPDATE",
    )
    .bind(sess_id)
    .bind(uid)
    .fetch_optional(&mut *tx)
    .await
    .ok()
    .flatten();
    if locked.is_none() {
        return;
    }

    let updated_existing = if !turn_key.is_empty() {
        sqlx::query(
            "UPDATE acp_turns
                SET payload = jsonb_strip_nulls(jsonb_build_object(
                        'turn_key', $4::text,
                        'run_id', $9::uuid,
                        'text', CASE WHEN $5::text IS NOT NULL
                                     THEN left($5, 262144)
                                     ELSE left(COALESCE(payload->>'text', '') || $6::text, 262144)
                                END,
                        'duration_ms', COALESCE(to_jsonb($7::bigint), payload->'duration_ms')
                    )),
                    status = $8,
                    updated_at = now()
              WHERE id = (
                  SELECT id FROM acp_turns
                   WHERE acp_session_id = $1 AND role = $2
                     AND payload->>'turn_key' = $3
                     AND payload->>'run_id' IS NOT DISTINCT FROM $9::uuid::text
                   LIMIT 1
              )
              RETURNING id, acp_session_id, seq, role, status, payload, created_at, updated_at",
        )
        .bind(sess_id)
        .bind(role)
        .bind(&turn_key)
        .bind(&turn_key)
        .bind(full_text.as_deref())
        .bind(&delta)
        .bind(duration_ms)
        .bind(status)
        .bind(run_id)
        .fetch_optional(&mut *tx)
        .await
        .unwrap_or(None)
    } else {
        None
    };

    let row = match updated_existing {
        Some(r) => Some(r),
        None => {
            let initial = full_text.unwrap_or(delta);
            let mut initial_payload = json!({ "turn_key": turn_key, "run_id": run_id, "text": initial });
            if let Some(ms) = duration_ms {
                initial_payload["duration_ms"] = json!(ms);
            }
            match insert_turn_tx(&mut *tx, sess_id, uid, role, status, &initial_payload).await {
                Ok(r) => Some(r),
                Err(e) => {
                    tracing::warn!(session_id = %sess_id, role, error = %e, "insert stream turn failed");
                    None
                }
            }
        }
    };

    if row.is_some() && tx.commit().await.is_ok() {
        if let Some(r) = row {
            let tv = turn_from_row(&r);
            broadcast_acp(
                st,
                uid,
                "turn_upserted",
                json!({ "session_id": sess_id, "turn": tv }),
            );
        }
    }
}

async fn handle_tool_call_update(
    st: &SharedState,
    sess_id: Uuid,
    uid: Uuid,
    run_id: Option<Uuid>,
    v: &Value,
) {
    let tool_call_id = v["tool_call_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, 128))
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    let mut tx = match st.pool.begin().await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(session_id = %sess_id, error = %e, "tool_call begin tx failed");
            return;
        }
    };
    let locked = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM acp_sessions WHERE id = $1 AND user_id = $2 FOR UPDATE",
    )
    .bind(sess_id)
    .bind(uid)
    .fetch_optional(&mut *tx)
    .await
    .ok()
    .flatten();
    if locked.is_none() {
        return;
    }

    let existing = sqlx::query_as::<_, (Uuid, String, Value)>(
        "SELECT id, status, payload FROM acp_turns
          WHERE acp_session_id = $1 AND role = 'tool_call'
            AND payload->>'tool_call_id' = $2
            AND payload->>'run_id' IS NOT DISTINCT FROM $3::uuid::text
          LIMIT 1",
    )
    .bind(sess_id)
    .bind(&tool_call_id)
    .bind(run_id)
    .fetch_optional(&mut *tx)
    .await
    .ok()
    .flatten();

    let next_status = normalize_tool_status(v["status"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| {
            existing
                .as_ref()
                .map(|(_, st_s, _)| st_s.clone())
                .unwrap_or_else(|| "in_progress".to_string())
        });

    let mut merged_payload = merge_tool_call_payload(
        existing.as_ref().map(|(_, _, p)| p),
        v,
        &tool_call_id,
    );
    merged_payload["run_id"] = json!(run_id);

    let row = match existing {
        Some((turn_id, _, _)) => sqlx::query(
            "UPDATE acp_turns
                SET status = $2, payload = $3, updated_at = now()
              WHERE id = $1
              RETURNING id, acp_session_id, seq, role, status, payload, created_at, updated_at",
        )
        .bind(turn_id)
        .bind(&next_status)
        .bind(&merged_payload)
        .fetch_optional(&mut *tx)
        .await
        .ok()
        .flatten(),
        None => {
            match insert_turn_tx(
                &mut *tx,
                sess_id,
                uid,
                "tool_call",
                &next_status,
                &merged_payload,
            )
            .await
            {
                Ok(r) => Some(r),
                Err(e) => {
                    tracing::warn!(session_id = %sess_id, error = %e, "insert tool_call turn failed");
                    None
                }
            }
        }
    };

    if row.is_some() && tx.commit().await.is_ok() {
        if let Some(r) = row {
            let tv = turn_from_row(&r);
            broadcast_acp(
                st,
                uid,
                "turn_upserted",
                json!({ "session_id": sess_id, "turn": tv }),
            );
        }
    }
}

pub(crate) async fn insert_turn_tx<'e, E>(
    exec: E,
    sess_id: Uuid,
    uid: Uuid,
    role: &str,
    status: &str,
    payload: &Value,
) -> Result<sqlx::postgres::PgRow, sqlx::Error>
where
    E: sqlx::PgExecutor<'e>,
{
    sqlx::query(
        "INSERT INTO acp_turns (acp_session_id, user_id, seq, role, status, payload)
         VALUES (
             $1,
             $2,
             (SELECT COALESCE(MAX(seq), 0) + 1 FROM acp_turns WHERE acp_session_id = $1),
             $3,
             $4,
             $5
         )
         RETURNING id, acp_session_id, seq, role, status, payload, created_at, updated_at",
    )
    .bind(sess_id)
    .bind(uid)
    .bind(role)
    .bind(status)
    .bind(payload)
    .fetch_one(exec)
    .await
}

pub(crate) async fn insert_turn(
    st: &SharedState,
    sess_id: Uuid,
    uid: Uuid,
    role: &str,
    status: &str,
    payload: Value,
) -> Option<sqlx::postgres::PgRow> {
    let mut tx = match st.pool.begin().await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(session_id = %sess_id, error = %e, "insert_turn begin tx failed");
            return None;
        }
    };
    let locked = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM acp_sessions WHERE id = $1 AND user_id = $2 FOR UPDATE",
    )
    .bind(sess_id)
    .bind(uid)
    .fetch_optional(&mut *tx)
    .await;
    if !matches!(locked, Ok(Some(_))) {
        return None;
    }
    match insert_turn_tx(&mut *tx, sess_id, uid, role, status, &payload).await {
        Ok(row) => {
            if let Err(e) = tx.commit().await {
                tracing::warn!(session_id = %sess_id, error = %e, "insert_turn commit failed");
                return None;
            }
            Some(row)
        }
        Err(e) => {
            tracing::warn!(session_id = %sess_id, error = %e, "insert_turn failed");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::merge_tool_call_payload;
    use serde_json::json;

    #[test]
    fn merge_tool_call_payload_supports_sparse_patch_delta_and_diffs() {
        let initial = merge_tool_call_payload(
            None,
            &json!({
                "kind": "tool_call",
                "tool_call_id": "call-1",
                "name": "edit",
                "tool_kind": "edit",
                "title": "修改 main.rs",
                "input": "{\"path\":\"src/main.rs\"}",
                "locations": ["src/main.rs:12"],
                "diffs": [{ "path": "src/main.rs", "old_text": "old", "new_text": "new" }],
                "status": "in_progress"
            }),
            "call-1",
        );
        assert_eq!(initial["tool_call_id"], "call-1");
        assert_eq!(initial["kind"], "edit");
        assert_eq!(initial["title"], "修改 main.rs");
        assert_eq!(initial["locations"], json!(["src/main.rs:12"]));
        assert_eq!(initial["diffs"][0]["new_text"], "new");
        assert_eq!(initial["is_error"], false);

        // 增量追加输出且保留既有 name / title / diffs
        let chunk1 = merge_tool_call_payload(
            Some(&initial),
            &json!({
                "kind": "tool_call",
                "tool_call_id": "call-1",
                "output_delta": "line 1\n"
            }),
            "call-1",
        );
        assert_eq!(chunk1["name"], "edit");
        assert_eq!(chunk1["kind"], "edit");
        assert_eq!(chunk1["output"], "line 1\n");
        assert_eq!(chunk1["diffs"][0]["path"], "src/main.rs");

        let chunk2 = merge_tool_call_payload(
            Some(&chunk1),
            &json!({
                "output_delta": "line 2\n",
                "duration_ms": 420,
                "status": "completed"
            }),
            "call-1",
        );
        assert_eq!(chunk2["output"], "line 1\nline 2\n");
        assert_eq!(chunk2["duration_ms"], 420);
        assert_eq!(chunk2["is_error"], false);

        // 全量 output 覆盖旧值且 failed 自动置 is_error=true
        let failed = merge_tool_call_payload(
            Some(&chunk2),
            &json!({
                "output": "final error output",
                "status": "failed"
            }),
            "call-1",
        );
        assert_eq!(failed["output"], "final error output");
        assert_eq!(failed["is_error"], true);

        // 超长输出截断到 65536 字符
        let huge = "x".repeat(70_000);
        let capped = merge_tool_call_payload(None, &json!({ "output": huge }), "call-2");
        assert_eq!(capped["output"].as_str().unwrap().chars().count(), 65_536);
    }
}
