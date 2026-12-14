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
            "driver_kind": "acp_cli",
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

    // 1. custom_http explicitly removed in ADR-003
    let bad = http()
        .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({
            "username": format!("sbad_{}", &uniq()[..6]),
            "driver_kind": "custom_http",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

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

    // 4. Legacy routes removed (404)
    for path in [
        format!("/v1/supervisors/{bot_id}/tasks"),
        "/v1/supervisor-tasks".to_string(),
        format!("/v1/supervisors/{bot_id}/schedules"),
        format!("/v1/supervisors/{bot_id}/memory-proposals"),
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
async fn sup_approval_reconciliation_is_host_scoped_and_bounded() {
    let base = spawn().await;
    let owner = register(&base, &format!("srec_{}", uniq())).await;
    let (host, _, token, mut ws) =
        pair_and_connect_host(&base, &owner, "First", &["host_first_v1"]).await;
    let (_, dm) = create_sup(&base, &owner, host, &format!("ra_{}", &uniq()[..8])).await;
    let (other, _, other_token, _other_ws) =
        pair_and_connect_host(&base, &owner, "Second", &["host_first_v1"]).await;
    create_sup(&base, &owner, other, &format!("rb_{}", &uniq()[..8])).await;
    let url = format!("{base}/v1/host-runtime/approvals");
    let ids = [Uuid::new_v4(), Uuid::new_v4()];
    for id in ids {
        http()
            .post(&url)
            .bearer_auth(&token)
            .json(&json!({
                "id": id, "conversation_id": dm, "subagent_run_id":"run",
                "identity_name":"Reviewer", "tool_title":"test", "command_preview":"cargo test"
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    ws.close(None).await.unwrap();
    let winner: Value = http()
        .post(format!("{base}/v1/supervisor-approvals/{}/resolve", ids[0]))
        .bearer_auth(&owner.access)
        .json(&json!({"decision":"reject_once"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let query = format!("{url}?ids={},{},{}", ids[0], ids[1], Uuid::new_v4());
    assert_eq!(
        http().get(&query).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let read = |token: String| async {
        http()
            .get(&query)
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Vec<Value>>()
            .await
            .unwrap()
    };
    assert!(read(other_token).await.is_empty());
    let rows = read(token.clone()).await;
    assert_eq!(rows.len(), 2);
    let resolved = rows.iter().find(|r| r["id"] == json!(ids[0])).unwrap();
    assert_eq!(resolved.as_object().unwrap().len(), 4);
    assert_eq!(resolved["status"], "reject_once");
    assert_eq!(resolved["decided_by_name"], winner["decided_by_name"]);
    assert!(resolved["decided_at"].is_string());
    assert!(rows
        .iter()
        .any(|r| r["id"] == json!(ids[1]) && r["status"] == "pending"));
    for ids in ["invalid".into(), vec![ids[0].to_string(); 101].join(",")] {
        let response = http()
            .get(format!("{url}?ids={ids}"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn sup_approvals_first_writer_wins_409_and_rpc_authz() {
    let base = spawn().await;
    let owner = register(&base, &format!("supa_{}", uniq())).await;
    let viewer = register(&base, &format!("supav_{}", uniq())).await;
    let oper = register(&base, &format!("supao_{}", uniq())).await;
    let (host_id, _inst, host_token, mut hws) =
        pair_and_connect_host(&base, &owner, "BoxAppr", &["host_first_v1"]).await;
    let (bot_id, dm_id) = create_sup(&base, &owner, host_id, &format!("sa_{}", &uniq()[..8])).await;
    grant_host(&base, &owner, host_id, &viewer.id, "viewer").await;
    grant_host(&base, &owner, host_id, &oper.id, "operator").await;

    // Create approval via host runtime API
    let created: Value = http()
        .post(format!("{base}/v1/host-runtime/approvals"))
        .header("authorization", format!("Bearer {host_token}"))
        .json(&json!({
            "conversation_id": dm_id,
            "subagent_run_id": "run-1",
            "identity_name": "代码审查官",
            "project_name": "chat",
            "tool_kind": "execute",
            "tool_title": "运行 cargo test",
            "command_preview": "cargo test --offline",
            "timeout_secs": 300
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let appr_id = created["approval"]["id"].as_str().unwrap();

    // P1 #4: stored message content must stay neutral so ungranted viewers never read raw commands
    let dm_msgs: Value = http()
        .get(format!("{base}/v1/conversations/{dm_id}/messages?limit=5"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let arr = dm_msgs["messages"]
        .as_array()
        .or_else(|| dm_msgs.as_array())
        .unwrap();
    let appr_msg = arr
        .iter()
        .find(|m| m["id"] == created["message_id"])
        .expect("approval message present");
    assert_eq!(appr_msg["content"], "[权限审批]");
    assert!(!appr_msg["content"].as_str().unwrap().contains("cargo test"));

    // Viewer cannot resolve (403)
    let v_deny = http()
        .post(format!("{base}/v1/supervisor-approvals/{appr_id}/resolve"))
        .header("authorization", authz(&viewer.access))
        .json(&json!({ "decision": "allow_once" }))
        .send()
        .await
        .unwrap();
    assert_eq!(v_deny.status(), StatusCode::FORBIDDEN);

    // Operator resolves first -> 200 & host receives approval_resolved frame
    let op_ok: Value = http()
        .post(format!("{base}/v1/supervisor-approvals/{appr_id}/resolve"))
        .header("authorization", authz(&oper.access))
        .json(&json!({ "decision": "allow_once" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(op_ok["status"], "allow_once");
    let frame = recv_type(&mut hws, "approval_resolved").await;
    assert_eq!(frame["approval_id"], appr_id);
    assert_eq!(frame["status"], "allow_once");

    // Second resolver loses -> 409 already_resolved (both user route & host route)
    let lose_user = http()
        .post(format!("{base}/v1/supervisor-approvals/{appr_id}/resolve"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "decision": "reject_once" }))
        .send()
        .await
        .unwrap();
    assert_eq!(lose_user.status(), StatusCode::CONFLICT);
    let lose_body: Value = lose_user.json().await.unwrap();
    assert_eq!(lose_body["code"], "already_resolved");

    let lose_host = http()
        .post(format!(
            "{base}/v1/host-runtime/approvals/{appr_id}/resolve"
        ))
        .header("authorization", format!("Bearer {host_token}"))
        .json(&json!({ "decision": "reject_once" }))
        .send()
        .await
        .unwrap();
    assert_eq!(lose_host.status(), StatusCode::CONFLICT);

    // Remote RPC authz: Viewer cannot cancel/followup (403)
    let c_deny = http()
        .post(format!(
            "{base}/v1/supervisors/{bot_id}/subagents/run-1/cancel"
        ))
        .header("authorization", authz(&viewer.access))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(c_deny.status(), StatusCode::FORBIDDEN);

    // Disconnect host -> GET /subagents & /brain return host_online: false cleanly
    let _ = hws.close(None).await;
    tokio::time::sleep(Dur::from_millis(80)).await;
    let offline_list: Value = http()
        .get(format!("{base}/v1/supervisors/{bot_id}/subagents"))
        .header("authorization", authz(&viewer.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(offline_list["host_online"], false);
    assert_eq!(offline_list["runs"], json!([]));
}

#[tokio::test]
async fn sup_delegations_antiloop_hops_cascade_cancel_and_token_rotate_isolation() {
    let base = spawn().await;
    let owner = register(&base, &format!("supd_{}", uniq())).await;
    let (h1, _i1, t1, mut ws1) =
        pair_and_connect_host(&base, &owner, "HostA", &["host_first_v1"]).await;
    let (h2, _i2, t2, mut ws2) =
        pair_and_connect_host(&base, &owner, "HostB", &["host_first_v1"]).await;
    let (h3, _i3, _t3, mut ws3) =
        pair_and_connect_host(&base, &owner, "HostC", &["host_first_v1"]).await;
    let (s1, _d1) = create_sup(&base, &owner, h1, &format!("da_{}", &uniq()[..7])).await;
    let (_s2, _d2) = create_sup(&base, &owner, h2, &format!("db_{}", &uniq()[..7])).await;
    let (_s3, _d3) = create_sup(&base, &owner, h3, &format!("dc_{}", &uniq()[..7])).await;

    // P0 #1: attacker with their own paired host cannot spoof victim's `requester_user_id`
    let attacker = register(&base, &format!("supatk_{}", uniq())).await;
    let (h_atk, _ia, t_atk, _ws_atk) =
        pair_and_connect_host(&base, &attacker, "HostAtk", &["host_first_v1"]).await;
    let (_s_atk, _da) = create_sup(&base, &attacker, h_atk, &format!("dk_{}", &uniq()[..7])).await;
    let spoof = http()
        .post(format!("{base}/v1/host-runtime/delegations"))
        .header("authorization", format!("Bearer {t_atk}"))
        .json(&json!({
            "target_host_id": h1,
            "requester_user_id": owner.id,
            "goal": "unauthorized exec"
        }))
        .send()
        .await
        .unwrap();
    assert!(
        matches!(
            spoof.status(),
            StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
        ),
        "spoofed requester_user_id must be rejected, got {}",
        spoof.status()
    );

    // Self-delegation blocked as delegation_loop
    let self_r = http()
        .post(format!("{base}/v1/host-runtime/delegations"))
        .header("authorization", format!("Bearer {t1}"))
        .json(&json!({ "target_host_id": h1, "goal": "loop self" }))
        .send()
        .await
        .unwrap();
    assert_eq!(self_r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        self_r.json::<Value>().await.unwrap()["code"],
        "delegation_loop"
    );

    // A -> B delegation (hop 1) with idempotency_key
    let d1: Value = http()
        .post(format!("{base}/v1/host-runtime/delegations"))
        .header("authorization", format!("Bearer {t1}"))
        .json(&json!({ "target_host_id": h2, "goal": "inspect B", "idempotency_key": "dk-1" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(d1["hop_depth"], 1);
    let _disp2 = recv_type(&mut ws2, "delegation_dispatch").await;

    let d1_dup: Value = http()
        .post(format!("{base}/v1/host-runtime/delegations"))
        .header("authorization", format!("Bearer {t1}"))
        .json(&json!({ "target_host_id": h2, "goal": "inspect B", "idempotency_key": "dk-1" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(d1_dup["id"], d1["id"]);

    // B -> A cycle rejected as delegation_loop
    let cyc = http()
        .post(format!("{base}/v1/host-runtime/delegations"))
        .header("authorization", format!("Bearer {t2}"))
        .json(
            &json!({ "target_host_id": h1, "parent_delegation_id": d1["id"], "goal": "back to A" }),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(cyc.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        cyc.json::<Value>().await.unwrap()["code"],
        "delegation_loop"
    );

    // B -> C child delegation (hop 2)
    let d2: Value = http()
        .post(format!("{base}/v1/host-runtime/delegations"))
        .header("authorization", format!("Bearer {t2}"))
        .json(
            &json!({ "target_host_id": h3, "parent_delegation_id": d1["id"], "goal": "inspect C" }),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(d2["hop_depth"], 2);
    assert_eq!(d2["root_delegation_id"], d1["id"]);
    let _disp3 = recv_type(&mut ws3, "delegation_dispatch").await;

    // Cancel root d1 -> cascades to d2, notifies both ws2 & ws3
    let c_res: Value = http()
        .post(format!(
            "{base}/v1/host-runtime/delegations/{}/cancel",
            d1["id"].as_str().unwrap()
        ))
        .header("authorization", format!("Bearer {t1}"))
        .json(&json!({ "reason": "user_abort" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(c_res["cancelled_count"], 2);
    let _ = recv_type(&mut ws2, "delegation_cancel").await;
    let _ = recv_type(&mut ws3, "delegation_cancel").await;

    // Cancelled delegation cannot be completed (409)
    let late = http()
        .post(format!(
            "{base}/v1/host-runtime/delegations/{}/complete",
            d1["id"].as_str().unwrap()
        ))
        .header("authorization", format!("Bearer {t2}"))
        .json(&json!({ "state": "completed", "result_summary": "late" }))
        .send()
        .await
        .unwrap();
    assert_eq!(late.status(), StatusCode::CONFLICT);

    // List delegations
    let list: Vec<Value> = http()
        .get(format!("{base}/v1/supervisors/{s1}/delegations"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list.len(), 1);

    // rotate_host_token on HostB MUST NOT kick HostA!
    http()
        .post(format!("{base}/v1/acp/hosts/{h2}/rotate-token"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    recv_none(&mut ws1, "force_logout", 250).await;
    let _ = ws1.close(None).await;
    let _ = ws3.close(None).await;
}

#[tokio::test]
async fn sup_activity_redaction_and_subagent_stream_forwarding() {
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

    // Transient supervisor_activity hides detail from bob
    hws.send(WsMsg::Text(
        json!({
            "type": "supervisor_activity",
            "conversation_id": grp_id,
            "run_id": "br-1",
            "phase": "tool",
            "label": "查找项目",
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

    // Owner subscribes -> forwarded to host; host emits subagent_stream -> owner receives
    owner_ws
        .send(WsMsg::Text(
            json!({ "type": "subagent_subscribe", "host_id": host_id, "run_id": "run-live", "after_seq": 0 })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let hsub = recv_type(&mut hws, "subagent_subscribe").await;
    assert_eq!(hsub["run_id"], "run-live");

    hws.send(WsMsg::Text(
        json!({ "type": "subagent_stream", "run_id": "run-live", "seq": 1, "event": { "kind": "text_delta", "text": "ok" } })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let strm = recv_type(&mut owner_ws, "subagent_stream").await;
    assert_eq!(strm["seq"], 1);
    assert_eq!(strm["event"]["text"], "ok");

    // Bob (no grant) cannot subscribe
    bob_ws
        .send(WsMsg::Text(
            json!({ "type": "subagent_subscribe", "host_id": host_id, "run_id": "run-live" })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let berr = recv_type(&mut bob_ws, "error").await;
    assert_eq!(berr["code"], "forbidden");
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
                "driver_kind": "acp_cli",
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
            "driver_kind": "acp_cli",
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
            "driver_kind": "acp_cli",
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

    // 2. Owner-only host config endpoints reject Operator & Viewer with 403
    for token in [&oper.access, &viewer.access] {
        let r = http()
            .get(format!("{base}/v1/acp/hosts/{host_id}/local-config"))
            .header("authorization", authz(token))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);

        let r2 = http()
            .post(format!("{base}/v1/acp/hosts/{host_id}/local-agents"))
            .header("authorization", authz(token))
            .json(&json!({ "name": "Unauth", "cmd": "claude" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::FORBIDDEN);
    }

    // 3. Worktree merge/cleanup rejects Viewer with 403
    let r_view = http()
        .post(format!(
            "{base}/v1/supervisors/{bot_id}/subagents/run-1/worktree/merge"
        ))
        .header("authorization", authz(&viewer.access))
        .json(&json!({ "cleanup": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_view.status(), StatusCode::FORBIDDEN);

    // 4. Owner host config RPC forwards to host WS and returns response
    let owner_token = owner.access.clone();
    let url = format!("{base}/v1/acp/hosts/{host_id}/local-agents");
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
    assert_eq!(rpc["method"], "host_list_agents");
    hws.send(WsMsg::Text(
        json!({
            "type": "rpc_result",
            "req_id": rpc["req_id"],
            "ok": true,
            "data": {
                "agents": [{ "id": "a1", "name": "Claude", "env": {}, "has_env_secrets": true }]
            },
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let agents = req_task.await.unwrap();
    assert!(agents.is_array());
    assert_eq!(agents[0]["id"], "a1");

    // 5. Operator worktree merge RPC forwards subagent_merge_worktree
    let oper_token = oper.access.clone();
    let wt_url = format!("{base}/v1/supervisors/{bot_id}/subagents/run-1/worktree/merge");
    let wt_task = tokio::spawn(async move {
        http()
            .post(wt_url)
            .header("authorization", authz(&oper_token))
            .json(&json!({ "target_branch": "main", "cleanup": true }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    });
    let wt_rpc = recv_type(&mut hws, "rpc_call").await;
    assert_eq!(wt_rpc["method"], "subagent_merge_worktree");
    assert_eq!(wt_rpc["params"]["run_id"], "run-1");
    assert_eq!(wt_rpc["params"]["target_branch"], "main");
    assert_eq!(wt_rpc["params"]["cleanup"], true);
    hws.send(WsMsg::Text(
        json!({
            "type": "rpc_result",
            "req_id": wt_rpc["req_id"],
            "ok": true,
            "data": { "merged": true },
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let wt_res = wt_task.await.unwrap();
    assert_eq!(wt_res["merged"], true);

    // 6. Owner-only operation status endpoint forwards host_get_operation and rejects Operator
    let op_forbid = http()
        .get(format!("{base}/v1/acp/hosts/{host_id}/operations/op-123"))
        .header("authorization", authz(&oper.access))
        .send()
        .await
        .unwrap();
    assert_eq!(op_forbid.status(), StatusCode::FORBIDDEN);

    let owner_token2 = owner.access.clone();
    let op_url = format!("{base}/v1/acp/hosts/{host_id}/operations/op-123");
    let op_task = tokio::spawn(async move {
        http()
            .get(op_url)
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
    let op_rpc = recv_type(&mut hws, "rpc_call").await;
    assert_eq!(op_rpc["method"], "host_get_operation");
    assert_eq!(op_rpc["params"]["op_id"], "op-123");
    hws.send(WsMsg::Text(
        json!({
            "type": "rpc_result",
            "req_id": op_rpc["req_id"],
            "ok": true,
            "data": { "op_id": "op-123", "status": "completed", "result": { "id": "a1" } },
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let op_res = op_task.await.unwrap();
    assert_eq!(op_res["status"], "completed");
    assert_eq!(op_res["result"]["id"], "a1");

    // 7. Owner-only direct API model listing forwards host_list_direct_api_models with empty params and rejects Operator/Viewer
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
}
