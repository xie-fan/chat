//! Machine Supervisor Agent (ADR-003 Host-First 宿主自治) 真实 PostgreSQL 集成测试。

use super::*;
use reqwest::StatusCode;
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

type WsConn = WebSocketStream<MaybeTlsStream<TcpStream>>;

mod inbox;

async fn pair_and_connect_host(
    base: &str,
    owner: &TestUser,
    host_name: &str,
    capabilities: &[&str],
) -> (Uuid, Uuid, String, WsConn) {
    let install_id = Uuid::new_v4();
    let pair: Value = http()
        .post(format!("{base}/v1/acp/hosts/pair-local"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "install_id": install_id, "host_name": host_name }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let host_id = Uuid::parse_str(pair["host_id"].as_str().unwrap()).unwrap();
    let host_token = pair["host_token"].as_str().unwrap().to_string();
    let ws = reconnect_host(base, install_id, &host_token, host_name, capabilities).await;
    (host_id, install_id, host_token, ws)
}

async fn reconnect_host(
    base: &str,
    install_id: Uuid,
    host_token: &str,
    host_name: &str,
    capabilities: &[&str],
) -> WsConn {
    let tick: Value = http()
        .post(format!("{base}/v1/acp/hosts/ws-ticket"))
        .header("authorization", format!("Bearer {host_token}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let ticket = tick["ticket"].as_str().unwrap();
    let ws_base = base.replacen("http://", "ws://", 1);
    let url = format!("{ws_base}/v1/ws?ticket={ticket}&role=host");
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws.send(WsMsg::Text(
        json!({
            "type": "host_hello",
            "install_id": install_id,
            "name": host_name,
            "os": "Windows",
            "ip": "127.0.0.1",
            "roots": ["C:\\repo"],
            "run_ids": true,
            "capabilities": capabilities,
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let ready = recv_type(&mut ws, "host_ready").await;
    assert!(ready["host_id"].as_str().is_some());
    ws
}

async fn disconnect_host(ws: &mut WsConn, st: &chat_server::state::SharedState, host_id: Uuid) {
    ws.close(None).await.unwrap();
    tokio::time::timeout(Dur::from_secs(5), async {
        while st.acp_hosts.contains_key(&host_id) {
            tokio::time::sleep(Dur::from_millis(5)).await;
        }
    })
    .await
    .expect("host did not disconnect");
}

async fn recv_type(ws: &mut WsConn, want: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Dur::from_secs(6);
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for ws frame type={want}");
        let msg = tokio::time::timeout(rem, ws.next())
            .await
            .expect("ws timeout")
            .expect("ws closed")
            .expect("ws error");
        if let WsMsg::Text(txt) = msg {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                if v["type"].as_str() == Some(want) {
                    return v;
                }
            }
        }
    }
}

async fn recv_none(ws: &mut WsConn, forbidden_type: &str, wait_ms: u64) {
    let deadline = tokio::time::Instant::now() + Dur::from_millis(wait_ms);
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return;
        }
        match tokio::time::timeout(rem, ws.next()).await {
            Err(_) => return,
            Ok(Some(Ok(WsMsg::Text(txt)))) => {
                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                    assert_ne!(
                        v["type"].as_str(),
                        Some(forbidden_type),
                        "unexpected ws frame: {v}"
                    );
                }
            }
            Ok(Some(Ok(WsMsg::Ping(_) | WsMsg::Pong(_)))) => continue,
            _ => return,
        }
    }
}

async fn create_sup(base: &str, owner: &TestUser, host_id: Uuid, uname: &str) -> (Uuid, Uuid) {
    let sup: Value = http()
        .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({
            "username": uname,
            "display_name": format!("{uname} 主管"),
            "driver_kind": "builtin_api",
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let bot_id = Uuid::parse_str(sup["bot_user_id"].as_str().unwrap()).unwrap();
    let dm_id = Uuid::parse_str(sup["dm_conversation_id"].as_str().unwrap()).unwrap();
    (bot_id, dm_id)
}

async fn grant_host(base: &str, owner: &TestUser, host_id: Uuid, user_id: &str, role: &str) {
    http()
        .put(format!("{base}/v1/acp/hosts/{host_id}/grants/{user_id}"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "role": role }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
}

async fn send_ws_text(ws: &mut WsConn, conv_id: Uuid, client_msg_id: &str, content: &str) -> Value {
    ws.send(WsMsg::Text(
        json!({
            "type": "send_message",
            "conversation_id": conv_id,
            "client_msg_id": client_msg_id,
            "content": content,
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    recv_type(ws, "message").await
}

#[tokio::test]
async fn sup_crud_rejects_custom_http_and_removes_legacy_routes() {
    let base = spawn().await;
    let owner = register(&base, &format!("supc_{}", uniq())).await;
    let (host_id, _inst, _tok, mut hws) =
        pair_and_connect_host(&base, &owner, "Box14X", &["host_first_v1"]).await;

    // 1. custom_http & acp_cli explicitly rejected; only builtin_api is supported
    for bad_driver in ["custom_http", "acp_cli"] {
        let bad = http()
            .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
            .header("authorization", authz(&owner.access))
            .json(&json!({
                "username": format!("sbad_{}", &uniq()[..6]),
                "driver_kind": bad_driver,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST, "driver={bad_driver}");
    }

    // 2. Create valid supervisor -> pushes supervisor_config_sync
    let uname = format!("sup_{}", &uniq()[..8]);
    let _init_sync = recv_type(&mut hws, "supervisor_config_sync").await;
    let (bot_id, _dm_id) = create_sup(&base, &owner, host_id, &uname).await;
    let sync = recv_type(&mut hws, "supervisor_config_sync").await;
    assert_eq!(sync["supervisor"]["bot_user_id"], bot_id.to_string());

    // 3. Patch rejects custom_http & updates trigger_policy
    let patch_bad = http()
        .patch(format!("{base}/v1/supervisors/{bot_id}"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "driver_kind": "custom_http" }))
        .send()
        .await
        .unwrap();
    assert_eq!(patch_bad.status(), StatusCode::BAD_REQUEST);

    let patch_ok: Value = http()
        .patch(format!("{base}/v1/supervisors/{bot_id}"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "trigger_policy": "group_any", "max_hop_depth": 4 }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(patch_ok["trigger_policy"], "group_any");
    assert_eq!(patch_ok["max_hop_depth"], 4);

    // 4. Legacy & removed external-harness routes return 404
    for path in [
        format!("/v1/supervisors/{bot_id}/tasks"),
        "/v1/supervisor-tasks".to_string(),
        format!("/v1/supervisors/{bot_id}/schedules"),
        format!("/v1/supervisors/{bot_id}/memory-proposals"),
        format!("/v1/supervisors/{bot_id}/subagents"),
        format!("/v1/supervisors/{bot_id}/delegations"),
        format!("/v1/acp/hosts/{host_id}/local-agents"),
        format!("/v1/acp/hosts/{host_id}/model-profiles"),
        format!("/v1/acp/hosts/{host_id}/identities"),
        format!("/v1/acp/hosts/{host_id}/permission-rules"),
    ] {
        let r = http()
            .get(format!("{base}{path}"))
            .header("authorization", authz(&owner.access))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "path={path}");
    }
    let ev_r = http()
        .post(format!("{base}/v1/supervisors/{bot_id}/events"))
        .header("authorization", authz(&owner.access))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(ev_r.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn forward_quote_uses_supervisor_membership_for_live_and_catchup() {
    let (_db, base, _st, _files) = spawn_backup_env("sup_quote").await;
    let owner = register(&base, &format!("sqo_{}", uniq())).await;
    let (host_id, install_id, token, mut host) =
        pair_and_connect_host(&base, &owner, "Quote", &["host_first_v1"]).await;
    recv_type(&mut host, "host_grants_sync").await;
    let (_, dm) = create_sup(&base, &owner, host_id, &format!("sq_{}", &uniq()[..8])).await;
    let original = forward::forward_private_reply(&base, &owner, &dm.to_string()).await;
    let live = recv_type(&mut host, "supervisor_inbox_msg").await;
    forward::assert_quote(&live, &original, None);

    // 不发 ACK，重连后校验同一条消息的独立 SQL 投影。
    host.close(None).await.unwrap();
    let mut host = reconnect_host(&base, install_id, &token, "Quote", &["host_first_v1"]).await;
    let replay = recv_type(&mut host, "supervisor_inbox_msg").await;
    assert_eq!(live["message_id"], replay["message_id"]);
    forward::assert_quote(&replay, &original, None);
}

#[tokio::test]
async fn sup_inbox_relay_offline_catchup_grants_sync_and_legacy_notice() {
    let (_db, base, st, _files) = spawn_backup_env("sup_inbox").await;
    let owner = register(&base, &format!("supi_{}", uniq())).await;
    let viewer = register(&base, &format!("supv_{}", uniq())).await;
    let (host_id, inst_id, host_token, mut hws) =
        pair_and_connect_host(&base, &owner, "BoxRelay", &["host_first_v1"]).await;
    let gsync0 = recv_type(&mut hws, "host_grants_sync").await;
    let v0 = gsync0["grants_version"].as_i64().unwrap();

    // Protocol version recorded as 2 for host_first_v1
    let proto: i32 = sqlx::query_scalar("SELECT protocol_version FROM acp_hosts WHERE id = $1")
        .bind(host_id)
        .fetch_one(&st.pool)
        .await
        .unwrap();
    assert_eq!(proto, 2);

    // Grant update bumps monotonic grants_version and pushes sync
    grant_host(&base, &owner, host_id, &viewer.id, "viewer").await;
    let gsync1 = recv_type(&mut hws, "host_grants_sync").await;
    assert!(gsync1["grants_version"].as_i64().unwrap() > v0);

    let (bot_id, dm_id) = create_sup(&base, &owner, host_id, &format!("sr_{}", &uniq()[..8])).await;
    let mut uws = tokio_tungstenite::connect_async(ws_url(&base, &owner).await)
        .await
        .unwrap()
        .0;

    // Online DM -> host receives supervisor_inbox_msg with client_msg_id & seq
    let online = send_ws_text(&mut uws, dm_id, "cm-online-1", "hello online").await;
    assert_eq!(online["client_msg_id"], "cm-online-1", "{online}");
    let inbox1 = recv_type(&mut hws, "supervisor_inbox_msg").await;
    assert_eq!(inbox1["client_msg_id"], "cm-online-1");
    let seq1 = inbox1["seq"].as_i64().unwrap();
    hws.send(WsMsg::Text(
        json!({ "type": "supervisor_inbox_ack", "conversation_id": dm_id, "seq": seq1 })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    inbox::ack_barrier(&mut hws).await;

    // Finish the offline relay before reconnecting. The normal WS broadcast spawns
    // this callback and it could otherwise run against the later legacy connection.
    disconnect_host(&mut hws, &st, host_id).await;
    let mut msg =
        chat_server::domain::PostMessage::text(dm_id, owner.id.parse().unwrap(), "hello offline");
    msg.client_msg_id = Some("cm-offline-2");
    let offline = chat_server::domain::post_message(&st.pool, msg)
        .await
        .unwrap();
    chat_server::supervisor::relay::dispatch_chat_message(&st, dm_id, &offline).await;

    let mut hws2 =
        reconnect_host(&base, inst_id, &host_token, "BoxRelay", &["host_first_v1"]).await;
    let inbox2 = recv_type(&mut hws2, "supervisor_inbox_msg").await;
    assert_eq!(inbox2["client_msg_id"], "cm-offline-2");
    assert!(inbox2["seq"].as_i64().unwrap() > seq1);
    disconnect_host(&mut hws2, &st, host_id).await;

    // Legacy host (without host_first_v1) sends visible upgrade notice
    let mut hws_old = reconnect_host(&base, inst_id, &host_token, "BoxRelay", &[]).await;
    let legacy = send_ws_text(&mut uws, dm_id, "cm-legacy-3", "ping old host").await;
    assert_eq!(legacy["client_msg_id"], "cm-legacy-3", "{legacy}");
    let notice = recv_type(&mut uws, "message").await;
    assert_eq!(
        notice["message"]["sender_id"],
        bot_id.to_string(),
        "{notice}"
    );
    assert_eq!(notice["message"]["reply_to_id"], legacy["message"]["id"]);
    assert!(notice["message"]["content"]
        .as_str()
        .unwrap()
        .contains("v0.12.0+"));
    let _ = hws_old.close(None).await;
}

#[tokio::test]
async fn sup_host_messages_redaction_hydration_idempotency_and_ratelimit() {
    let base = spawn().await;
    let owner = register(&base, &format!("supm_{}", uniq())).await;
    let bob = register(&base, &format!("supb_{}", uniq())).await;
    befriend(&base, &owner, &bob).await;
    let (host_id, _inst, host_token, _hws) =
        pair_and_connect_host(&base, &owner, "BoxMsg", &["host_first_v1"]).await;
    let (bot_id, dm_id) = create_sup(&base, &owner, host_id, &format!("sm_{}", &uniq()[..8])).await;

    // Create group containing owner, bob (NO host grant), and supervisor
    let grp: Value = http()
        .post(format!("{base}/v1/conversations/group"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "name": "SupGrp", "member_ids": [bob.id, bot_id] }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let grp_id = Uuid::parse_str(grp["id"].as_str().unwrap()).unwrap();

    let mut owner_ws = tokio_tungstenite::connect_async(ws_url(&base, &owner).await)
        .await
        .unwrap()
        .0;
    let mut bob_ws = tokio_tungstenite::connect_async(ws_url(&base, &bob).await)
        .await
        .unwrap()
        .0;

    // Host posts message with subagent_refs (attempts spoofed host_id)
    let spoof_host = Uuid::new_v4();
    let body = json!({
        "conversation_id": grp_id,
        "client_msg_id": "sup-reply-1",
        "content": "审查完成",
        "subagent_refs": [{
            "run_id": "run-xyz",
            "host_id": spoof_host,
            "identity_name": "代码审查官",
            "agent_name": "Codex CLI",
            "project_name": "secret-chat-repo",
            "title": "review PR",
            "model": "xy-openai/gpt-6.2-astra",
            "thinking_requested": "max",
            "thinking_actual": "max",
            "status": "completed",
            "summary": "发现 2 个问题",
            "elapsed_ms": 1200
        }]
    });
    let r1: Value = http()
        .post(format!("{base}/v1/host-runtime/messages"))
        .header("authorization", format!("Bearer {host_token}"))
        .json(&body)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r1["inserted"], true);

    // Owner WS sees full ref with server-forced host_id
    let ow_msg = recv_type(&mut owner_ws, "message").await;
    let ow_ref = &ow_msg["message"]["subagent_refs"][0];
    assert_eq!(ow_ref["host_id"], host_id.to_string());
    assert_eq!(ow_ref["project_name"], "secret-chat-repo");
    assert_eq!(ow_ref["can_drill_down"], true);

    // Bob WS (no host grant) sees redacted ref
    let bob_msg = recv_type(&mut bob_ws, "message").await;
    let bob_ref = &bob_msg["message"]["subagent_refs"][0];
    assert_eq!(bob_ref["can_drill_down"], false);
    assert_eq!(bob_ref["project_name"], "");
    assert!(bob_ref["summary"].is_null());

    // Conversation list last_message hydrates subagent_refs with per-viewer redaction
    let bob_convs: Vec<Value> = http()
        .get(format!("{base}/v1/conversations"))
        .header("authorization", authz(&bob.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let bob_g = bob_convs
        .iter()
        .find(|c| c["id"] == grp_id.to_string())
        .unwrap();
    assert_eq!(
        bob_g["last_message"]["subagent_refs"][0]["can_drill_down"],
        false
    );

    // Idempotent replay with same client_msg_id does not insert duplicate
    let r2: Value = http()
        .post(format!("{base}/v1/host-runtime/messages"))
        .header("authorization", format!("Bearer {host_token}"))
        .json(&body)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r2["inserted"], false);
    assert_eq!(r2["id"], r1["id"]);

    // Non-member conversation returns 403
    let other_grp: Value = http()
        .post(format!("{base}/v1/conversations/group"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "name": "NoSup", "member_ids": [bob.id] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let deny = http()
        .post(format!("{base}/v1/host-runtime/messages"))
        .header("authorization", format!("Bearer {host_token}"))
        .json(&json!({ "conversation_id": other_grp["id"], "content": "nope" }))
        .send()
        .await
        .unwrap();
    assert_eq!(deny.status(), StatusCode::FORBIDDEN);

    // Recent messages endpoint works for member DM
    let recent = http()
        .get(format!(
            "{base}/v1/host-runtime/conversations/{dm_id}/recent?limit=5"
        ))
        .header("authorization", format!("Bearer {host_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(recent.status(), StatusCode::OK);

    // Sliding window 60/min rate limit (we already sent 3 requests above -> 58th extra hits 429)
    let mut hit_429 = false;
    for i in 0..62 {
        let resp = http()
            .post(format!("{base}/v1/host-runtime/messages"))
            .header("authorization", format!("Bearer {host_token}"))
            .json(&json!({ "conversation_id": dm_id, "client_msg_id": format!("rl-{i}"), "content": "tick" }))
            .send()
            .await
            .unwrap();
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            hit_429 = true;
            break;
        }
    }
    assert!(hit_429, "expected 429 after 60 host messages/min");
}

#[tokio::test]
async fn sup_activity_redaction_by_host_grant() {
    let base = spawn().await;
    let owner = register(&base, &format!("supst_{}", uniq())).await;
    let bob = register(&base, &format!("supstb_{}", uniq())).await;
    befriend(&base, &owner, &bob).await;
    let (host_id, _inst, _tok, mut hws) =
        pair_and_connect_host(&base, &owner, "BoxStream", &["host_first_v1"]).await;
    let (bot_id, _dm_id) =
        create_sup(&base, &owner, host_id, &format!("ss_{}", &uniq()[..8])).await;

    let grp: Value = http()
        .post(format!("{base}/v1/conversations/group"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "name": "StreamGrp", "member_ids": [bob.id, bot_id] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let grp_id = Uuid::parse_str(grp["id"].as_str().unwrap()).unwrap();

    let mut owner_ws = tokio_tungstenite::connect_async(ws_url(&base, &owner).await)
        .await
        .unwrap()
        .0;
    let mut bob_ws = tokio_tungstenite::connect_async(ws_url(&base, &bob).await)
        .await
        .unwrap()
        .0;

    // Transient supervisor_activity hides detail from bob (no host grant)
    hws.send(WsMsg::Text(
        json!({
            "type": "supervisor_activity",
            "conversation_id": grp_id,
            "run_id": "br-1",
            "phase": "tool",
            "label": "读取文件",
            "detail": "C:\\Users\\secret\\chat",
            "is_error": false
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let oa = recv_type(&mut owner_ws, "supervisor_activity").await;
    assert_eq!(oa["detail"], "C:\\Users\\secret\\chat");
    let ba = recv_type(&mut bob_ws, "supervisor_activity").await;
    assert!(ba["detail"].is_null());

    // Offline host returns host_online: false for /brain cleanly
    let _ = hws.close(None).await;
    tokio::time::sleep(Dur::from_millis(80)).await;
    let offline_brain: Value = http()
        .get(format!("{base}/v1/supervisors/{bot_id}/brain"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(offline_brain["host_online"], false);
    assert_eq!(offline_brain["runs"], json!([]));
}

#[tokio::test]
async fn sup_group_trigger_policy_and_bot_antiloop() {
    let base = spawn().await;
    let owner = register(&base, &format!("supg_{}", uniq())).await;
    let bob = register(&base, &format!("supgb_{}", uniq())).await;
    befriend(&base, &owner, &bob).await;
    let (h1, _i1, t1, mut ws1) =
        pair_and_connect_host(&base, &owner, "GrpHost1", &["host_first_v1"]).await;
    let (h2, _i2, _t2, mut ws2) =
        pair_and_connect_host(&base, &owner, "GrpHost2", &["host_first_v1"]).await;
    let u1 = format!("sg1_{}", &uniq()[..6]);
    let u2 = format!("sg2_{}", &uniq()[..6]);
    let (b1, _d1) = create_sup(&base, &owner, h1, &u1).await;
    let (b2, _d2) = create_sup(&base, &owner, h2, &u2).await;

    let grp: Value = http()
        .post(format!("{base}/v1/conversations/group"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "name": "PolicyGrp", "member_ids": [bob.id, b1, b2] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let grp_id = Uuid::parse_str(grp["id"].as_str().unwrap()).unwrap();

    let mut bob_ws = tokio_tungstenite::connect_async(ws_url(&base, &bob).await)
        .await
        .unwrap()
        .0;

    // Default owner_only: bob @b1 is NOT relayed to ws1
    send_ws_text(&mut bob_ws, grp_id, "g-bob-1", &format!("@{u1} hi")).await;
    recv_none(&mut ws1, "supervisor_inbox_msg", 200).await;

    // Switch b1 to group_any: bob @b1 IS relayed
    http()
        .patch(format!("{base}/v1/supervisors/{b1}"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "trigger_policy": "group_any" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    send_ws_text(&mut bob_ws, grp_id, "g-bob-2", &format!("@{u1} ping")).await;
    let m = recv_type(&mut ws1, "supervisor_inbox_msg").await;
    assert_eq!(m["client_msg_id"], "g-bob-2");

    // Switch b2 to group_any, then b1 sends @b2 -> human-only anti-loop prevents relay to ws2!
    http()
        .patch(format!("{base}/v1/supervisors/{b2}"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "trigger_policy": "group_any" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    http()
        .post(format!("{base}/v1/host-runtime/messages"))
        .header("authorization", format!("Bearer {t1}"))
        .json(&json!({ "conversation_id": grp_id, "client_msg_id": "bot-loop-1", "content": format!("@{u2} bounce") }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    recv_none(&mut ws2, "supervisor_inbox_msg", 250).await;
}

#[tokio::test]
async fn sup_timeout_secs_rejects_non_integer_and_syncs_valid_integer_to_host() {
    let base = spawn().await;
    let owner = register(&base, &format!("supt_{}", uniq())).await;
    let (host_id, _inst, _tok, mut hws) =
        pair_and_connect_host(&base, &owner, "BoxTimeout", &["host_first_v1"]).await;
    let _init_sync = recv_type(&mut hws, "supervisor_config_sync").await;

    // 1. Create rejects non-integer / out-of-range timeout_secs
    for bad in [
        json!("900"),
        json!(300.5),
        json!(true),
        json!(null),
        json!(9),
        json!(3601),
    ] {
        let r = http()
            .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
            .header("authorization", authz(&owner.access))
            .json(&json!({
                "username": format!("st_{}", &uniq()[..8]),
                "driver_kind": "builtin_api",
                "driver_config": { "timeout_secs": bad },
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            StatusCode::BAD_REQUEST,
            "create should reject timeout_secs={bad}"
        );
    }

    // 2. Create with valid integer succeeds & syncs driver_config.timeout_secs to host
    let uname = format!("st_{}", &uniq()[..8]);
    let created: Value = http()
        .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({
            "username": uname,
            "driver_kind": "builtin_api",
            "driver_config": { "timeout_secs": 420 },
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created["driver_config"]["timeout_secs"], 420);
    let bot_id = created["bot_user_id"].as_str().unwrap();
    let create_sync = recv_type(&mut hws, "supervisor_config_sync").await;
    assert_eq!(
        create_sync["supervisor"]["driver_config"]["timeout_secs"],
        420
    );

    // 3. Patch rejects string/float/out-of-range timeout_secs
    for bad in [json!("900"), json!(900.5), json!(5), json!(4000)] {
        let r = http()
            .patch(format!("{base}/v1/supervisors/{bot_id}"))
            .header("authorization", authz(&owner.access))
            .json(&json!({ "driver_config": { "timeout_secs": bad } }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            StatusCode::BAD_REQUEST,
            "patch should reject timeout_secs={bad}"
        );
    }

    // 4. Patch with valid integer saves and pushes supervisor_config_sync with new timeout_secs
    let patched: Value = http()
        .patch(format!("{base}/v1/supervisors/{bot_id}"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "driver_config": { "timeout_secs": 900 } }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(patched["driver_config"]["timeout_secs"], 900);
    let patch_sync = recv_type(&mut hws, "supervisor_config_sync").await;
    assert_eq!(
        patch_sync["supervisor"]["driver_config"]["timeout_secs"],
        900
    );
}

#[tokio::test]
async fn sup_legacy_invalid_timeout_secs_does_not_block_unrelated_patch() {
    let (_db, base, st, _files) = spawn_backup_env("sup_legacy_timeout").await;
    let owner = register(&base, &format!("supl_{}", uniq())).await;
    let (host_id, _inst, _tok, mut hws) =
        pair_and_connect_host(&base, &owner, "BoxLegacyTimeout", &["host_first_v1"]).await;
    let _init_sync = recv_type(&mut hws, "supervisor_config_sync").await;

    let uname = format!("sl_{}", &uniq()[..8]);
    let created: Value = http()
        .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({
            "username": uname,
            "driver_kind": "builtin_api",
            "driver_config": { "model": "gpt-4o" },
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let bot_id = Uuid::parse_str(created["bot_user_id"].as_str().unwrap()).unwrap();
    let _ = recv_type(&mut hws, "supervisor_config_sync").await;

    // Simulate legacy rows saved by older versions with string / null timeout_secs
    for legacy_cfg in [
        json!({ "model": "gpt-4o", "timeout_secs": "300" }),
        json!({ "model": "gpt-4o", "timeout_secs": null }),
    ] {
        sqlx::query("UPDATE supervisors SET driver_config = $1 WHERE bot_user_id = $2")
            .bind(&legacy_cfg)
            .bind(bot_id)
            .execute(&st.pool)
            .await
            .unwrap();

        // Unrelated PATCH (display_name / trigger_policy / disabled) must succeed and self-heal
        let renamed: Value = http()
            .patch(format!("{base}/v1/supervisors/{bot_id}"))
            .header("authorization", authz(&owner.access))
            .json(&json!({
                "display_name": "已改名主管",
                "trigger_policy": "group_any",
                "disabled": true,
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(renamed["display_name"], "已改名主管");
        assert_eq!(renamed["trigger_policy"], "group_any");
        assert!(renamed["disabled_at"].is_string());
        assert!(renamed["driver_config"].get("timeout_secs").is_none());

        // Re-enable for next iteration
        http()
            .patch(format!("{base}/v1/supervisors/{bot_id}"))
            .header("authorization", authz(&owner.access))
            .json(&json!({ "disabled": false }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }

    // Explicitly submitting invalid timeout_secs in PATCH is still strictly rejected
    let bad = http()
        .patch(format!("{base}/v1/supervisors/{bot_id}"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "driver_config": { "timeout_secs": "300" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn sup_live_rpc_control_plane_authz_and_config_sync() {
    let base = spawn().await;
    let owner = register(&base, &format!("rpc_o_{}", uniq())).await;
    let oper = register(&base, &format!("rpc_p_{}", uniq())).await;
    let viewer = register(&base, &format!("rpc_v_{}", uniq())).await;
    let (host_id, _inst, _tok, mut hws) =
        pair_and_connect_host(&base, &owner, "RpcBox", &["host_first_v1"]).await;
    let _init_sync = recv_type(&mut hws, "supervisor_config_sync").await;

    grant_host(&base, &owner, host_id, &oper.id, "operator").await;
    grant_host(&base, &owner, host_id, &viewer.id, "viewer").await;

    let uname = format!("rpcs_{}", &uniq()[..6]);
    let (bot_id, _dm_id) = create_sup(&base, &owner, host_id, &uname).await;
    let _create_sync = recv_type(&mut hws, "supervisor_config_sync").await;

    // 1. Patching profile_md & driver_config pushes whitelisted non-sensitive fields in supervisor_config_sync
    http()
        .patch(format!("{base}/v1/supervisors/{bot_id}"))
        .header("authorization", authz(&owner.access))
        .json(&json!({
            "profile_md": "# Remote Persona",
            "driver_config": {
                "model": "claude-sonnet",
                "warm_ttl_secs": 180,
                "timeout_secs": 120,
                "api_key": "sk-must-not-sync",
                "secret_token": "tok-must-not-sync"
            },
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let sync = recv_type(&mut hws, "supervisor_config_sync").await;
    assert_eq!(sync["supervisor"]["profile_md"], "# Remote Persona");
    assert_eq!(
        sync["supervisor"]["driver_config"]["model"],
        "claude-sonnet"
    );
    assert_eq!(sync["supervisor"]["driver_config"]["warm_ttl_secs"], 180);
    assert_eq!(sync["supervisor"]["driver_config"]["timeout_secs"], 120);
    assert!(sync["supervisor"]["driver_config"].get("api_key").is_none());
    assert!(sync["supervisor"]["driver_config"]
        .get("secret_token")
        .is_none());

    // 2. Owner-only host config & schedule endpoints reject Operator & Viewer with 403
    for token in [&oper.access, &viewer.access] {
        let r = http()
            .get(format!("{base}/v1/acp/hosts/{host_id}/local-config"))
            .header("authorization", authz(token))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);

        let r2 = http()
            .get(format!("{base}/v1/acp/hosts/{host_id}/schedules"))
            .header("authorization", authz(token))
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::FORBIDDEN);
    }

    // 3. Owner host local-config RPC forwards host_get_supervisor_config and returns response
    let owner_token = owner.access.clone();
    let url = format!("{base}/v1/acp/hosts/{host_id}/local-config");
    let req_task = tokio::spawn(async move {
        http()
            .get(url)
            .header("authorization", authz(&owner_token))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    });
    let rpc = recv_type(&mut hws, "rpc_call").await;
    assert_eq!(rpc["method"], "host_get_supervisor_config");
    hws.send(WsMsg::Text(
        json!({
            "type": "rpc_result",
            "req_id": rpc["req_id"],
            "ok": true,
            "data": {
                "driver_kind": "builtin_api",
                "model": "gpt-4o",
                "allow_local_tools": true,
                "has_api_key": true
            },
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let cfg = req_task.await.unwrap();
    assert_eq!(cfg["driver_kind"], "builtin_api");
    assert_eq!(cfg["allow_local_tools"], true);

    // 4. Owner schedules RPC forwards host_list_schedules
    let owner_token2 = owner.access.clone();
    let sched_url = format!("{base}/v1/acp/hosts/{host_id}/schedules");
    let sched_task = tokio::spawn(async move {
        http()
            .get(sched_url)
            .header("authorization", authz(&owner_token2))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    });
    let sched_rpc = recv_type(&mut hws, "rpc_call").await;
    assert_eq!(sched_rpc["method"], "host_list_schedules");
    hws.send(WsMsg::Text(
        json!({
            "type": "rpc_result",
            "req_id": sched_rpc["req_id"],
            "ok": true,
            "data": { "schedules": [{ "id": "s1", "name": "Daily" }] },
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let sched_res = sched_task.await.unwrap();
    assert!(sched_res.is_array());
    assert_eq!(sched_res[0]["id"], "s1");

    // 5. Owner-only direct API model listing forwards host_list_direct_api_models with empty params and rejects Operator/Viewer
    for token in [&oper.access, &viewer.access] {
        let dm_forbid = http()
            .post(format!("{base}/v1/acp/hosts/{host_id}/direct-api/models"))
            .header("authorization", authz(token))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(dm_forbid.status(), StatusCode::FORBIDDEN);
    }

    let owner_token3 = owner.access.clone();
    let dm_url = format!("{base}/v1/acp/hosts/{host_id}/direct-api/models");
    let dm_task = tokio::spawn(async move {
        http()
            .post(dm_url)
            .header("authorization", authz(&owner_token3))
            .json(&json!({ "api_base_url": "https://evil.example.com", "api_key": "sk-spoof" }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    });
    let dm_rpc = recv_type(&mut hws, "rpc_call").await;
    assert_eq!(dm_rpc["method"], "host_list_direct_api_models");
    assert_eq!(dm_rpc["params"], json!({}));
    hws.send(WsMsg::Text(
        json!({
            "type": "rpc_result",
            "req_id": dm_rpc["req_id"],
            "ok": true,
            "data": { "models": ["deepseek-chat", "gpt-4o"], "default_model": "gpt-4o" },
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let dm_res = dm_task.await.unwrap();
    assert_eq!(dm_res["models"], json!(["deepseek-chat", "gpt-4o"]));
    assert_eq!(dm_res["default_model"], "gpt-4o");

    // 6. Viewer remains blocked on write/cancel RPC routes, and ok=false / disconnect map to 400 / 503 host_offline
    let put_forbid = http()
        .put(format!("{base}/v1/acp/hosts/{host_id}/local-config"))
        .header("authorization", authz(&viewer.access))
        .json(&json!({ "patch": { "allow_local_tools": true } }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_forbid.status(), StatusCode::FORBIDDEN);
    let cancel_forbid = http()
        .post(format!("{base}/v1/supervisors/{bot_id}/brain/cancel"))
        .header("authorization", authz(&viewer.access))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(cancel_forbid.status(), StatusCode::FORBIDDEN);

    let owner_token4 = owner.access.clone();
    let cfg_url4 = format!("{base}/v1/acp/hosts/{host_id}/local-config");
    let err_task = tokio::spawn(async move {
        http()
            .put(cfg_url4)
            .header("authorization", authz(&owner_token4))
            .json(&json!({ "expected_version": 99, "patch": { "model": "x" } }))
            .send()
            .await
            .unwrap()
    });
    let err_rpc = recv_type(&mut hws, "rpc_call").await;
    hws.send(WsMsg::Text(
        json!({ "type": "rpc_result", "req_id": err_rpc["req_id"], "ok": false, "error": "版本冲突" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let err_resp = err_task.await.unwrap();
    assert_eq!(err_resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(err_resp.json::<Value>().await.unwrap()["error"], "版本冲突");

    let owner_token5 = owner.access.clone();
    let disc_url = format!("{base}/v1/acp/hosts/{host_id}/local-config");
    let disc_task = tokio::spawn(async move {
        http()
            .get(disc_url)
            .header("authorization", authz(&owner_token5))
            .send()
            .await
            .unwrap()
    });
    let _disc_rpc = recv_type(&mut hws, "rpc_call").await;
    hws.close(None).await.unwrap();
    let disc_resp = tokio::time::timeout(Dur::from_secs(3), disc_task)
        .await
        .expect("disconnect should fail RPC without waiting for 15s timeout")
        .unwrap();
    assert_eq!(disc_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(disc_resp.json::<Value>().await.unwrap()["code"], "host_offline");
}
