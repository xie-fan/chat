//! 服务端轻量消息中继、权限同步与子代理限频流转发（ADR-003）。

use crate::acp::authz::HostRole;
use crate::domain;
use crate::model::{AttachmentView, MessageView, ReplyPreview, WsOut};
use crate::state::{ConnMsg, SharedState};
use crate::supervisor::{json_uuid_vec, members_host_roles};
use dashmap::DashMap;
use serde_json::{json, Value};
use sqlx::Row;
use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use uuid::Uuid;

const LEGACY_NOTICE_COOLDOWN: Duration = Duration::from_secs(300);
const LEGACY_UPGRADE_NOTICE: &str = "宿主版本过低，请升级至 v0.12.0+ 以继续使用机器主管。";

pub fn notify_host_frame(st: &SharedState, host_id: Uuid, payload: &Value) -> bool {
    st.acp_hosts
        .get(&host_id)
        .is_some_and(|c| c.tx.try_send(ConnMsg::Frame(payload.to_string())).is_ok())
}

/// 推送当前主机有效团队授权列表（24h 短租约 + 单调 `grants_version`）。
pub async fn push_host_grants_sync(st: &SharedState, host_id: Uuid, bump_version: bool) {
    let version: i64 = if bump_version {
        sqlx::query_scalar(
            "UPDATE acp_hosts SET grants_version = grants_version + 1 WHERE id = $1 RETURNING grants_version",
        )
        .bind(host_id)
        .fetch_optional(&st.pool)
        .await
        .ok()
        .flatten()
        .unwrap_or(1)
    } else {
        sqlx::query_scalar("SELECT grants_version FROM acp_hosts WHERE id = $1")
            .bind(host_id)
            .fetch_optional(&st.pool)
            .await
            .ok()
            .flatten()
            .unwrap_or(1)
    };
    let rows = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT g.user_id, g.role
           FROM acp_host_grants g
           JOIN users u ON u.id = g.user_id
          WHERE g.host_id = $1 AND u.disabled_at IS NULL",
    )
    .bind(host_id)
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();
    let grants: Vec<Value> = rows
        .into_iter()
        .map(|(uid, role)| json!({ "user_id": uid, "role": role }))
        .collect();
    notify_host_frame(
        st,
        host_id,
        &json!({
            "type": "host_grants_sync",
            "host_id": host_id,
            "grants_version": version,
            "ttl_secs": 86400,
            "grants": grants,
        }),
    );
}

/// 管理员禁用/启用用户时，向其拥有授权的所有在线主机推送最新 `host_grants_sync`。
pub async fn push_host_grants_sync_for_user(st: &SharedState, user_id: Uuid) {
    let host_ids =
        sqlx::query_scalar::<_, Uuid>("SELECT host_id FROM acp_host_grants WHERE user_id = $1")
            .bind(user_id)
            .fetch_all(&st.pool)
            .await
            .unwrap_or_default();
    for hid in host_ids {
        push_host_grants_sync(st, hid, true).await;
    }
}

const SYNC_DRIVER_CONFIG_ALLOWLIST: &[&str] = &[
    "model",
    "thinking_level",
    "timeout_secs",
    "warm_ttl_secs",
    "warm_max_turns",
    "max_parallel_subagents",
    "max_blocked_tool_calls",
    "approval_timeout_secs",
    "isolate_default_customizations",
    "allowed_global_mcp_prefixes",
    "timeout_secs",
];

fn sanitize_driver_config_for_sync(raw: &Value) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(obj) = raw.as_object() {
        for &key in SYNC_DRIVER_CONFIG_ALLOWLIST {
            if let Some(val) = obj.get(key) {
                out.insert(key.to_string(), val.clone());
            }
        }
    }
    Value::Object(out)
}

/// 推送主管路由策略配置给在线宿主。
pub async fn push_supervisor_config_sync(st: &SharedState, host_id: Uuid) {
    if !st.acp_hosts.contains_key(&host_id) {
        return;
    }
    let sup = crate::supervisor::load_supervisor_row_by_host(st, host_id)
        .await
        .ok()
        .flatten();
    notify_host_frame(
        st,
        host_id,
        &json!({
            "type": "supervisor_config_sync",
            "host_id": host_id,
            "supervisor": sup.map(|s| json!({
                "bot_user_id": s.bot_user_id,
                "username": s.username,
                "display_name": s.display_name,
                "driver_kind": s.driver_kind,
                "driver_agent_id": s.driver_agent_id,
                "driver_config": sanitize_driver_config_for_sync(&s.driver_config),
                "profile_md": s.profile_md,
                "profile_version": s.profile_version,
                "trigger_policy": s.trigger_policy,
                "allowed_sender_ids": s.allowed_sender_ids,
                "notify_conv_ids": s.notify_conv_ids,
                "max_parallel_workers": s.max_parallel_workers,
                "max_hop_depth": s.max_hop_depth,
                "disabled": s.disabled_at.is_some(),
            })),
        }),
    );
}

pub fn sender_allowed(
    conv_type: &str,
    trigger_policy: &str,
    allowed_sender_ids: &[Uuid],
    sender_id: Uuid,
    sender_role: Option<HostRole>,
) -> bool {
    match trigger_policy {
        "owner_only" => sender_role == Some(HostRole::Owner),
        "allowlist" => {
            sender_role == Some(HostRole::Owner) || allowed_sender_ids.contains(&sender_id)
        }
        "group_any" => {
            conv_type == "group"
                || sender_role.is_some_and(|r| r >= HostRole::Operator)
                || allowed_sender_ids.contains(&sender_id)
        }
        _ => false,
    }
}

/// 收到新聊天消息后，校验人类防环与 `trigger_policy` 并向在线 `host_first_v1` 宿主转发 `supervisor_inbox_msg`。
/// 旧版宿主在冷却期内发出一条可见升级提示；离线宿主保留 `memberships.delivered_seq` 待重连补推。
pub async fn dispatch_chat_message(st: &SharedState, conv_id: Uuid, msg: &MessageView) {
    if msg.deleted_at.is_some()
        || matches!(
            msg.kind.as_str(),
            "system" | "supervisor_approval" | "supervisor_card"
        )
    {
        return;
    }
    let is_human = sqlx::query_scalar::<_, bool>(
        "SELECT account_kind = 'human' AND disabled_at IS NULL FROM users WHERE id = $1",
    )
    .bind(msg.sender_id)
    .fetch_optional(&st.pool)
    .await
    .ok()
    .flatten()
    .unwrap_or(false);
    if !is_human {
        return;
    }
    let Some((conv_type, client_msg_id)) = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT c.type, m.client_msg_id
           FROM conversations c
           JOIN messages m ON m.conversation_id = c.id
          WHERE c.id = $1 AND m.id = $2",
    )
    .bind(conv_id)
    .bind(msg.id)
    .fetch_optional(&st.pool)
    .await
    .ok()
    .flatten() else {
        return;
    };

    let rows = sqlx::query(
        "SELECT s.host_id, s.bot_user_id, s.trigger_policy, s.allowed_sender_ids
           FROM supervisors s
           JOIN memberships mb ON mb.user_id = s.bot_user_id AND mb.conversation_id = $1
           JOIN users bu ON bu.id = s.bot_user_id
          WHERE s.disabled_at IS NULL
            AND bu.disabled_at IS NULL
            AND s.bot_user_id <> $2
            AND (
                $3 = 'dm'
                OR s.bot_user_id = ANY($4)
                OR ($5::uuid IS NOT NULL AND EXISTS (
                    SELECT 1 FROM messages rm
                     WHERE rm.id = $5
                       AND rm.conversation_id = $1
                       AND rm.sender_id = s.bot_user_id
                ))
            )",
    )
    .bind(conv_id)
    .bind(msg.sender_id)
    .bind(&conv_type)
    .bind(&msg.mentions)
    .bind(msg.reply_to_id)
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();

    for r in rows {
        let host_id: Uuid = r.get("host_id");
        let bot_user_id: Uuid = r.get("bot_user_id");
        let policy: String = r.get("trigger_policy");
        let allowed = json_uuid_vec(&r.get::<Value, _>("allowed_sender_ids"));
        let role = sqlx::query_scalar::<_, String>(
            "SELECT g.role FROM acp_host_grants g JOIN users u ON u.id = g.user_id
              WHERE g.host_id = $1 AND g.user_id = $2 AND u.disabled_at IS NULL",
        )
        .bind(host_id)
        .bind(msg.sender_id)
        .fetch_optional(&st.pool)
        .await
        .ok()
        .flatten()
        .and_then(|s| HostRole::from_str(&s));

        if !sender_allowed(&conv_type, &policy, &allowed, msg.sender_id, role) {
            continue;
        }

        let host_state = st.acp_hosts.get(&host_id).map(|c| c.host_first_v1);
        match host_state {
            Some(true) => {
                let mut frame = json!({
                    "type": "supervisor_inbox_msg",
                    "conversation_id": conv_id,
                    "conv_type": conv_type,
                    "supervisor_bot_id": bot_user_id,
                    "message_id": msg.id,
                    "seq": msg.seq,
                    "client_msg_id": client_msg_id,
                    "sender_id": msg.sender_id,
                    "sender_username": msg.sender_username,
                    "sender_name": msg.sender_name,
                    "sender_host_role": role.map(|x| x.as_str()),
                    "content": msg.content,
                    "attachment": msg.attachment,
                    "reply_to_id": msg.reply_to_id,
                    "reply_to_preview": msg.reply_to_preview,
                    "created_at": msg.created_at,
                });
                if let Some(ref ctx) = msg.ai_context {
                    if let Some(obj) = frame.as_object_mut() {
                        obj.insert("ai_context".into(), json!(ctx));
                        let summary = ctx.summary_line();
                        if !summary.is_empty() {
                            obj.insert("ai_context_summary".into(), json!(summary));
                        }
                    }
                }
                notify_host_frame(st, host_id, &frame);
            }
            Some(false) => {
                static COOLDOWN: OnceLock<DashMap<(Uuid, Uuid), Instant>> = OnceLock::new();
                let map = COOLDOWN.get_or_init(DashMap::new);
                let should_send = map
                    .get(&(host_id, conv_id))
                    .is_none_or(|t| t.elapsed() >= LEGACY_NOTICE_COOLDOWN);
                if should_send {
                    map.insert((host_id, conv_id), Instant::now());
                    let pm = domain::PostMessage {
                        reply_to_id: Some(msg.id),
                        ..domain::PostMessage::text(conv_id, bot_user_id, LEGACY_UPGRADE_NOTICE)
                    };
                    let _ = crate::ws::post_and_broadcast(st, pm).await;
                }
            }
            None => {
                // 离线：保持 memberships.delivered_seq 不变，宿主重连后由 catchup_supervisor_inbox 补推。
            }
        }
    }
}

/// 宿主 `host_ready` 重连后，补推所有 `seq > memberships.delivered_seq` 的未交付人类消息。
pub async fn catchup_supervisor_inbox(st: &SharedState, host_id: Uuid) {
    let is_v1 = st.acp_hosts.get(&host_id).is_some_and(|c| c.host_first_v1);
    if !is_v1 {
        return;
    }
    let Ok(Some(sup)) = crate::supervisor::load_supervisor_row_by_host(st, host_id).await else {
        return;
    };
    if sup.disabled_at.is_some() {
        return;
    }

    let rows = sqlx::query(
        "SELECT m.conversation_id, c.type AS conv_type,
                msg.id AS message_id, msg.seq, msg.client_msg_id,
                msg.sender_id, u.username::text AS sender_username, u.display_name AS sender_name,
                msg.content, msg.reply_to_id, msg.created_at, msg.ai_context,
                g.role AS sender_role,
                a.id AS att_id, a.file_name AS att_name, a.mime AS att_mime, a.size AS att_size,
                a.width AS att_width, a.height AS att_height,
                (a.thumb_path IS NOT NULL) AS att_has_thumb, a.duration_ms AS att_duration_ms,
                CASE WHEN msg.reply_to_id IS NULL THEN NULL ELSE jsonb_build_object(
                    'message_id', rm.id,
                    'seq', rm.seq,
                    'sender_name', ru.display_name,
                    'excerpt', CASE WHEN rm.deleted_at IS NULL THEN left(rm.content, 120) ELSE '' END,
                    'kind', rm.kind,
                    'deleted', rm.deleted_at IS NOT NULL,
                    'recalled_by_name', rdu.display_name
                ) END AS reply_to
           FROM memberships m
           JOIN conversations c ON c.id = m.conversation_id
           JOIN messages msg ON msg.conversation_id = m.conversation_id AND msg.seq > m.delivered_seq
           JOIN users u ON u.id = msg.sender_id
           LEFT JOIN acp_host_grants g ON g.host_id = $2 AND g.user_id = msg.sender_id
           LEFT JOIN attachments a ON a.id = msg.attachment_id AND msg.deleted_at IS NULL
           LEFT JOIN messages rm ON rm.id = msg.reply_to_id
           LEFT JOIN users ru ON ru.id = rm.sender_id
           LEFT JOIN users rdu ON rdu.id = rm.deleted_by
          WHERE m.user_id = $1
            AND msg.deleted_at IS NULL
            AND msg.sender_id <> $1
            AND u.account_kind = 'human'
            AND u.disabled_at IS NULL
            AND msg.kind NOT IN ('system', 'supervisor_approval', 'supervisor_card')
            AND (
                c.type = 'dm'
                OR EXISTS(SELECT 1 FROM message_mentions mm WHERE mm.message_id = msg.id AND mm.user_id = $1)
                OR (msg.reply_to_id IS NOT NULL AND EXISTS(
                    SELECT 1 FROM messages rm
                     WHERE rm.id = msg.reply_to_id
                       AND rm.conversation_id = m.conversation_id
                       AND rm.sender_id = $1
                ))
            )
          ORDER BY m.conversation_id ASC, msg.seq ASC
          LIMIT 200",
    )
    .bind(sup.bot_user_id)
    .bind(host_id)
    .fetch_all(&st.pool)
    .await
    .unwrap_or_else(|e| {
        tracing::warn!(error = %e, %host_id, "catchup_supervisor_inbox query failed");
        Vec::new()
    });

    let mut conv_has_unacked: HashSet<Uuid> = HashSet::new();
    for r in rows {
        let conv_id: Uuid = r.get("conversation_id");
        let conv_type: String = r.get("conv_type");
        let seq: i64 = r.get("seq");
        let sender_id: Uuid = r.get("sender_id");
        let role = r
            .get::<Option<String>, _>("sender_role")
            .and_then(|s| HostRole::from_str(&s));
        if !sender_allowed(
            &conv_type,
            &sup.trigger_policy,
            &sup.allowed_sender_ids,
            sender_id,
            role,
        ) {
            if !conv_has_unacked.contains(&conv_id) {
                ack_inbox_seq(st, host_id, conv_id, seq).await;
            }
            continue;
        }
        conv_has_unacked.insert(conv_id);
        let attachment = r.get::<Option<Uuid>, _>("att_id").map(|id| AttachmentView {
            id,
            file_name: r.get::<Option<String>, _>("att_name").unwrap_or_default(),
            mime: r.get::<Option<String>, _>("att_mime").unwrap_or_default(),
            size: r.get::<Option<i64>, _>("att_size").unwrap_or_default(),
            width: r.get::<Option<i32>, _>("att_width"),
            height: r.get::<Option<i32>, _>("att_height"),
            has_thumb: r.get::<Option<bool>, _>("att_has_thumb").unwrap_or(false),
            duration_ms: r.get::<Option<i32>, _>("att_duration_ms"),
        });
        let reply_to_preview = r
            .get::<Option<sqlx::types::Json<ReplyPreview>>, _>("reply_to")
            .map(|j| {
                let mut p = j.0;
                if p.kind == "chat_record" && !p.deleted {
                    p.excerpt = p.excerpt.lines().next().unwrap_or_default().to_string();
                }
                p
            });
        let ai_context: Option<crate::model::AiContext> = r
            .get::<Option<sqlx::types::Json<crate::model::AiContext>>, _>("ai_context")
            .map(|j| j.0);
        let mut frame = json!({
            "type": "supervisor_inbox_msg",
            "conversation_id": conv_id,
            "conv_type": conv_type,
            "supervisor_bot_id": sup.bot_user_id,
            "message_id": r.get::<Uuid, _>("message_id"),
            "seq": seq,
            "client_msg_id": r.get::<Option<String>, _>("client_msg_id"),
            "sender_id": sender_id,
            "sender_username": r.get::<String, _>("sender_username"),
            "sender_name": r.get::<String, _>("sender_name"),
            "sender_host_role": role.map(|x| x.as_str()),
            "content": r.get::<String, _>("content"),
            "attachment": attachment,
            "reply_to_id": r.get::<Option<Uuid>, _>("reply_to_id"),
            "reply_to_preview": reply_to_preview,
            "created_at": r.get::<chrono::DateTime<chrono::Utc>, _>("created_at"),
        });
        if let Some(ref ctx) = ai_context {
            if let Some(obj) = frame.as_object_mut() {
                obj.insert("ai_context".into(), json!(ctx));
                let summary = ctx.summary_line();
                if !summary.is_empty() {
                    obj.insert("ai_context_summary".into(), json!(summary));
                }
            }
        }
        notify_host_frame(st, host_id, &frame);
    }
}

/// 单调前移主管在某会话的 `memberships.delivered_seq` 交付游标。
pub async fn ack_inbox_seq(st: &SharedState, host_id: Uuid, conv_id: Uuid, seq: i64) {
    let _ = sqlx::query(
        "UPDATE memberships
            SET delivered_seq = GREATEST(delivered_seq, $3)
          WHERE conversation_id = $1
            AND user_id = (SELECT bot_user_id FROM supervisors WHERE host_id = $2)",
    )
    .bind(conv_id)
    .bind(host_id)
    .bind(seq)
    .execute(&st.pool)
    .await;
}

/// 广播瞬态 `WsOut::SupervisorActivity` 步骤帧（不落库；未获主机授权成员隐藏 `detail`）。
pub async fn broadcast_supervisor_activity(st: &SharedState, host_id: Uuid, v: &Value) {
    let Some(conv_id) = v
        .get("conversation_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
    else {
        return;
    };
    let Ok(Some(sup)) = crate::supervisor::load_supervisor_row_by_host(st, host_id).await else {
        return;
    };
    if sup.disabled_at.is_some() {
        return;
    }
    if domain::membership(&st.pool, conv_id, sup.bot_user_id)
        .await
        .ok()
        .flatten()
        .is_none()
    {
        return;
    }
    let Ok(members) = domain::member_ids(&st.pool, conv_id).await else {
        return;
    };
    let roles = members_host_roles(&st.pool, host_id, &members).await;
    let run_id = v
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let phase = v
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("thinking")
        .to_string();
    let label = v
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let full_detail = v
        .get("detail")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let thinking_requested = v
        .get("thinking_requested")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let thinking_actual = v
        .get("thinking_actual")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
    let ts = v
        .get("ts")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());

    let full_payload = serde_json::to_string(&WsOut::SupervisorActivity {
        conversation_id: conv_id,
        supervisor_bot_id: sup.bot_user_id,
        run_id: run_id.clone(),
        phase: phase.clone(),
        label: label.clone(),
        detail: full_detail,
        thinking_requested,
        thinking_actual,
        is_error,
        ts,
    })
    .unwrap_or_default();
    let redacted_payload = serde_json::to_string(&WsOut::SupervisorActivity {
        conversation_id: conv_id,
        supervisor_bot_id: sup.bot_user_id,
        run_id,
        phase,
        label,
        detail: None,
        thinking_requested: None,
        thinking_actual: None,
        is_error,
        ts,
    })
    .unwrap_or_default();

    for uid in members {
        let frame = if roles.contains_key(&uid) {
            &full_payload
        } else {
            &redacted_payload
        };
        st.send_to_user(uid, frame);
    }
}

/// 将宿主 100ms 合并限频的子代理流帧非阻塞 `try_send` 扇出给已订阅且鉴权通过的连接。
pub fn forward_subagent_stream(
    st: &SharedState,
    host_id: Uuid,
    run_id: &str,
    seq: i64,
    event: Value,
) {
    let subs: Vec<(Uuid, Uuid)> = match st.subagent_subs.get(&(host_id, run_id.to_owned())) {
        Some(set) => set.iter().copied().collect(),
        None => return,
    };
    if subs.is_empty() {
        return;
    }
    let payload = serde_json::to_string(&WsOut::SubagentStream {
        host_id,
        run_id: run_id.to_owned(),
        seq,
        event,
    })
    .unwrap_or_default();
    for (uid, conn_id) in subs {
        if let Some(user_conns) = st.conns.get(&uid) {
            if let Some(conn) = user_conns.get(&conn_id) {
                let _ = conn.tx.try_send(ConnMsg::Frame(payload.clone()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_driver_config_for_sync;
    use serde_json::json;

    #[test]
    fn sanitize_driver_config_strips_non_allowlisted_and_sensitive_keys() {
        let raw = json!({
            "model": "claude-sonnet",
            "thinking_level": "medium",
            "warm_ttl_secs": 300,
            "warm_max_turns": 20,
            "max_parallel_subagents": 4,
            "max_blocked_tool_calls": 5,
            "approval_timeout_secs": 120,
            "isolate_default_customizations": true,
            "allowed_global_mcp_prefixes": ["github"],
            "timeout_secs": 180,
            "api_key": "sk-secret",
            "secret_token": "tok-123",
            "arbitrary_extra": "should-be-stripped"
        });
        let filtered = sanitize_driver_config_for_sync(&raw);
        let obj = filtered.as_object().expect("filtered object");
        assert_eq!(obj.len(), 10);
        assert_eq!(obj["model"], "claude-sonnet");
        assert_eq!(obj["timeout_secs"], 180);
        assert!(!obj.contains_key("api_key"));
        assert!(!obj.contains_key("secret_token"));
        assert!(!obj.contains_key("arbitrary_extra"));
    }
}
