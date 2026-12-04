//! Machine Supervisor Agent (ADR-002 P3–P6) 真实 PostgreSQL 集成测试。

use super::*;
use axum::extract::State as AxumState;
use axum::routing::post as axum_post;
use axum::{Json as AxumJson, Router as AxumRouter};
use chat_server::state::SharedState;
use chat_server::supervisor::dispatcher;
use reqwest::StatusCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

type WsConn = WebSocketStream<MaybeTlsStream<TcpStream>>;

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
            "os": "Linux",
            "ip": "127.0.0.1",
            "roots": ["/repo"],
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

async fn setup_agent_and_ws(
    base: &str,
    owner: &TestUser,
    host_id: Uuid,
    cwd: &str,
) -> (Uuid, Uuid) {
    let ag: Value = http()
        .post(format!("{base}/v1/acp/agents"))
        .header("authorization", authz(&owner.access))
        .json(&json!({
            "host_id": host_id,
            "preset": "codex",
            "name": "Codex Worker",
            "cmd": "codex-acp",
            "local_probed": true,
            "status": "online",
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let ws: Value = http()
        .post(format!("{base}/v1/acp/workspaces"))
        .header("authorization", authz(&owner.access))
        .json(&json!({
            "host_id": host_id,
            "cwd": cwd,
            "name": "repo",
            "local_probed": true,
            "branch": "main",
            "branches": ["main"],
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    (
        Uuid::parse_str(ag["id"].as_str().unwrap()).unwrap(),
        Uuid::parse_str(ws["id"].as_str().unwrap()).unwrap(),
    )
}

async fn make_friends(base: &str, a: &TestUser, b: &TestUser) {
    let req: Value = http()
        .post(format!("{base}/v1/friends/requests"))
        .header("authorization", authz(&a.access))
        .json(&json!({ "username": b.username, "message": "hi" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let rid = req["id"].as_str().unwrap();
    http()
        .post(format!("{base}/v1/friends/requests/{rid}/accept"))
        .header("authorization", authz(&b.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
}

async fn send_ws_text(ws: &mut WsConn, conv_id: &str, content: &str) -> Value {
    let cid = Uuid::new_v4().to_string();
    ws.send(WsMsg::Text(
        json!({
            "type": "send_message",
            "conversation_id": conv_id,
            "client_msg_id": cid,
            "content": content,
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    recv_type(ws, "message_ack").await
}

async fn wait_for_event_count(st: &SharedState, sup_id: Uuid, min: i64) -> i64 {
    for _ in 0..40 {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM supervisor_events WHERE supervisor_bot_id = $1",
        )
        .bind(sup_id)
        .fetch_one(&st.pool)
        .await
        .unwrap();
        if n >= min {
            return n;
        }
        tokio::time::sleep(Dur::from_millis(50)).await;
    }
    sqlx::query_scalar("SELECT count(*) FROM supervisor_events WHERE supervisor_bot_id = $1")
        .bind(sup_id)
        .fetch_one(&st.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn supervisor_crud_rbac_secret_masking_and_optimistic_lock() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_sup1_{}", uniq())).await;
    let owner = register(&base, &format!("so_{}", uniq())).await;
    let oper = register(&base, &format!("sp_{}", uniq())).await;
    let viewer = register(&base, &format!("sv_{}", uniq())).await;

    let (host_id, _, _, _host_ws) = pair_and_connect_host(&base, &owner, "box1", &[]).await;
    for (u, role) in [(&oper, "operator"), (&viewer, "viewer")] {
        http()
            .put(format!("{base}/v1/acp/hosts/{host_id}/grants/{}", u.id))
            .header("authorization", authz(&owner.access))
            .json(&json!({ "role": role }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }

    let uname = format!("sup_{}", uniq());
    // 非 owner 不能创建主管
    let r_op = http()
        .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
        .header("authorization", authz(&oper.access))
        .json(&json!({ "username": uname }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_op.status(), StatusCode::FORBIDDEN);

    let r_vw = http()
        .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
        .header("authorization", authz(&viewer.access))
        .json(&json!({ "username": uname }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_vw.status(), StatusCode::FORBIDDEN);

    // Owner 创建主管（team billing + builtin_api 密钥）
    let created: Value = http()
        .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({
            "username": uname,
            "display_name": "Box1 主管",
            "driver_kind": "builtin_api",
            "driver_config": {
                "base_url": "https://api.example.com/v1",
                "model": "gpt-test",
                "api_key": "sk-secret-123"
            },
            "billing_mode": "team",
            "profile_md": "# HOST\nInitial"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let sup_id = Uuid::parse_str(created["bot_user_id"].as_str().unwrap()).unwrap();
    assert!(created["billing_user_id"].is_null());
    assert_eq!(created["driver_config"]["has_api_key"], true);
    assert!(created["driver_config"].get("api_key").is_none());
    assert_eq!(created["profile_version"], 1);
    assert!(created["dm_conversation_id"].as_str().is_some());

    // Viewer 看不到 has_api_key 或 base_url，更看不到明文
    let v_get: Value = http()
        .get(format!("{base}/v1/supervisors/{sup_id}"))
        .header("authorization", authz(&viewer.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(v_get["driver_config"].get("api_key").is_none());
    assert!(v_get["driver_config"].get("has_api_key").is_none());
    assert!(v_get["driver_config"].get("base_url").is_none());
    assert_eq!(v_get["driver_config"]["model"], "gpt-test");
    assert_eq!(v_get["profile_md"], "");
    assert_eq!(v_get["allowed_sender_ids"], json!([]));
    assert_eq!(v_get["notify_conv_ids"], json!([]));

    // 同一宿主重复创建 -> 409
    let dup_host = http()
        .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "username": format!("s2_{}", uniq()) }))
        .send()
        .await
        .unwrap();
    assert_eq!(dup_host.status(), StatusCode::CONFLICT);

    // 另一宿主重复用户名 -> 409
    let (host2, _, _, _ws2) = pair_and_connect_host(&base, &owner, "box2", &[]).await;
    let dup_name = http()
        .post(format!("{base}/v1/acp/hosts/{host2}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "username": uname }))
        .send()
        .await
        .unwrap();
    assert_eq!(dup_name.status(), StatusCode::CONFLICT);

    // 不可登录、不可被普通用户搜索、不可加为宿主授权
    let login_res = http()
        .post(format!("{base}/v1/auth/login"))
        .json(&json!({ "username": uname, "password": "!" }))
        .send()
        .await
        .unwrap();
    assert_eq!(login_res.status(), StatusCode::UNAUTHORIZED);

    let search_res: Vec<Value> = http()
        .get(format!("{base}/v1/users/search?q={uname}"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(search_res.is_empty());

    let grant_sup = http()
        .put(format!("{base}/v1/acp/hosts/{host2}/grants/{sup_id}"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "role": "viewer" }))
        .send()
        .await
        .unwrap();
    assert_eq!(grant_sup.status(), StatusCode::BAD_REQUEST);

    // PATCH 留空 api_key 保留旧密钥 + HOST.md 乐观锁
    let patched: Value = http()
        .patch(format!("{base}/v1/supervisors/{sup_id}"))
        .header("authorization", authz(&owner.access))
        .json(&json!({
            "driver_config": { "model": "gpt-test-2", "api_key": "" },
            "profile_md": "# HOST\nUpdated",
            "expected_profile_version": 1
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(patched["profile_version"], 2);
    assert_eq!(patched["driver_config"]["has_api_key"], true);
    let raw_key: String = sqlx::query_scalar(
        "SELECT driver_config->>'api_key' FROM supervisors WHERE bot_user_id = $1",
    )
    .bind(sup_id)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(raw_key, "sk-secret-123");

    // 过期版本号 -> 409 profile_version_conflict
    let conflict = http()
        .patch(format!("{base}/v1/supervisors/{sup_id}"))
        .header("authorization", authz(&owner.access))
        .json(&json!({
            "profile_md": "# HOST\nStale",
            "expected_profile_version": 1
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    let cbody: Value = conflict.json().await.unwrap();
    assert_eq!(cbody["code"], "profile_version_conflict");

    // bootstrap 返回 host.supervisor 摘要
    let bs: Value = http()
        .get(format!("{base}/v1/acp/bootstrap?include_turns=0"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let h1 = bs["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == host_id.to_string())
        .unwrap();
    assert_eq!(h1["supervisor"]["username"], uname);
}

#[tokio::test]
async fn supervisor_anti_loop_guard_blocks_bot_and_supervisor_mentions() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_sup2_{}", uniq())).await;
    let owner = register(&base, &format!("so_{}", uniq())).await;
    let (h1, _, _, _w1) = pair_and_connect_host(&base, &owner, "h1", &[]).await;
    let (h2, _, _, _w2) = pair_and_connect_host(&base, &owner, "h2", &[]).await;

    let s1_name = format!("s1_{}", uniq());
    let s2_name = format!("s2_{}", uniq());
    let s1: Value = http()
        .post(format!("{base}/v1/acp/hosts/{h1}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "username": s1_name, "trigger_policy": "group_any" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let s2: Value = http()
        .post(format!("{base}/v1/acp/hosts/{h2}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "username": s2_name, "trigger_policy": "group_any" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let s1_id = Uuid::parse_str(s1["bot_user_id"].as_str().unwrap()).unwrap();
    let s2_id = Uuid::parse_str(s2["bot_user_id"].as_str().unwrap()).unwrap();

    // 同时建一个普通 webhook bot
    let bot: Value = http()
        .post(format!("{base}/v1/bots"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "username": format!("bt_{}", uniq()) }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let bot_id = bot["id"].as_str().unwrap();
    let bot_tok: Value = http()
        .post(format!("{base}/v1/bots/{bot_id}/tokens"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "name": "t" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let hook_token = bot_tok["tokens"][0]["token"].as_str().unwrap();

    let grp: Value = http()
        .post(format!("{base}/v1/conversations/group"))
        .header("authorization", authz(&owner.access))
        .json(&json!({
            "name": "anti-loop",
            "member_ids": [s1_id, s2_id, bot_id]
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let conv_id = Uuid::parse_str(grp["id"].as_str().unwrap()).unwrap();

    // 1. webhook bot @主管 s2 -> 绝不触发 supervisor_events
    http()
        .post(format!("{base}/v1/hooks"))
        .header("authorization", format!("Bearer {hook_token}"))
        .json(&json!({
            "conversation_id": conv_id,
            "content": format!("@{s2_name} ping from bot")
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // 2. 主管 s1 通过 post-message @主管 s2 -> 绝不触发 supervisor_events
    let claims = chat_server::auth::WakeupClaims {
        wakeup_id: Uuid::new_v4(),
        supervisor_bot_id: s1_id,
        host_id: h1,
        conversation_id: conv_id,
        source_kind: "chat".into(),
        root_task_id: None,
        requester_user_id: None,
        brain_session_id: None,
    };
    let wtok = chat_server::auth::issue_wakeup_token(&claims, &st.cfg.jwt_secret).unwrap();
    http()
        .post(format!("{base}/v1/supervisor-tools/post-message"))
        .header("authorization", format!("Bearer {wtok}"))
        .json(&json!({ "content": format!("@{s2_name} hello from supervisor") }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    tokio::time::sleep(Dur::from_millis(200)).await;
    let s2_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM supervisor_events WHERE supervisor_bot_id = $1",
    )
    .bind(s2_id)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(s2_events, 0, "non-human mentions must never wake supervisor");

    // 3. 即使直接调用 dispatch_chat_message 传入 s1 发的消息，SQL s.account_kind='human' 也挡住
    let fake_msg = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM messages WHERE conversation_id = $1 AND sender_id = $2 LIMIT 1",
    )
    .bind(conv_id)
    .bind(s1_id)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    let mut mv = chat_server::domain::messages_by_ids(&st.pool, conv_id, s1_id, &[fake_msg])
        .await
        .unwrap()
        .remove(0);
    mv.mentions = vec![s2_id];
    dispatcher::dispatch_chat_message(&st, conv_id, &mv).await;
    let s2_events_after: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM supervisor_events WHERE supervisor_bot_id = $1",
    )
    .bind(s2_id)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(s2_events_after, 0);
}

#[tokio::test]
async fn supervisor_acp_cli_e2e_wakeup_tools_message_cap_and_silent_final_text() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_sup3_{}", uniq())).await;
    *st.supervisor_tool_base_url.write().await = Some(base.clone());

    let owner = register(&base, &format!("so_{}", uniq())).await;
    let (host_id, _, _, mut host_ws) =
        pair_and_connect_host(&base, &owner, "devbox", &["mcp_bridge", "run_survival"]).await;
    let (agent_id, ws_id) = setup_agent_and_ws(&base, &owner, host_id, "/repo").await;

    let sup: Value = http()
        .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({
            "username": format!("sup_{}", uniq()),
            "display_name": "DevBox 主管",
            "driver_kind": "acp_cli",
            "driver_agent_id": agent_id
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let sup_id = Uuid::parse_str(sup["bot_user_id"].as_str().unwrap()).unwrap();
    let dm_id = sup["dm_conversation_id"].as_str().unwrap().to_string();

    // 人类发私聊消息给主管
    let (mut owner_ws, _) = tokio_tungstenite::connect_async(ws_url(&base, &owner).await)
        .await
        .unwrap();
    send_ws_text(&mut owner_ws, &dm_id, "帮我检查测试").await;
    assert_eq!(wait_for_event_count(&st, sup_id, 1).await, 1);

    // 后台触发一次 dispatcher，在假宿主 WS 上接住 wakeup_start
    let st_disp = st.clone();
    let disp_task = tokio::spawn(async move { dispatcher::run_dispatcher_once(&st_disp).await });
    let wake = recv_type(&mut host_ws, "wakeup_start").await;
    let wakeup_id = wake["wakeup_id"].as_str().unwrap().to_string();
    let brain_sess_id = wake["brain_session_id"].as_str().unwrap().to_string();
    let wtok = wake["wakeup_token"].as_str().unwrap().to_string();
    assert_eq!(wake["allowed_mcp_prefix"], "chat-supervisor");
    assert!(wake["prompt"].as_str().unwrap().contains("post_message"));

    // wakeup JWT 绝不能通过普通用户鉴权或审批权限接口
    let me_res = http()
        .get(format!("{base}/v1/users/me"))
        .header("authorization", format!("Bearer {wtok}"))
        .send()
        .await
        .unwrap();
    assert_eq!(me_res.status(), StatusCode::UNAUTHORIZED);
    let perm_res = http()
        .post(format!("{base}/v1/acp/permissions/{}", Uuid::new_v4()))
        .header("authorization", format!("Bearer {wtok}"))
        .json(&json!({ "option_id": "allow_once" }))
        .send()
        .await
        .unwrap();
    assert_eq!(perm_res.status(), StatusCode::UNAUTHORIZED);

    // 1. capabilities
    let caps: Value = http()
        .get(format!("{base}/v1/supervisor-tools/capabilities"))
        .header("authorization", format!("Bearer {wtok}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(caps["agents"].as_array().unwrap().len(), 1);
    assert_eq!(caps["workspaces"].as_array().unwrap().len(), 1);

    // 2. dispatch-worker（默认 bootstrap 隐藏 supervisor_worker 与 supervisor_brain）
    let disp: Value = http()
        .post(format!("{base}/v1/supervisor-tools/dispatch-worker"))
        .header("authorization", format!("Bearer {wtok}"))
        .json(&json!({
            "workspace_id": ws_id,
            "title": "跑全量单测",
            "prompt": "cargo test",
            "mode": "read"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let task_id = disp["task_id"].as_str().unwrap().to_string();
    let worker_sess_id = disp["session_id"].as_str().unwrap().to_string();
    let worker_run_id = disp["run_id"].as_str().unwrap().to_string();
    let ps = recv_type(&mut host_ws, "prompt_start").await;
    assert_eq!(ps["session_id"], worker_sess_id);
    assert!(ps["worker_progress_token"].as_str().is_some());

    let bs: Value = http()
        .get(format!("{base}/v1/acp/bootstrap?include_turns=0"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        bs["sessions"].as_array().unwrap().is_empty(),
        "supervisor_brain & supervisor_worker must be excluded from direct bootstrap"
    );

    // 3. update_plan
    http()
        .post(format!("{base}/v1/supervisor-tools/tasks/{task_id}/plan"))
        .header("authorization", format!("Bearer {wtok}"))
        .json(&json!({ "plan": [{ "title": "run tests", "state": "in_progress" }] }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // 4. post-message：跨会话 403、dedupe_key 幂等不重复计数、第 6 条 429
    let other_conv: Value = http()
        .post(format!("{base}/v1/conversations/group"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "name": "other", "member_ids": [sup_id] }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let wrong_conv = http()
        .post(format!("{base}/v1/supervisor-tools/post-message"))
        .header("authorization", format!("Bearer {wtok}"))
        .json(&json!({ "conversation_id": other_conv["id"], "content": "nope" }))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_conv.status(), StatusCode::FORBIDDEN);

    let m1: Value = http()
        .post(format!("{base}/v1/supervisor-tools/post-message"))
        .header("authorization", format!("Bearer {wtok}"))
        .json(&json!({ "content": "进度 1", "dedupe_key": "k1" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let m1_dup: Value = http()
        .post(format!("{base}/v1/supervisor-tools/post-message"))
        .header("authorization", format!("Bearer {wtok}"))
        .json(&json!({ "content": "进度 1", "dedupe_key": "k1" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(m1["message_id"], m1_dup["message_id"]);
    assert_eq!(m1_dup["deduplicated"], true);
    for i in 2..=5 {
        let r = http()
            .post(format!("{base}/v1/supervisor-tools/post-message"))
            .header("authorization", format!("Bearer {wtok}"))
            .json(&json!({ "content": format!("进度 {i}") }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }
    let sixth = http()
        .post(format!("{base}/v1/supervisor-tools/post-message"))
        .header("authorization", format!("Bearer {wtok}"))
        .json(&json!({ "content": "第 6 条应被拦" }))
        .send()
        .await
        .unwrap();
    assert_eq!(sixth.status(), StatusCode::TOO_MANY_REQUESTS);

    // 5. wakeup_done 携带 internal final_text -> 写入 brain turn，绝不写入 messages！
    host_ws
        .send(WsMsg::Text(
            json!({
                "type": "wakeup_done",
                "wakeup_id": wakeup_id,
                "brain_session_id": brain_sess_id,
                "status": "ok",
                "final_text": "SECRET_INTERNAL_REASONING_NEVER_TO_CHAT"
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    assert_eq!(disp_task.await.unwrap(), 1);

    let dm_msgs: Value = http()
        .get(format!("{base}/v1/conversations/{dm_id}/messages"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let arr = dm_msgs["messages"].as_array().unwrap();
    assert!(
        !arr.iter().any(|m| m["content"]
            .as_str()
            .unwrap_or("")
            .contains("SECRET_INTERNAL_REASONING")),
        "wakeup final_text must never be written to chat messages"
    );
    let brain_turns: Value = http()
        .get(format!("{base}/v1/acp/sessions/{brain_sess_id}/turns"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(brain_turns["turns"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["payload"]["text"]
            .as_str()
            .unwrap_or("")
            .contains("SECRET_INTERNAL_REASONING")));

    // 6. Worker prompt_done 带 handover_facts -> 落库并入队 worker_completed
    host_ws
        .send(WsMsg::Text(
            json!({
                "type": "session_update",
                "session_id": worker_sess_id,
                "run_id": worker_run_id,
                "kind": "session_ready",
                "resume_state": "new",
                "acp_session_key": "acp-key-1"
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    host_ws
        .send(WsMsg::Text(
            json!({
                "type": "session_update",
                "session_id": worker_sess_id,
                "run_id": worker_run_id,
                "kind": "prompt_done",
                "handover_facts": { "branch": "main", "exit_code": 0, "changed_files": ["a.rs"] }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    assert_eq!(wait_for_event_count(&st, sup_id, 2).await, 2);

    let tv: Value = http()
        .get(format!("{base}/v1/supervisor-tasks/{task_id}"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(tv["resumed_state"], "new");
    assert_eq!(tv["handover"]["facts"]["exit_code"], 0);

    // 7. 取消任务
    let cancelled: Value = http()
        .post(format!("{base}/v1/supervisor-tasks/{task_id}/cancel"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "reason": "done_check" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cancelled["state"], "cancelled");
}

#[tokio::test]
async fn supervisor_group_card_desensitization_rest_and_ws() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_sup4_{}", uniq())).await;
    let owner = register(&base, &format!("so_{}", uniq())).await;
    let outsider = register(&base, &format!("sx_{}", uniq())).await;
    make_friends(&base, &owner, &outsider).await;

    let (host_id, _, _, _host_ws) = pair_and_connect_host(&base, &owner, "box", &[]).await;
    let (agent_id, ws_id) = setup_agent_and_ws(&base, &owner, host_id, "/repo").await;
    let sup: Value = http()
        .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "username": format!("sup_{}", uniq()), "driver_agent_id": agent_id }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let sup_id = Uuid::parse_str(sup["bot_user_id"].as_str().unwrap()).unwrap();

    let grp: Value = http()
        .post(format!("{base}/v1/conversations/group"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "name": "team", "member_ids": [sup_id, outsider.id] }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let conv_id = Uuid::parse_str(grp["id"].as_str().unwrap()).unwrap();

    let (mut owner_ws, _) = tokio_tungstenite::connect_async(ws_url(&base, &owner).await)
        .await
        .unwrap();
    let (mut out_ws, _) = tokio_tungstenite::connect_async(ws_url(&base, &outsider).await)
        .await
        .unwrap();

    let claims = chat_server::auth::WakeupClaims {
        wakeup_id: Uuid::new_v4(),
        supervisor_bot_id: sup_id,
        host_id,
        conversation_id: conv_id,
        source_kind: "chat".into(),
        root_task_id: None,
        requester_user_id: Some(Uuid::parse_str(&owner.id).unwrap()),
        brain_session_id: None,
    };
    let wtok = chat_server::auth::issue_wakeup_token(&claims, &st.cfg.jwt_secret).unwrap();
    let disp: Value = http()
        .post(format!("{base}/v1/supervisor-tools/dispatch-worker"))
        .header("authorization", format!("Bearer {wtok}"))
        .json(&json!({ "workspace_id": ws_id, "title": "敏感发布任务", "prompt": "deploy" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let task_id = disp["task_id"].as_str().unwrap();

    // WS 实时广播脱敏：owner 看到 acp_session_id & can_drill_down=true，outsider 均被隐藏
    let f_owner = recv_type(&mut owner_ws, "message").await;
    assert_eq!(f_owner["message"]["kind"], "supervisor_card");
    assert_eq!(f_owner["message"]["supervisor_card"]["can_drill_down"], true);
    assert!(f_owner["message"]["supervisor_card"]["acp_session_id"]
        .as_str()
        .is_some());

    let f_out = recv_type(&mut out_ws, "message").await;
    assert_eq!(f_out["message"]["kind"], "supervisor_card");
    assert_eq!(f_out["message"]["supervisor_card"]["can_drill_down"], false);
    assert!(f_out["message"]["supervisor_card"]
        .get("acp_session_id")
        .is_none());

    // REST 消息列表脱敏 + /conversations last_message 脱敏
    let out_msgs: Value = http()
        .get(format!("{base}/v1/conversations/{conv_id}/messages"))
        .header("authorization", authz(&outsider.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let card_m = out_msgs["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["kind"] == "supervisor_card")
        .unwrap();
    assert_eq!(card_m["supervisor_card"]["can_drill_down"], false);
    assert!(card_m["supervisor_card"].get("acp_session_id").is_none());

    let out_convs: Vec<Value> = http()
        .get(format!("{base}/v1/conversations"))
        .header("authorization", authz(&outsider.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let gc = out_convs
        .iter()
        .find(|c| c["id"] == conv_id.to_string())
        .unwrap();
    assert_eq!(gc["last_message"]["supervisor_card"]["can_drill_down"], false);

    // 未授权群成员下钻任务详情 -> 404
    let drill = http()
        .get(format!("{base}/v1/supervisor-tasks/{task_id}"))
        .header("authorization", authz(&outsider.access))
        .send()
        .await
        .unwrap();
    assert!(matches!(drill.status(), StatusCode::FORBIDDEN | StatusCode::NOT_FOUND));
}

#[tokio::test]
async fn supervisor_trigger_policy_and_root_budget_exhaustion() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_sup5_{}", uniq())).await;
    let owner = register(&base, &format!("so_{}", uniq())).await;
    let bob = register(&base, &format!("sb_{}", uniq())).await;
    make_friends(&base, &owner, &bob).await;

    let (host_id, _, _, _hws) = pair_and_connect_host(&base, &owner, "box", &[]).await;
    let (agent_id, ws_id) = setup_agent_and_ws(&base, &owner, host_id, "/repo").await;
    let uname = format!("sup_{}", uniq());
    let sup: Value = http()
        .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "username": uname, "driver_agent_id": agent_id, "trigger_policy": "owner_only" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let sup_id = Uuid::parse_str(sup["bot_user_id"].as_str().unwrap()).unwrap();

    let grp: Value = http()
        .post(format!("{base}/v1/conversations/group"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "name": "pol", "member_ids": [sup_id, bob.id] }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let conv_id = grp["id"].as_str().unwrap().to_string();

    let (mut bob_ws, _) = tokio_tungstenite::connect_async(ws_url(&base, &bob).await)
        .await
        .unwrap();
    // owner_only: bob @ 不触发
    send_ws_text(&mut bob_ws, &conv_id, &format!("@{uname} hi1")).await;
    tokio::time::sleep(Dur::from_millis(150)).await;
    assert_eq!(wait_for_event_count(&st, sup_id, 0).await, 0);

    // allowlist 包含 bob: 触发 1 次
    http()
        .patch(format!("{base}/v1/supervisors/{sup_id}"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "trigger_policy": "allowlist", "allowed_sender_ids": [bob.id] }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    send_ws_text(&mut bob_ws, &conv_id, &format!("@{uname} hi2")).await;
    assert_eq!(wait_for_event_count(&st, sup_id, 1).await, 1);

    // 根任务 worker 预算耗尽 -> 429 budget_exhausted
    let conv_uuid = Uuid::parse_str(&conv_id).unwrap();
    let claims = chat_server::auth::WakeupClaims {
        wakeup_id: Uuid::new_v4(),
        supervisor_bot_id: sup_id,
        host_id,
        conversation_id: conv_uuid,
        source_kind: "chat".into(),
        root_task_id: None,
        requester_user_id: None,
        brain_session_id: None,
    };
    let wtok = chat_server::auth::issue_wakeup_token(&claims, &st.cfg.jwt_secret).unwrap();
    let d1: Value = http()
        .post(format!("{base}/v1/supervisor-tools/dispatch-worker"))
        .header("authorization", format!("Bearer {wtok}"))
        .json(&json!({
            "workspace_id": ws_id,
            "prompt": "step 1",
            "budget": { "max_wakeups": 1, "used_wakeups": 0, "max_workers": 1, "used_workers": 0 }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let root_id = Uuid::parse_str(d1["task_id"].as_str().unwrap()).unwrap();
    let c2 = chat_server::auth::WakeupClaims {
        root_task_id: Some(root_id),
        ..claims
    };
    let wtok2 = chat_server::auth::issue_wakeup_token(&c2, &st.cfg.jwt_secret).unwrap();
    let d2 = http()
        .post(format!("{base}/v1/supervisor-tools/dispatch-worker"))
        .header("authorization", format!("Bearer {wtok2}"))
        .json(&json!({ "workspace_id": ws_id, "prompt": "step 2" }))
        .send()
        .await
        .unwrap();
    assert_eq!(d2.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(d2.json::<Value>().await.unwrap()["code"], "budget_exhausted");
}

#[tokio::test]
async fn supervisor_run_survival_host_seq_dedupe_and_grace_expiry() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_sup6_{}", uniq())).await;
    let owner = register(&base, &format!("so_{}", uniq())).await;
    let (host_id, install_id, host_token, mut host_ws) =
        pair_and_connect_host(&base, &owner, "surv", &["run_survival"]).await;
    let (agent_id, ws_id) = setup_agent_and_ws(&base, &owner, host_id, "/repo").await;
    let sup: Value = http()
        .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "username": format!("sup_{}", uniq()), "driver_agent_id": agent_id }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let sup_id = Uuid::parse_str(sup["bot_user_id"].as_str().unwrap()).unwrap();
    let dm_id = Uuid::parse_str(sup["dm_conversation_id"].as_str().unwrap()).unwrap();

    let claims = chat_server::auth::WakeupClaims {
        wakeup_id: Uuid::new_v4(),
        supervisor_bot_id: sup_id,
        host_id,
        conversation_id: dm_id,
        source_kind: "chat".into(),
        root_task_id: None,
        requester_user_id: None,
        brain_session_id: None,
    };
    let wtok = chat_server::auth::issue_wakeup_token(&claims, &st.cfg.jwt_secret).unwrap();
    let d: Value = http()
        .post(format!("{base}/v1/supervisor-tools/dispatch-worker"))
        .header("authorization", format!("Bearer {wtok}"))
        .json(&json!({ "workspace_id": ws_id, "prompt": "long run" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let sess_id = Uuid::parse_str(d["session_id"].as_str().unwrap()).unwrap();
    let run_id = Uuid::parse_str(d["run_id"].as_str().unwrap()).unwrap();
    let _ = recv_type(&mut host_ws, "prompt_start").await;

    // 发一条 host_seq=1 的 terminal_out
    host_ws
        .send(WsMsg::Text(
            json!({
                "type": "session_update",
                "session_id": sess_id,
                "run_id": run_id,
                "host_seq": 1,
                "kind": "terminal_out",
                "command": "echo hi",
                "output": "hi",
                "exit_code": 0
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    tokio::time::sleep(Dur::from_millis(120)).await;

    // 断开宿主 WS：因为有 run_survival，会话保持 running=true 且写入 disconnect_grace_until
    let _ = host_ws.close(None).await;
    tokio::time::sleep(Dur::from_millis(150)).await;
    let (running, grace): (bool, Option<chrono::DateTime<chrono::Utc>>) = sqlx::query_as(
        "SELECT running, disconnect_grace_until FROM acp_sessions WHERE id = $1",
    )
    .bind(sess_id)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert!(running);
    assert!(grace.is_some());

    // 宽限期内重连并上报 host_runs_sync + 重放 host_seq=1（应去重）
    let mut host_ws2 =
        reconnect_host(&base, install_id, &host_token, "surv", &["run_survival"]).await;
    host_ws2
        .send(WsMsg::Text(
            json!({
                "type": "host_runs_sync",
                "active_runs": [{ "session_id": sess_id, "run_id": run_id, "last_host_seq": 1 }]
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    host_ws2
        .send(WsMsg::Text(
            json!({
                "type": "session_update",
                "session_id": sess_id,
                "run_id": run_id,
                "host_seq": 1,
                "kind": "terminal_out",
                "command": "echo hi",
                "output": "hi",
                "exit_code": 0
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    tokio::time::sleep(Dur::from_millis(150)).await;
    let (running2, grace2): (bool, Option<chrono::DateTime<chrono::Utc>>) = sqlx::query_as(
        "SELECT running, disconnect_grace_until FROM acp_sessions WHERE id = $1",
    )
    .bind(sess_id)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert!(running2);
    assert!(grace2.is_none());
    let term_cnt: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM acp_turns WHERE acp_session_id = $1 AND role = 'terminal_out'",
    )
    .bind(sess_id)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(term_cnt, 1, "replayed host_seq=1 must be deduplicated");

    // 模拟宽限期过期 -> sweep_timeouts_once 自动收敛会话与任务
    sqlx::query(
        "UPDATE acp_sessions SET disconnect_grace_until = now() - interval '5 seconds' WHERE id = $1",
    )
    .bind(sess_id)
    .execute(&st.pool)
    .await
    .unwrap();
    assert!(dispatcher::sweep_timeouts_once(&st).await >= 1);
    let running3: bool = sqlx::query_scalar("SELECT running FROM acp_sessions WHERE id = $1")
        .bind(sess_id)
        .fetch_one(&st.pool)
        .await
        .unwrap();
    assert!(!running3);
}

#[tokio::test]
async fn supervisor_followup_queue_auto_drain_and_write_lease_worktree() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_sup7_{}", uniq())).await;
    let owner = register(&base, &format!("so_{}", uniq())).await;
    let (host_id, _, _, mut host_ws) = pair_and_connect_host(&base, &owner, "fq", &[]).await;
    let (agent_id, ws_id) = setup_agent_and_ws(&base, &owner, host_id, "/repo").await;
    let sup: Value = http()
        .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "username": format!("sup_{}", uniq()), "driver_agent_id": agent_id }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let sup_id = Uuid::parse_str(sup["bot_user_id"].as_str().unwrap()).unwrap();
    let dm_id = Uuid::parse_str(sup["dm_conversation_id"].as_str().unwrap()).unwrap();
    http()
        .patch(format!("{base}/v1/supervisors/{sup_id}"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "max_parallel_workers": 4 }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let claims = chat_server::auth::WakeupClaims {
        wakeup_id: Uuid::new_v4(),
        supervisor_bot_id: sup_id,
        host_id,
        conversation_id: dm_id,
        source_kind: "chat".into(),
        root_task_id: None,
        requester_user_id: None,
        brain_session_id: None,
    };
    let wtok = chat_server::auth::issue_wakeup_token(&claims, &st.cfg.jwt_secret).unwrap();

    // 写任务 1 获取工作区写租约
    let w1: Value = http()
        .post(format!("{base}/v1/supervisor-tools/dispatch-worker"))
        .header("authorization", format!("Bearer {wtok}"))
        .json(&json!({ "workspace_id": ws_id, "prompt": "edit A", "mode": "write" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(w1["write_leased"], true);
    assert_eq!(w1["use_worktree"], false);
    let _ = recv_type(&mut host_ws, "prompt_start").await;

    // 写任务 2 显式 use_worktree=false -> 409 workspace_leased
    let conflict = http()
        .post(format!("{base}/v1/supervisor-tools/dispatch-worker"))
        .header("authorization", format!("Bearer {wtok}"))
        .json(&json!({
            "workspace_id": ws_id,
            "prompt": "edit B",
            "mode": "write",
            "use_worktree": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    assert_eq!(conflict.json::<Value>().await.unwrap()["code"], "workspace_leased");

    // 写任务 2 未禁用 worktree -> 自动升级 use_worktree=true
    let w2: Value = http()
        .post(format!("{base}/v1/supervisor-tools/dispatch-worker"))
        .header("authorization", format!("Bearer {wtok}"))
        .json(&json!({ "workspace_id": ws_id, "prompt": "edit B", "mode": "write" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(w2["use_worktree"], true);
    let ps2 = recv_type(&mut host_ws, "prompt_start").await;
    assert_eq!(ps2["use_worktree"], true);

    // 运行中追问 w1 -> 202 queued=true
    let fq_res = http()
        .post(format!("{base}/v1/supervisor-tools/followup-worker"))
        .header("authorization", format!("Bearer {wtok}"))
        .json(&json!({ "task_id": w1["task_id"], "prompt": "follow up now" }))
        .send()
        .await
        .unwrap();
    assert_eq!(fq_res.status(), StatusCode::ACCEPTED);
    let fq_body: Value = fq_res.json().await.unwrap();
    assert_eq!(fq_body["queued"], true);
    assert_eq!(fq_body["queued_followups"], 1);

    // w1 prompt_done -> 自动 drain 下发下一轮 prompt_start（带 acp_session_key 温续）
    host_ws
        .send(WsMsg::Text(
            json!({
                "type": "session_update",
                "session_id": w1["session_id"],
                "run_id": w1["run_id"],
                "kind": "prompt_done",
                "acp_session_key": "warm-key-1"
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let drained = recv_type(&mut host_ws, "prompt_start").await;
    assert_eq!(drained["session_id"], w1["session_id"]);
    assert_eq!(drained["text"], "follow up now");
    assert_eq!(drained["acp_session_key"], "warm-key-1");

    // 完成 w1 后释放写租约
    http()
        .post(format!("{base}/v1/supervisor-tools/complete"))
        .header("authorization", format!("Bearer {wtok}"))
        .json(&json!({ "task_id": w1["task_id"], "state": "completed", "narrative": "all good" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let holder: Option<Uuid> =
        sqlx::query_scalar("SELECT write_lease_task_id FROM acp_workspaces WHERE id = $1")
            .bind(ws_id)
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert!(holder.is_none());
}

#[tokio::test]
async fn supervisor_three_timeouts_and_approval_binding() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_sup8_{}", uniq())).await;
    let owner = register(&base, &format!("so_{}", uniq())).await;
    let (host_id, _, _, mut host_ws) = pair_and_connect_host(&base, &owner, "to", &[]).await;
    let (agent_id, ws_id) = setup_agent_and_ws(&base, &owner, host_id, "/repo").await;
    let sup: Value = http()
        .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "username": format!("sup_{}", uniq()), "driver_agent_id": agent_id }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let sup_id = Uuid::parse_str(sup["bot_user_id"].as_str().unwrap()).unwrap();
    let dm_id = Uuid::parse_str(sup["dm_conversation_id"].as_str().unwrap()).unwrap();
    http()
        .patch(format!("{base}/v1/supervisors/{sup_id}"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "max_parallel_workers": 6 }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let claims = chat_server::auth::WakeupClaims {
        wakeup_id: Uuid::new_v4(),
        supervisor_bot_id: sup_id,
        host_id,
        conversation_id: dm_id,
        source_kind: "chat".into(),
        root_task_id: None,
        requester_user_id: None,
        brain_session_id: None,
    };
    let wtok = chat_server::auth::issue_wakeup_token(&claims, &st.cfg.jwt_secret).unwrap();

    let mk = |prompt: &'static str| {
        let base = base.clone();
        let wtok = wtok.clone();
        async move {
            http()
                .post(format!("{base}/v1/supervisor-tools/dispatch-worker"))
                .header("authorization", format!("Bearer {wtok}"))
                .json(&json!({ "workspace_id": ws_id, "prompt": prompt }))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    let t_hard = mk("hard").await;
    let _ = recv_type(&mut host_ws, "prompt_start").await;
    let t_idle = mk("idle").await;
    let _ = recv_type(&mut host_ws, "prompt_start").await;
    let t_appr = mk("appr").await;
    let _ = recv_type(&mut host_ws, "prompt_start").await;

    // t_appr 触发 permission_request
    host_ws
        .send(WsMsg::Text(
            json!({
                "type": "session_update",
                "session_id": t_appr["session_id"],
                "run_id": t_appr["run_id"],
                "kind": "permission_request",
                "req_id": "req-timeout-1",
                "tool_kind": "bash",
                "command": "rm -rf /tmp/x",
                "cwd": "/repo"
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    tokio::time::sleep(Dur::from_millis(120)).await;

    let perm_turn_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM acp_turns WHERE acp_session_id = $1 AND role = 'permission' LIMIT 1",
    )
    .bind(Uuid::parse_str(t_appr["session_id"].as_str().unwrap()).unwrap())
    .fetch_one(&st.pool)
    .await
    .unwrap();

    // 模拟 3 类超时到期
    sqlx::query("UPDATE supervisor_tasks SET hard_deadline_at = now() - interval '10 seconds' WHERE id = $1")
        .bind(Uuid::parse_str(t_hard["task_id"].as_str().unwrap()).unwrap())
        .execute(&st.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE supervisor_tasks SET last_activity_at = now() - interval '600 seconds' WHERE id = $1")
        .bind(Uuid::parse_str(t_idle["task_id"].as_str().unwrap()).unwrap())
        .execute(&st.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE supervisor_tasks SET approval_waiting_since = now() - interval '900 seconds' WHERE id = $1")
        .bind(Uuid::parse_str(t_appr["task_id"].as_str().unwrap()).unwrap())
        .execute(&st.pool)
        .await
        .unwrap();

    assert_eq!(dispatcher::sweep_timeouts_once(&st).await, 3);

    // 宿主收到自动 reject_once
    let pr = recv_type(&mut host_ws, "permission_reply").await;
    assert_eq!(pr["req_id"], "req-timeout-1");
    assert_eq!(pr["option_id"], "reject_once");

    // 过期/已解决的审批再次提交 -> 409
    let stale_reply = http()
        .post(format!("{base}/v1/acp/permissions/{perm_turn_id}"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "option_id": "allow_once" }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_reply.status(), StatusCode::CONFLICT);

    for (tid, want_reason) in [
        (t_hard["task_id"].as_str().unwrap(), "hard_deadline_exceeded"),
        (t_idle["task_id"].as_str().unwrap(), "idle_timeout"),
        (t_appr["task_id"].as_str().unwrap(), "approval_timeout"),
    ] {
        let (st_s, rsn): (String, Option<String>) =
            sqlx::query_as("SELECT state, cancel_reason FROM supervisor_tasks WHERE id = $1")
                .bind(Uuid::parse_str(tid).unwrap())
                .fetch_one(&st.pool)
                .await
                .unwrap();
        assert_eq!(st_s, "timed_out");
        assert_eq!(rsn.as_deref(), Some(want_reason));
    }
}

#[tokio::test]
async fn supervisor_schedules_external_events_and_worker_report_progress() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_sup9_{}", uniq())).await;
    let owner = register(&base, &format!("so_{}", uniq())).await;
    let (host_id, _, _, mut host_ws) = pair_and_connect_host(&base, &owner, "sc", &[]).await;
    let (agent_id, ws_id) = setup_agent_and_ws(&base, &owner, host_id, "/repo").await;
    let sup: Value = http()
        .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "username": format!("sup_{}", uniq()), "driver_agent_id": agent_id }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let sup_id = Uuid::parse_str(sup["bot_user_id"].as_str().unwrap()).unwrap();
    let dm_id = sup["dm_conversation_id"].as_str().unwrap().to_string();

    // <60s 间隔被拒
    let bad_int = http()
        .post(format!("{base}/v1/supervisors/{sup_id}/schedules"))
        .header("authorization", authz(&owner.access))
        .json(&json!({
            "conversation_id": dm_id,
            "name": "too-fast",
            "schedule_kind": "interval",
            "interval_secs": 30,
            "prompt": "check"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_int.status(), StatusCode::BAD_REQUEST);

    // 创建 20 个活跃 schedule，第 21 个 409
    let mut first_id = String::new();
    for i in 0..20 {
        let r: Value = http()
            .post(format!("{base}/v1/supervisors/{sup_id}/schedules"))
            .header("authorization", authz(&owner.access))
            .json(&json!({
                "conversation_id": dm_id,
                "name": format!("s-{i}"),
                "schedule_kind": if i == 0 { "once" } else { "cron" },
                "run_at": if i == 0 { Some((chrono::Utc::now() - chrono::Duration::seconds(5)).to_rfc3339()) } else { None },
                "cron_expr": if i == 0 { None } else { Some("0 9 * * *") },
                "prompt": "check health"
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        if i == 0 {
            first_id = r["id"].as_str().unwrap().to_string();
        }
    }
    let over = http()
        .post(format!("{base}/v1/supervisors/{sup_id}/schedules"))
        .header("authorization", authz(&owner.access))
        .json(&json!({
            "conversation_id": dm_id,
            "name": "s-21",
            "schedule_kind": "interval",
            "interval_secs": 120,
            "prompt": "overflow"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(over.status(), StatusCode::CONFLICT);

    // 触发到期的 once schedule -> 入队 timer_fired 且自动禁用
    assert_eq!(dispatcher::tick_schedules_once(&st).await, 1);
    let enabled_after: bool =
        sqlx::query_scalar("SELECT enabled FROM supervisor_schedules WHERE id = $1")
            .bind(Uuid::parse_str(&first_id).unwrap())
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert!(!enabled_after);

    // 外部事件入口（含 dedupe_key 幂等）
    let e1: Value = http()
        .post(format!("{base}/v1/supervisors/{sup_id}/events"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "title": "CI failed", "detail": "job #42", "dedupe_key": "ci-42" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(e1["queued"], true);
    let e2: Value = http()
        .post(format!("{base}/v1/supervisors/{sup_id}/events"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "title": "CI failed", "detail": "job #42", "dedupe_key": "ci-42" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(e2["queued"], false);

    // Worker report-progress：milestone wake_required=false，blocker wake_required=true，错 run_id 403
    let claims = chat_server::auth::WakeupClaims {
        wakeup_id: Uuid::new_v4(),
        supervisor_bot_id: sup_id,
        host_id,
        conversation_id: Uuid::parse_str(&dm_id).unwrap(),
        source_kind: "chat".into(),
        root_task_id: None,
        requester_user_id: None,
        brain_session_id: None,
    };
    let wtok = chat_server::auth::issue_wakeup_token(&claims, &st.cfg.jwt_secret).unwrap();
    let d: Value = http()
        .post(format!("{base}/v1/supervisor-tools/dispatch-worker"))
        .header("authorization", format!("Bearer {wtok}"))
        .json(&json!({ "workspace_id": ws_id, "prompt": "build" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let ps = recv_type(&mut host_ws, "prompt_start").await;
    let wptok = ps["worker_progress_token"].as_str().unwrap();

    let ms: Value = http()
        .post(format!("{base}/v1/supervisor-tools/report-progress"))
        .header("authorization", format!("Bearer {wptok}"))
        .json(&json!({ "kind": "milestone", "summary": "compiled 50%" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ms["wake_required"], false);

    let blk: Value = http()
        .post(format!("{base}/v1/supervisor-tools/report-progress"))
        .header("authorization", format!("Bearer {wptok}"))
        .json(&json!({ "kind": "blocker", "summary": "missing env var" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(blk["wake_required"], true);

    let wrong_tok = chat_server::auth::issue_worker_progress_token(
        Uuid::parse_str(d["task_id"].as_str().unwrap()).unwrap(),
        Uuid::parse_str(d["session_id"].as_str().unwrap()).unwrap(),
        Uuid::new_v4(),
        sup_id,
        host_id,
        &st.cfg.jwt_secret,
    )
    .unwrap();
    let bad_wp = http()
        .post(format!("{base}/v1/supervisor-tools/report-progress"))
        .header("authorization", format!("Bearer {wrong_tok}"))
        .json(&json!({ "kind": "milestone", "summary": "stale" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_wp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn supervisor_cross_machine_delegate_cycle_hop_cancel_and_memory_proposals() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_sup10_{}", uniq())).await;
    let owner = register(&base, &format!("so_{}", uniq())).await;
    let (h1, _, _, _w1) = pair_and_connect_host(&base, &owner, "h1", &[]).await;
    let (h2, _, _, _w2) = pair_and_connect_host(&base, &owner, "h2", &[]).await;
    let (h3, _, _, _w3) = pair_and_connect_host(&base, &owner, "h3", &[]).await;

    let mk_sup = |hid: Uuid, pfx: &str| {
        let base = base.clone();
        let acc = owner.access.clone();
        let un = format!("{pfx}_{}", uniq());
        async move {
            let v: Value = http()
                .post(format!("{base}/v1/acp/hosts/{hid}/supervisor"))
                .header("authorization", authz(&acc))
                .json(&json!({ "username": un, "profile_md": "Base" }))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            (
                Uuid::parse_str(v["bot_user_id"].as_str().unwrap()).unwrap(),
                un,
                Uuid::parse_str(v["dm_conversation_id"].as_str().unwrap()).unwrap(),
            )
        }
    };
    let (s1, s1_un, dm1) = mk_sup(h1, "s1").await;
    let (s2, s2_un, dm2) = mk_sup(h2, "s2").await;
    let (_s3, s3_un, _dm3) = mk_sup(h3, "s3").await;

    // 限制 s2 max_hop_depth = 1 以验证跳数上限
    http()
        .patch(format!("{base}/v1/supervisors/{s2}"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "max_hop_depth": 1 }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let c1 = chat_server::auth::WakeupClaims {
        wakeup_id: Uuid::new_v4(),
        supervisor_bot_id: s1,
        host_id: h1,
        conversation_id: dm1,
        source_kind: "chat".into(),
        root_task_id: None,
        requester_user_id: Some(Uuid::parse_str(&owner.id).unwrap()),
        brain_session_id: None,
    };
    let t1 = chat_server::auth::issue_wakeup_token(&c1, &st.cfg.jwt_secret).unwrap();

    // s1 -> s2 委派（含幂等键）
    let del1: Value = http()
        .post(format!("{base}/v1/supervisor-tools/delegate"))
        .header("authorization", format!("Bearer {t1}"))
        .json(&json!({
            "target_supervisor": s2_un,
            "title": "GPU 跑推理",
            "goal": "run bench",
            "idempotency_key": "del-key-1"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let parent_id = del1["parent_task_id"].as_str().unwrap().to_string();
    let child_id = del1["child_task_id"].as_str().unwrap().to_string();
    assert_eq!(del1["hop_depth"], 1);
    assert_eq!(wait_for_event_count(&st, s2, 1).await, 1);

    let c2 = chat_server::auth::WakeupClaims {
        wakeup_id: Uuid::new_v4(),
        supervisor_bot_id: s2,
        host_id: h2,
        conversation_id: dm2,
        source_kind: "delegation".into(),
        root_task_id: Some(Uuid::parse_str(&parent_id).unwrap()),
        requester_user_id: Some(Uuid::parse_str(&owner.id).unwrap()),
        brain_session_id: None,
    };
    let t2 = chat_server::auth::issue_wakeup_token(&c2, &st.cfg.jwt_secret).unwrap();

    // s2 -> s1 环路检测 -> 409 delegation_cycle
    let cyc = http()
        .post(format!("{base}/v1/supervisor-tools/delegate"))
        .header("authorization", format!("Bearer {t2}"))
        .json(&json!({
            "target_supervisor": s1_un,
            "parent_task_id": child_id,
            "goal": "loop back"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(cyc.status(), StatusCode::CONFLICT);
    assert_eq!(cyc.json::<Value>().await.unwrap()["code"], "delegation_cycle");

    // s2 -> s3 超过 max_hop_depth(1) -> 400 max_hop_depth_exceeded
    let hop = http()
        .post(format!("{base}/v1/supervisor-tools/delegate"))
        .header("authorization", format!("Bearer {t2}"))
        .json(&json!({
            "target_supervisor": s3_un,
            "parent_task_id": child_id,
            "goal": "too deep"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(hop.status(), StatusCode::BAD_REQUEST);
    assert_eq!(hop.json::<Value>().await.unwrap()["code"], "max_hop_depth_exceeded");

    // 取消父任务 -> 递归级联取消子任务
    http()
        .post(format!("{base}/v1/supervisor-tasks/{parent_id}/cancel"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "reason": "abort_all" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let child_state: String =
        sqlx::query_scalar("SELECT state FROM supervisor_tasks WHERE id = $1")
            .bind(Uuid::parse_str(&child_id).unwrap())
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert_eq!(child_state, "cancelled");

    // propose-memory：不自动写 profile_md，Owner 批准后追加并递增 profile_version，拒绝保持不变
    let p_ok: Value = http()
        .post(format!("{base}/v1/supervisor-tools/propose-memory"))
        .header("authorization", format!("Bearer {t1}"))
        .json(&json!({ "proposed_append": "- Rust 1.97 installed", "reason": "verified" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let p_rej: Value = http()
        .post(format!("{base}/v1/supervisor-tools/propose-memory"))
        .header("authorization", format!("Bearer {t1}"))
        .json(&json!({ "proposed_append": "- Bad rule", "reason": "guess" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    let before: Value = http()
        .get(format!("{base}/v1/supervisors/{s1}"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(before["profile_md"], "Base");
    assert_eq!(before["profile_version"], 1);

    let after_ok: Value = http()
        .post(format!(
            "{base}/v1/supervisors/{s1}/memory-proposals/{}/decide",
            p_ok["event_id"].as_str().unwrap()
        ))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "approve": true }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after_ok["profile_version"], 2);
    assert!(after_ok["profile_md"]
        .as_str()
        .unwrap()
        .contains("Rust 1.97 installed"));

    let after_rej: Value = http()
        .post(format!(
            "{base}/v1/supervisors/{s1}/memory-proposals/{}/decide",
            p_rej["event_id"].as_str().unwrap()
        ))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "approve": false }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after_rej["profile_version"], 2);
    assert!(!after_rej["profile_md"].as_str().unwrap().contains("Bad rule"));
}

#[tokio::test]
async fn supervisor_builtin_api_and_custom_http_drivers_e2e() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_sup11_{}", uniq())).await;
    *st.supervisor_tool_base_url.write().await = Some(base.clone());
    st.allow_private_driver_urls.store(true, Ordering::Relaxed);

    // 启动进程内 mock HTTP 服务器同时模拟 OpenAI /chat/completions 与 custom_http webhook
    let round = Arc::new(AtomicUsize::new(0));
    let mock_app = AxumRouter::new()
        .route(
            "/v1/chat/completions",
            axum_post(
                |AxumState(cnt): AxumState<Arc<AtomicUsize>>, AxumJson(_body): AxumJson<Value>| async move {
                    let n = cnt.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        AxumJson(json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": "",
                                    "tool_calls": [{
                                        "id": "call_1",
                                        "type": "function",
                                        "function": {
                                            "name": "post_message",
                                            "arguments": "{\"content\":\"Hello from builtin_api tool!\"}"
                                        }
                                    }]
                                }
                            }]
                        }))
                    } else {
                        AxumJson(json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": "INTERNAL_ONLY_BUILTIN_TEXT"
                                }
                            }]
                        }))
                    }
                },
            ),
        )
        .route(
            "/custom-wakeup",
            axum_post(|AxumJson(body): AxumJson<Value>| async move {
                let tok = body["wakeup_token"].as_str().unwrap().to_string();
                let tbase = body["tool_base_url"].as_str().unwrap().to_string();
                let _ = reqwest::Client::builder()
                    .no_proxy()
                    .build()
                    .unwrap()
                    .post(format!("{tbase}/v1/supervisor-tools/post-message"))
                    .bearer_auth(tok)
                    .json(&json!({ "content": "Hello from custom_http!" }))
                    .send()
                    .await
                    .unwrap();
                AxumJson(json!({ "status": "ok", "final_text": "INTERNAL_ONLY_CUSTOM_TEXT" }))
            }),
        )
        .with_state(round);
    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(mock_listener, mock_app).await.unwrap();
    });

    let owner = register(&base, &format!("so_{}", uniq())).await;
    let (h1, _, _, _w1) = pair_and_connect_host(&base, &owner, "api-box", &[]).await;
    let (h2, _, _, _w2) = pair_and_connect_host(&base, &owner, "http-box", &[]).await;

    let s_api: Value = http()
        .post(format!("{base}/v1/acp/hosts/{h1}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({
            "username": format!("sa_{}", uniq()),
            "driver_kind": "builtin_api",
            "driver_config": {
                "base_url": format!("http://{mock_addr}/v1"),
                "model": "mock-gpt",
                "api_key": "sk-mock"
            }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let s_api_id = Uuid::parse_str(s_api["bot_user_id"].as_str().unwrap()).unwrap();
    let dm_api = s_api["dm_conversation_id"].as_str().unwrap().to_string();

    let s_http: Value = http()
        .post(format!("{base}/v1/acp/hosts/{h2}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({
            "username": format!("sh_{}", uniq()),
            "driver_kind": "custom_http",
            "driver_config": {
                "endpoint_url": format!("http://{mock_addr}/custom-wakeup"),
                "auth_token": "tok-mock"
            }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let s_http_id = Uuid::parse_str(s_http["bot_user_id"].as_str().unwrap()).unwrap();
    let dm_http = s_http["dm_conversation_id"].as_str().unwrap().to_string();

    let (mut owner_ws, _) = tokio_tungstenite::connect_async(ws_url(&base, &owner).await)
        .await
        .unwrap();
    send_ws_text(&mut owner_ws, &dm_api, "test builtin").await;
    send_ws_text(&mut owner_ws, &dm_http, "test custom").await;
    assert_eq!(wait_for_event_count(&st, s_api_id, 1).await, 1);
    assert_eq!(wait_for_event_count(&st, s_http_id, 1).await, 1);

    assert_eq!(dispatcher::run_dispatcher_once(&st).await, 1);
    assert_eq!(dispatcher::run_dispatcher_once(&st).await, 1);

    let m_api: Value = http()
        .get(format!("{base}/v1/conversations/{dm_api}/messages"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let contents_api: Vec<&str> = m_api["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert!(contents_api.contains(&"Hello from builtin_api tool!"));
    assert!(!contents_api.iter().any(|c| c.contains("INTERNAL_ONLY")));

    let m_http: Value = http()
        .get(format!("{base}/v1/conversations/{dm_http}/messages"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let contents_http: Vec<&str> = m_http["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert!(contents_http.contains(&"Hello from custom_http!"));
    assert!(!contents_http.iter().any(|c| c.contains("INTERNAL_ONLY")));
}

#[tokio::test]
async fn supervisor_audit_hardening_ssrf_lease_fencing_host_token_and_concurrent_brain() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_sup12_{}", uniq())).await;
    let owner = register(&base, &format!("so_{}", uniq())).await;
    let (host_id, _, _, mut host_ws) = pair_and_connect_host(&base, &owner, "sec", &[]).await;
    let (agent_id, ws_id) = setup_agent_and_ws(&base, &owner, host_id, "/repo").await;

    // 1. 默认 allow_private_driver_urls=false 拦截 loopback/私网/云 metadata/IPv4-mapped IPv6/内嵌凭据
    for bad_url in [
        "http://127.0.0.1:8080/v1",
        "http://localhost:11434/v1",
        "http://10.0.0.1/v1",
        "http://192.168.1.1/v1",
        "http://169.254.169.254/latest/meta-data",
        "http://metadata.google.internal/computeMetadata/v1",
        "http://[::1]:8080/v1",
        "http://[::ffff:127.0.0.1]:8080/v1",
        "https://user:pass@api.example.com/v1",
    ] {
        let r = http()
            .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
            .header("authorization", authz(&owner.access))
            .json(&json!({
                "username": format!("sb_{}", uniq()),
                "driver_kind": "builtin_api",
                "driver_config": { "base_url": bad_url }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "must reject SSRF url {bad_url}");
    }

    let sup: Value = http()
        .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
        .header("authorization", authz(&owner.access))
        .json(&json!({
            "username": format!("sc_{}", uniq()),
            "driver_kind": "acp_cli",
            "driver_agent_id": agent_id
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let sup_id = Uuid::parse_str(sup["bot_user_id"].as_str().unwrap()).unwrap();
    let dm_id = Uuid::parse_str(sup["dm_conversation_id"].as_str().unwrap()).unwrap();

    // 2. 过期 lease_owner 不能 ack 或 retry 已被新调度器接管的事件
    let eid = dispatcher::enqueue_event(
        &st.pool,
        sup_id,
        dm_id,
        None,
        None,
        "external_event",
        json!({ "title": "fence" }),
        &format!("fence:{}", Uuid::new_v4()),
        true,
    )
    .await
    .unwrap()
    .unwrap();
    sqlx::query(
        "UPDATE supervisor_events
            SET lease_owner = 'srv:new_owner', lease_until = now() + interval '5 minutes'
          WHERE id = $1",
    )
    .bind(eid)
    .execute(&st.pool)
    .await
    .unwrap();
    assert_eq!(dispatcher::ack_events(&st.pool, &[eid], "srv:stale_owner", None).await, 0);
    assert_eq!(
        dispatcher::retry_events(&st.pool, &[eid], "srv:stale_owner", "stale err").await,
        0
    );
    let still_unacked: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT acked_at FROM supervisor_events WHERE id = $1")
            .bind(eid)
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert!(still_unacked.is_none());
    assert_eq!(dispatcher::ack_events(&st.pool, &[eid], "srv:new_owner", None).await, 1);

    // 3. 跨宿主 host_id 伪造的 worker_progress token 被拒（403）
    let claims = chat_server::auth::WakeupClaims {
        wakeup_id: Uuid::new_v4(),
        supervisor_bot_id: sup_id,
        host_id,
        conversation_id: dm_id,
        source_kind: "chat".into(),
        root_task_id: None,
        requester_user_id: None,
        brain_session_id: None,
    };
    let wtok = chat_server::auth::issue_wakeup_token(&claims, &st.cfg.jwt_secret).unwrap();
    let d: Value = http()
        .post(format!("{base}/v1/supervisor-tools/dispatch-worker"))
        .header("authorization", format!("Bearer {wtok}"))
        .json(&json!({ "workspace_id": ws_id, "prompt": "check" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let _ = recv_type(&mut host_ws, "prompt_start").await;
    let forged_host_tok = chat_server::auth::issue_worker_progress_token(
        Uuid::parse_str(d["task_id"].as_str().unwrap()).unwrap(),
        Uuid::parse_str(d["session_id"].as_str().unwrap()).unwrap(),
        Uuid::parse_str(d["run_id"].as_str().unwrap()).unwrap(),
        sup_id,
        Uuid::new_v4(), // mismatched host_id
        &st.cfg.jwt_secret,
    )
    .unwrap();
    let forged_res = http()
        .post(format!("{base}/v1/supervisor-tools/report-progress"))
        .header("authorization", format!("Bearer {forged_host_tok}"))
        .json(&json!({ "kind": "blocker", "summary": "spoofed host" }))
        .send()
        .await
        .unwrap();
    assert_eq!(forged_res.status(), StatusCode::FORBIDDEN);

    // 4. 并发 ensure_brain_session 只建 1 条，并发 record_brain_turn 零丢记录
    let sup_row = chat_server::supervisor::load_supervisor_row(&st, sup_id)
        .await
        .unwrap();
    let mut b_tasks = Vec::new();
    for _ in 0..8 {
        let st_c = st.clone();
        let sr = sup_row.clone();
        b_tasks.push(tokio::spawn(async move {
            chat_server::supervisor::ensure_brain_session(&st_c, &sr, Some(agent_id))
                .await
                .unwrap()
                .unwrap()
        }));
    }
    let mut brain_ids = Vec::new();
    for t in b_tasks {
        brain_ids.push(t.await.unwrap());
    }
    let first_brain = brain_ids[0];
    assert!(brain_ids.iter().all(|&id| id == first_brain));
    let brain_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM acp_sessions s JOIN acp_workspaces w ON w.id = s.acp_workspace_id
          WHERE w.acp_host_id = $1 AND s.origin = 'supervisor_brain'",
    )
    .bind(host_id)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(brain_count, 1);

    let owner_uid = Uuid::parse_str(&owner.id).unwrap();
    let mut t_tasks = Vec::new();
    for i in 0..12 {
        let st_c = st.clone();
        t_tasks.push(tokio::spawn(async move {
            chat_server::supervisor::record_brain_turn(
                &st_c,
                first_brain,
                owner_uid,
                "agent_text",
                "done",
                json!({ "text": format!("thought-{i}") }),
            )
            .await;
        }));
    }
    for t in t_tasks {
        t.await.unwrap();
    }
    let turn_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM acp_turns WHERE acp_session_id = $1")
            .bind(first_brain)
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert_eq!(turn_count, 12, "concurrent record_brain_turn must not drop turns");
}

#[tokio::test]
async fn supervisor_consensus_audit_six_fixes_regression() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_sup13_{}", uniq())).await;
    st.allow_private_driver_urls.store(true, Ordering::Relaxed);
    *st.supervisor_tool_base_url.write().await = Some(base.clone());

    let owner_a = register(&base, &format!("ca_{}", uniq())).await;
    let owner_b = register(&base, &format!("cb_{}", uniq())).await;
    let op_user = register(&base, &format!("co_{}", uniq())).await;
    let vw_user = register(&base, &format!("cv_{}", uniq())).await;
    let dis_user = register(&base, &format!("cd_{}", uniq())).await;
    let owner_a_uid = Uuid::parse_str(&owner_a.id).unwrap();
    let op_uid = Uuid::parse_str(&op_user.id).unwrap();
    let dis_uid = Uuid::parse_str(&dis_user.id).unwrap();

    make_friends(&base, &owner_a, &op_user).await;
    make_friends(&base, &owner_a, &vw_user).await;
    make_friends(&base, &owner_a, &owner_b).await;

    let (host_a, inst_a, tok_a, mut ws_a) =
        pair_and_connect_host(&base, &owner_a, "box-a", &[]).await;
    let (_ag_a, ws_a_id) = setup_agent_and_ws(&base, &owner_a, host_a, "/repo/a").await;
    let (host_b, _, _, _ws_b) = pair_and_connect_host(&base, &owner_b, "box-b", &[]).await;
    let (host_c, _, _, _ws_c) = pair_and_connect_host(&base, &owner_b, "box-c", &[]).await;
    let (host_d, _, _, _ws_d) = pair_and_connect_host(&base, &owner_b, "box-d", &[]).await;
    let (host_e, _, _, _ws_e) = pair_and_connect_host(&base, &owner_b, "box-e", &[]).await;
    let (host_f, _, _, _ws_f) = pair_and_connect_host(&base, &owner_b, "box-f", &[]).await;

    // 授权 op_user / vw_user 到 host_a；授权 owner_a / dis_user 为 host_c 的 operator
    for (host, actor, target_id, role) in [
        (host_a, &owner_a, op_user.id.as_str(), "operator"),
        (host_a, &owner_a, vw_user.id.as_str(), "viewer"),
        (host_c, &owner_b, owner_a.id.as_str(), "operator"),
        (host_c, &owner_b, dis_user.id.as_str(), "operator"),
    ] {
        http()
            .put(format!("{base}/v1/acp/hosts/{host}/grants/{target_id}"))
            .header("authorization", authz(&actor.access))
            .json(&json!({ "role": role }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }

    // 启动 mock custom_http 服务端用于 [B-6]
    let hits = Arc::new(AtomicUsize::new(0));
    let mock_app = AxumRouter::new()
        .route(
            "/wakeup",
            axum_post(|AxumState(h): AxumState<Arc<AtomicUsize>>| async move {
                h.fetch_add(1, Ordering::SeqCst);
                AxumJson(json!({ "status": "ok" }))
            }),
        )
        .with_state(hits.clone());
    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(mock_listener, mock_app).await.unwrap();
    });

    // 创建 6 个主管
    let create_sup = |host: Uuid, token: String, prefix: &str, body: Value| {
        let base = base.clone();
        let uname = format!("{prefix}_{}", uniq());
        async move {
            let mut payload = body;
            payload["username"] = json!(uname);
            let v: Value = http()
                .post(format!("{base}/v1/acp/hosts/{host}/supervisor"))
                .header("authorization", authz(&token))
                .json(&payload)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            (
                Uuid::parse_str(v["bot_user_id"].as_str().unwrap()).unwrap(),
                v["dm_conversation_id"]
                    .as_str()
                    .map(|s| Uuid::parse_str(s).unwrap()),
            )
        }
    };

    let (sup_a, dm_a_opt) = create_sup(
        host_a,
        owner_a.access.clone(),
        "sa",
        json!({
            "driver_kind": "custom_http",
            "driver_config": { "endpoint_url": format!("http://{mock_addr}/wakeup"), "auth_token": "tok-a" },
            "trigger_policy": "allowlist",
            "profile_md": "# SECRET HOST A\ninternal runbook"
        }),
    )
    .await;
    let dm_a = dm_a_opt.unwrap();
    let (sup_b, _) = create_sup(host_b, owner_b.access.clone(), "sb", json!({ "trigger_policy": "owner_only" })).await;
    let (sup_c, _) = create_sup(host_c, owner_b.access.clone(), "sc", json!({ "trigger_policy": "owner_only" })).await;
    let (sup_d, _) = create_sup(host_d, owner_b.access.clone(), "sd", json!({ "trigger_policy": "group_any" })).await;
    let (sup_e, _) = create_sup(host_e, owner_b.access.clone(), "se", json!({ "trigger_policy": "owner_only" })).await;
    let (sup_f, _) = create_sup(host_f, owner_b.access.clone(), "sf", json!({ "trigger_policy": "allowlist" })).await;

    // 1. [A-2] 非 Owner（operator / viewer）获取主管详情与列表时，敏感字段脱敏为空
    http()
        .patch(format!("{base}/v1/supervisors/{sup_a}"))
        .header("authorization", authz(&owner_a.access))
        .json(&json!({
            "allowed_sender_ids": [op_uid],
            "notify_conv_ids": [dm_a],
            "profile_md": "# SECRET HOST A\nv2",
            "expected_profile_version": 1
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let own_v: Value = http()
        .get(format!("{base}/v1/supervisors/{sup_a}"))
        .header("authorization", authz(&owner_a.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(own_v["profile_md"], "# SECRET HOST A\nv2");
    assert_eq!(own_v["allowed_sender_ids"], json!([op_uid]));
    assert_eq!(own_v["notify_conv_ids"], json!([dm_a]));

    for non_owner in [&op_user, &vw_user] {
        let detail: Value = http()
            .get(format!("{base}/v1/supervisors/{sup_a}"))
            .header("authorization", authz(&non_owner.access))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["profile_md"], "");
        assert_eq!(detail["allowed_sender_ids"], json!([]));
        assert_eq!(detail["notify_conv_ids"], json!([]));
        assert!(detail["driver_config"].get("endpoint_url").is_none());

        let list: Value = http()
            .get(format!("{base}/v1/supervisors"))
            .header("authorization", authz(&non_owner.access))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let entry = list
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["bot_user_id"] == json!(sup_a))
            .unwrap();
        assert_eq!(entry["profile_md"], "");
        assert_eq!(entry["allowed_sender_ids"], json!([]));
        assert_eq!(entry["notify_conv_ids"], json!([]));
    }

    // 2. [A-1] list_capabilities 仅返回当前 actor 有权访问的 peer supervisors
    let grp: Value = http()
        .post(format!("{base}/v1/conversations/group"))
        .header("authorization", authz(&owner_b.access))
        .json(&json!({ "name": "peer-grp", "member_ids": [owner_a.id] }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let grp_id = Uuid::parse_str(grp["id"].as_str().unwrap()).unwrap();
    for bot_id in [sup_a, sup_d, sup_e, sup_f] {
        sqlx::query(
            "INSERT INTO memberships (conversation_id, user_id, role)
             VALUES ($1, $2, 'member') ON CONFLICT DO NOTHING",
        )
        .bind(grp_id)
        .bind(bot_id)
        .execute(&st.pool)
        .await
        .unwrap();
    }

    let fetch_peers = |conv_id: Uuid, requester: Option<Uuid>| {
        let base = base.clone();
        let secret = st.cfg.jwt_secret.clone();
        async move {
            let claims = chat_server::auth::WakeupClaims {
                wakeup_id: Uuid::new_v4(),
                supervisor_bot_id: sup_a,
                host_id: host_a,
                conversation_id: conv_id,
                source_kind: "chat".into(),
                root_task_id: None,
                requester_user_id: requester,
                brain_session_id: None,
            };
            let wtok = chat_server::auth::issue_wakeup_token(&claims, &secret).unwrap();
            let v: Value = http()
                .get(format!("{base}/v1/supervisor-tools/capabilities"))
                .bearer_auth(wtok)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            v["peer_supervisors"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| Uuid::parse_str(p["bot_user_id"].as_str().unwrap()).unwrap())
                .collect::<Vec<_>>()
        }
    };

    // owner_a: 可见 sup_c (operator) 与 sup_d (同群 group_any)，不可见 sup_b (陌生机) / sup_e (同群 owner_only) / sup_f (未入白名单)
    let peers_initial = fetch_peers(grp_id, Some(owner_a_uid)).await;
    assert!(peers_initial.contains(&sup_c));
    assert!(peers_initial.contains(&sup_d));
    assert!(!peers_initial.contains(&sup_a));
    assert!(!peers_initial.contains(&sup_b));
    assert!(!peers_initial.contains(&sup_e));
    assert!(!peers_initial.contains(&sup_f));

    // requester_user_id = None 时回退到 created_by_user_id (owner_a)，结果与 tool_delegate 对齐
    let peers_bg = fetch_peers(grp_id, None).await;
    assert_eq!(peers_bg, peers_initial);

    // 将 owner_a 和 dis_user 加入 sup_f 白名单后，owner_a 可见 sup_f
    http()
        .patch(format!("{base}/v1/supervisors/{sup_f}"))
        .header("authorization", authz(&owner_b.access))
        .json(&json!({ "allowed_sender_ids": [owner_a_uid, dis_uid] }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let peers_allow = fetch_peers(grp_id, Some(owner_a_uid)).await;
    assert!(peers_allow.contains(&sup_f));

    // 禁用 dis_user 后，即使拥有 host_c operator 与 sup_f 白名单也只能看到 group_any 的 sup_d
    sqlx::query("UPDATE users SET disabled_at = now() WHERE id = $1")
        .bind(dis_uid)
        .execute(&st.pool)
        .await
        .unwrap();
    let peers_disabled = fetch_peers(grp_id, Some(dis_uid)).await;
    assert_eq!(peers_disabled, vec![sup_d]);

    // 3. [B-1] 混合 attempts 批次调用 retry_events 仅 ack 达到上限的事件，保留低 attempts 事件继续退避
    let e_high = dispatcher::enqueue_event(
        &st.pool, sup_a, dm_a, None, None, "external_event",
        json!({ "k": "high" }), &format!("b1h:{}", Uuid::new_v4()), true,
    ).await.unwrap().unwrap();
    let e_low = dispatcher::enqueue_event(
        &st.pool, sup_a, dm_a, None, None, "external_event",
        json!({ "k": "low" }), &format!("b1l:{}", Uuid::new_v4()), true,
    ).await.unwrap().unwrap();
    sqlx::query(
        "UPDATE supervisor_events
            SET attempts = 4, lease_owner = 'srv:mix', lease_until = now() + interval '5 minutes'
          WHERE id = $1",
    )
    .bind(e_high)
    .execute(&st.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE supervisor_events
            SET attempts = 0, lease_owner = 'srv:mix', lease_until = now() + interval '5 minutes'
          WHERE id = $1",
    )
    .bind(e_low)
    .execute(&st.pool)
    .await
    .unwrap();
    assert_eq!(
        dispatcher::retry_events(&st.pool, &[e_high, e_low], "srv:mix", "boom").await,
        2
    );
    let (h_att, h_ack, h_owner): (i32, Option<chrono::DateTime<chrono::Utc>>, Option<String>) =
        sqlx::query_as("SELECT attempts, acked_at, lease_owner FROM supervisor_events WHERE id = $1")
            .bind(e_high)
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert_eq!(h_att, 5);
    assert!(h_ack.is_some());
    assert!(h_owner.is_none());

    let (l_att, l_ack, l_owner, l_future): (i32, Option<chrono::DateTime<chrono::Utc>>, Option<String>, bool) =
        sqlx::query_as(
            "SELECT attempts, acked_at, lease_owner, next_retry_at > now()
               FROM supervisor_events WHERE id = $1",
        )
        .bind(e_low)
        .fetch_one(&st.pool)
        .await
        .unwrap();
    assert_eq!(l_att, 1);
    assert!(l_ack.is_none());
    assert!(l_owner.is_none());
    assert!(l_future, "low-attempt event must be scheduled for backoff retry");
    // 清理 e_low 以免干扰后续 [B-6] 调度断言
    sqlx::query("UPDATE supervisor_events SET acked_at = now() WHERE id = $1")
        .bind(e_low)
        .execute(&st.pool)
        .await
        .unwrap();

    // 4. [B-2] drain_followup_queue 不复活已取消任务，活跃任务可原子出队
    let claims_a = chat_server::auth::WakeupClaims {
        wakeup_id: Uuid::new_v4(),
        supervisor_bot_id: sup_a,
        host_id: host_a,
        conversation_id: dm_a,
        source_kind: "chat".into(),
        root_task_id: None,
        requester_user_id: Some(owner_a_uid),
        brain_session_id: None,
    };
    let wtok_a = chat_server::auth::issue_wakeup_token(&claims_a, &st.cfg.jwt_secret).unwrap();
    let d1: Value = http()
        .post(format!("{base}/v1/supervisor-tools/dispatch-worker"))
        .bearer_auth(&wtok_a)
        .json(&json!({ "workspace_id": ws_a_id, "prompt": "step 1" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let t1 = Uuid::parse_str(d1["task_id"].as_str().unwrap()).unwrap();
    let s1 = Uuid::parse_str(d1["session_id"].as_str().unwrap()).unwrap();
    let r1 = Uuid::parse_str(d1["run_id"].as_str().unwrap()).unwrap();
    let _ = recv_type(&mut ws_a, "prompt_start").await;

    sqlx::query(
        "UPDATE acp_sessions
            SET running = false, run_id = NULL,
                followup_queue = $2::jsonb
          WHERE id = $1",
    )
    .bind(s1)
    .bind(json!([{ "prompt": "queued followup" }]))
    .execute(&st.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE supervisor_tasks SET state = 'cancelled' WHERE id = $1")
        .bind(t1)
        .execute(&st.pool)
        .await
        .unwrap();
    assert!(!dispatcher::drain_followup_queue(&st, host_a, s1).await);
    let t1_state: String =
        sqlx::query_scalar("SELECT state FROM supervisor_tasks WHERE id = $1")
            .bind(t1)
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert_eq!(t1_state, "cancelled");
    let (s1_running, s1_q): (bool, Value) =
        sqlx::query_as("SELECT running, followup_queue FROM acp_sessions WHERE id = $1")
            .bind(s1)
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert!(!s1_running);
    assert_eq!(s1_q.as_array().unwrap().len(), 1);

    // 恢复活跃状态后应正常原子出队并插入 from_followup_queue turn
    sqlx::query("UPDATE supervisor_tasks SET state = 'running' WHERE id = $1")
        .bind(t1)
        .execute(&st.pool)
        .await
        .unwrap();
    assert!(dispatcher::drain_followup_queue(&st, host_a, s1).await);
    let _ = recv_type(&mut ws_a, "prompt_start").await;
    let (s1_running2, s1_q2): (bool, Value) =
        sqlx::query_as("SELECT running, followup_queue FROM acp_sessions WHERE id = $1")
            .bind(s1)
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert!(s1_running2);
    assert!(s1_q2.as_array().unwrap().is_empty());
    let fq_turns: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM acp_turns
          WHERE acp_session_id = $1 AND (payload->>'from_followup_queue')::boolean = true",
    )
    .bind(s1)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(fq_turns, 1);

    // 5. [B-5] host_seq_hwm 在 5 条异常/终态路径均被清理
    // 5a) cancel_task_cascade
    st.host_seq_hwm.insert((s1, r1), 11);
    chat_server::supervisor::cancel_task_cascade(&st, t1, "stop")
        .await
        .unwrap();
    assert!(!st.host_seq_hwm.contains_key(&(s1, r1)));

    // 5b) cancel_prompt HTTP 端点
    let r_cancel = Uuid::new_v4();
    sqlx::query("UPDATE acp_sessions SET running = true, run_id = $2 WHERE id = $1")
        .bind(s1)
        .bind(r_cancel)
        .execute(&st.pool)
        .await
        .unwrap();
    st.host_seq_hwm.insert((s1, r_cancel), 22);
    http()
        .post(format!("{base}/v1/acp/sessions/{s1}/cancel"))
        .header("authorization", authz(&owner_a.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(!st.host_seq_hwm.contains_key(&(s1, r_cancel)));

    // 5c) sweep_timeouts_once (finalize_timed_out_task)
    let r_to = Uuid::new_v4();
    sqlx::query("UPDATE acp_sessions SET running = true, run_id = $2 WHERE id = $1")
        .bind(s1)
        .bind(r_to)
        .execute(&st.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE supervisor_tasks
            SET state = 'running', run_id = $2, idle_timeout_secs = 10,
                last_activity_at = now() - interval '60 seconds'
          WHERE id = $1",
    )
    .bind(t1)
    .bind(r_to)
    .execute(&st.pool)
    .await
    .unwrap();
    st.host_seq_hwm.insert((s1, r_to), 33);
    assert!(dispatcher::sweep_timeouts_once(&st).await >= 1);
    assert!(!st.host_seq_hwm.contains_key(&(s1, r_to)));

    // 5d) settle_specific_sessions（通过 disconnect_grace_until 到期清扫）
    let r_grace = Uuid::new_v4();
    sqlx::query(
        "UPDATE acp_sessions
            SET running = true, run_id = $2,
                disconnect_grace_until = now() - interval '10 seconds'
          WHERE id = $1",
    )
    .bind(s1)
    .bind(r_grace)
    .execute(&st.pool)
    .await
    .unwrap();
    st.host_seq_hwm.insert((s1, r_grace), 44);
    assert!(dispatcher::sweep_timeouts_once(&st).await >= 1);
    assert!(!st.host_seq_hwm.contains_key(&(s1, r_grace)));

    // 5e) settle_host_running_sessions（宿主 WS 断开）
    let r_disc = Uuid::new_v4();
    sqlx::query(
        "UPDATE acp_sessions
            SET running = true, run_id = $2, disconnect_grace_until = NULL
          WHERE id = $1",
    )
    .bind(s1)
    .bind(r_disc)
    .execute(&st.pool)
    .await
    .unwrap();
    st.host_seq_hwm.insert((s1, r_disc), 55);
    drop(ws_a);
    let deadline = tokio::time::Instant::now() + Dur::from_secs(5);
    while st.host_seq_hwm.contains_key(&(s1, r_disc)) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Dur::from_millis(25)).await;
    }
    assert!(
        !st.host_seq_hwm.contains_key(&(s1, r_disc)),
        "host disconnect must clear host_seq_hwm"
    );
    let _ws_a2 = reconnect_host(&base, inst_a, &tok_a, "box-a", &[]).await;

    // 清理超时产生的事件以免干扰 [B-6]
    sqlx::query("UPDATE supervisor_events SET acked_at = now() WHERE supervisor_bot_id = $1 AND acked_at IS NULL")
        .bind(sup_a)
        .execute(&st.pool)
        .await
        .unwrap();

    // 6. [B-6] 同会话不同 root_task_id 分批 lease，各自独立扣减 max_wakeups 且互不误 ack
    let insert_root = |used: i32, max_w: i32| {
        let pool = st.pool.clone();
        async move {
            let id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO supervisor_tasks
                    (id, root_task_id, hop_depth, supervisor_bot_id, host_id,
                     conversation_id, requester_user_id, title, origin_prompt, state,
                     correlation_id, budget_json)
                 VALUES ($1, $1, 0, $2, $3, $4, $5, 'root', 'p', 'planning', $6, $7)",
            )
            .bind(id)
            .bind(sup_a)
            .bind(host_a)
            .bind(dm_a)
            .bind(owner_a_uid)
            .bind(Uuid::new_v4())
            .bind(json!({
                "max_wakeups": max_w,
                "used_wakeups": used,
                "max_workers": 4,
                "used_workers": 0
            }))
            .execute(&pool)
            .await
            .unwrap();
            id
        }
    };
    let root_a = insert_root(1, 1).await; // 已耗尽
    let root_b = insert_root(0, 2).await;
    let root_c = insert_root(0, 2).await;

    let ea = dispatcher::enqueue_event(
        &st.pool, sup_a, dm_a, Some(root_a), Some(root_a), "worker_done",
        json!({ "r": "a" }), &format!("b6a:{}", Uuid::new_v4()), true,
    ).await.unwrap().unwrap();
    let eb1 = dispatcher::enqueue_event(
        &st.pool, sup_a, dm_a, Some(root_b), Some(root_b), "worker_done",
        json!({ "r": "b1" }), &format!("b6b1:{}", Uuid::new_v4()), true,
    ).await.unwrap().unwrap();
    let eb2 = dispatcher::enqueue_event(
        &st.pool, sup_a, dm_a, Some(root_b), Some(root_b), "worker_done",
        json!({ "r": "b2" }), &format!("b6b2:{}", Uuid::new_v4()), true,
    ).await.unwrap().unwrap();
    let ec = dispatcher::enqueue_event(
        &st.pool, sup_a, dm_a, Some(root_c), Some(root_c), "worker_done",
        json!({ "r": "c" }), &format!("b6c:{}", Uuid::new_v4()), true,
    ).await.unwrap().unwrap();

    // 第 1 轮：仅 ack 耗尽的 root_a，不误伤 root_b / root_c
    assert_eq!(dispatcher::run_dispatcher_once(&st).await, 1);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    let ea_err: Option<String> =
        sqlx::query_scalar("SELECT last_error FROM supervisor_events WHERE id = $1 AND acked_at IS NOT NULL")
            .bind(ea)
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert_eq!(ea_err.as_deref(), Some("wakeup_budget_exhausted"));
    let unacked_bc: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM supervisor_events WHERE id = ANY($1) AND acked_at IS NULL",
    )
    .bind(&[eb1, eb2, ec][..])
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(unacked_bc, 3);

    // 第 2 轮：仅合并派发 root_b 的 eb1+eb2，root_b.used_wakeups = 1，root_c 仍未派发
    assert_eq!(dispatcher::run_dispatcher_once(&st).await, 1);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let used_b: i32 = sqlx::query_scalar(
        "SELECT (budget_json->>'used_wakeups')::int FROM supervisor_tasks WHERE id = $1",
    )
    .bind(root_b)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    let used_c_mid: i32 = sqlx::query_scalar(
        "SELECT (budget_json->>'used_wakeups')::int FROM supervisor_tasks WHERE id = $1",
    )
    .bind(root_c)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(used_b, 1);
    assert_eq!(used_c_mid, 0);

    // 第 3 轮：独立派发 root_c，root_c.used_wakeups = 1
    assert_eq!(dispatcher::run_dispatcher_once(&st).await, 1);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let used_c: i32 = sqlx::query_scalar(
        "SELECT (budget_json->>'used_wakeups')::int FROM supervisor_tasks WHERE id = $1",
    )
    .bind(root_c)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(used_c, 1);
    let still_open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM supervisor_events WHERE id = ANY($1) AND acked_at IS NULL",
    )
    .bind(&[ea, eb1, eb2, ec][..])
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(still_open, 0);
}
