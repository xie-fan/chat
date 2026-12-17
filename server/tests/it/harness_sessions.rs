use super::*;

async fn create_harness_token(base: &str, u: &TestUser, name: &str) -> (String, String) {
    let r = http()
        .post(format!("{base}/v1/harness/tokens"))
        .header("authorization", authz(&u.access))
        .json(&json!({ "name": name }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 201);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["name"], name);
    let tok = v["token"].as_str().unwrap().to_string();
    assert!(tok.starts_with("ch_harn_"));
    (v["id"].as_str().unwrap().to_string(), tok)
}

#[tokio::test]
async fn harness_multi_session_isolation_wait_attachments_and_cleanup() {
    let base = spawn().await;
    let alice = register(&base, "harn_alice").await;

    // 1. Issue a single machine token (no persistent Bot user created!)
    let (tok_id, tok) = create_harness_token(&base, &alice, "gpu-box").await;

    // Confirm no bot user was created
    let bots_res: Value = http()
        .get(format!("{base}/v1/bots"))
        .header("authorization", authz(&alice.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bots_res.as_array().unwrap().len(), 0);

    // 2. Create two concurrent sessions on the SAME machine using the SAME token
    let r1 = http()
        .post(format!("{base}/v1/harness/ext/sessions"))
        .bearer_auth(&tok)
        .json(&json!({
            "project": "chat",
            "name": "重构支付状态机",
            "harness": "Claude Code",
            "session_key": "pay-fsm",
            "initial_message": "开始重构支付状态机"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status().as_u16(), 201);
    let s1: Value = r1.json().await.unwrap();
    assert_eq!(s1["machine"], "gpu-box");
    assert_eq!(s1["harness"], "Claude Code");
    assert_eq!(s1["project"], "chat");
    assert_eq!(s1["name"], "重构支付状态机");
    assert_eq!(s1["reused"], false);
    let s1_id = s1["session_id"].as_str().unwrap().to_string();

    // Idempotent reuse via same (project, session_key)
    let r1_again = http()
        .post(format!("{base}/v1/harness/ext/sessions"))
        .bearer_auth(&tok)
        .json(&json!({
            "project": "chat",
            "name": "重构支付状态机",
            "session_key": "pay-fsm"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r1_again.status().as_u16(), 200);
    let s1_reused: Value = r1_again.json().await.unwrap();
    assert_eq!(s1_reused["session_id"], s1_id);
    assert_eq!(s1_reused["reused"], true);

    // Second independent concurrent session on the same machine
    let r2 = http()
        .post(format!("{base}/v1/harness/ext/sessions"))
        .bearer_auth(&tok)
        .json(&json!({
            "project": "crawler-ops",
            "name": "夜间数据巡检",
            "harness": "Codex"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status().as_u16(), 201);
    let s2: Value = r2.json().await.unwrap();
    let s2_id = s2["session_id"].as_str().unwrap().to_string();
    assert_ne!(s1_id, s2_id);

    // 3. Upload attachment to session 1 and send a question
    let form = reqwest::multipart::Form::new()
        .text("session_id", s1_id.clone())
        .part(
            "file",
            reqwest::multipart::Part::bytes(b"diff --git a/a.rs b/a.rs\n+ok\n".to_vec())
                .file_name("migration.log")
                .mime_str("text/plain")
                .unwrap(),
        );
    let att_r = http()
        .post(format!("{base}/v1/harness/ext/files"))
        .bearer_auth(&tok)
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_eq!(att_r.status().as_u16(), 200);
    let att: Value = att_r.json().await.unwrap();
    let att_id = att["id"].as_str().unwrap().to_string();

    let send1 = http()
        .post(format!("{base}/v1/harness/ext/sessions/{s1_id}/messages"))
        .bearer_auth(&tok)
        .json(&json!({
            "content": "是否按方案 1 执行？",
            "attachment_id": att_id,
            "status": "waiting"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(send1.status().as_u16(), 200);

    // 4. Start two concurrent waits on s1 and s2; reply to s2 FIRST and verify s1 does NOT receive it!
    let base_a = base.clone();
    let tok_a = tok.clone();
    let id_a = s1_id.clone();
    let wait_s1 = tokio::spawn(async move {
        http()
            .get(format!("{base_a}/v1/harness/ext/sessions/{id_a}/wait?timeout=5"))
            .bearer_auth(&tok_a)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    });

    let base_b = base.clone();
    let tok_b = tok.clone();
    let id_b = s2_id.clone();
    let wait_s2 = tokio::spawn(async move {
        http()
            .get(format!("{base_b}/v1/harness/ext/sessions/{id_b}/wait?timeout=5"))
            .bearer_auth(&tok_b)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    });

    tokio::time::sleep(Dur::from_millis(120)).await;

    // Alice replies to s2 first, then replies to s1
    let rep2 = http()
        .post(format!("{base}/v1/harness/sessions/{s2_id}/messages"))
        .header("authorization", authz(&alice.access))
        .json(&json!({ "content": "s2 继续爬" }))
        .send()
        .await
        .unwrap();
    assert_eq!(rep2.status().as_u16(), 200);

    let got2 = wait_s2.await.unwrap();
    assert_eq!(got2["status"], "messages");
    assert_eq!(got2["messages"][0]["content"], "s2 继续爬");

    let rep1 = http()
        .post(format!("{base}/v1/harness/sessions/{s1_id}/messages"))
        .header("authorization", authz(&alice.access))
        .json(&json!({ "content": "选 1，不锁表" }))
        .send()
        .await
        .unwrap();
    assert_eq!(rep1.status().as_u16(), 200);

    let got1 = wait_s1.await.unwrap();
    assert_eq!(got1["status"], "messages");
    assert_eq!(got1["messages"][0]["content"], "选 1，不锁表");

    // Verify user can download the attachment
    let dl = http()
        .get(format!("{base}/v1/harness/files/{att_id}"))
        .header("authorization", authz(&alice.access))
        .send()
        .await
        .unwrap();
    assert_eq!(dl.status().as_u16(), 200);
    assert!(dl.text().await.unwrap().contains("diff --git"));

    // 5. List sessions ordered reverse chronologically
    let list: Value = http()
        .get(format!("{base}/v1/harness/sessions"))
        .header("authorization", authz(&alice.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let arr = list.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    // s1 was replied to most recently -> appears first!
    assert_eq!(arr[0]["id"], s1_id);
    assert_eq!(arr[1]["id"], s2_id);

    // 6. Mark s1 done & one-click cleanup done sessions
    let done_r = http()
        .patch(format!("{base}/v1/harness/sessions/{s1_id}"))
        .header("authorization", authz(&alice.access))
        .json(&json!({ "status": "done" }))
        .send()
        .await
        .unwrap();
    assert_eq!(done_r.status().as_u16(), 200);

    let clean_r: Value = http()
        .post(format!("{base}/v1/harness/sessions/cleanup"))
        .header("authorization", authz(&alice.access))
        .json(&json!({ "scope": "done" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(clean_r["deleted_count"], 1);

    let list_after: Value = http()
        .get(format!("{base}/v1/harness/sessions"))
        .header("authorization", authz(&alice.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list_after.as_array().unwrap().len(), 1);
    assert_eq!(list_after[0]["id"], s2_id);

    // 7. Auto-cleanup settings roundtrip + revoke token
    let set_r: Value = http()
        .put(format!("{base}/v1/harness/settings"))
        .header("authorization", authz(&alice.access))
        .json(&json!({ "auto_cleanup_days": 30 }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(set_r["auto_cleanup_days"], 30);

    let del_tok = http()
        .delete(format!("{base}/v1/harness/tokens/{tok_id}"))
        .header("authorization", authz(&alice.access))
        .send()
        .await
        .unwrap();
    assert_eq!(del_tok.status().as_u16(), 204);

    // Revoked token immediately gets 401
    let unauth = http()
        .post(format!("{base}/v1/harness/ext/sessions"))
        .bearer_auth(&tok)
        .json(&json!({ "project": "p", "name": "n" }))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status().as_u16(), 401);
}

#[tokio::test]
async fn harness_remote_mcp_endpoint_full_three_tool_flow() {
    let base = spawn().await;
    let alice = register(&base, "mcp_alice").await;
    let (_, tok) = create_harness_token(&base, &alice, "mac-mini").await;

    // 1. initialize & tools/list
    let init: Value = http()
        .post(format!("{base}/v1/harness/mcp"))
        .bearer_auth(&tok)
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "chat-harness");

    let list: Value = http()
        .post(format!("{base}/v1/harness/mcp"))
        .bearer_auth(&tok)
        .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["chat_create_session", "chat_send", "chat_wait"]);

    // 2. chat_create_session
    let created: Value = http()
        .post(format!("{base}/v1/harness/mcp"))
        .bearer_auth(&tok)
        .header("x-harness-name", "OpenCode")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "chat_create_session",
                "arguments": {
                    "project": "chat",
                    "name": "MCP 联调测试",
                    "initial_message": "你好，开始联调"
                }
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created["result"]["isError"], false);
    let sid = created["result"]["structuredContent"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(created["result"]["structuredContent"]["machine"], "mac-mini");
    assert_eq!(created["result"]["structuredContent"]["harness"], "OpenCode");

    // 3. chat_send -> Alice replies quickly BEFORE chat_wait is called (race-condition test!)
    let sent: Value = http()
        .post(format!("{base}/v1/harness/mcp"))
        .bearer_auth(&tok)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "chat_send",
                "arguments": {
                    "session_id": sid,
                    "content": "是否继续发布？",
                    "status": "waiting"
                }
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sent["result"]["isError"], false);

    // User sends TWO quick bubbles before chat_wait starts
    for msg in ["继续吧", "顺便跑下测试"] {
        let r = http()
            .post(format!("{base}/v1/harness/sessions/{sid}/messages"))
            .header("authorization", authz(&alice.access))
            .json(&json!({ "content": msg }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
    }

    // 4. chat_wait picks up BOTH messages in order without missing a single one!
    let waited: Value = http()
        .post(format!("{base}/v1/harness/mcp"))
        .bearer_auth(&tok)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "chat_wait",
                "arguments": {
                    "session_id": sid,
                    "timeout_secs": 0
                }
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(waited["result"]["isError"], false);
    let sc = &waited["result"]["structuredContent"];
    assert_eq!(sc["status"], "messages");
    assert_eq!(sc["messages"].as_array().unwrap().len(), 2);
    assert_eq!(sc["messages"][0]["content"], "继续吧");
    assert_eq!(sc["messages"][1]["content"], "顺便跑下测试");
}
