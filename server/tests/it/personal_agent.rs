use super::*;
use reqwest::Method;
use uuid::Uuid;

pub(super) async fn api_req(
    base: &str,
    token: Option<&str>,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let mut req = http().request(method, format!("{base}{path}"));
    if let Some(t) = token {
        req = req.header("authorization", authz(t));
    }
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

async fn get_pa(base: &str, token: &str) -> (u16, Value) {
    api_req(base, Some(token), Method::GET, "/v1/personal-agent", None).await
}

pub(super) async fn put_pa(base: &str, token: &str, body: Value) -> (u16, Value) {
    api_req(base, Some(token), Method::PUT, "/v1/personal-agent", Some(body)).await
}

async fn cancel_pa_batch(base: &str, token: &str, batch_id: &str) -> (u16, Value) {
    api_req(
        base,
        Some(token),
        Method::POST,
        &format!("/v1/personal-agent/batches/{batch_id}/cancel"),
        None,
    )
    .await
}

async fn put_pa_avatar(base: &str, token: &str, bytes: Vec<u8>) -> (u16, Value) {
    let r = http()
        .put(format!("{base}/v1/personal-agent/avatar"))
        .header("authorization", authz(token))
        .multipart(avatar_part(bytes, "image/png"))
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

async fn assert_avatar_png(base: &str, uid: &str, ver: i32) {
    let r = http()
        .get(format!("{base}/v1/users/{uid}/avatar?v={ver}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    assert_eq!(r.bytes().await.unwrap().as_ref(), png_bytes().as_slice());
}

pub(super) async fn open_ws(
    base: &str,
    u: &TestUser,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url(base, u).await)
        .await
        .unwrap();
    next_of(&mut ws, "presence_init").await;
    ws
}

async fn ws_send_expect_err<S>(s: &mut S, conv: &str, mut frame: Value) -> Value
where
    S: StreamExt<Item = Result<WsMsg, tokio_tungstenite::tungstenite::Error>>
        + futures_util::Sink<WsMsg, Error = tokio_tungstenite::tungstenite::Error>
        + Unpin,
{
    frame["type"] = json!("send_message");
    frame["conversation_id"] = json!(conv);
    s.send(WsMsg::Text(frame.to_string().into())).await.unwrap();
    next_of(s, "error").await
}

fn batch_frame(
    client_msg_id: &str,
    content: &str,
    att_id: Option<&str>,
    reply_to: Option<&Value>,
    batch_id: &str,
    index: i32,
    count: i32,
) -> Value {
    let mut f = json!({
        "client_msg_id": client_msg_id,
        "content": content,
        "ai_context": {"batch": {"id": batch_id, "index": index, "count": count}},
    });
    if let Some(a) = att_id {
        f["attachment_id"] = json!(a);
    }
    if let Some(r) = reply_to {
        f["reply_to_id"] = r.clone();
    }
    f
}

pub(super) async fn upload_img(base: &str, conv: &str, token: &str, name: &str) -> String {
    let (st, att) = upload_att(base, conv, token, name, "image/png", png_bytes()).await;
    assert_eq!(st, 200, "{att}");
    att["id"].as_str().unwrap().to_string()
}

async fn upload_voice(base: &str, conv: &str, token: &str, duration_ms: &str) -> String {
    let part = reqwest::multipart::Part::bytes(b"webm-voice-data".to_vec())
        .file_name("voice.webm".to_string())
        .mime_str("audio/webm")
        .unwrap();
    let r = http()
        .post(format!("{base}/v1/files"))
        .header("authorization", authz(token))
        .multipart(
            reqwest::multipart::Form::new()
                .text("conversation_id", conv.to_string())
                .text("duration_ms", duration_ms.to_string())
                .part("file", part),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    r.json::<Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn count_inputs(pool: &sqlx::PgPool, owner_id: Uuid, kind: Option<&str>) -> i64 {
    match kind {
        Some(k) => sqlx::query_scalar(
            "SELECT count(*) FROM agent_inputs WHERE owner_id = $1 AND source_kind = $2",
        )
        .bind(owner_id)
        .bind(k)
        .fetch_one(pool)
        .await
        .unwrap(),
        None => sqlx::query_scalar("SELECT count(*) FROM agent_inputs WHERE owner_id = $1")
            .bind(owner_id)
            .fetch_one(pool)
            .await
            .unwrap(),
    }
}

/// 多端并发启用、停用重开、昵称/性格/头像复用与多端刷新通知。
#[tokio::test]
async fn personal_agent_concurrent_enable_settings_avatar_and_sync() {
    let (_guard, base, st) = spawn_named_state(&format!("chat_it_pa_sync_{}", uniq())).await;
    let owner = register(&base, &format!("pao_{}", uniq())).await;
    let dev2 = login_device(&base, &owner.username, "secret123", "phone").await;

    let (code, init) = get_pa(&base, &owner.access).await;
    assert_eq!(code, 200, "{init}");
    assert_eq!(init["enabled"], false);
    assert!(init["agent_user_id"].is_null() && init["dm_id"].is_null());
    assert_eq!(put_pa(&base, &owner.access, json!({"display_name": "early"})).await.0, 400);
    let (code, noop) = put_pa(&base, &owner.access, json!({"enabled": false})).await;
    assert_eq!(code, 200);
    assert!(noop["agent_user_id"].is_null());

    let mut ws2 = open_ws(&base, &dev2).await;

    // 多端并发首次启用：必须共用唯一账号、好友和 DM
    let body = json!({"enabled": true, "display_name": "阿福", "persona": "简洁直接"});
    let (r1, r2) = tokio::join!(
        put_pa(&base, &owner.access, body.clone()),
        put_pa(&base, &dev2.access, body),
    );
    assert_eq!((r1.0, r2.0), (200, 200));
    assert_eq!(r1.1["agent_user_id"], r2.1["agent_user_id"]);
    assert_eq!(r1.1["dm_id"], r2.1["dm_id"]);
    assert_eq!(r1.1["username"], r2.1["username"]);
    assert_eq!(r1.1["enabled"], true);

    let agent_str = r1.1["agent_user_id"].as_str().unwrap().to_string();
    let dm_str = r1.1["dm_id"].as_str().unwrap().to_string();
    let agent_id = Uuid::parse_str(&agent_str).unwrap();
    let owner_id = Uuid::parse_str(&owner.id).unwrap();

    let inv = next_of(&mut ws2, "invalidate").await;
    assert!(
        matches!(inv["what"].as_str(), Some("friends" | "conversations" | "personal_agent")),
        "{inv}"
    );

    let (agent_users, bots_rows): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM users WHERE bot_owner_id = $1 AND account_kind = 'bot'),
                (SELECT count(*) FROM bots WHERE user_id = $2)",
    )
    .bind(owner_id)
    .bind(agent_id)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!((agent_users, bots_rows), (1, 0));

    // 停用 → 改昵称/性格/头像 → 重新启用：始终复用同一个账号与私聊
    let (code, off) = put_pa(
        &base,
        &dev2.access,
        json!({"enabled": false, "display_name": "小助理", "persona": "先给结论"}),
    )
    .await;
    assert_eq!(code, 200, "{off}");
    assert_eq!(
        (&off["enabled"], &off["display_name"], &off["persona"], &off["agent_user_id"], &off["dm_id"]),
        (&json!(false), &json!("小助理"), &json!("先给结论"), &json!(agent_str), &json!(dm_str))
    );

    let (code, av_view) = put_pa_avatar(&base, &owner.access, png_bytes()).await;
    assert_eq!(code, 200, "{av_view}");
    assert_eq!((&av_view["has_avatar"], &av_view["avatar_version"]), (&json!(true), &json!(1)));
    assert_avatar_png(&base, &agent_str, 1).await;

    let (code, on_again) = put_pa(&base, &owner.access, json!({"enabled": true})).await;
    assert_eq!(code, 200);
    assert_eq!(
        (&on_again["enabled"], &on_again["agent_user_id"], &on_again["dm_id"], &on_again["display_name"], &on_again["persona"], &on_again["has_avatar"]),
        (&json!(true), &json!(agent_str), &json!(dm_str), &json!("小助理"), &json!("先给结论"), &json!(true))
    );

    let (code, av_after) = api_req(&base, Some(&dev2.access), Method::DELETE, "/v1/personal-agent/avatar", None).await;
    assert_eq!(code, 200);
    assert_eq!((&av_after["has_avatar"], &av_after["avatar_version"]), (&json!(false), &json!(2)));
}

/// 隔离与权限边界：禁登录/搜人/加好友/普通 Bot API/非本人访问/拉群/另建 DM/删好友，且旧 Bot 照常使用。
#[tokio::test]
async fn personal_agent_isolation_guards_and_legacy_bot_coexistence() {
    let (_guard, base, st) = spawn_named_state(&format!("chat_it_pa_iso_{}", uniq())).await;
    let alice = register(&base, &format!("paa_{}", uniq())).await;
    let bob = register(&base, &format!("pab_{}", uniq())).await;
    befriend(&base, &alice, &bob).await;

    let (code, pa) = put_pa(&base, &alice.access, json!({"enabled": true})).await;
    assert_eq!(code, 200, "{pa}");
    let agent_id = pa["agent_user_id"].as_str().unwrap().to_string();
    let agent_uuid = Uuid::parse_str(&agent_id).unwrap();
    let agent_username = pa["username"].as_str().unwrap().to_string();
    let dm_id = pa["dm_id"].as_str().unwrap().to_string();

    // 禁登录、搜不到、不能发好友申请
    assert_eq!(
        api_req(&base, None, Method::POST, "/v1/auth/login", Some(json!({"username": agent_username, "password": "!"}))).await.0,
        401
    );
    let (_, found) = api_req(&base, Some(&bob.access), Method::GET, &format!("/v1/users/search?q={agent_username}"), None).await;
    assert!(found.as_array().unwrap().is_empty());
    assert_eq!(
        api_req(&base, Some(&bob.access), Method::POST, "/v1/friends/requests", Some(json!({"username": agent_username, "message": "hi"}))).await.0,
        404
    );

    // 禁普通 Bot 列表、令牌和删除，禁非本人访问私聊
    let (_, bots) = api_req(&base, Some(&alice.access), Method::GET, "/v1/bots", None).await;
    assert!(bots.as_array().unwrap().is_empty());
    assert_eq!(api_req(&base, Some(&alice.access), Method::POST, &format!("/v1/bots/{agent_id}/tokens"), Some(json!({"name": "bad"}))).await.0, 404);
    assert_eq!(api_req(&base, Some(&alice.access), Method::DELETE, &format!("/v1/bots/{agent_id}"), None).await.0, 404);
    assert_eq!(api_req(&base, Some(&bob.access), Method::GET, &format!("/v1/conversations/{dm_id}/messages"), None).await.0, 403);

    // 禁拉群（新建群 & 已有群拉人）、禁删好友、禁非本人另建 DM
    assert_eq!(
        api_req(&base, Some(&alice.access), Method::POST, "/v1/conversations/group", Some(json!({"name": "g", "member_ids": [bob.id, agent_id]}))).await.0,
        403
    );
    let group = mk_group(&base, &alice, std::slice::from_ref(&bob.id)).await;
    assert_eq!(
        api_req(&base, Some(&alice.access), Method::POST, &format!("/v1/conversations/{group}/members"), Some(json!({"user_ids": [agent_id]}))).await.0,
        403
    );
    assert_eq!(api_req(&base, Some(&alice.access), Method::DELETE, &format!("/v1/friends/{agent_id}"), None).await.0, 403);

    let mut tx = st.pool.begin().await.unwrap();
    let foreign_dm = chat_server::domain::ensure_dm(&mut tx, Uuid::parse_str(&bob.id).unwrap(), agent_uuid).await;
    assert!(foreign_dm.is_err(), "non-owner must not create DM with personal agent");
    tx.rollback().await.unwrap();

    // 旧普通 Bot 路径照常可用，且不写入 agent_inputs
    let (_, bot) = api_req(&base, Some(&alice.access), Method::POST, "/v1/bots", Some(json!({"username": format!("ob{}", uniq())}))).await;
    let bot_id = bot["id"].as_str().unwrap();
    let (_, tok_res) = api_req(&base, Some(&alice.access), Method::POST, &format!("/v1/bots/{bot_id}/tokens"), Some(json!({"name": "ci"}))).await;
    let bot_token = tok_res["tokens"][0]["token"].as_str().unwrap();
    assert_eq!(api_req(&base, Some(bot_token), Method::POST, "/v1/hooks", Some(json!({"content": "legacy bot ok"}))).await.0, 200);
    assert_eq!(api_req(&base, Some(&alice.access), Method::POST, &format!("/v1/conversations/{group}/members"), Some(json!({"user_ids": [bot_id]}))).await.0, 204);
    assert_eq!(count_inputs(&st.pool, Uuid::parse_str(&alice.id).unwrap(), None).await, 0);
}

/// 收到消息：文字/单图/语音引用/转发、幂等重发、确定队列序号、Agent 自身跳过、停用拒绝新批次且普通消息不回填。
#[tokio::test]
async fn personal_agent_message_inputs_retry_self_skip_disabled_and_forwards() {
    let (_guard, base, st) = spawn_named_state(&format!("chat_it_pa_msg_{}", uniq())).await;
    let alice = register(&base, &format!("pam_{}", uniq())).await;
    let bob = register(&base, &format!("pab_{}", uniq())).await;
    befriend(&base, &alice, &bob).await;
    let ab_dm = dm_conv(&base, &alice).await;

    let (code, pa) = put_pa(&base, &alice.access, json!({"enabled": true})).await;
    assert_eq!(code, 200);
    let dm_id = pa["dm_id"].as_str().unwrap().to_string();
    let dm_uuid = Uuid::parse_str(&dm_id).unwrap();
    let agent_uuid = Uuid::parse_str(pa["agent_user_id"].as_str().unwrap()).unwrap();
    let owner_uuid = Uuid::parse_str(&alice.id).unwrap();

    let mut ws = open_ws(&base, &alice).await;

    // 1) 普通消息 + client_msg_id 幂等重发
    let m1 = ws_send(&mut ws, &dm_id, json!({"client_msg_id": "pa-m1", "content": "查一下接口"})).await;
    let m1_dup = ws_send(&mut ws, &dm_id, json!({"client_msg_id": "pa-m1", "content": "查一下接口"})).await;
    assert_eq!(m1["id"], m1_dup["id"]);

    // 2) 单发图片与带引用的单发语音均登记待处理输入（模型判断留给 Go）
    let img_att = upload_img(&base, &dm_id, &alice.access, "shot.png").await;
    let m_img = ws_send(&mut ws, &dm_id, json!({"client_msg_id": "pa-img", "content": "", "attachment_id": img_att})).await;
    let voice_att = upload_voice(&base, &dm_id, &alice.access, "2400").await;
    let m_voice = ws_send(
        &mut ws,
        &dm_id,
        json!({"client_msg_id": "pa-voice", "content": "", "attachment_id": voice_att, "reply_to_id": m_img["id"]}),
    )
    .await;

    // 3) 转发（单条转发幂等重试 + merged + separate）
    let src1 = ws_send(&mut ws, &ab_dm, json!({"client_msg_id": "src-1", "content": "来自普通私聊1"})).await;
    let src2 = ws_send(&mut ws, &ab_dm, json!({"client_msg_id": "src-2", "content": "来自普通私聊2"})).await;
    let src_ids = [src1["id"].as_str().unwrap().to_string(), src2["id"].as_str().unwrap().to_string()];
    let fwd_op = Uuid::new_v4().to_string();
    for _ in 0..2 {
        assert_eq!(
            api_req(
                &base,
                Some(&alice.access),
                Method::POST,
                &format!("/v1/messages/{}/forward", src_ids[0]),
                Some(json!({"conversation_ids": [&dm_id], "client_op_id": &fwd_op})),
            )
            .await
            .0,
            200
        );
    }
    for mode in ["merged", "separate"] {
        let r = forward_batch::post_batch(&base, &alice, &ab_dm, &src_ids, std::slice::from_ref(&dm_id), mode, &Uuid::new_v4().to_string()).await;
        assert_eq!(r.status().as_u16(), 200);
    }

    // 4) Agent 自身回复必须跳过输入登记
    chat_server::domain::post_message(
        &st.pool,
        chat_server::domain::PostMessage::text(dm_uuid, agent_uuid, "收到，正在处理"),
    )
    .await
    .unwrap();

    // 校验队列确定顺序 seq = 1..=7 与 DM 消息顺序严格一致
    let rows: Vec<(i64, i64, String, String, Option<Uuid>, String)> = sqlx::query_as(
        "SELECT i.seq, m.seq, i.source_kind, i.source_key, i.message_id, i.status
           FROM agent_inputs i
           JOIN messages m ON m.id = i.message_id
          WHERE i.owner_id = $1
          ORDER BY i.seq ASC",
    )
    .bind(owner_uuid)
    .fetch_all(&st.pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 7, "{rows:?}");
    for (idx, (input_seq, msg_seq, kind, key, mid, status)) in rows.iter().enumerate() {
        assert_eq!(*input_seq, (idx + 1) as i64);
        assert_eq!(*msg_seq, (idx + 1) as i64);
        assert_eq!((kind.as_str(), status.as_str()), ("message", "pending"));
        assert_eq!(mid.map(|u| u.to_string()).as_deref(), Some(key.as_str()));
    }
    assert_eq!(rows[0].3, m1["id"].as_str().unwrap());
    assert_eq!(rows[1].3, m_img["id"].as_str().unwrap());
    assert_eq!(rows[2].3, m_voice["id"].as_str().unwrap());

    // 5) 停用后使用新登录设备的干净 WS 验证：
    //    - 普通消息正常落库且不登记输入；
    //    - 已发送消息按原 client_msg_id 重试仍幂等返回原消息；
    //    - 新组合批次消息直接拒绝（conflict），不无声丢弃；
    //    - 重新启用后不回填停用期间的历史消息。
    assert_eq!(put_pa(&base, &alice.access, json!({"enabled": false})).await.0, 200);
    let dev_off = login_device(&base, &alice.username, "secret123", "tablet").await;
    let mut ws_off = open_ws(&base, &dev_off).await;

    let while_off = ws_send(&mut ws_off, &dm_id, json!({"client_msg_id": "pa-off", "content": "停用期间的消息"})).await;
    assert_eq!(while_off["content"], "停用期间的消息");

    let replay_while_off = ws_send(&mut ws_off, &dm_id, json!({"client_msg_id": "pa-m1", "content": "查一下接口"})).await;
    assert_eq!(replay_while_off["id"], m1["id"]);

    let off_att = upload_img(&base, &dm_id, &dev_off.access, "off.png").await;
    let err_off_batch = ws_send_expect_err(
        &mut ws_off,
        &dm_id,
        batch_frame("pa-off-b0", "", Some(&off_att), None, "batch_while_off", 0, 2),
    )
    .await;
    assert_eq!(err_off_batch["code"], "conflict");

    assert_eq!(put_pa(&base, &alice.access, json!({"enabled": true})).await.0, 200);
    assert_eq!(
        count_inputs(&st.pool, owner_uuid, None).await,
        7,
        "disabled messages must not be enqueued or backfilled"
    );
    let off_batches: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM agent_input_batches WHERE owner_id = $1 AND batch_key = 'batch_while_off'",
    )
    .bind(owner_uuid)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(off_batches, 0);
}

/// 组合发送批次：乱序收齐、缺件重发、重复/冲突拦截、主人取消与取消重试、跨 DM 伪造拦截。
#[tokio::test]
async fn personal_agent_compose_batch_out_of_order_retry_cancel_and_anti_spoofing() {
    let (_guard, base, st) = spawn_named_state(&format!("chat_it_pa_batch_{}", uniq())).await;
    let alice = register(&base, &format!("pba_{}", uniq())).await;
    let bob = register(&base, &format!("pbb_{}", uniq())).await;
    befriend(&base, &alice, &bob).await;
    let ab_dm = dm_conv(&base, &alice).await;

    let dm_a = put_pa(&base, &alice.access, json!({"enabled": true})).await.1["dm_id"]
        .as_str()
        .unwrap()
        .to_string();
    let dm_b = put_pa(&base, &bob.access, json!({"enabled": true})).await.1["dm_id"]
        .as_str()
        .unwrap()
        .to_string();
    let alice_uuid = Uuid::parse_str(&alice.id).unwrap();

    let mut ws_a = open_ws(&base, &alice).await;

    // 乱序收齐：先发 index=2（带要求与引用），再发 index=0，缺 index=1 期间不建输入
    let anchor = ws_send(&mut ws_a, &dm_a, json!({"client_msg_id": "anchor", "content": "前置消息"})).await;
    let a0 = upload_img(&base, &dm_a, &alice.access, "0.png").await;
    let a1 = upload_img(&base, &dm_a, &alice.access, "1.png").await;
    let a2 = upload_img(&base, &dm_a, &alice.access, "2.png").await;
    let a_dup = upload_img(&base, &dm_a, &alice.access, "dup.png").await;
    let a_bad = upload_img(&base, &dm_a, &alice.access, "bad.png").await;

    let m2 = ws_send(&mut ws_a, &dm_a, batch_frame("b1-2", "按顺序看三张截图", Some(&a2), Some(&anchor["id"]), "batch_1", 2, 3)).await;
    let m0 = ws_send(&mut ws_a, &dm_a, batch_frame("b1-0", "", Some(&a0), None, "batch_1", 0, 3)).await;
    assert_eq!(count_inputs(&st.pool, alice_uuid, Some("batch")).await, 0);

    // 冲突校验：重复 index 与 count 冲突均拒绝
    assert_eq!(
        ws_send_expect_err(&mut ws_a, &dm_a, batch_frame("b1-0-dup", "", Some(&a_dup), None, "batch_1", 0, 3)).await["code"],
        "conflict"
    );
    assert_eq!(
        ws_send_expect_err(&mut ws_a, &dm_a, batch_frame("b1-cnt", "", Some(&a_bad), None, "batch_1", 1, 4)).await["code"],
        "conflict"
    );

    // 补发缺失项 index=1：收齐 0..3，仅生成 1 条 batch 输入（seq=2，message_id 指向逻辑末条 m2）
    let m1 = ws_send(&mut ws_a, &dm_a, batch_frame("b1-1", "", Some(&a1), None, "batch_1", 1, 3)).await;
    let (batch_row_id, input_msg_id, input_seq): (Uuid, Uuid, i64) = sqlx::query_as(
        "SELECT batch_id, message_id, seq FROM agent_inputs
          WHERE owner_id = $1 AND source_kind = 'batch' AND source_key = 'batch_1'",
    )
    .bind(alice_uuid)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(input_msg_id.to_string(), m2["id"].as_str().unwrap());
    assert_eq!(input_seq, 2);

    let ordered_msgs: Vec<Uuid> = sqlx::query_scalar(
        "SELECT message_id FROM agent_input_batch_items WHERE batch_id = $1 ORDER BY item_index ASC",
    )
    .bind(batch_row_id)
    .fetch_all(&st.pool)
    .await
    .unwrap();
    assert_eq!(
        ordered_msgs.iter().map(ToString::to_string).collect::<Vec<_>>(),
        vec![m0["id"].as_str().unwrap(), m1["id"].as_str().unwrap(), m2["id"].as_str().unwrap()]
    );

    // 已收齐项原 client_msg_id 重发幂等；已收齐批次取消返回 409
    let m2_retry = ws_send(&mut ws_a, &dm_a, batch_frame("b1-2", "按顺序看三张截图", Some(&a2), None, "batch_1", 2, 3)).await;
    assert_eq!(m2_retry["id"], m2["id"]);
    assert_eq!(cancel_pa_batch(&base, &alice.access, "batch_1").await.0, 409);

    // 缺件取消：仅主人可取消且支持重试，取消后拒绝继续补件
    let c0 = upload_img(&base, &dm_a, &alice.access, "c0.png").await;
    let c1 = upload_img(&base, &dm_a, &alice.access, "c1.png").await;
    ws_send(&mut ws_a, &dm_a, batch_frame("bc-0", "", Some(&c0), None, "batch_cancel", 0, 2)).await;
    assert_eq!(cancel_pa_batch(&base, &bob.access, "batch_cancel").await.0, 404);
    for _ in 0..2 {
        let (code, body) = cancel_pa_batch(&base, &alice.access, "batch_cancel").await;
        assert_eq!(code, 200, "{body}");
        assert_eq!((&body["status"], &body["received_count"], &body["item_count"]), (&json!("cancelled"), &json!(1), &json!(2)));
    }
    assert_eq!(
        ws_send_expect_err(&mut ws_a, &dm_a, batch_frame("bc-1", "", Some(&c1), None, "batch_cancel", 1, 2)).await["code"],
        "conflict"
    );

    // 边界校验（无附件、越界）与跨 DM 伪造拦截
    assert_eq!(
        ws_send_expect_err(&mut ws_a, &dm_a, batch_frame("no-att", "text only", None, None, "batch_no_att", 0, 2)).await["code"],
        "bad_message"
    );
    assert_eq!(
        ws_send_expect_err(&mut ws_a, &dm_a, batch_frame("bad-bounds", "", Some(&c1), None, "batch_bounds", 2, 2)).await["code"],
        "bad_message"
    );
    let other_att = upload_img(&base, &ab_dm, &alice.access, "x.png").await;
    assert_eq!(
        ws_send_expect_err(&mut ws_a, &ab_dm, batch_frame("cross-dm", "", Some(&other_att), None, "shared_key", 0, 2)).await["code"],
        "bad_message"
    );

    // Bob 在自己的 PA DM 使用同名 batch_key 互不干扰
    let mut ws_b = open_ws(&base, &bob).await;
    let b0 = upload_img(&base, &dm_b, &bob.access, "b0.png").await;
    let b1 = upload_img(&base, &dm_b, &bob.access, "b1.png").await;
    ws_send(&mut ws_b, &dm_b, batch_frame("bob-0", "", Some(&b0), None, "batch_1", 0, 2)).await;
    ws_send(&mut ws_b, &dm_b, batch_frame("bob-1", "bob batch", Some(&b1), None, "batch_1", 1, 2)).await;
    assert_eq!(count_inputs(&st.pool, Uuid::parse_str(&bob.id).unwrap(), Some("batch")).await, 1);
}

/// 整轮事务失败：agent_inputs 写入失败时，消息、seq、last_input_seq 与批次状态整事务回滚，恢复后同幂等键可重试。
#[tokio::test]
async fn personal_agent_transaction_failure_rolls_back_message_and_input() {
    let (_guard, base, st) = spawn_named_state(&format!("chat_it_pa_tx_{}", uniq())).await;
    let alice = register(&base, &format!("patx_{}", uniq())).await;
    let dm_id = put_pa(&base, &alice.access, json!({"enabled": true})).await.1["dm_id"]
        .as_str()
        .unwrap()
        .to_string();
    let dm_uuid = Uuid::parse_str(&dm_id).unwrap();
    let owner_uuid = Uuid::parse_str(&alice.id).unwrap();

    let mut ws = open_ws(&base, &alice).await;

    let fail_fn = "CREATE OR REPLACE FUNCTION fail_agent_inputs_insert() RETURNS trigger AS $$
                   BEGIN RAISE EXCEPTION 'simulated_input_failure'; END;
                   $$ LANGUAGE plpgsql";
    let add_trig = "CREATE TRIGGER trg_fail_agent_inputs
                    BEFORE INSERT ON agent_inputs
                    FOR EACH ROW EXECUTE FUNCTION fail_agent_inputs_insert()";
    let drop_trig = "DROP TRIGGER IF EXISTS trg_fail_agent_inputs ON agent_inputs";

    // 1) 普通消息整事务回滚
    sqlx::query(fail_fn).execute(&st.pool).await.unwrap();
    sqlx::query(add_trig).execute(&st.pool).await.unwrap();

    let err = ws_send_expect_err(&mut ws, &dm_id, json!({"client_msg_id": "tx-plain-1", "content": "should rollback"})).await;
    assert_eq!(err["code"], "internal");

    let state0: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT last_seq FROM conversations WHERE id = $1),
                (SELECT count(*) FROM messages WHERE conversation_id = $1),
                (SELECT last_input_seq FROM personal_agents WHERE owner_id = $2),
                (SELECT count(*) FROM agent_inputs WHERE owner_id = $2)",
    )
    .bind(dm_uuid)
    .bind(owner_uuid)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(state0, (0, 0, 0, 0));

    sqlx::query(drop_trig).execute(&st.pool).await.unwrap();
    let ok_msg = ws_send(&mut ws, &dm_id, json!({"client_msg_id": "tx-plain-1", "content": "should rollback"})).await;
    assert_eq!(ok_msg["seq"], 1);

    // 2) 组合批次末条触发输入落库失败：批次保持 collecting，恢复后重发末条收齐
    let a0 = upload_img(&base, &dm_id, &alice.access, "t0.png").await;
    let a1 = upload_img(&base, &dm_id, &alice.access, "t1.png").await;
    ws_send(&mut ws, &dm_id, batch_frame("tx-b-0", "", Some(&a0), None, "tx_batch", 0, 2)).await;

    sqlx::query(add_trig).execute(&st.pool).await.unwrap();
    let err_b = ws_send_expect_err(&mut ws, &dm_id, batch_frame("tx-b-1", "完成批次", Some(&a1), None, "tx_batch", 1, 2)).await;
    assert_eq!(err_b["code"], "internal");

    let mid_state: (String, i64, i64, i64) = sqlx::query_as(
        "SELECT b.status,
                (SELECT count(*) FROM agent_input_batch_items i WHERE i.batch_id = b.id),
                (SELECT last_seq FROM conversations WHERE id = $2),
                (SELECT last_input_seq FROM personal_agents WHERE owner_id = $1)
           FROM agent_input_batches b
          WHERE b.owner_id = $1 AND b.batch_key = 'tx_batch'",
    )
    .bind(owner_uuid)
    .bind(dm_uuid)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(mid_state, ("collecting".to_string(), 1, 2, 1));

    sqlx::query(drop_trig).execute(&st.pool).await.unwrap();
    let ok_b1 = ws_send(&mut ws, &dm_id, batch_frame("tx-b-1", "完成批次", Some(&a1), None, "tx_batch", 1, 2)).await;
    assert_eq!(ok_b1["seq"], 3);
    let done_state: (String, i64) = sqlx::query_as(
        "SELECT b.status, pa.last_input_seq
           FROM agent_input_batches b
           JOIN personal_agents pa ON pa.owner_id = b.owner_id
          WHERE b.owner_id = $1 AND b.batch_key = 'tx_batch'",
    )
    .bind(owner_uuid)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(done_state, ("completed".to_string(), 2));
}

/// 备份恢复兼容：v60 旧备份升级后可无损恢复（新表归空且可重新启用），含个人 Agent 与批次的全量往返恢复一致（兼容 62+）。
#[tokio::test]
async fn personal_agent_backup_restore_compat_and_roundtrip() {
    let mut v60 = sqlx::migrate!("./migrations");
    v60.migrations.to_mut().retain(|m| m.version <= 60);
    let (_guard, base, st, _files_dir) = spawn_backup_env_with_migrations("pa60", v60).await;
    let admin = register(&base, &format!("pa60adm_{}", uniq())).await;

    let v60_name = create_and_wait_backup(&base, &admin.access).await;
    let v60_bytes = download_backup(&base, &admin.access, &v60_name).await;
    let v60_entries = read_backup(&v60_bytes);
    let v60_manifest: Value = serde_json::from_slice(&v60_entries["manifest.json"]).unwrap();
    assert_eq!(v60_manifest["format"], 1);
    assert_eq!(v60_manifest["migration_version"], 60);
    let v60_tables: Vec<&str> = v60_manifest["tables"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for t in ["personal_agents", "agent_input_batches", "agent_input_batch_items", "agent_inputs"] {
        assert!(!v60_tables.contains(&t), "v60 manifest must not contain {t}");
        assert!(!v60_entries.contains_key(&format!("db/{t}.csv")));
    }

    // 升级到当前最新迁移（>=61）并创建个人 Agent、头像、待处理输入与未完成批次
    sqlx::migrate!("./migrations").run(&st.pool).await.unwrap();
    let (code, pa) = put_pa(
        &base,
        &admin.access,
        json!({"enabled": true, "display_name": "备份助手", "persona": "严谨"}),
    )
    .await;
    assert_eq!(code, 200, "{pa}");
    let dm_id = pa["dm_id"].as_str().unwrap().to_string();
    let agent_id = pa["agent_user_id"].as_str().unwrap().to_string();
    assert_eq!(put_pa_avatar(&base, &admin.access, png_bytes()).await.0, 200);

    let mut ws = open_ws(&base, &admin).await;
    ws_send(&mut ws, &dm_id, json!({"client_msg_id": "bk-1", "content": "persist input"})).await;
    let att0 = upload_img(&base, &dm_id, &admin.access, "bk0.png").await;
    ws_send(&mut ws, &dm_id, batch_frame("bk-b0", "", Some(&att0), None, "bk_batch", 0, 2)).await;

    // 写入 0068 实发指令与受控产物行，验证旧备份(v60)恢复归空 + 新备份完整往返。
    let (c, pair_bk) = api_req(
        &base,
        Some(&admin.access),
        Method::POST,
        "/v1/acp/hosts/pair-local",
        Some(json!({ "install_id": Uuid::new_v4(), "host_name": "BkHost" })),
    )
    .await;
    assert_eq!(c, 200, "{pair_bk}");
    let bk_host_id = Uuid::parse_str(pair_bk["host_id"].as_str().unwrap()).unwrap();
    let bk_task_id = Uuid::new_v4();
    let bk_op_id = Uuid::new_v4();
    let bk_att_id =
        Uuid::parse_str(&upload_img(&base, &dm_id, &admin.access, "bk_art.png").await).unwrap();
    let admin_uid = Uuid::parse_str(&admin.id).unwrap();
    let dm_uid = Uuid::parse_str(&dm_id).unwrap();
    let bk_delivered = "  keep\r\n[Chat Attachments]\n- bk_art.png  ";
    sqlx::query(
        "INSERT INTO agent_tasks (id, owner_id, dm_id, host_id, host_name, task_kind, executor, work_dir, title, status)
         VALUES ($1, $2, $3, $4, 'BkHost', 'harness', 'codex', '/work', 'bk task', 'completed')",
    )
    .bind(bk_task_id)
    .bind(admin_uid)
    .bind(dm_uid)
    .bind(bk_host_id)
    .execute(&st.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO agent_operations
             (id, task_id, owner_id, seq, kind, tool_name, status, instruction,
              delivered_instruction, delivered_attachments_json, request_hash)
         VALUES ($1, $2, $3, 1, 'create', 'harness_create', 'completed', 'bk', $4, '[{\"delivery\":\"cli_flag_image\"}]'::jsonb, $5)",
    )
    .bind(bk_op_id)
    .bind(bk_task_id)
    .bind(admin_uid)
    .bind(bk_delivered)
    .bind("c".repeat(64))
    .execute(&st.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO agent_artifacts
             (owner_id, dm_id, task_id, operation_id, attachment_id, source, source_path)
         VALUES ($1, $2, $3, $4, $5, 'on_demand', '/work/out.png')",
    )
    .bind(admin_uid)
    .bind(dm_uid)
    .bind(bk_task_id)
    .bind(bk_op_id)
    .bind(bk_att_id)
    .execute(&st.pool)
    .await
    .unwrap();

    let v61_name = create_and_wait_backup(&base, &admin.access).await;
    let v61_bytes = download_backup(&base, &admin.access, &v61_name).await;
    let v61_manifest: Value = serde_json::from_slice(&read_backup(&v61_bytes)["manifest.json"]).unwrap();
    assert_eq!(v61_manifest["format"], 1);
    assert!(v61_manifest["migration_version"].as_i64().unwrap() >= 68);

    // 1) 恢复 v60 旧备份：新增表（含 0068 agent_artifacts）全部归空，重登录后可正常重新启用
    let r60 = restore_upload(&base, &admin.access, v60_bytes, Some("RESTORE")).await;
    assert_eq!(r60.status().as_u16(), 200, "{}", r60.text().await.unwrap());
    let empty_counts: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM personal_agents),
                (SELECT count(*) FROM agent_input_batches),
                (SELECT count(*) FROM agent_input_batch_items),
                (SELECT count(*) FROM agent_inputs),
                (SELECT count(*) FROM agent_artifacts)",
    )
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(empty_counts, (0, 0, 0, 0, 0));

    let admin2 = login_again(&base, &admin.username).await;
    let (code, fresh) = put_pa(&base, &admin2.access, json!({"enabled": true})).await;
    assert_eq!(code, 200, "{fresh}");
    assert!(fresh["agent_user_id"].is_string());

    // 2) 恢复当前版本备份：身份、头像、设置、队列序列、待处理输入与未完成批次完整回滚且续写不撞 seq
    let r61 = restore_upload(&base, &admin2.access, v61_bytes, Some("RESTORE")).await;
    assert_eq!(r61.status().as_u16(), 200, "{}", r61.text().await.unwrap());
    let admin3 = login_again(&base, &admin.username).await;
    let (code, restored_pa) = get_pa(&base, &admin3.access).await;
    assert_eq!(code, 200, "{restored_pa}");
    assert_eq!(
        (&restored_pa["agent_user_id"], &restored_pa["dm_id"], &restored_pa["display_name"], &restored_pa["persona"], &restored_pa["has_avatar"]),
        (&json!(agent_id), &json!(dm_id), &json!("备份助手"), &json!("严谨"), &json!(true))
    );
    assert_avatar_png(&base, &agent_id, 1).await;

    let restored_counts: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM agent_inputs WHERE status = 'pending' AND seq = 1),
                (SELECT last_input_seq FROM personal_agents WHERE owner_id = $1),
                (SELECT count(*) FROM agent_input_batches WHERE batch_key = 'bk_batch' AND status = 'collecting'),
                (SELECT count(*) FROM agent_input_batch_items)",
    )
    .bind(Uuid::parse_str(&admin3.id).unwrap())
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(restored_counts, (1, 1, 1, 1));
    let (restored_delivered, restored_art_count): (Option<String>, i64) = sqlx::query_as(
        "SELECT (SELECT delivered_instruction FROM agent_operations WHERE id = $1),
                (SELECT count(*) FROM agent_artifacts WHERE task_id = $2 AND attachment_id = $3)",
    )
    .bind(bk_op_id)
    .bind(bk_task_id)
    .bind(bk_att_id)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(restored_delivered.as_deref(), Some(bk_delivered));
    assert_eq!(restored_art_count, 1);

    let mut ws3 = open_ws(&base, &admin3).await;
    ws_send(&mut ws3, &dm_id, json!({"client_msg_id": "bk-after-restore", "content": "after restore"})).await;
    let next_seq: i64 = sqlx::query_scalar(
        "SELECT max(seq) FROM agent_inputs WHERE owner_id = $1",
    )
    .bind(Uuid::parse_str(&admin3.id).unwrap())
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(next_seq, 2);
}

// ============================================================================
// T06: 服务端模型配置、加密与授权 + 独立内网工作接口集成测试
// ============================================================================

const TEST_MASTER_KEY_HEX: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
pub(super) const TEST_SERVICE_TOKEN: &str = "pa-internal-service-token-0123456789abcdef";

pub(super) async fn spawn_pa_internal(st: chat_server::state::SharedState, service_token: &str) -> String {
    st.personal_agent
        .set_master_key(Some(
            chat_server::personal_agent::MasterKey::parse(TEST_MASTER_KEY_HEX).unwrap(),
        ));
    st.personal_agent
        .set_service_token(Some(service_token.to_string()));
    let app = chat_server::personal_agent::build_internal_router(st);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    format!("http://{addr}")
}

pub(super) async fn internal_req(
    base: &str,
    service_token: Option<&str>,
    lease_token: Option<&str>,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let mut req = http().request(method, format!("{base}{path}"));
    if let Some(t) = service_token {
        req = req.header("authorization", authz(t));
    }
    if let Some(lt) = lease_token {
        req = req.header(chat_server::personal_agent::LEASE_TOKEN_HEADER, lt);
    }
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

pub(super) async fn create_provider_and_model(
    base: &str,
    admin_token: &str,
    name: &str,
    protocol: &str,
    base_url: &str,
    api_key: &str,
    model_id: &str,
    model_kind: &str,
    context_limit: i32,
) -> (String, String) {
    let (code, prov) = api_req(
        base,
        Some(admin_token),
        Method::POST,
        "/v1/admin/personal-agent/providers",
        Some(json!({
            "name": name,
            "protocol": protocol,
            "base_url": base_url,
            "api_key": api_key,
        })),
    )
    .await;
    assert_eq!(code, 201, "{prov}");
    let pid = prov["id"].as_str().unwrap().to_string();
    let (code, model) = api_req(
        base,
        Some(admin_token),
        Method::POST,
        "/v1/admin/personal-agent/models",
        Some(json!({
            "provider_id": &pid,
            "model_id": model_id,
            "display_name": format!("{name}-{model_id}"),
            "model_kind": model_kind,
            "protocol": protocol,
            "capabilities": {
                "vision": model_kind == "llm",
                "tools": model_kind == "llm",
                "streaming": model_kind == "llm",
                "thinking": protocol == "openai_responses" || protocol == "gemini",
                "audio_input": model_kind == "stt",
            },
            "context_limit": context_limit,
            "max_output_tokens": if model_kind == "llm" { 8192 } else { 0 },
        })),
    )
    .await;
    assert_eq!(code, 201, "{model}");
    (pid, model["id"].as_str().unwrap().to_string())
}

pub(super) async fn grant_models(base: &str, admin_token: &str, user_id: &str, model_ids: &[&str]) {
    let (code, body) = api_req(
        base,
        Some(admin_token),
        Method::PUT,
        &format!("/v1/admin/personal-agent/users/{user_id}/models"),
        Some(json!({ "model_ids": model_ids })),
    )
    .await;
    assert_eq!(code, 200, "{body}");
}

/// T06a：鉴权/角色、未配置主密钥安全拒绝、AEAD 密文落库与空更新沿用、重启解密、摘要跟随/自选切换与撤权/停用拒绝。
#[tokio::test]
async fn personal_agent_models_authz_encryption_restart_follow_switch_and_revoke() {
    let (_guard, base, st) = spawn_named_state(&format!("chat_it_pa_m_{}", uniq())).await;
    // 确保初始处于未配置主密钥状态，验证旧 Chat 与无密钥路径正常，需密钥新增安全拒绝。
    st.personal_agent.set_master_key(None);

    let admin = register(&base, &format!("pamadm_{}", uniq())).await;
    let alice = register(&base, &format!("pamal_{}", uniq())).await;
    let bob = register(&base, &format!("pambo_{}", uniq())).await;

    // 鉴权与管理员角色校验
    assert_eq!(
        api_req(&base, None, Method::GET, "/v1/admin/personal-agent/providers", None)
            .await
            .0,
        401
    );
    assert_eq!(
        api_req(
            &base,
            Some(&alice.access),
            Method::GET,
            "/v1/admin/personal-agent/providers",
            None
        )
        .await
        .0,
        403
    );

    // 未配置 AGENT_MASTER_KEY 时拒绝携带密钥的新增，且不写库；无密钥本地供应商仍可创建。
    let (code, err) = api_req(
        &base,
        Some(&admin.access),
        Method::POST,
        "/v1/admin/personal-agent/providers",
        Some(json!({
            "name": "OpenAI",
            "protocol": "openai_chat",
            "base_url": "https://api.openai.com/v1",
            "api_key": "sk-must-reject",
        })),
    )
    .await;
    assert_eq!(code, 503, "{err}");
    assert_eq!(err["code"], "master_key_unconfigured");

    let (code, local_p) = api_req(
        &base,
        Some(&admin.access),
        Method::POST,
        "/v1/admin/personal-agent/providers",
        Some(json!({
            "name": "LocalOllama",
            "protocol": "openai_chat",
            "base_url": "http://127.0.0.1:11434/v1",
        })),
    )
    .await;
    assert_eq!(code, 201, "{local_p}");
    assert_eq!(local_p["has_api_key"], false);

    // 配置主密钥后创建四类协议供应商（chat / responses / gemini / 独立 stt）
    st.personal_agent.set_master_key(Some(
        chat_server::personal_agent::MasterKey::parse(TEST_MASTER_KEY_HEX).unwrap(),
    ));
    let (p_chat, m_chat) = create_provider_and_model(
        &base,
        &admin.access,
        "OAI-Chat",
        "openai_chat",
        "https://chat.example.com/v1",
        "sk-secret-chat-111",
        "gpt-4o",
        "llm",
        128_000,
    )
    .await;
    let (p_resp, m_resp) = create_provider_and_model(
        &base,
        &admin.access,
        "OAI-Resp",
        "openai_responses",
        "https://resp.example.com/v1",
        "sk-secret-chat-111",
        "gpt-5",
        "llm",
        200_000,
    )
    .await;
    let (_p_gem, m_gem) = create_provider_and_model(
        &base,
        &admin.access,
        "Gemini",
        "gemini",
        "",
        "AIza-secret-gem-222",
        "gemini-2.5-flash",
        "llm",
        1_000_000,
    )
    .await;
    let (_p_stt, m_stt) = create_provider_and_model(
        &base,
        &admin.access,
        "Whisper-STT",
        "openai_stt",
        "https://stt.example.com/v1",
        "sk-secret-stt-333",
        "whisper-1",
        "stt",
        0,
    )
    .await;

    // 管理员查询绝不回显明文或密文，只返回 has_api_key
    let (code, plist) = api_req(
        &base,
        Some(&admin.access),
        Method::GET,
        "/v1/admin/personal-agent/providers",
        None,
    )
    .await;
    assert_eq!(code, 200);
    let plist_text = plist.to_string();
    assert!(!plist_text.contains("sk-secret-chat-111"));
    assert!(!plist_text.contains("AIza-secret-gem-222"));
    assert!(!plist_text.contains("v1:"));

    // 核对库内密文格式、非明文与随机 nonce（两家同密钥密文不同），以及空更新沿用旧密文
    let (ct_chat, ct_resp): (String, String) = sqlx::query_as(
        "SELECT (SELECT api_key_encrypted FROM agent_providers WHERE id = $1),
                (SELECT api_key_encrypted FROM agent_providers WHERE id = $2)",
    )
    .bind(Uuid::parse_str(&p_chat).unwrap())
    .bind(Uuid::parse_str(&p_resp).unwrap())
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert!(ct_chat.starts_with("v1:") && !ct_chat.contains("sk-secret-chat-111"));
    assert_ne!(ct_chat, ct_resp, "same plaintext must produce distinct random nonces");

    let (code, updated_p) = api_req(
        &base,
        Some(&admin.access),
        Method::PUT,
        &format!("/v1/admin/personal-agent/providers/{p_chat}"),
        Some(json!({ "name": "OAI-Chat-Renamed", "api_key": "" })),
    )
    .await;
    assert_eq!(code, 200, "{updated_p}");
    assert_eq!(updated_p["has_api_key"], true);
    let ct_after_empty: String =
        sqlx::query_scalar("SELECT api_key_encrypted FROM agent_providers WHERE id = $1")
            .bind(Uuid::parse_str(&p_chat).unwrap())
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert_eq!(ct_after_empty, ct_chat, "empty api_key update must keep old ciphertext");

    // 授权给 Alice（不授给 Bob），验证普通用户列表不含 base_url / has_api_key / api_key
    grant_models(&base, &admin.access, &alice.id, &[&m_chat, &m_resp, &m_gem, &m_stt]).await;
    let (code, alice_models) =
        api_req(&base, Some(&alice.access), Method::GET, "/v1/personal-agent/models", None).await;
    assert_eq!(code, 200);
    assert_eq!(alice_models.as_array().unwrap().len(), 4);
    let am_text = alice_models.to_string();
    assert!(!am_text.contains("base_url") && !am_text.contains("has_api_key") && !am_text.contains("sk-secret"));
    let (_, bob_models) =
        api_req(&base, Some(&bob.access), Method::GET, "/v1/personal-agent/models", None).await;
    assert!(bob_models.as_array().unwrap().is_empty());

    // 归属与类型校验
    assert_eq!(put_pa(&base, &bob.access, json!({"enabled": true})).await.0, 200);
    let (code, err) = put_pa(&base, &bob.access, json!({"primary_model_id": &m_chat})).await;
    assert_eq!(code, 403, "{err}");
    assert_eq!(err["code"], "model_not_authorized");

    let (code, err) = put_pa(
        &base,
        &alice.access,
        json!({"enabled": true, "primary_model_id": &m_stt}),
    )
    .await;
    assert_eq!(code, 400, "{err}");
    assert_eq!(err["code"], "model_kind_mismatch");

    // 主模型选择、摘要默认跟随、主模型切换跟随、自选摘要、恢复跟随与留空
    let (code, pa1) = put_pa(
        &base,
        &alice.access,
        json!({"enabled": true, "primary_model_id": &m_chat, "stt_model_id": &m_stt}),
    )
    .await;
    assert_eq!(code, 200, "{pa1}");
    assert_eq!(
        (&pa1["primary_model_id"], &pa1["summary_model_id"], &pa1["summary_follows_primary"], &pa1["effective_summary_model_id"], &pa1["stt_model_id"]),
        (&json!(m_chat), &Value::Null, &json!(true), &json!(m_chat), &json!(m_stt))
    );

    let (code, pa2) = put_pa(&base, &alice.access, json!({"primary_model_id": &m_resp})).await;
    assert_eq!(code, 200);
    assert_eq!((&pa2["summary_follows_primary"], &pa2["effective_summary_model_id"]), (&json!(true), &json!(m_resp)));

    let (code, pa3) = put_pa(&base, &alice.access, json!({"summary_model_id": &m_gem})).await;
    assert_eq!(code, 200);
    assert_eq!((&pa3["summary_follows_primary"], &pa3["summary_model_id"], &pa3["effective_summary_model_id"]), (&json!(false), &json!(m_gem), &json!(m_gem)));

    // 模拟服务端重启：构造全新 AppState + 同一主密钥，服务端解析解密正常
    let pool2 = PgPoolOptions::new().connect(&st.cfg.database_url).await.unwrap();
    let restarted = AppState::new(pool2.clone(), st.cfg.clone());
    restarted.personal_agent.set_master_key(Some(
        chat_server::personal_agent::MasterKey::parse(TEST_MASTER_KEY_HEX).unwrap(),
    ));
    let alice_uuid = Uuid::parse_str(&alice.id).unwrap();
    let resolved = chat_server::personal_agent::resolve_owner_models(&restarted, alice_uuid)
        .await
        .unwrap();
    assert_eq!(resolved.primary.as_ref().unwrap().api_key, "sk-secret-chat-111");
    assert_eq!(resolved.primary.as_ref().unwrap().protocol, "openai_responses");
    assert_eq!(resolved.summary.as_ref().unwrap().api_key, "AIza-secret-gem-222");
    assert!(!resolved.summary_follows_primary);
    assert_eq!(resolved.stt.as_ref().unwrap().as_ref().unwrap().api_key, "sk-secret-stt-333");
    pool2.close().await;

    // 停用模型/供应商 + 撤销授权：切换与服务端解析均明确拒绝，不解密
    assert_eq!(
        api_req(
            &base,
            Some(&admin.access),
            Method::PUT,
            &format!("/v1/admin/personal-agent/models/{m_chat}"),
            Some(json!({"enabled": false})),
        )
        .await
        .0,
        200
    );
    let (code, err) = put_pa(&base, &alice.access, json!({"primary_model_id": &m_chat})).await;
    assert_eq!(code, 409, "{err}");
    assert_eq!(err["code"], "model_disabled");

    assert_eq!(
        api_req(
            &base,
            Some(&admin.access),
            Method::DELETE,
            &format!("/v1/admin/personal-agent/users/{}/models/{m_resp}", alice.id),
            None,
        )
        .await
        .0,
        204
    );
    let resolved_after_revoke = chat_server::personal_agent::resolve_owner_models(&st, alice_uuid)
        .await
        .unwrap();
    assert_eq!(
        resolved_after_revoke.primary.unwrap_err(),
        chat_server::personal_agent::ModelResolveError::NotAuthorized
    );
    let (code, cleared) = put_pa(
        &base,
        &alice.access,
        json!({"primary_model_id": null, "summary_model_id": null, "stt_model_id": null}),
    )
    .await;
    assert_eq!(code, 200, "{cleared}");
    assert!(cleared["primary_model_id"].is_null() && cleared["summary_follows_primary"] == true && cleared["stt_model_id"].is_null());
}

/// T06b 核心闭环：真实内网 listener 鉴权与隔离、跨主人并行与同主人串行、语音转写与附件按需读取、
/// 跨账号与撤回防泄漏、SDK 带类型增量历史/检查点/用量、短回复广播、空回复只记上下文与重复 finish 幂等。
#[tokio::test]
async fn personal_agent_internal_claim_context_media_transcript_finish_and_idempotency() {
    let (_guard, base, st) = spawn_named_state(&format!("chat_it_pa_w1_{}", uniq())).await;
    let internal = spawn_pa_internal(st.clone(), TEST_SERVICE_TOKEN).await;

    let admin = register(&base, &format!("pw1adm_{}", uniq())).await;
    let alice = register(&base, &format!("pw1a_{}", uniq())).await;
    let bob = register(&base, &format!("pw1b_{}", uniq())).await;
    let dave = register(&base, &format!("pw1d_{}", uniq())).await;
    befriend(&base, &bob, &dave).await;
    let bd_dm = dm_conv(&base, &bob).await;

    // 公开 /v1 路由不挂内部接口；内网 listener 独立强凭据认证且不挂 /v1
    assert_eq!(api_req(&base, Some(TEST_SERVICE_TOKEN), Method::POST, "/v1/internal/agent/claim", Some(json!({}))).await.0, 404);
    assert_eq!(api_req(&base, Some(TEST_SERVICE_TOKEN), Method::POST, "/internal/agent/claim", Some(json!({}))).await.0, 404);
    assert_eq!(internal_req(&internal, None, None, Method::POST, "/internal/agent/claim", Some(json!({}))).await.0, 401);
    assert_eq!(internal_req(&internal, Some("wrong-service-token-000000000000000000"), None, Method::POST, "/internal/agent/claim", Some(json!({}))).await.0, 401);
    assert_eq!(internal_req(&internal, Some(TEST_SERVICE_TOKEN), None, Method::GET, "/v1/users/me", None).await.0, 404);

    // 准备模型并授权给 Alice 与 Bob
    let (_p_llm, m_llm) = create_provider_and_model(
        &base, &admin.access, "MainOAI", "openai_chat", "https://llm.example.com/v1",
        "sk-main-secret", "gpt-4o", "llm", 128_000,
    ).await;
    let (_p_stt, m_stt) = create_provider_and_model(
        &base, &admin.access, "MainSTT", "openai_stt", "https://stt.example.com/v1",
        "sk-stt-secret", "whisper-1", "stt", 0,
    ).await;
    grant_models(&base, &admin.access, &alice.id, &[&m_llm, &m_stt]).await;
    grant_models(&base, &admin.access, &bob.id, &[&m_llm]).await;

    let dm_a = put_pa(
        &base,
        &alice.access,
        json!({"enabled": true, "persona": "先给结论", "primary_model_id": &m_llm, "stt_model_id": &m_stt}),
    )
    .await
    .1["dm_id"]
        .as_str()
        .unwrap()
        .to_string();
    let dm_b = put_pa(
        &base,
        &bob.access,
        json!({"enabled": true, "primary_model_id": &m_llm}),
    )
    .await
    .1["dm_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Bob 与 Dave 的私密消息和附件（用于跨账号防泄漏断言）
    let mut ws_b = open_ws(&base, &bob).await;
    let bd_att = upload_img(&base, &bd_dm, &bob.access, "secret_bob.png").await;
    let bd_msg = ws_send(
        &mut ws_b,
        &bd_dm,
        json!({"client_msg_id": "bd-sec", "content": "TOP_SECRET_BOB_KEYWORD", "attachment_id": &bd_att}),
    )
    .await;
    let bd_msg_id = bd_msg["id"].as_str().unwrap().to_string();

    // Alice 发第 1 条语音（seq=1），再发一条稍后被撤回的消息（seq=2），再发 2 图组合批次引用第 1 条（seq=3）；Bob 也发 1 条。
    let mut ws_a = open_ws(&base, &alice).await;
    let voice_att = upload_voice(&base, &dm_a, &alice.access, "2400").await;
    let m_voice = ws_send(
        &mut ws_a,
        &dm_a,
        json!({"client_msg_id": "a-voice", "content": "", "attachment_id": &voice_att}),
    )
    .await;
    let voice_msg_id = m_voice["id"].as_str().unwrap().to_string();

    let rec_att = upload_img(&base, &dm_a, &alice.access, "to_recall.png").await;
    let m_recalled = ws_send(
        &mut ws_a,
        &dm_a,
        json!({"client_msg_id": "a-rec", "content": "待撤回内容", "attachment_id": &rec_att}),
    )
    .await;
    let recalled_msg_id = m_recalled["id"].as_str().unwrap().to_string();
    assert_eq!(
        api_req(&base, Some(&alice.access), Method::POST, &format!("/v1/messages/{recalled_msg_id}/recall"), None).await.0,
        200
    );

    let b0_att = upload_img(&base, &dm_a, &alice.access, "b0.png").await;
    let b1_att = upload_img(&base, &dm_a, &alice.access, "b1.png").await;
    let _mb0 = ws_send(&mut ws_a, &dm_a, batch_frame("ab-0", "", Some(&b0_att), None, "abatch1", 0, 2)).await;
    let mb1 = ws_send(&mut ws_a, &dm_a, batch_frame("ab-1", "结合这两张图看下", Some(&b1_att), Some(&m_voice["id"]), "abatch1", 1, 2)).await;
    let _bob_m1 = ws_send(&mut ws_b, &dm_b, json!({"client_msg_id": "b-1", "content": "bob hello"})).await;

    // 领取 Alice seq=1（同时可并行领取 Bob seq=1；但 Alice 无法同时领第 2 轮）
    let (code, claim_a1) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), None, Method::POST, "/internal/agent/claim",
        Some(json!({"worker_id": "w1", "owner_id": &alice.id})),
    ).await;
    assert_eq!(code, 200, "{claim_a1}");
    assert_eq!(claim_a1["claimed"], true);
    let job_a1 = &claim_a1["job"];
    let input_a1 = job_a1["lease"]["input_id"].as_str().unwrap().to_string();
    let lease_a1 = job_a1["lease"]["token"].as_str().unwrap().to_string();
    assert_eq!(job_a1["input"]["seq"], 1);
    assert_eq!(job_a1["agent"]["persona"], "先给结论");
    assert_eq!(job_a1["models"]["primary"]["api_key"], "sk-main-secret");
    assert_eq!(job_a1["models"]["summary_follows_primary"], true);
    assert_eq!(job_a1["models"]["stt"]["api_key"], "sk-stt-secret");

    // 同一主人并发再领必须返回 claimed=false；跨主人（Bob）可同时并行领取
    let (_, dup_a) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), None, Method::POST, "/internal/agent/claim",
        Some(json!({"worker_id": "w2", "owner_id": &alice.id})),
    ).await;
    assert_eq!(dup_a["claimed"], false);
    let (code, claim_b1) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), None, Method::POST, "/internal/agent/claim",
        Some(json!({"worker_id": "w2", "owner_id": &bob.id})),
    ).await;
    assert_eq!(code, 200);
    assert_eq!(claim_b1["claimed"], true);
    assert_eq!(claim_b1["job"]["lease"]["owner_id"], bob.id);

    // renew 续租成功
    let (code, renewed) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(&lease_a1), Method::POST,
        &format!("/internal/agent/inputs/{input_a1}/renew"), Some(json!({"lease_ttl_secs": 120})),
    ).await;
    assert_eq!(code, 200, "{renewed}");
    assert_eq!(renewed["attempt"], 1);

    // 语音转写以原消息 ID 持久保存，并可随消息回读
    let (code, tr) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(&lease_a1), Method::PUT,
        &format!("/internal/agent/inputs/{input_a1}/messages/{voice_msg_id}/transcript"),
        Some(json!({"transcript": "帮我看看登录页截图", "language": "zh", "model_id": &m_stt, "provider_model": "whisper-1"})),
    ).await;
    assert_eq!(code, 200, "{tr}");
    let (code, vmsg) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(&lease_a1), Method::GET,
        &format!("/internal/agent/inputs/{input_a1}/messages/{voice_msg_id}"), None,
    ).await;
    assert_eq!(code, 200, "{vmsg}");
    assert_eq!(vmsg["transcript"], "帮我看看登录页截图");

    // 附件按需授权读取：本人语音可读，撤回件 404，他人附件/原消息/搜索均隔离不可见
    let dl_ok = http()
        .get(format!("{internal}/internal/agent/inputs/{input_a1}/attachments/{voice_att}"))
        .header("authorization", authz(TEST_SERVICE_TOKEN))
        .header(chat_server::personal_agent::LEASE_TOKEN_HEADER, &lease_a1)
        .send().await.unwrap();
    assert_eq!(dl_ok.status().as_u16(), 200);
    assert_eq!(dl_ok.bytes().await.unwrap().as_ref(), b"webm-voice-data");

    let dl_recalled = http()
        .get(format!("{internal}/internal/agent/inputs/{input_a1}/attachments/{rec_att}"))
        .header("authorization", authz(TEST_SERVICE_TOKEN))
        .header(chat_server::personal_agent::LEASE_TOKEN_HEADER, &lease_a1)
        .send().await.unwrap();
    assert_eq!(dl_recalled.status().as_u16(), 404);
    let (_, rec_view) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(&lease_a1), Method::GET,
        &format!("/internal/agent/inputs/{input_a1}/messages/{recalled_msg_id}"), None,
    ).await;
    assert_eq!(rec_view["recalled"], true);
    assert!(rec_view["attachment"].is_null());

    let dl_bob = http()
        .get(format!("{internal}/internal/agent/inputs/{input_a1}/attachments/{bd_att}"))
        .header("authorization", authz(TEST_SERVICE_TOKEN))
        .header(chat_server::personal_agent::LEASE_TOKEN_HEADER, &lease_a1)
        .send().await.unwrap();
    assert_eq!(dl_bob.status().as_u16(), 404);
    assert_eq!(
        internal_req(
            &internal, Some(TEST_SERVICE_TOKEN), Some(&lease_a1), Method::GET,
            &format!("/internal/agent/inputs/{input_a1}/messages/{bd_msg_id}"), None,
        ).await.0,
        404
    );
    let (_, search_bob) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(&lease_a1), Method::GET,
        &format!("/internal/agent/inputs/{input_a1}/messages/search?q=TOP_SECRET_BOB_KEYWORD"), None,
    ).await;
    assert!(search_bob["messages"].as_array().unwrap().is_empty());

    // finish（带 SDK 带类型 JSON + 用量 + 短回复）→ 写消息并 WS 广播；重复 finish 幂等且不发重消息
    let finish_body = json!({
        "base_history_version": 0,
        "history_append": [
            {"seq": 1, "message": {"role": "user", "parts": [{"type": "text", "text": "帮我看看登录页截图"}]}},
            {"seq": 2, "message": {"role": "assistant", "parts": [
                {"type": "thinking", "text": "check layout", "thought_signature": "sig-alpha"},
                {"type": "tool_call", "id": "call_1", "name": "inspect", "arguments": "{\"k\":1}", "thought_signature": "sig-tc"},
                {"type": "tool_result", "tool_call_id": "call_1", "name": "inspect", "content": "ok"},
                {"type": "text", "text": "已收到你的语音需求"}
            ]}}
        ],
        "usage": [{"source": "agent", "model_id": &m_llm, "provider_model": "gpt-4o", "step": 1, "input_tokens": 120, "output_tokens": 40, "cached_tokens": 20, "total_tokens": 160}],
        "reply": {"content": "已收到你的语音需求", "reply_to_id": &voice_msg_id}
    });
    let (code, fin1) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(&lease_a1), Method::POST,
        &format!("/internal/agent/inputs/{input_a1}/finish"), Some(finish_body.clone()),
    ).await;
    assert_eq!(code, 200, "{fin1}");
    assert_eq!((&fin1["status"], &fin1["history_version"], &fin1["last_history_seq"]), (&json!("done"), &json!(1), &json!(2)));
    let reply_id = fin1["reply_message_id"].as_str().unwrap().to_string();

    // 验证 WS 收到广播回复
    let ws_reply = next_of(&mut ws_a, "message").await;
    assert_eq!(ws_reply["message"]["id"], reply_id);
    assert_eq!(ws_reply["message"]["content"], "已收到你的语音需求");

    // 模拟响应丢失后重试 finish & 按 input_id 查询：返回同一结果，不产生重复回复/历史/用量
    let (code, fin1_dup) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(&lease_a1), Method::POST,
        &format!("/internal/agent/inputs/{input_a1}/finish"), Some(finish_body),
    ).await;
    assert_eq!(code, 200, "{fin1_dup}");
    assert_eq!(fin1_dup, fin1);
    let (code, queried) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), None, Method::GET,
        &format!("/internal/agent/inputs/{input_a1}"), None,
    ).await;
    assert_eq!(code, 200, "{queried}");
    assert_eq!(queried["status"], "done");
    assert_eq!(queried["reply_message_id"], reply_id);

    // 跳过已撤回消息（seq=2）用空回复完成，再领组合批次（seq=3）验证批次消息、引用快照、context、版本冲突、序号连续性与空回复检查点
    let (_, claim_a2) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), None, Method::POST, "/internal/agent/claim",
        Some(json!({"owner_id": &alice.id})),
    ).await;
    let id_a2 = claim_a2["job"]["lease"]["input_id"].as_str().unwrap().to_string();
    let tok_a2 = claim_a2["job"]["lease"]["token"].as_str().unwrap().to_string();
    assert_eq!(claim_a2["job"]["input"]["seq"], 2);
    assert_eq!(claim_a2["job"]["input"]["messages"][0]["recalled"], true);
    assert_eq!(
        internal_req(
            &internal, Some(TEST_SERVICE_TOKEN), Some(&tok_a2), Method::POST,
            &format!("/internal/agent/inputs/{id_a2}/finish"),
            Some(json!({"base_history_version": 1, "history_append": [], "reply": null})),
        ).await.0,
        200
    );

    let (code, claim_a3) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), None, Method::POST, "/internal/agent/claim",
        Some(json!({"owner_id": &alice.id})),
    ).await;
    assert_eq!(code, 200, "{claim_a3}");
    let job_a3 = &claim_a3["job"];
    let id_a3 = job_a3["lease"]["input_id"].as_str().unwrap().to_string();
    let tok_a3 = job_a3["lease"]["token"].as_str().unwrap().to_string();
    assert_eq!(job_a3["input"]["seq"], 3);
    assert_eq!(job_a3["input"]["source_kind"], "batch");
    let batch_msgs = job_a3["input"]["messages"].as_array().unwrap();
    assert_eq!(batch_msgs.len(), 2);
    assert_eq!(batch_msgs[1]["id"], mb1["id"]);
    assert_eq!(batch_msgs[1]["reply_to_preview"]["message_id"], voice_msg_id);

    // 读取 context：完整保留 SDK typed JSON（含 thought_signature 与 tool_call/tool_result）
    let (code, ctx) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(&tok_a3), Method::GET,
        &format!("/internal/agent/inputs/{id_a3}/context"), None,
    ).await;
    assert_eq!(code, 200, "{ctx}");
    assert_eq!(ctx["history_version"], 2);
    assert_eq!(ctx["records"][1]["message"]["parts"][0]["thought_signature"], "sig-alpha");
    assert_eq!(ctx["records"][1]["message"]["parts"][1]["type"], "tool_call");

    // 错误历史版本 / 不连续序号必须拒绝
    let (code, ver_err) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(&tok_a3), Method::POST,
        &format!("/internal/agent/inputs/{id_a3}/finish"),
        Some(json!({"base_history_version": 0, "history_append": []})),
    ).await;
    assert_eq!(code, 409, "{ver_err}");
    assert_eq!(ver_err["code"], "history_version_conflict");

    let (code, seq_err) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(&tok_a3), Method::POST,
        &format!("/internal/agent/inputs/{id_a3}/finish"),
        Some(json!({
            "base_history_version": 2,
            "history_append": [{"seq": 99, "message": {"role": "user", "parts": [{"type": "text", "text": "gap"}]}}]
        })),
    ).await;
    assert_eq!(code, 400, "{seq_err}");
    assert_eq!(seq_err["code"], "non_contiguous_history_seq");

    // 正常空回复 + 检查点提交：仅记上下文，不新增 DM 消息
    let before_count = conv_messages(&base, &alice, &dm_a).await.len();
    let (code, fin_a3) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(&tok_a3), Method::POST,
        &format!("/internal/agent/inputs/{id_a3}/finish"),
        Some(json!({
            "base_history_version": 2,
            "history_append": [
                {"seq": 3, "message": {"role": "user", "parts": [{"type": "text", "text": "结合这两张图看下"}]}},
                {"seq": 4, "message": {"role": "assistant", "parts": [{"type": "text", "text": "已记录上下文"}]}}
            ],
            "checkpoint": {
                "compacted_through_seq": 3,
                "prefix": [{"role": "user", "parts": [{"type": "text", "text": "摘要前缀"}]}]
            },
            "reply": null
        })),
    ).await;
    assert_eq!(code, 200, "{fin_a3}");
    assert_eq!((&fin_a3["history_version"], &fin_a3["last_history_seq"], &fin_a3["compacted_through_seq"]), (&json!(3), &json!(4), &json!(3)));
    assert!(fin_a3["reply_message_id"].is_null());
    assert_eq!(conv_messages(&base, &alice, &dm_a).await.len(), before_count);

    // 再发一条触发 from_checkpoint=true 读取，只返回 seq > 3 的增量与检查点
    ws_send(&mut ws_a, &dm_a, json!({"client_msg_id": "a-cp-check", "content": "继续"})).await;
    let (_, claim_a4) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), None, Method::POST, "/internal/agent/claim",
        Some(json!({"owner_id": &alice.id})),
    ).await;
    let id_a4 = claim_a4["job"]["lease"]["input_id"].as_str().unwrap().to_string();
    let tok_a4 = claim_a4["job"]["lease"]["token"].as_str().unwrap().to_string();
    let (_, ctx_cp) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(&tok_a4), Method::GET,
        &format!("/internal/agent/inputs/{id_a4}/context?from_checkpoint=true"), None,
    ).await;
    assert_eq!(ctx_cp["compacted_through_seq"], 3);
    assert_eq!(ctx_cp["checkpoint"]["prefix"][0]["parts"][0]["text"], "摘要前缀");
    let cp_records = ctx_cp["records"].as_array().unwrap();
    assert_eq!(cp_records.len(), 1);
    assert_eq!(cp_records[0]["seq"], 4);

    // 确认用量与历史数量未因重试重复写入
    let (hist_cnt, usage_cnt): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM agent_history WHERE owner_id = $1),
                (SELECT count(*) FROM agent_usage_records WHERE owner_id = $1)",
    )
    .bind(Uuid::parse_str(&alice.id).unwrap())
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!((hist_cnt, usage_cnt), (4, 1));
}

/// T06b 故障与边界：未配置模型可见提示防毒消息、同用户过期抢占拒旧持有者、重启 instance 失效、
/// fail 后切换模型重试且防跨账号重试、关闭个人 Agent 后绝不发回复。
#[tokio::test]
async fn personal_agent_internal_takeover_fail_retry_disable_and_unconfigured_guard() {
    let (_guard, base, st) = spawn_named_state(&format!("chat_it_pa_w2_{}", uniq())).await;
    let internal = spawn_pa_internal(st.clone(), TEST_SERVICE_TOKEN).await;

    let admin = register(&base, &format!("pw2adm_{}", uniq())).await;
    let alice = register(&base, &format!("pw2a_{}", uniq())).await;
    let eve = register(&base, &format!("pw2e_{}", uniq())).await;

    let (_p1, m1) = create_provider_and_model(
        &base, &admin.access, "P1", "openai_chat", "https://p1.example.com/v1",
        "sk-p1-secret", "m1", "llm", 64_000,
    ).await;
    let (_p2, m2) = create_provider_and_model(
        &base, &admin.access, "P2", "openai_responses", "https://p2.example.com/v1",
        "sk-p2-secret", "m2", "llm", 128_000,
    ).await;
    grant_models(&base, &admin.access, &alice.id, &[&m1, &m2]).await;

    // Eve 启用但未配主模型；Alice 启用且配了 m1
    let dm_e = put_pa(&base, &eve.access, json!({"enabled": true})).await.1["dm_id"]
        .as_str().unwrap().to_string();
    let dm_a = put_pa(&base, &alice.access, json!({"enabled": true, "primary_model_id": &m1})).await.1["dm_id"]
        .as_str().unwrap().to_string();

    let mut ws_e = open_ws(&base, &eve).await;
    let mut ws_a = open_ws(&base, &alice).await;
    ws_send(&mut ws_e, &dm_e, json!({"client_msg_id": "e-1", "content": "未配模型发消息"})).await;
    ws_send(&mut ws_a, &dm_a, json!({"client_msg_id": "a-1", "content": "正常消息1"})).await;

    // 1) 未配置模型的 Eve 输入被自动标记失败并给可见提示，且不阻塞 Alice 的领取
    let (code, claim1) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), None, Method::POST, "/internal/agent/claim",
        Some(json!({"worker_id": "w-a"})),
    ).await;
    assert_eq!(code, 200, "{claim1}");
    assert_eq!(claim1["claimed"], true);
    assert_eq!(claim1["job"]["lease"]["owner_id"], alice.id);
    let eve_msgs = conv_messages(&base, &eve, &dm_e).await;
    assert_eq!(eve_msgs.len(), 2, "Eve should receive a visible hint reply");
    assert!(eve_msgs[1]["content"].as_str().unwrap().contains("主模型"));

    // 2) 租约过期抢占：旧持有者 renew/context/finish/fail 全部被拒，只产出一条回复
    let in1 = claim1["job"]["lease"]["input_id"].as_str().unwrap().to_string();
    let tok_old = claim1["job"]["lease"]["token"].as_str().unwrap().to_string();
    sqlx::query("UPDATE agent_inputs SET lease_expires_at = now() - interval '2 seconds' WHERE id = $1")
        .bind(Uuid::parse_str(&in1).unwrap())
        .execute(&st.pool)
        .await
        .unwrap();

    let (code, takeover) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), None, Method::POST, "/internal/agent/claim",
        Some(json!({"worker_id": "w-b", "owner_id": &alice.id})),
    ).await;
    assert_eq!(code, 200, "{takeover}");
    assert_eq!(takeover["job"]["lease"]["input_id"], in1);
    assert_eq!(takeover["job"]["lease"]["attempt"], 2);
    let tok_new = takeover["job"]["lease"]["token"].as_str().unwrap().to_string();
    assert_ne!(tok_old, tok_new);

    for (method, path, body) in [
        (Method::POST, format!("/internal/agent/inputs/{in1}/renew"), Some(json!({}))),
        (Method::GET, format!("/internal/agent/inputs/{in1}/context"), None),
        (Method::POST, format!("/internal/agent/inputs/{in1}/finish"), Some(json!({"base_history_version": 0, "reply": {"content": "旧执行者不该发出"}}))),
        (Method::POST, format!("/internal/agent/inputs/{in1}/fail"), Some(json!({"error_code": "late"}))),
    ] {
        let (st_code, err) = internal_req(&internal, Some(TEST_SERVICE_TOKEN), Some(&tok_old), method, &path, body).await;
        assert_eq!(st_code, 409, "{path}: {err}");
        assert_eq!(err["code"], "lease_superseded");
    }

    let (code, fin_new) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(&tok_new), Method::POST,
        &format!("/internal/agent/inputs/{in1}/finish"),
        Some(json!({"base_history_version": 0, "reply": {"content": "接管成功回复"}})),
    ).await;
    assert_eq!(code, 200, "{fin_new}");
    // 完成后旧持有者迟到提交仍被拒
    assert_eq!(
        internal_req(
            &internal, Some(TEST_SERVICE_TOKEN), Some(&tok_old), Method::POST,
            &format!("/internal/agent/inputs/{in1}/finish"),
            Some(json!({"base_history_version": 0, "reply": {"content": "迟到重复回复"}})),
        ).await.0,
        409
    );
    let alice_replies: Vec<_> = conv_messages(&base, &alice, &dm_a)
        .await
        .into_iter()
        .filter(|m| m["sender_id"] != alice.id)
        .collect();
    assert_eq!(alice_replies.len(), 1);
    assert_eq!(alice_replies[0]["content"], "接管成功回复");

    // 3) fail 后切模型并由主人重试：防重复错误提示、防跨账号重试、切模型后拿到新解密配置并仅发一条回复
    ws_send(&mut ws_a, &dm_a, json!({"client_msg_id": "a-2", "content": "模型将失败的消息"})).await;
    let (_, claim2) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), None, Method::POST, "/internal/agent/claim",
        Some(json!({"owner_id": &alice.id})),
    ).await;
    let in2 = claim2["job"]["lease"]["input_id"].as_str().unwrap().to_string();
    let tok2 = claim2["job"]["lease"]["token"].as_str().unwrap().to_string();

    let fail_payload = json!({
        "error_code": "upstream_rate_limit",
        "error_message": "429",
        "user_notice": "当前模型限流，请重试或切换模型",
        "retryable": true,
        "usage": [{"source": "agent", "model_id": &m1, "provider_model": "m1", "input_tokens": 10, "output_tokens": 0}]
    });
    let (code, fail_r1) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(&tok2), Method::POST,
        &format!("/internal/agent/inputs/{in2}/fail"), Some(fail_payload.clone()),
    ).await;
    assert_eq!(code, 200, "{fail_r1}");
    let (code, fail_r2) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(&tok2), Method::POST,
        &format!("/internal/agent/inputs/{in2}/fail"), Some(fail_payload),
    ).await;
    assert_eq!(code, 200);
    assert_eq!(fail_r1, fail_r2, "duplicate fail must be idempotent");

    // Eve 不能重试 Alice 的失败输入
    assert_eq!(
        api_req(&base, Some(&eve.access), Method::POST, &format!("/v1/personal-agent/inputs/{in2}/retry"), None).await.0,
        404
    );
    // Alice 切到 m2 并重试
    assert_eq!(put_pa(&base, &alice.access, json!({"primary_model_id": &m2})).await.0, 200);
    assert_eq!(
        api_req(&base, Some(&alice.access), Method::POST, &format!("/v1/personal-agent/inputs/{in2}/retry"), None).await.0,
        200
    );
    let (_, claim2_retry) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), None, Method::POST, "/internal/agent/claim",
        Some(json!({"owner_id": &alice.id})),
    ).await;
    assert_eq!(claim2_retry["job"]["models"]["primary"]["model_id"], "m2");
    assert_eq!(claim2_retry["job"]["models"]["primary"]["api_key"], "sk-p2-secret");
    let tok2_retry = claim2_retry["job"]["lease"]["token"].as_str().unwrap().to_string();
    assert_eq!(
        internal_req(
            &internal, Some(TEST_SERVICE_TOKEN), Some(&tok2_retry), Method::POST,
            &format!("/internal/agent/inputs/{in2}/finish"),
            Some(json!({"base_history_version": 1, "reply": {"content": "切模型后成功"}})),
        ).await.0,
        200
    );
    // 已完成输入不可再次重试
    assert_eq!(
        api_req(&base, Some(&alice.access), Method::POST, &format!("/v1/personal-agent/inputs/{in2}/retry"), None).await.0,
        409
    );

    // 4) 服务端重启（新 instance_id）立即作废旧实例租约并允许新实例接管
    ws_send(&mut ws_a, &dm_a, json!({"client_msg_id": "a-3", "content": "重启测试"})).await;
    let (_, claim3) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), None, Method::POST, "/internal/agent/claim",
        Some(json!({"owner_id": &alice.id})),
    ).await;
    let in3 = claim3["job"]["lease"]["input_id"].as_str().unwrap().to_string();
    let tok3_old_inst = claim3["job"]["lease"]["token"].as_str().unwrap().to_string();

    let restarted_st = AppState::new(st.pool.clone(), st.cfg.clone());
    let restarted_internal = spawn_pa_internal(restarted_st.clone(), TEST_SERVICE_TOKEN).await;
    let (code, stale_err) = internal_req(
        &restarted_internal, Some(TEST_SERVICE_TOKEN), Some(&tok3_old_inst), Method::POST,
        &format!("/internal/agent/inputs/{in3}/finish"),
        Some(json!({"base_history_version": 2, "reply": {"content": "旧实例不该提交"}})),
    ).await;
    assert_eq!(code, 409, "{stale_err}");
    assert_eq!(stale_err["code"], "lease_stale_instance");
    let (_, claim3_new_inst) = internal_req(
        &restarted_internal, Some(TEST_SERVICE_TOKEN), None, Method::POST, "/internal/agent/claim",
        Some(json!({"owner_id": &alice.id})),
    ).await;
    assert_eq!(claim3_new_inst["job"]["lease"]["input_id"], in3);
    let tok3_new = claim3_new_inst["job"]["lease"]["token"].as_str().unwrap().to_string();
    assert_eq!(
        internal_req(
            &restarted_internal, Some(TEST_SERVICE_TOKEN), Some(&tok3_new), Method::POST,
            &format!("/internal/agent/inputs/{in3}/finish"),
            Some(json!({"base_history_version": 2, "reply": null})),
        ).await.0,
        200
    );

    // 5) 推理中途关闭个人 Agent：renew / finish 被拒且绝无回复；立即重开后旧租约仍失效
    ws_send(&mut ws_a, &dm_a, json!({"client_msg_id": "a-4", "content": "关闭前消息"})).await;
    let (_, claim4) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), None, Method::POST, "/internal/agent/claim",
        Some(json!({"owner_id": &alice.id})),
    ).await;
    let in4 = claim4["job"]["lease"]["input_id"].as_str().unwrap().to_string();
    let tok4 = claim4["job"]["lease"]["token"].as_str().unwrap().to_string();
    let msgs_before_disable = conv_messages(&base, &alice, &dm_a).await.len();

    assert_eq!(put_pa(&base, &alice.access, json!({"enabled": false})).await.0, 200);
    assert_eq!(
        internal_req(&internal, Some(TEST_SERVICE_TOKEN), Some(&tok4), Method::POST, &format!("/internal/agent/inputs/{in4}/renew"), Some(json!({}))).await.0,
        409
    );
    assert_eq!(
        internal_req(
            &internal, Some(TEST_SERVICE_TOKEN), Some(&tok4), Method::POST,
            &format!("/internal/agent/inputs/{in4}/finish"),
            Some(json!({"base_history_version": 3, "reply": {"content": "关闭后不该出现"}})),
        ).await.0,
        409
    );
    assert_eq!(put_pa(&base, &alice.access, json!({"enabled": true})).await.0, 200);
    assert_eq!(
        internal_req(
            &internal, Some(TEST_SERVICE_TOKEN), Some(&tok4), Method::POST,
            &format!("/internal/agent/inputs/{in4}/finish"),
            Some(json!({"base_history_version": 3, "reply": {"content": "重开后旧租约也不该出现"}})),
        ).await.0,
        409
    );
    assert_eq!(conv_messages(&base, &alice, &dm_a).await.len(), msgs_before_disable);
}

/// T06 备份恢复与维护闸：维护模式 503 阻断内网接口；恢复含在途租约的 v62 备份后
/// `restore_epoch` 立即作废旧租约，且加密供应商密钥、模型、授权、历史、检查点与转写无损往返。
#[tokio::test]
async fn personal_agent_internal_restore_epoch_and_v62_backup_roundtrip() {
    let (_guard, base, st, _files_dir) = spawn_backup_env("pa62").await;
    let internal = spawn_pa_internal(st.clone(), TEST_SERVICE_TOKEN).await;
    let admin = register(&base, &format!("pa62adm_{}", uniq())).await;

    let (_p_id, m_id) = create_provider_and_model(
        &base, &admin.access, "BkProvider", "gemini", "",
        "AIza-backup-roundtrip-key", "gemini-2.5-pro", "llm", 500_000,
    ).await;
    grant_models(&base, &admin.access, &admin.id, &[&m_id]).await;
    let dm_id = put_pa(
        &base,
        &admin.access,
        json!({"enabled": true, "primary_model_id": &m_id}),
    )
    .await
    .1["dm_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Turn 1：含语音转写 + 历史 + 检查点 + 用量
    let mut ws = open_ws(&base, &admin).await;
    let voice_att = upload_voice(&base, &dm_id, &admin.access, "1500").await;
    let mv = ws_send(
        &mut ws,
        &dm_id,
        json!({"client_msg_id": "bk62-v1", "content": "", "attachment_id": &voice_att}),
    )
    .await;
    let mv_id = mv["id"].as_str().unwrap().to_string();
    let (_, c1) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), None, Method::POST, "/internal/agent/claim", Some(json!({})),
    ).await;
    let in1 = c1["job"]["lease"]["input_id"].as_str().unwrap().to_string();
    let tok1 = c1["job"]["lease"]["token"].as_str().unwrap().to_string();
    assert_eq!(
        internal_req(
            &internal, Some(TEST_SERVICE_TOKEN), Some(&tok1), Method::PUT,
            &format!("/internal/agent/inputs/{in1}/messages/{mv_id}/transcript"),
            Some(json!({"transcript": "备份前的语音转写"})),
        ).await.0,
        200
    );
    assert_eq!(
        internal_req(
            &internal, Some(TEST_SERVICE_TOKEN), Some(&tok1), Method::POST,
            &format!("/internal/agent/inputs/{in1}/finish"),
            Some(json!({
                "base_history_version": 0,
                "history_append": [
                    {"seq": 1, "message": {"role": "user", "parts": [{"type": "text", "text": "备份前的语音转写"}]}},
                    {"seq": 2, "message": {"role": "assistant", "parts": [{"type": "text", "text": "已保存"}]}}
                ],
                "checkpoint": {
                    "compacted_through_seq": 1,
                    "prefix": [{"role": "user", "parts": [{"type": "text", "text": "备份检查点"}]}]
                },
                "usage": [{"source": "agent", "model_id": &m_id, "provider_model": "gemini-2.5-pro", "input_tokens": 50, "output_tokens": 20}],
                "reply": {"content": "已保存"}
            })),
        ).await.0,
        200
    );

    // Turn 2：领取在途租约后立即备份，使备份里精确留有 status='claimed' 与同 instance_id
    ws_send(&mut ws, &dm_id, json!({"client_msg_id": "bk62-2", "content": "恢复前已领取"})).await;
    let (_, c2) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), None, Method::POST, "/internal/agent/claim", Some(json!({})),
    ).await;
    let in2 = c2["job"]["lease"]["input_id"].as_str().unwrap().to_string();
    let tok2_pre_restore = c2["job"]["lease"]["token"].as_str().unwrap().to_string();

    let bk_name = create_and_wait_backup(&base, &admin.access).await;
    let bk_bytes = download_backup(&base, &admin.access, &bk_name).await;

    // 维护模式阻断内网接口（503）
    st.maintenance.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        internal_req(&internal, Some(TEST_SERVICE_TOKEN), None, Method::POST, "/internal/agent/claim", Some(json!({}))).await.0,
        503
    );
    st.maintenance.store(false, std::sync::atomic::Ordering::SeqCst);

    // 恢复备份：restore_epoch 递增，旧租约虽与库中 claimed 行同 token/instance_id 仍必须被拒绝
    let res = restore_upload(&base, &admin.access, bk_bytes, Some("RESTORE")).await;
    assert_eq!(res.status().as_u16(), 200, "{}", res.text().await.unwrap());

    let (code, err) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(&tok2_pre_restore), Method::POST,
        &format!("/internal/agent/inputs/{in2}/finish"),
        Some(json!({"base_history_version": 1, "reply": {"content": "恢复前迟到写入"}})),
    ).await;
    assert_eq!(code, 409, "{err}");
    assert_eq!(err["code"], "lease_stale_epoch");

    // 新一轮 claim 可接管 Turn 2，且恢复后的密文密钥、历史、检查点、转写均完整可用
    let (code, c2_after) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), None, Method::POST, "/internal/agent/claim", Some(json!({})),
    ).await;
    assert_eq!(code, 200, "{c2_after}");
    assert_eq!(c2_after["job"]["lease"]["input_id"], in2);
    assert_eq!(c2_after["job"]["models"]["primary"]["api_key"], "AIza-backup-roundtrip-key");
    let tok2_after = c2_after["job"]["lease"]["token"].as_str().unwrap().to_string();

    let (_, ctx_after) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(&tok2_after), Method::GET,
        &format!("/internal/agent/inputs/{in2}/context"), None,
    ).await;
    assert_eq!(ctx_after["history_version"], 1);
    assert_eq!(ctx_after["compacted_through_seq"], 1);
    assert_eq!(ctx_after["records"].as_array().unwrap().len(), 2);

    let (_, mv_after) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(&tok2_after), Method::GET,
        &format!("/internal/agent/inputs/{in2}/messages/{mv_id}"), None,
    ).await;
    assert_eq!(mv_after["transcript"], "备份前的语音转写");
}

/// T08 服务端设备身份绑定（acp_hosts ↔ harness_tokens）、唯一有效归属、权限/轮换/降级即时重验、
/// harness 令牌隔离、允许机器查询（公开 + 内网租约）以及 0063 前后备份恢复兼容。
#[tokio::test]
async fn personal_agent_host_binding_authz_revalidation_and_backup_compat() {
    let (_guard, base, st, _files_dir) = spawn_backup_env("pa63").await;
    let internal = spawn_pa_internal(st.clone(), TEST_SERVICE_TOKEN).await;
    let alice = register(&base, &format!("pa8a_{}", uniq())).await;
    let bob = register(&base, &format!("pa8b_{}", uniq())).await;
    let carol = register(&base, &format!("pa8c_{}", uniq())).await;

    // 1. Alice 配对两台宿主 H1 / H2，并创建两个 harness 通知机器 M1 / M2
    let inst1 = Uuid::new_v4();
    let inst2 = Uuid::new_v4();
    let (_, pair1) = api_req(
        &base,
        Some(&alice.access),
        Method::POST,
        "/v1/acp/hosts/pair-local",
        Some(json!({ "install_id": inst1, "host_name": "OfficePC" })),
    )
    .await;
    let (_, pair2) = api_req(
        &base,
        Some(&alice.access),
        Method::POST,
        "/v1/acp/hosts/pair-local",
        Some(json!({ "install_id": inst2, "host_name": "HomePC" })),
    )
    .await;
    let h1 = pair1["host_id"].as_str().unwrap().to_string();
    let h1_tok = pair1["host_token"].as_str().unwrap().to_string();
    let h2_tok = pair2["host_token"].as_str().unwrap().to_string();

    let (c, m1_resp) = api_req(
        &base,
        Some(&alice.access),
        Method::POST,
        "/v1/harness/machines",
        Some(json!({ "name": "OfficeNotify-1" })),
    )
    .await;
    assert_eq!(c, 201, "{m1_resp}");
    let m1_id = m1_resp["machine"]["id"].as_str().unwrap().to_string();
    let m1_tok = m1_resp["token"].as_str().unwrap().to_string();

    let (c, m2_resp) = api_req(
        &base,
        Some(&alice.access),
        Method::POST,
        "/v1/harness/machines",
        Some(json!({ "name": "OfficeNotify-2" })),
    )
    .await;
    assert_eq!(c, 201, "{m2_resp}");
    let m2_id = m2_resp["machine"]["id"].as_str().unwrap().to_string();
    let m2_tok = m2_resp["token"].as_str().unwrap().to_string();

    // Harness 令牌只能通知/在场，不能调 personal-agent 或 acp 控制面接口
    assert_eq!(
        api_req(&base, Some(&m1_tok), Method::GET, "/v1/personal-agent/hosts", None).await.0,
        401
    );
    assert_eq!(
        api_req(&base, Some(&m1_tok), Method::POST, "/v1/acp/hosts/ws-ticket", None).await.0,
        401
    );

    // 2. 配对验证：错误 host_token / 错宿主 token / 错 install_id / viewer / 无权限者全部拒绝
    assert_eq!(
        api_req(
            &base, Some(&alice.access), Method::PUT, &format!("/v1/personal-agent/hosts/{h1}/binding"),
            Some(json!({ "machine_id": &m1_id, "host_token": "chost_wrong", "install_id": inst1 })),
        ).await.0,
        401
    );
    assert_eq!(
        api_req(
            &base, Some(&alice.access), Method::PUT, &format!("/v1/personal-agent/hosts/{h1}/binding"),
            Some(json!({ "machine_id": &m1_id, "host_token": &h2_tok, "install_id": inst1 })),
        ).await.0,
        401
    );
    assert_eq!(
        api_req(
            &base, Some(&alice.access), Method::PUT, &format!("/v1/personal-agent/hosts/{h1}/binding"),
            Some(json!({ "machine_id": &m1_id, "host_token": &h1_tok, "install_id": inst2 })),
        ).await.0,
        403
    );

    // 授予 Bob operator、Carol viewer
    assert_eq!(
        api_req(
            &base, Some(&alice.access), Method::PUT,
            &format!("/v1/acp/hosts/{h1}/grants/{}", bob.id),
            Some(json!({ "role": "operator" })),
        ).await.0,
        200
    );
    assert_eq!(
        api_req(
            &base, Some(&alice.access), Method::PUT,
            &format!("/v1/acp/hosts/{h1}/grants/{}", carol.id),
            Some(json!({ "role": "viewer" })),
        ).await.0,
        200
    );
    let (_, mb_resp) = api_req(
        &base, Some(&bob.access), Method::POST, "/v1/harness/machines", Some(json!({ "name": "BobPC" })),
    ).await;
    let mb_id = mb_resp["machine"]["id"].as_str().unwrap().to_string();
    let mb_tok = mb_resp["token"].as_str().unwrap().to_string();
    let (_, mc_resp) = api_req(
        &base, Some(&carol.access), Method::POST, "/v1/harness/machines", Some(json!({ "name": "CarolPC" })),
    ).await;
    let mc_id = mc_resp["machine"]["id"].as_str().unwrap().to_string();

    // Viewer 不能绑定也不能在 personal-agent/hosts 中看到该宿主
    assert_eq!(
        api_req(
            &base, Some(&carol.access), Method::PUT, &format!("/v1/personal-agent/hosts/{h1}/binding"),
            Some(json!({ "machine_id": &mc_id, "host_token": &h1_tok, "install_id": inst1 })),
        ).await.0,
        403
    );
    assert_eq!(
        api_req(&base, Some(&carol.access), Method::GET, "/v1/personal-agent/hosts", None)
            .await
            .1
            .as_array()
            .unwrap()
            .len(),
        0
    );
    // 不能绑定他人名下的 harness_tokens
    assert_eq!(
        api_req(
            &base, Some(&bob.access), Method::PUT, &format!("/v1/personal-agent/hosts/{h1}/binding"),
            Some(json!({ "machine_id": &m1_id, "host_token": &h1_tok, "install_id": inst1 })),
        ).await.0,
        404
    );

    // 3. Alice 先绑 M1，再改绑 M2：同用户同宿主唯一有效归属，M1 自动解绑但保留原有通知能力
    let (c, b1) = api_req(
        &base, Some(&alice.access), Method::PUT, &format!("/v1/personal-agent/hosts/{h1}/binding"),
        Some(json!({ "machine_id": &m1_id, "host_token": &h1_tok, "install_id": inst1 })),
    ).await;
    assert_eq!(c, 200, "{b1}");
    assert_eq!(b1["machine_id"], m1_id);
    assert!(!b1.to_string().contains("chost_") && !b1.to_string().contains("ch_harn_"));

    let (c, who1) = api_req(&base, Some(&m1_tok), Method::GET, "/v1/harness/client/whoami", None).await;
    assert_eq!(c, 200);
    assert_eq!(who1["host_id"], h1);

    let (c, _) = api_req(
        &base, Some(&alice.access), Method::PUT, &format!("/v1/personal-agent/hosts/{h1}/binding"),
        Some(json!({ "machine_id": &m2_id, "host_token": &h1_tok, "install_id": inst1 })),
    ).await;
    assert_eq!(c, 200);
    let (_, who1_after) = api_req(&base, Some(&m1_tok), Method::GET, "/v1/harness/client/whoami", None).await;
    assert!(who1_after.get("host_id").is_none(), "M1 must be unbound: {who1_after}");
    let (_, who2_after) = api_req(&base, Some(&m2_tok), Method::GET, "/v1/harness/client/whoami", None).await;
    assert_eq!(who2_after["host_id"], h1);
    // 旧未绑定通知令牌仍可正常上报通知
    let (c, notify_legacy) = api_req(
        &base, Some(&m1_tok), Method::POST, "/v1/harness/client/notify",
        Some(json!({ "project": "chat", "title": "legacy", "content": "still works" })),
    ).await;
    assert_eq!(c, 200, "{notify_legacy}");
    assert_eq!(notify_legacy["skipped"], false);

    // 4. Bob（operator）绑定自己的 MB 成功；降级为 viewer 后即时解绑
    let (c, _) = api_req(
        &base, Some(&bob.access), Method::PUT, &format!("/v1/personal-agent/hosts/{h1}/binding"),
        Some(json!({ "machine_id": &mb_id, "host_token": &h1_tok, "install_id": inst1 })),
    ).await;
    assert_eq!(c, 200);
    let (_, who_b) = api_req(&base, Some(&mb_tok), Method::GET, "/v1/harness/client/whoami", None).await;
    assert_eq!(who_b["host_id"], h1);

    assert_eq!(
        api_req(
            &base, Some(&alice.access), Method::PUT,
            &format!("/v1/acp/hosts/{h1}/grants/{}", bob.id),
            Some(json!({ "role": "viewer" })),
        ).await.0,
        200
    );
    let (_, who_b_demoted) = api_req(&base, Some(&mb_tok), Method::GET, "/v1/harness/client/whoami", None).await;
    assert!(who_b_demoted.get("host_id").is_none(), "demoted operator must lose host binding immediately");

    // 5. 启用 Alice 个人 Agent 并通过内网租约查询允许机器清单（不含密钥/配对码）
    let (_, m_id) = create_provider_and_model(
        &base, &alice.access, "P8", "openai_chat", "https://api.example.com/v1",
        "sk-t08-secret", "gpt-5", "llm", 128_000,
    ).await;
    grant_models(&base, &alice.access, &alice.id, &[&m_id]).await;
    let dm_id = put_pa(&base, &alice.access, json!({"enabled": true, "primary_model_id": &m_id}))
        .await
        .1["dm_id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut ws = open_ws(&base, &alice).await;
    ws_send(&mut ws, &dm_id, json!({"client_msg_id": "t08-q1", "content": "查机器"})).await;
    let (_, claimed) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), None, Method::POST, "/internal/agent/claim", Some(json!({})),
    ).await;
    let input_id = claimed["job"]["lease"]["input_id"].as_str().unwrap();
    let lease_tok = claimed["job"]["lease"]["token"].as_str().unwrap();
    let (c, int_hosts) = internal_req(
        &internal, Some(TEST_SERVICE_TOKEN), Some(lease_tok), Method::GET,
        &format!("/internal/agent/inputs/{input_id}/hosts"), None,
    ).await;
    assert_eq!(c, 200, "{int_hosts}");
    let h1_view = int_hosts
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["host_id"] == h1)
        .unwrap();
    assert_eq!(h1_view["bound_machine_id"], m2_id);
    assert_eq!(h1_view["local_tools_enabled"], false);
    assert!(!int_hosts.to_string().contains("chost_") && !int_hosts.to_string().contains("ch_harn_"));

    // 6. 备份/恢复兼容：既支持完整 v63 往返，也兼容缺 agent_host_snapshots 与 harness_tokens.host_id 的 v62 备份
    let bk_name = create_and_wait_backup(&base, &alice.access).await;
    let bk_bytes = download_backup(&base, &alice.access, &bk_name).await;

    // 轮换宿主令牌必须立即清除该宿主的绑定并使旧 host_token 无法重新绑定
    assert_eq!(
        api_req(&base, Some(&alice.access), Method::POST, &format!("/v1/acp/hosts/{h1}/rotate-token"), None).await.0,
        200
    );
    let (_, who2_rot) = api_req(&base, Some(&m2_tok), Method::GET, "/v1/harness/client/whoami", None).await;
    assert!(who2_rot.get("host_id").is_none());
    assert_eq!(
        api_req(
            &base, Some(&alice.access), Method::PUT, &format!("/v1/personal-agent/hosts/{h1}/binding"),
            Some(json!({ "machine_id": &m2_id, "host_token": &h1_tok, "install_id": inst1 })),
        ).await.0,
        401
    );

    // 恢复 v63 备份后绑定恢复
    let res = restore_upload(&base, &alice.access, bk_bytes.clone(), Some("RESTORE")).await;
    assert_eq!(res.status().as_u16(), 200, "{}", res.text().await.unwrap());
    let (_, who2_restored) = api_req(&base, Some(&m2_tok), Method::GET, "/v1/harness/client/whoami", None).await;
    assert_eq!(who2_restored["host_id"], h1);

    // 模拟 pre-0063（v62）旧备份：删去 agent_host_snapshots 及 harness_tokens.host_id/host_bound_at
    let mut entries = read_backup(&bk_bytes);
    let mut manifest: Value = serde_json::from_slice(&entries["manifest.json"]).unwrap();
    manifest["migration_version"] = json!(62);
    manifest["tables"]
        .as_array_mut()
        .unwrap()
        .retain(|t| t["name"] != "agent_host_snapshots");
    entries.insert("manifest.json".into(), serde_json::to_vec(&manifest).unwrap());
    entries.remove("db/agent_host_snapshots.csv");
    let ht_csv = String::from_utf8(entries["db/harness_tokens.csv"].clone()).unwrap();
    let ht_v62 =
        backup::csv_drop_column(&backup::csv_drop_column(&ht_csv, "host_bound_at"), "host_id");
    entries.insert("db/harness_tokens.csv".into(), ht_v62.into_bytes());
    let pre63_backup = write_backup(&entries);

    let alice2 = login_again(&base, &alice.username).await;
    let res = restore_upload(&base, &alice2.access, pre63_backup, Some("RESTORE")).await;
    assert_eq!(res.status().as_u16(), 200, "{}", res.text().await.unwrap());
    let (_, who2_pre63) = api_req(&base, Some(&m2_tok), Method::GET, "/v1/harness/client/whoami", None).await;
    assert!(who2_pre63.get("host_id").is_none());
}

pub(super) struct TempDirGuard(pub(super) std::path::PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        for _ in 0..5 {
            if std::fs::remove_dir_all(&self.0).is_ok() {
                break;
            }
            std::thread::sleep(Dur::from_millis(80));
        }
    }
}

pub(super) struct ChildGuard(pub(super) Option<std::process::Child>);
impl ChildGuard {
    pub(super) fn stop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 每个 `it` 测试进程仅构建一次真实 `chat-host` 二进制，自动尊重当前 Cargo 目标目录配置；
/// 若 Windows 上默认目标目录中的 `chat-host.exe` 被运行中进程占用，则回退到 `server/target/it-chat-host`。
pub(super) fn ensure_chat_host_binary() -> std::path::PathBuf {
    static CHAT_HOST_BIN: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    CHAT_HOST_BIN
        .get_or_init(|| {
            fn run_build(
                manifest: &std::path::Path,
                target_dir: Option<&std::path::Path>,
            ) -> std::process::Output {
                let mut cmd = std::process::Command::new("cargo");
                cmd.args([
                    "build",
                    "--locked",
                    "--manifest-path",
                    manifest.to_str().expect("utf8 manifest path"),
                    "--message-format=json-render-diagnostics",
                ]);
                if let Some(dir) = target_dir {
                    cmd.args(["--target-dir", dir.to_str().expect("utf8 target dir")]);
                }
                cmd.output().expect("run cargo build for chat-host")
            }

            let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
            let repo_root = manifest_dir.parent().expect("repo root");
            let manifest = repo_root
                .join("crates")
                .join("host-cli")
                .join("Cargo.toml");

            let mut out = run_build(&manifest, None);
            let mut fallback_target = None;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let locked_exe = stderr.contains("os error 5")
                    || stderr.contains("os error 32")
                    || stderr.contains("failed to remove file");
                if locked_exe {
                    let alt = manifest_dir.join("target").join("it-chat-host");
                    out = run_build(&manifest, Some(&alt));
                    fallback_target = Some(alt);
                }
            }
            assert!(
                out.status.success(),
                "cargo build chat-host failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            let mut bin_path = None;
            for line in stdout.lines() {
                let Ok(msg) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                if msg["reason"] == "compiler-artifact" && msg["target"]["name"] == "chat-host" {
                    if let Some(exe) = msg["executable"].as_str() {
                        bin_path = Some(std::path::PathBuf::from(exe));
                    }
                }
            }
            let bin = bin_path.unwrap_or_else(|| {
                let bin_name = if cfg!(windows) {
                    "chat-host.exe"
                } else {
                    "chat-host"
                };
                fallback_target
                    .unwrap_or_else(|| repo_root.join("crates").join("host-cli").join("target"))
                    .join("debug")
                    .join(bin_name)
            });
            assert!(
                bin.is_file(),
                "chat-host binary missing after build at {}",
                bin.display()
            );
            bin
        })
        .clone()
}

/// 真实 `chat-host` 进程 + 真实 PostgreSQL/HTTP/WS 服务端隔离端到端验收：
/// 配对 → `personal_agent_v1` 握手与 `host_grants_sync` → 远程旧配置不可打开本机控制 →
/// 本地开启控制与 `list_dir` 成功 → 越界/敏感/审批拦截 → operator 执行后撤权 + 旧版本重放拒绝 →
/// 关闭本机控制开关后主人执行亦被拒绝（已授权 Harness 保留）。
#[tokio::test]
async fn personal_agent_real_chat_host_e2e_pair_grant_sync_list_dir_toggle_and_revoke_replay() {
    let chat_host_bin = ensure_chat_host_binary();

    let work = TempDirGuard(
        std::env::temp_dir().join(format!("chat-t08-realhost-{}", Uuid::new_v4().simple())),
    );
    let host_data_dir = work.0.join("host-data");
    let home_dir = work.0.join("home");
    let empty_cli_bin = work.0.join("cli-bin");
    let sandbox_dir = work.0.join("sandbox");
    let outside_dir = work.0.join("outside");
    std::fs::create_dir_all(&host_data_dir).unwrap();
    std::fs::create_dir_all(&home_dir).unwrap();
    std::fs::create_dir_all(&empty_cli_bin).unwrap();
    std::fs::create_dir_all(&sandbox_dir).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::fs::write(sandbox_dir.join("hello.txt"), "real-host-ok").unwrap();
    std::fs::write(sandbox_dir.join(".env"), "TOP_SECRET=1").unwrap();
    std::fs::write(outside_dir.join("forbidden.txt"), "outside").unwrap();

    let (_db, base, st) = spawn_named_state(&format!("chat_it_pa_rh_{}", uniq())).await;
    let alice = register(&base, &format!("parha_{}", uniq())).await;
    let bob = register(&base, &format!("parhb_{}", uniq())).await;
    let carol = register(&base, &format!("parhc_{}", uniq())).await;
    let alice_id = Uuid::parse_str(&alice.id).unwrap();
    let bob_id = Uuid::parse_str(&bob.id).unwrap();
    let carol_id = Uuid::parse_str(&carol.id).unwrap();

    // 1. 生成配对码，用真实 chat-host 进程完成隔离配对（绝不碰真实用户目录）
    let (c, code_resp) = api_req(
        &base, Some(&alice.access), Method::POST, "/v1/acp/hosts/pair-code", None,
    ).await;
    assert_eq!(c, 200, "{code_resp}");
    let pair_code = code_resp["code"].as_str().unwrap();

    let pair_out = tokio::process::Command::new(&chat_host_bin)
        .env("CHAT_HOST_DATA_DIR", &host_data_dir)
        .env("HOME", &home_dir)
        .env("USERPROFILE", &home_dir)
        .args([
            "--server",
            &base,
            "--pair",
            pair_code,
            "--name",
            "RealOfficeHost",
            "--pa-home-dir",
            home_dir.to_str().unwrap(),
            "--pa-cli-path",
            empty_cli_bin.to_str().unwrap(),
            "--no-run",
        ])
        .output()
        .await
        .expect("run chat-host pair");
    assert!(
        pair_out.status.success(),
        "chat-host pair failed: stdout={} stderr={}",
        String::from_utf8_lossy(&pair_out.stdout),
        String::from_utf8_lossy(&pair_out.stderr)
    );

    let hosts = chat_server::personal_agent::list_allowed_hosts_for_owner(&st, alice_id, false)
        .await
        .unwrap();
    assert_eq!(hosts.len(), 1);
    let host_id = hosts[0].host_id;

    // 授予 Bob operator、Carol viewer
    assert_eq!(
        api_req(
            &base, Some(&alice.access), Method::PUT,
            &format!("/v1/acp/hosts/{host_id}/grants/{}", bob.id),
            Some(json!({ "role": "operator" })),
        ).await.0,
        200
    );
    assert_eq!(
        api_req(
            &base, Some(&alice.access), Method::PUT,
            &format!("/v1/acp/hosts/{host_id}/grants/{}", carol.id),
            Some(json!({ "role": "viewer" })),
        ).await.0,
        200
    );

    let spawn_host_daemon = || -> ChildGuard {
        let child = std::process::Command::new(&chat_host_bin)
            .env("CHAT_HOST_DATA_DIR", &host_data_dir)
            .env("HOME", &home_dir)
            .env("USERPROFILE", &home_dir)
            .args([
                "--pa-home-dir",
                home_dir.to_str().unwrap(),
                "--pa-cli-path",
                empty_cli_bin.to_str().unwrap(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn chat-host daemon");
        ChildGuard(Some(child))
    };
    let wait_host_online = |expect_pa: bool| {
        let st = st.clone();
        async move {
            tokio::time::timeout(Dur::from_secs(8), async {
                loop {
                    if st
                        .acp_hosts
                        .get(&host_id)
                        .is_some_and(|c| !expect_pa || c.personal_agent_v1)
                    {
                        return;
                    }
                    tokio::time::sleep(Dur::from_millis(25)).await;
                }
            })
            .await
            .expect("chat-host did not come online with personal_agent_v1");
        }
    };
    let wait_host_offline = || {
        let st = st.clone();
        async move {
            tokio::time::timeout(Dur::from_secs(5), async {
                while st.acp_hosts.contains_key(&host_id) {
                    tokio::time::sleep(Dur::from_millis(25)).await;
                }
            })
            .await
            .expect("chat-host did not disconnect");
        }
    };

    // 2. 启动未开启本机控制的真实宿主：远程 supervisor local-config 无法打开 personal agent 本机控制！
    let mut daemon = spawn_host_daemon();
    wait_host_online(true).await;

    let (c, remote_cfg) = api_req(
        &base, Some(&alice.access), Method::PUT,
        &format!("/v1/acp/hosts/{host_id}/local-config"),
        Some(json!({ "patch": { "allow_local_tools": true } })),
    ).await;
    assert_eq!(c, 200, "{remote_cfg}");

    let disabled_err = chat_server::personal_agent::execute_local_tool(
        &st,
        alice_id,
        host_id,
        "list_dir",
        json!({ "path": sandbox_dir.to_string_lossy() }),
    )
    .await
    .unwrap_err();
    assert!(
        format!("{disabled_err:?}").contains("local_tools_disabled"),
        "remote config must NOT enable personal agent local_tools: {disabled_err:?}"
    );

    // 3. 停机后通过本机 CLI 显式开启 Alice 与 Bob 的本机控制和授权目录，再启动真实宿主
    daemon.stop();
    wait_host_offline().await;

    for (uid, extra) in [
        (
            alice.id.as_str(),
            vec![
                "--pa-harness",
                "antigravity=on",
                "--pa-first-harness-local-tools",
                "on",
            ],
        ),
        (bob.id.as_str(), vec!["--pa-local-tools", "on"]),
    ] {
        let mut args = vec![
            "--pa-account",
            uid,
            "--pa-allow-root",
            sandbox_dir.to_str().unwrap(),
            "--no-run",
        ];
        args.extend(extra);
        let out = tokio::process::Command::new(&chat_host_bin)
            .env("CHAT_HOST_DATA_DIR", &host_data_dir)
            .env("HOME", &home_dir)
            .env("USERPROFILE", &home_dir)
            .args([
                "--pa-home-dir",
                home_dir.to_str().unwrap(),
                "--pa-cli-path",
                empty_cli_bin.to_str().unwrap(),
            ])
            .args(&args)
            .output()
            .await
            .expect("configure chat-host local settings");
        assert!(
            out.status.success(),
            "pa config failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let mut daemon = spawn_host_daemon();
    wait_host_online(true).await;

    // 4. 实时能力查询 + Alice & Bob list_dir 成功（忽略伪造 role/trigger_kind/env）
    let (c, refreshed) = api_req(
        &base,
        Some(&alice.access),
        Method::GET,
        &format!("/v1/personal-agent/hosts/{host_id}?refresh=1"),
        None,
    )
    .await;
    assert_eq!(c, 200, "{refreshed}");
    assert_eq!(refreshed["personal_agent_v1"], true);
    assert_eq!(refreshed["local_tools_enabled"], true);
    assert!(refreshed["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .any(|h| h["id"] == "antigravity" && h["enabled"] == true));

    let res_a = chat_server::personal_agent::execute_local_tool(
        &st,
        alice_id,
        host_id,
        "list_dir",
        json!({
            "path": sandbox_dir.to_string_lossy(),
            "role": "viewer",
            "trigger_kind": "cron",
            "env": { "EVIL": "1" }
        }),
    )
    .await
    .unwrap();
    assert_eq!(res_a["result"]["count"], 1);
    assert!(
        res_a["content"]
            .as_str()
            .unwrap_or("")
            .contains("hello.txt"),
        "list_dir content should include hello.txt: {res_a}"
    );

    // 敏感文件、脱离授权目录、未审批 write_file、Viewer 均被安全拒绝
    for (uid, tool, args, want_code) in [
        (carol_id, "list_dir", json!({"path": sandbox_dir.to_string_lossy()}), "insufficient host role"),
        (alice_id, "read_file", json!({"path": sandbox_dir.join(".env").to_string_lossy()}), "sensitive_path"),
        (alice_id, "read_file", json!({"path": outside_dir.join("forbidden.txt").to_string_lossy()}), "path_outside_authorized_dirs"),
        (alice_id, "write_file", json!({"path": sandbox_dir.join("w.txt").to_string_lossy(), "content": "x"}), "approval_required"),
    ] {
        let err = chat_server::personal_agent::execute_local_tool(&st, uid, host_id, tool, args)
            .await
            .unwrap_err();
        assert!(format!("{err:?}").contains(want_code), "tool={tool} err={err:?}");
    }

    // Bob（operator）在撤权前 list_dir 成功，记录当时的 grants_version
    let res_b = chat_server::personal_agent::execute_local_tool(
        &st,
        bob_id,
        host_id,
        "list_dir",
        json!({ "path": sandbox_dir.to_string_lossy() }),
    )
    .await
    .unwrap();
    let old_grants_version = res_b["grants_version"].as_i64().unwrap();
    assert_eq!(res_b["result"]["count"], 1);

    // 5. 撤销 Bob 权限：服务端推送最新 host_grants_sync(v+1)，新请求与旧版本重放均被拒绝！
    assert_eq!(
        api_req(
            &base, Some(&alice.access), Method::DELETE,
            &format!("/v1/acp/hosts/{host_id}/grants/{}", bob.id),
            None,
        ).await.0,
        204
    );
    let bob_new_err = chat_server::personal_agent::execute_local_tool(
        &st,
        bob_id,
        host_id,
        "list_dir",
        json!({ "path": sandbox_dir.to_string_lossy() }),
    )
    .await
    .unwrap_err();
    assert!(format!("{bob_new_err:?}").contains("NotFound"), "{bob_new_err:?}");

    // 直接向运行中的真实 chat-host 重放撤权前的旧 grants_version rpc_call，确认宿主本地 grant_cache 拒绝重放！
    let mut replay_rejected = false;
    for _ in 0..40 {
        let req_id = Uuid::new_v4();
        let (wait_tx, wait_rx) = tokio::sync::oneshot::channel();
        {
            let conn = st.acp_hosts.get(&host_id).unwrap();
            st.acp_rpc_wait.insert(
                req_id,
                chat_server::state::PendingHostRpc {
                    host_id,
                    conn_id: conn.conn_id,
                    tx: wait_tx,
                },
            );
            conn.tx
                .try_send(chat_server::state::ConnMsg::Frame(
                    json!({
                        "type": "rpc_call",
                        "req_id": req_id,
                        "method": "pa_op_submit",
                        "params": {
                            "protocol": "personal_agent_v1",
                            "host_id": host_id,
                            "requester_user_id": bob_id,
                            "grants_version": old_grants_version,
                            "task_id": Uuid::new_v4(),
                            "operation_id": Uuid::new_v4(),
                            "kind": "create",
                            "task_kind": "local_tool",
                            "executor": "list_dir",
                            "params": { "path": sandbox_dir.to_string_lossy() }
                        }
                    })
                    .to_string(),
                ))
                .unwrap();
        }
        let outcome = tokio::time::timeout(Dur::from_secs(3), wait_rx)
            .await
            .unwrap()
            .unwrap();
        if let Err(ref msg) = outcome {
            if msg.starts_with("stale_request_grants_version:") {
                replay_rejected = true;
                break;
            }
        }
        tokio::time::sleep(Dur::from_millis(50)).await;
    }
    assert!(
        replay_rejected,
        "replayed old grants_version request MUST be rejected by real chat-host"
    );

    // 6. 关闭本机控制开关：Alice 即使仍为 owner，list_dir 也被拒绝，但 antigravity 授权保持开启
    daemon.stop();
    wait_host_offline().await;
    let off_out = tokio::process::Command::new(&chat_host_bin)
        .env("CHAT_HOST_DATA_DIR", &host_data_dir)
        .env("HOME", &home_dir)
        .env("USERPROFILE", &home_dir)
        .args([
            "--pa-home-dir",
            home_dir.to_str().unwrap(),
            "--pa-cli-path",
            empty_cli_bin.to_str().unwrap(),
            "--pa-account",
            &alice.id,
            "--pa-local-tools",
            "off",
            "--no-run",
        ])
        .output()
        .await
        .expect("disable local tools");
    assert!(off_out.status.success());

    let mut daemon = spawn_host_daemon();
    wait_host_online(true).await;
    let err_off = chat_server::personal_agent::execute_local_tool(
        &st,
        alice_id,
        host_id,
        "list_dir",
        json!({ "path": sandbox_dir.to_string_lossy() }),
    )
    .await
    .unwrap_err();
    assert!(format!("{err_off:?}").contains("local_tools_disabled"), "{err_off:?}");

    let (_, after_off) = api_req(
        &base,
        Some(&alice.access),
        Method::GET,
        &format!("/v1/personal-agent/hosts/{host_id}?refresh=1"),
        None,
    )
    .await;
    assert_eq!(after_off["local_tools_enabled"], false);
    assert!(after_off["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .any(|h| h["id"] == "antigravity" && h["enabled"] == true));

    daemon.stop();
    wait_host_offline().await;

    // 7. 未声明 personal_agent_v1 的旧宿主连接必须被明确拒绝（409 host_capability_unsupported）
    let legacy_inst = Uuid::new_v4();
    let (_, lpair) = api_req(
        &base,
        Some(&alice.access),
        Method::POST,
        "/v1/acp/hosts/pair-local",
        Some(json!({ "install_id": legacy_inst, "host_name": "LegacyHost" })),
    )
    .await;
    let legacy_hid = Uuid::parse_str(lpair["host_id"].as_str().unwrap()).unwrap();
    let legacy_tok = lpair["host_token"].as_str().unwrap();
    let (_, tick) = api_req(
        &base,
        Some(legacy_tok),
        Method::POST,
        "/v1/acp/hosts/ws-ticket",
        None,
    )
    .await;
    let ws_url = format!(
        "{}/v1/ws?ticket={}&role=host",
        base.replacen("http://", "ws://", 1),
        tick["ticket"].as_str().unwrap()
    );
    let (mut lws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    lws.send(WsMsg::Text(
        json!({
            "type": "host_hello",
            "install_id": legacy_inst,
            "name": "LegacyHost",
            "os": "Linux",
            "roots": [],
            "run_ids": true,
            "capabilities": ["host_first_v1"]
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    next_of(&mut lws, "host_ready").await;

    let cap_err = chat_server::personal_agent::execute_local_tool(
        &st,
        alice_id,
        legacy_hid,
        "list_dir",
        json!({ "path": sandbox_dir.to_string_lossy() }),
    )
    .await
    .unwrap_err();
    assert!(
        format!("{cap_err:?}").contains("host_capability_unsupported"),
        "{cap_err:?}"
    );
    let _ = lws.close(None).await;
}

/// T08b 旧版无 account_user_id 的 host-auth.json 升级校验：
/// - 令牌创建者且当前为活跃 owner + 匹配 install_id + 有效 host_token → 200 通过
/// - 其他人（即使后来被授予 owner/operator）、错误 install_id、已轮换/撤销 token、已停用用户 → 拒绝
/// - created_by_user_id 为 NULL 的极旧令牌：仅在唯一活跃 owner 且 acp_hosts.user_id 匹配时放行；多 owner 存在歧义时拒绝
#[tokio::test]
async fn personal_agent_verify_legacy_host_claim_evidence_boundaries() {
    let (_guard, base, st, _files_dir) = spawn_backup_env("pa_leg").await;
    let admin = register(&base, &format!("paleg_adm_{}", uniq())).await;
    let alice = register(&base, &format!("paleg_a_{}", uniq())).await;
    let bob = register(&base, &format!("paleg_b_{}", uniq())).await;
    let install_id = Uuid::new_v4();

    let (code, pair) = api_req(
        &base,
        Some(&alice.access),
        Method::POST,
        "/v1/acp/hosts/pair-local",
        Some(json!({
            "install_id": install_id,
            "host_name": "AliceLegacyBox",
            "os": "Windows",
            "roots": []
        })),
    )
    .await;
    assert_eq!(code, 200, "{pair}");
    let host_id = pair["host_id"].as_str().unwrap().to_string();
    let host_token = pair["host_token"].as_str().unwrap().to_string();
    let host_uuid = Uuid::parse_str(&host_id).unwrap();

    // 1. 原创建者 + 活跃 owner + 匹配 install_id + 有效 token → 200 verified
    let (code, ok_resp) = api_req(
        &base,
        Some(&alice.access),
        Method::POST,
        &format!("/v1/personal-agent/hosts/{host_id}/verify-legacy"),
        Some(json!({ "host_token": &host_token, "install_id": install_id })),
    )
    .await;
    assert_eq!(code, 200, "{ok_resp}");
    assert_eq!(ok_resp["verified"], true);
    assert_eq!(ok_resp["host_id"], host_id);
    assert_eq!(ok_resp["my_role"], "owner");

    // 2. 错误 install_id → 403 install_id_mismatch
    let (code, bad_inst) = api_req(
        &base,
        Some(&alice.access),
        Method::POST,
        &format!("/v1/personal-agent/hosts/{host_id}/verify-legacy"),
        Some(json!({ "host_token": &host_token, "install_id": Uuid::new_v4() })),
    )
    .await;
    assert_eq!(code, 403, "{bad_inst}");
    assert_eq!(bad_inst["code"], "install_id_mismatch");

    // 3. 无权限的 Bob → 404；即使授予 Bob operator 或 co-owner，也因 created_by_user_id = Alice 被拒（403）
    let (code, _) = api_req(
        &base,
        Some(&bob.access),
        Method::POST,
        &format!("/v1/personal-agent/hosts/{host_id}/verify-legacy"),
        Some(json!({ "host_token": &host_token, "install_id": install_id })),
    )
    .await;
    assert_eq!(code, 404);

    assert_eq!(
        api_req(
            &base,
            Some(&alice.access),
            Method::PUT,
            &format!("/v1/acp/hosts/{host_id}/grants/{}", bob.id),
            Some(json!({ "role": "operator" })),
        )
        .await
        .0,
        200
    );
    assert_eq!(
        api_req(
            &base,
            Some(&bob.access),
            Method::POST,
            &format!("/v1/personal-agent/hosts/{host_id}/verify-legacy"),
            Some(json!({ "host_token": &host_token, "install_id": install_id })),
        )
        .await
        .0,
        403
    );

    assert_eq!(
        api_req(
            &base,
            Some(&alice.access),
            Method::PUT,
            &format!("/v1/acp/hosts/{host_id}/grants/{}", bob.id),
            Some(json!({ "role": "owner" })),
        )
        .await
        .0,
        200
    );
    let (code, co_owner_err) = api_req(
        &base,
        Some(&bob.access),
        Method::POST,
        &format!("/v1/personal-agent/hosts/{host_id}/verify-legacy"),
        Some(json!({ "host_token": &host_token, "install_id": install_id })),
    )
    .await;
    assert_eq!(code, 403, "{co_owner_err}");
    assert_eq!(co_owner_err["code"], "legacy_claim_unverified");

    // 4. 模拟历史无 created_by_user_id 的令牌：存在多名活跃 owner（Alice + Bob）时存在歧义 → 双方均拒；
    //    撤销 Bob 后 Alice 为唯一活跃 owner 且匹配 acp_hosts.user_id → 放行
    sqlx::query("UPDATE acp_host_tokens SET created_by_user_id = NULL WHERE host_id = $1")
        .bind(host_uuid)
        .execute(&st.pool)
        .await
        .unwrap();
    let (code, ambig) = api_req(
        &base,
        Some(&alice.access),
        Method::POST,
        &format!("/v1/personal-agent/hosts/{host_id}/verify-legacy"),
        Some(json!({ "host_token": &host_token, "install_id": install_id })),
    )
    .await;
    assert_eq!(code, 403, "{ambig}");
    assert_eq!(ambig["code"], "legacy_claim_unverified");

    assert_eq!(
        api_req(
            &base,
            Some(&alice.access),
            Method::DELETE,
            &format!("/v1/acp/hosts/{host_id}/grants/{}", bob.id),
            None,
        )
        .await
        .0,
        204
    );
    let (code, sole_ok) = api_req(
        &base,
        Some(&alice.access),
        Method::POST,
        &format!("/v1/personal-agent/hosts/{host_id}/verify-legacy"),
        Some(json!({ "host_token": &host_token, "install_id": install_id })),
    )
    .await;
    assert_eq!(code, 200, "{sole_ok}");
    assert_eq!(sole_ok["verified"], true);

    // 5. 轮换令牌后旧 host_token 立即失效（401）
    let (code, rot) = api_req(
        &base,
        Some(&alice.access),
        Method::POST,
        &format!("/v1/acp/hosts/{host_id}/rotate-token"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{rot}");
    let new_token = rot["host_token"].as_str().unwrap().to_string();
    assert_eq!(
        api_req(
            &base,
            Some(&alice.access),
            Method::POST,
            &format!("/v1/personal-agent/hosts/{host_id}/verify-legacy"),
            Some(json!({ "host_token": &host_token, "install_id": install_id })),
        )
        .await
        .0,
        401
    );
    assert_eq!(
        api_req(
            &base,
            Some(&alice.access),
            Method::POST,
            &format!("/v1/personal-agent/hosts/{host_id}/verify-legacy"),
            Some(json!({ "host_token": &new_token, "install_id": install_id })),
        )
        .await
        .0,
        200
    );

    // 6. 停用 Alice 后，即使持有有效新 token 也被拒绝
    assert_eq!(
        api_req(
            &base,
            Some(&admin.access),
            Method::POST,
            &format!("/v1/admin/users/{}/disable", alice.id),
            None,
        )
        .await
        .0,
        204
    );
    let (code, _) = api_req(
        &base,
        Some(&alice.access),
        Method::POST,
        &format!("/v1/personal-agent/hosts/{host_id}/verify-legacy"),
        Some(json!({ "host_token": &new_token, "install_id": install_id })),
    )
    .await;
    assert!(code == 401 || code == 403, "expected 401/403, got {code}");
}

async fn next_message_updated_for<S>(s: &mut S, target_msg_id: &str) -> Value
where
    S: futures_util::StreamExt<
            Item = Result<tokio_tungstenite::tungstenite::Message, tokio_tungstenite::tungstenite::Error>,
        > + Unpin,
{
    let mut seen = Vec::new();
    for _ in 0..40 {
        let m = s.next().await.unwrap().unwrap();
        if let tokio_tungstenite::tungstenite::Message::Text(t) = m {
            let v: Value = serde_json::from_str(&t).unwrap();
            let ty = v["type"].as_str().unwrap_or("?").to_string();
            let mid = v["message"]["id"].as_str().unwrap_or("").to_string();
            if ty == "message_updated" && mid == target_msg_id {
                return v;
            }
            seen.push(format!("{ty}:{mid}"));
        }
    }
    panic!("did not receive message_updated for {target_msg_id}; seen={seen:?}");
}

/// 个人 Agent 失败提示消息的 retry_input_id 水合、WS/列表/重连同步、retry 守卫与跨端失效：
/// 覆盖 pa_nomodel、显式 retryable=false、旧数据兼容、撤回源消息/批次项、停用、reaction 保真、跨账号隔离与防重复执行。
#[tokio::test]
async fn personal_agent_retry_marker_hydration_guards_and_ws_invalidation() {
    let (_guard, base, st) = spawn_named_state(&format!("chat_it_pa_retry_{}", uniq())).await;
    let internal = spawn_pa_internal(st.clone(), TEST_SERVICE_TOKEN).await;

    let admin = register(&base, &format!("par_adm_{}", uniq())).await;
    let alice = register(&base, &format!("par_ali_{}", uniq())).await;
    let alice_dev2 = login_device(&base, &alice.username, "secret123", "phone").await;
    let eve = register(&base, &format!("par_eve_{}", uniq())).await;

    let (c, prov) = api_req(
        &base,
        Some(&admin.access),
        Method::POST,
        "/v1/admin/personal-agent/providers",
        Some(json!({
            "name": "RetryP",
            "protocol": "openai_chat",
            "base_url": "https://api.example.invalid/v1",
            "api_key": "sk-retry-secret"
        })),
    )
    .await;
    assert_eq!(c, 201, "{prov}");
    let prov_id = prov["id"].as_str().unwrap();

    let (c, m1) = api_req(
        &base,
        Some(&admin.access),
        Method::POST,
        "/v1/admin/personal-agent/models",
        Some(json!({
            "provider_id": prov_id,
            "model_id": "m-retry",
            "model_kind": "llm",
            "context_limit": 32000
        })),
    )
    .await;
    assert_eq!(c, 201, "{m1}");
    let model_id = m1["id"].as_str().unwrap();

    assert_eq!(
        api_req(
            &base,
            Some(&admin.access),
            Method::PUT,
            &format!("/v1/admin/personal-agent/users/{}/models", alice.id),
            Some(json!({"model_ids": [model_id]})),
        )
        .await
        .0,
        200
    );

    // 启用个人 Agent 但暂不配主模型
    let (c, pa) = put_pa(
        &base,
        &alice.access,
        json!({"enabled": true, "display_name": "青岚"}),
    )
    .await;
    assert_eq!(c, 200, "{pa}");
    let dm = pa["dm_id"].as_str().unwrap().to_string();

    let mut ws1 = open_ws(&base, &alice).await;
    let mut ws2 = open_ws(&base, &alice_dev2).await;

    // 1. pa_nomodel 自动失败：WS 实时帧、列表、重连 refresh 均带 personal_agent_retry_input_id
    ws_send(&mut ws1, &dm, json!({"client_msg_id": "r-1", "content": "未配主模型时发送"})).await;
    let (c, claim_res) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({"owner_id": &alice.id})),
    )
    .await;
    assert_eq!(c, 200, "{claim_res}");
    assert_eq!(claim_res["claimed"], false);

    let ws_notice_1 = next_of(&mut ws1, "message").await;
    let _ws2_user_echo = next_of(&mut ws2, "message").await;
    let ws_notice_2 = next_of(&mut ws2, "message").await;
    let notice_id = ws_notice_1["message"]["id"].as_str().unwrap().to_string();
    assert_eq!(ws_notice_2["message"]["id"], notice_id);
    let input_id = ws_notice_1["message"]["personal_agent_retry_input_id"]
        .as_str()
        .expect("live WS notice must expose personal_agent_retry_input_id")
        .to_string();
    assert_eq!(
        ws_notice_2["message"]["personal_agent_retry_input_id"].as_str(),
        Some(input_id.as_str())
    );

    let listed = conv_messages(&base, &alice, &dm).await;
    let listed_notice = listed.iter().find(|m| m["id"] == notice_id).unwrap();
    assert_eq!(listed_notice["personal_agent_retry_input_id"], input_id);

    let (c, refreshed) = api_req(
        &base,
        Some(&alice.access),
        Method::POST,
        &format!("/v1/conversations/{dm}/messages/refresh"),
        Some(json!({"ids": [&notice_id]})),
    )
    .await;
    assert_eq!(c, 200, "{refreshed}");
    assert_eq!(
        refreshed["messages"][0]["personal_agent_retry_input_id"],
        input_id
    );

    // 对失败提示加表态不能丢失 personal_agent_retry_input_id
    let (c, rx_resp) = api_req(
        &base,
        Some(&alice.access),
        Method::PUT,
        &format!("/v1/messages/{notice_id}/reactions/%F0%9F%91%8D"),
        None,
    )
    .await;
    assert_eq!(c, 200, "{rx_resp}");
    assert_eq!(rx_resp["personal_agent_retry_input_id"], input_id);
    let ws_rx = next_of(&mut ws2, "reaction_update").await;
    assert_eq!(ws_rx["message"]["personal_agent_retry_input_id"], input_id);

    // 跨账号不能重试
    assert_eq!(
        api_req(
            &base,
            Some(&eve.access),
            Method::POST,
            &format!("/v1/personal-agent/inputs/{input_id}/retry"),
            None,
        )
        .await
        .0,
        404
    );

    // 恢复主模型后重试：仅成功一次，且两端均收到 message_updated 同步撤下重试入口
    assert_eq!(
        put_pa(&base, &alice.access, json!({"primary_model_id": model_id}))
            .await
            .0,
        200
    );
    let (c, retry_ok) = api_req(
        &base,
        Some(&alice.access),
        Method::POST,
        &format!("/v1/personal-agent/inputs/{input_id}/retry"),
        None,
    )
    .await;
    assert_eq!(c, 200, "{retry_ok}");
    assert_eq!(retry_ok["status"], "pending");
    // 二次并发/重复重试被拒
    assert_eq!(
        api_req(
            &base,
            Some(&alice.access),
            Method::POST,
            &format!("/v1/personal-agent/inputs/{input_id}/retry"),
            None,
        )
        .await
        .0,
        409
    );

    let upd1 = next_message_updated_for(&mut ws1, &notice_id).await;
    let upd2 = next_message_updated_for(&mut ws2, &notice_id).await;
    assert_eq!(upd1["message"]["id"], notice_id);
    assert!(upd1["message"]["personal_agent_retry_input_id"].is_null());
    assert_eq!(upd2["message"]["id"], notice_id);
    assert!(upd2["message"]["personal_agent_retry_input_id"].is_null());

    // 正常领取并结束该输入
    let (_, c_ok) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({"owner_id": &alice.id})),
    )
    .await;
    let tok_ok = c_ok["job"]["lease"]["token"].as_str().unwrap();
    assert_eq!(
        internal_req(
            &internal,
            Some(TEST_SERVICE_TOKEN),
            Some(tok_ok),
            Method::POST,
            &format!("/internal/agent/inputs/{input_id}/finish"),
            Some(json!({"base_history_version": 0, "reply": {"content": "重试成功"}})),
        )
        .await
        .0,
        200
    );

    // 2. 显式 retryable=false：不水合入口且拒绝重试
    ws_send(&mut ws1, &dm, json!({"client_msg_id": "r-2", "content": "不可重试请求"})).await;
    let (_, c_nr) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({"owner_id": &alice.id})),
    )
    .await;
    let in_nr = c_nr["job"]["lease"]["input_id"].as_str().unwrap().to_string();
    let tok_nr = c_nr["job"]["lease"]["token"].as_str().unwrap();
    let (c, f_nr) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok_nr),
        Method::POST,
        &format!("/internal/agent/inputs/{in_nr}/fail"),
        Some(json!({
            "error_code": "policy_blocked",
            "user_notice": "该请求不可重试",
            "retryable": false
        })),
    )
    .await;
    assert_eq!(c, 200, "{f_nr}");
    let nr_notice = f_nr["notice_message_id"].as_str().unwrap();
    let listed = conv_messages(&base, &alice, &dm).await;
    let nr_msg = listed.iter().find(|m| m["id"] == nr_notice).unwrap();
    assert!(nr_msg.get("personal_agent_retry_input_id").is_none());
    assert_eq!(
        api_req(
            &base,
            Some(&alice.access),
            Method::POST,
            &format!("/v1/personal-agent/inputs/{in_nr}/retry"),
            None,
        )
        .await
        .0,
        409
    );

    // 3. 原本可重试旧数据（result_summary 为 NULL 且非 personal_agent_disabled）：仍允许重试
    sqlx::query("UPDATE agent_inputs SET result_summary = NULL, last_error = 'legacy_err' WHERE id = $1")
        .bind(Uuid::parse_str(&in_nr).unwrap())
        .execute(&st.pool)
        .await
        .unwrap();
    assert_eq!(
        api_req(
            &base,
            Some(&alice.access),
            Method::POST,
            &format!("/v1/personal-agent/inputs/{in_nr}/retry"),
            None,
        )
        .await
        .0,
        200
    );
    let (_, c_leg) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({"owner_id": &alice.id})),
    )
    .await;
    let tok_leg = c_leg["job"]["lease"]["token"].as_str().unwrap();
    assert_eq!(
        internal_req(
            &internal,
            Some(TEST_SERVICE_TOKEN),
            Some(tok_leg),
            Method::POST,
            &format!("/internal/agent/inputs/{in_nr}/finish"),
            Some(json!({"base_history_version": 1, "reply": null})),
        )
        .await
        .0,
        200
    );

    // 4. 撤回批次中任一成员消息：立即使失败输入不可重试并推送 WS message_updated 撤下入口
    let att0 = upload_img(&base, &dm, &alice.access, "b0.png").await;
    let att1 = upload_img(&base, &dm, &alice.access, "b1.png").await;
    let bkey = format!("b_{}", uniq());
    let bm0 = ws_send(
        &mut ws1,
        &dm,
        batch_frame("rb-0", "", Some(&att0), None, &bkey, 0, 2),
    )
    .await;
    let _bm1 = ws_send(
        &mut ws1,
        &dm,
        batch_frame("rb-1", "批次失败测试", Some(&att1), None, &bkey, 1, 2),
    )
    .await;
    let (_, c_batch) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({"owner_id": &alice.id})),
    )
    .await;
    let in_batch = c_batch["job"]["lease"]["input_id"].as_str().unwrap().to_string();
    let tok_batch = c_batch["job"]["lease"]["token"].as_str().unwrap();
    let (c, f_batch) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok_batch),
        Method::POST,
        &format!("/internal/agent/inputs/{in_batch}/fail"),
        Some(json!({
            "error_code": "upstream_500",
            "user_notice": "批次处理失败，请重试",
            "retryable": true
        })),
    )
    .await;
    assert_eq!(c, 200, "{f_batch}");
    let batch_notice = f_batch["notice_message_id"].as_str().unwrap().to_string();
    let listed = conv_messages(&base, &alice, &dm).await;
    assert_eq!(
        listed.iter().find(|m| m["id"] == batch_notice).unwrap()["personal_agent_retry_input_id"],
        in_batch
    );

    // 撤回批次首项 bm0
    let bm0_id = bm0["id"].as_str().unwrap();
    assert_eq!(
        api_req(
            &base,
            Some(&alice.access),
            Method::POST,
            &format!("/v1/messages/{bm0_id}/recall"),
            None,
        )
        .await
        .0,
        200
    );
    let recalled_upd = next_message_updated_for(&mut ws2, &batch_notice).await;
    assert_eq!(recalled_upd["message"]["id"], batch_notice);
    assert!(recalled_upd["message"]["personal_agent_retry_input_id"].is_null());
    assert_eq!(
        api_req(
            &base,
            Some(&alice.access),
            Method::POST,
            &format!("/v1/personal-agent/inputs/{in_batch}/retry"),
            None,
        )
        .await
        .0,
        409
    );

    // 5. 停用个人 Agent：使可重试入口同步失效且拒绝重试；因停用中止的在途输入重开后亦不可误重试
    ws_send(&mut ws1, &dm, json!({"client_msg_id": "r-5", "content": "停用前失败"})).await;
    let (_, c_dis) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({"owner_id": &alice.id})),
    )
    .await;
    let in_dis = c_dis["job"]["lease"]["input_id"].as_str().unwrap().to_string();
    let tok_dis = c_dis["job"]["lease"]["token"].as_str().unwrap();
    let (c, f_dis) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok_dis),
        Method::POST,
        &format!("/internal/agent/inputs/{in_dis}/fail"),
        Some(json!({
            "error_code": "upstream_timeout",
            "user_notice": "超时失败",
            "retryable": true
        })),
    )
    .await;
    assert_eq!(c, 200, "{f_dis}");
    let dis_notice = f_dis["notice_message_id"].as_str().unwrap().to_string();

    // 再发一条在途 claimed 输入，然后停用个人 Agent
    ws_send(&mut ws1, &dm, json!({"client_msg_id": "r-6", "content": "在途停用"})).await;
    let (_, c_inflight) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({"owner_id": &alice.id})),
    )
    .await;
    let in_inflight = c_inflight["job"]["lease"]["input_id"].as_str().unwrap().to_string();

    assert_eq!(put_pa(&base, &alice.access, json!({"enabled": false})).await.0, 200);
    let dis_upd = next_message_updated_for(&mut ws2, &dis_notice).await;
    assert_eq!(dis_upd["message"]["id"], dis_notice);
    assert!(dis_upd["message"]["personal_agent_retry_input_id"].is_null());
    assert_eq!(
        api_req(
            &base,
            Some(&alice.access),
            Method::POST,
            &format!("/v1/personal-agent/inputs/{in_dis}/retry"),
            None,
        )
        .await
        .0,
        409
    );

    // 重新启用后，被停用中止的在途输入（last_error='personal_agent_disabled'）仍禁止重试
    assert_eq!(put_pa(&base, &alice.access, json!({"enabled": true})).await.0, 200);
    assert_eq!(
        api_req(
            &base,
            Some(&alice.access),
            Method::POST,
            &format!("/v1/personal-agent/inputs/{in_inflight}/retry"),
            None,
        )
        .await
        .0,
        409
    );
}

/// M-01: finish_input 必须在检查停用状态并落库 failed 之前先完成全部租约所有权与新鲜度校验。
#[tokio::test]
async fn personal_agent_finish_checks_lease_before_disabled_mutation() {
    let (_guard, base, st) = spawn_named_state(&format!("chat_it_pa_m01_{}", uniq())).await;
    let internal = spawn_pa_internal(st.clone(), TEST_SERVICE_TOKEN).await;

    let admin = register(&base, &format!("pm01adm_{}", uniq())).await;
    let alice = register(&base, &format!("pm01a_{}", uniq())).await;
    let (_p, m1) = create_provider_and_model(
        &base,
        &admin.access,
        "P-M01",
        "openai_chat",
        "https://m01.example.com/v1",
        "sk-m01",
        "gpt-m01",
        "llm",
        64_000,
    )
    .await;
    grant_models(&base, &admin.access, &alice.id, &[&m1]).await;
    let dm = put_pa(
        &base,
        &alice.access,
        json!({"enabled": true, "primary_model_id": &m1}),
    )
    .await
    .1["dm_id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut ws = open_ws(&base, &alice).await;
    ws_send(
        &mut ws,
        &dm,
        json!({"client_msg_id": "m01-1", "content": "测试停用前租约校验"}),
    )
    .await;

    let (code, claimed) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({"owner_id": &alice.id})),
    )
    .await;
    assert_eq!(code, 200, "{claimed}");
    let in_id = claimed["job"]["lease"]["input_id"].as_str().unwrap().to_string();
    let in_uuid = Uuid::parse_str(&in_id).unwrap();
    let tok = claimed["job"]["lease"]["token"].as_str().unwrap().to_string();
    let alice_uuid = Uuid::parse_str(&alice.id).unwrap();

    // 模拟停用状态已生效但输入仍处于 claimed（例如 owner/agent 账号被禁用或停用并发竞态）
    sqlx::query("UPDATE personal_agents SET enabled = false WHERE owner_id = $1")
        .bind(alice_uuid)
        .execute(&st.pool)
        .await
        .unwrap();

    // 1) 错误租约令牌：返回 lease_superseded，不将输入改为 failed
    let (code, err) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some("pat_superseded"),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/finish"),
        Some(json!({"base_history_version": 0, "reply": {"content": "x"}})),
    )
    .await;
    assert_eq!(code, 409, "{err}");
    assert_eq!(err["code"], "lease_superseded");

    // 2) 陈旧服务端实例：返回 lease_stale_instance，不将输入改为 failed
    let restarted_st = AppState::new(st.pool.clone(), st.cfg.clone());
    let restarted_internal = spawn_pa_internal(restarted_st, TEST_SERVICE_TOKEN).await;
    let (code, err) = internal_req(
        &restarted_internal,
        Some(TEST_SERVICE_TOKEN),
        Some(&tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/finish"),
        Some(json!({"base_history_version": 0, "reply": {"content": "x"}})),
    )
    .await;
    assert_eq!(code, 409, "{err}");
    assert_eq!(err["code"], "lease_stale_instance");

    // 3) 陈旧恢复代次：返回 lease_stale_epoch，不将输入改为 failed
    sqlx::query("UPDATE agent_inputs SET claim_restore_epoch = claim_restore_epoch - 1 WHERE id = $1")
        .bind(in_uuid)
        .execute(&st.pool)
        .await
        .unwrap();
    let (code, err) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(&tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/finish"),
        Some(json!({"base_history_version": 0, "reply": {"content": "x"}})),
    )
    .await;
    sqlx::query("UPDATE agent_inputs SET claim_restore_epoch = claim_restore_epoch + 1 WHERE id = $1")
        .bind(in_uuid)
        .execute(&st.pool)
        .await
        .unwrap();
    assert_eq!(code, 409, "{err}");
    assert_eq!(err["code"], "lease_stale_epoch");

    // 4) 已过期租约：返回 lease_expired，不将输入改为 failed
    sqlx::query("UPDATE agent_inputs SET lease_expires_at = now() - interval '5 seconds' WHERE id = $1")
        .bind(in_uuid)
        .execute(&st.pool)
        .await
        .unwrap();
    let (code, err) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(&tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/finish"),
        Some(json!({"base_history_version": 0, "reply": {"content": "x"}})),
    )
    .await;
    assert_eq!(code, 409, "{err}");
    assert_eq!(err["code"], "lease_expired");

    // 恢复租约有效期后：5) 历史版本冲突返回 history_version_conflict，仍不篡改 claimed 状态
    sqlx::query("UPDATE agent_inputs SET lease_expires_at = now() + interval '60 seconds' WHERE id = $1")
        .bind(in_uuid)
        .execute(&st.pool)
        .await
        .unwrap();
    let (code, err) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(&tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/finish"),
        Some(json!({"base_history_version": 99, "reply": {"content": "x"}})),
    )
    .await;
    assert_eq!(code, 409, "{err}");
    assert_eq!(err["code"], "history_version_conflict");

    let status_before_valid: String =
        sqlx::query_scalar("SELECT status FROM agent_inputs WHERE id = $1")
            .bind(in_uuid)
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert_eq!(status_before_valid, "claimed");

    // 6) 所有租约校验均通过且 PA 停用：拒绝并置为 failed / personal_agent_disabled
    let (code, err) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(&tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/finish"),
        Some(json!({"base_history_version": 0, "reply": {"content": "x"}})),
    )
    .await;
    assert_eq!(code, 409, "{err}");
    assert_eq!(err["code"], "agent_disabled");

    let (status_after, last_err): (String, Option<String>) =
        sqlx::query_as("SELECT status, last_error FROM agent_inputs WHERE id = $1")
            .bind(in_uuid)
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert_eq!(status_after, "failed");
    assert_eq!(last_err.as_deref(), Some("personal_agent_disabled"));
}

/// H-10: GET /internal/agent/inputs/{input_id} 可选校验 x-agent-lease-token 并返回 lease_matches。
#[tokio::test]
async fn personal_agent_get_input_status_lease_matches() {
    let (_guard, base, st) = spawn_named_state(&format!("chat_it_pa_h10_{}", uniq())).await;
    let internal = spawn_pa_internal(st.clone(), TEST_SERVICE_TOKEN).await;

    let admin = register(&base, &format!("ph10adm_{}", uniq())).await;
    let alice = register(&base, &format!("ph10a_{}", uniq())).await;
    let (_p, m1) = create_provider_and_model(
        &base,
        &admin.access,
        "P-H10",
        "openai_chat",
        "https://h10.example.com/v1",
        "sk-h10",
        "gpt-h10",
        "llm",
        64_000,
    )
    .await;
    grant_models(&base, &admin.access, &alice.id, &[&m1]).await;
    let dm = put_pa(
        &base,
        &alice.access,
        json!({"enabled": true, "primary_model_id": &m1}),
    )
    .await
    .1["dm_id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut ws = open_ws(&base, &alice).await;
    ws_send(
        &mut ws,
        &dm,
        json!({"client_msg_id": "h10-1", "content": "接管核对"}),
    )
    .await;

    // Worker 1 领取
    let (_, c1) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({"worker_id": "w1", "owner_id": &alice.id})),
    )
    .await;
    let in1 = c1["job"]["lease"]["input_id"].as_str().unwrap().to_string();
    let tok1 = c1["job"]["lease"]["token"].as_str().unwrap().to_string();

    // 1) claimed 状态：不传/空白头省略 lease_matches；传 tok1 为 true，传错误 token 为 false
    let (code, no_hdr) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::GET,
        &format!("/internal/agent/inputs/{in1}"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{no_hdr}");
    assert!(no_hdr.get("lease_matches").is_none(), "{no_hdr}");

    let (code, blank_hdr) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some("   "),
        Method::GET,
        &format!("/internal/agent/inputs/{in1}"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{blank_hdr}");
    assert!(blank_hdr.get("lease_matches").is_none(), "{blank_hdr}");

    let (code, match_c1) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(&tok1),
        Method::GET,
        &format!("/internal/agent/inputs/{in1}"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{match_c1}");
    assert_eq!(match_c1["lease_matches"], true);

    let (code, mismatch_c1) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some("pat_other"),
        Method::GET,
        &format!("/internal/agent/inputs/{in1}"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{mismatch_c1}");
    assert_eq!(mismatch_c1["lease_matches"], false);

    // 2) 租约过期后 Worker 2 接管并 finish，状态为 done：tok1 为 false，tok2 为 true，无头省略
    sqlx::query("UPDATE agent_inputs SET lease_expires_at = now() - interval '2 seconds' WHERE id = $1")
        .bind(Uuid::parse_str(&in1).unwrap())
        .execute(&st.pool)
        .await
        .unwrap();
    let (_, c2) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({"worker_id": "w2", "owner_id": &alice.id})),
    )
    .await;
    let tok2 = c2["job"]["lease"]["token"].as_str().unwrap().to_string();
    assert_eq!(
        internal_req(
            &internal,
            Some(TEST_SERVICE_TOKEN),
            Some(&tok2),
            Method::POST,
            &format!("/internal/agent/inputs/{in1}/finish"),
            Some(json!({"base_history_version": 0, "reply": {"content": "Worker 2 完成"}})),
        )
        .await
        .0,
        200
    );

    let (code, done_no_hdr) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::GET,
        &format!("/internal/agent/inputs/{in1}"),
        None,
    )
    .await;
    assert_eq!(code, 200);
    assert!(done_no_hdr.get("lease_matches").is_none(), "{done_no_hdr}");

    let (code, done_w1) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(&tok1),
        Method::GET,
        &format!("/internal/agent/inputs/{in1}"),
        None,
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(done_w1["status"], "done");
    assert_eq!(done_w1["lease_matches"], false);

    let (code, done_w2) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(&tok2),
        Method::GET,
        &format!("/internal/agent/inputs/{in1}"),
        None,
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(done_w2["status"], "done");
    assert_eq!(done_w2["lease_matches"], true);

    // 3) failed 状态也校验 finished_token_hash
    ws_send(
        &mut ws,
        &dm,
        json!({"client_msg_id": "h10-2", "content": "失败核对"}),
    )
    .await;
    let (_, c3) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({"worker_id": "w3", "owner_id": &alice.id})),
    )
    .await;
    let in2 = c3["job"]["lease"]["input_id"].as_str().unwrap().to_string();
    let tok3 = c3["job"]["lease"]["token"].as_str().unwrap().to_string();
    assert_eq!(
        internal_req(
            &internal,
            Some(TEST_SERVICE_TOKEN),
            Some(&tok3),
            Method::POST,
            &format!("/internal/agent/inputs/{in2}/fail"),
            Some(json!({"error_code": "upstream_err"})),
        )
        .await
        .0,
        200
    );
    let (_, fail_w3) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(&tok3),
        Method::GET,
        &format!("/internal/agent/inputs/{in2}"),
        None,
    )
    .await;
    assert_eq!(fail_w3["status"], "failed");
    assert_eq!(fail_w3["lease_matches"], true);
    let (_, fail_w2) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(&tok2),
        Method::GET,
        &format!("/internal/agent/inputs/{in2}"),
        None,
    )
    .await;
    assert_eq!(fail_w2["status"], "failed");
    assert_eq!(fail_w2["lease_matches"], false);
}

/// H-04: 停用个人 Agent 时同时作废 pending 与 claimed 输入，重新启用后绝不消费停用前残留的 pending 输入。
#[tokio::test]
async fn personal_agent_disable_cancels_pending_inputs_across_reenable() {
    let (_guard, base, st) = spawn_named_state(&format!("chat_it_pa_h04_{}", uniq())).await;
    let internal = spawn_pa_internal(st.clone(), TEST_SERVICE_TOKEN).await;

    let admin = register(&base, &format!("ph04adm_{}", uniq())).await;
    let alice = register(&base, &format!("ph04a_{}", uniq())).await;
    let (_p, m1) = create_provider_and_model(
        &base,
        &admin.access,
        "P-H04",
        "openai_chat",
        "https://h04.example.com/v1",
        "sk-h04",
        "gpt-h04",
        "llm",
        64_000,
    )
    .await;
    grant_models(&base, &admin.access, &alice.id, &[&m1]).await;
    let dm = put_pa(
        &base,
        &alice.access,
        json!({"enabled": true, "primary_model_id": &m1}),
    )
    .await
    .1["dm_id"]
        .as_str()
        .unwrap()
        .to_string();
    let alice_uuid = Uuid::parse_str(&alice.id).unwrap();

    let mut ws = open_ws(&base, &alice).await;
    ws_send(
        &mut ws,
        &dm,
        json!({"client_msg_id": "h04-1", "content": "停用前待处理消息"}),
    )
    .await;
    assert_eq!(count_inputs(&st.pool, alice_uuid, None).await, 1);

    // 停用个人 Agent：pending 输入立即标记为 failed / personal_agent_disabled
    assert_eq!(
        put_pa(&base, &alice.access, json!({"enabled": false}))
            .await
            .0,
        200
    );
    assert_eq!(count_inputs(&st.pool, alice_uuid, None).await, 1);
    let (in1_id, st1, err1): (Uuid, String, Option<String>) = sqlx::query_as(
        "SELECT id, status, last_error FROM agent_inputs WHERE owner_id = $1",
    )
    .bind(alice_uuid)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(st1, "failed");
    assert_eq!(err1.as_deref(), Some("personal_agent_disabled"));

    // 重新启用个人 Agent：/claim 不得领取停用前遗留输入，且该输入禁止 retry
    assert_eq!(
        put_pa(&base, &alice.access, json!({"enabled": true}))
            .await
            .0,
        200
    );
    let (code, empty_claim) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({"owner_id": &alice.id})),
    )
    .await;
    assert_eq!(code, 200, "{empty_claim}");
    assert_eq!(empty_claim["claimed"], false);
    assert!(empty_claim["job"].is_null());
    assert_eq!(
        api_req(
            &base,
            Some(&alice.access),
            Method::POST,
            &format!("/v1/personal-agent/inputs/{in1_id}/retry"),
            None,
        )
        .await
        .0,
        409
    );

    // 重新启用后的新消息正常入队与领取
    ws_send(
        &mut ws,
        &dm,
        json!({"client_msg_id": "h04-2", "content": "重开后新消息"}),
    )
    .await;
    let (code, new_claim) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({"owner_id": &alice.id})),
    )
    .await;
    assert_eq!(code, 200, "{new_claim}");
    assert_eq!(new_claim["claimed"], true);
    assert_ne!(new_claim["job"]["lease"]["input_id"], in1_id.to_string());
    assert_eq!(count_inputs(&st.pool, alice_uuid, None).await, 2);
}

/// L-04: 管理员更新或删除供应商/模型时，必须在提交后向所有受影响用户（含授权表与 personal_agents 模型引用）
/// 发送 `personal_agent` WS 失效通知，且不误发给无关用户。
#[tokio::test]
async fn personal_agent_admin_provider_model_mutations_notify_affected_users() {
    let (_guard, base, st) = spawn_named_state(&format!("chat_it_pa_l04_{}", uniq())).await;
    st.personal_agent.set_master_key(Some(
        chat_server::personal_agent::MasterKey::parse(TEST_MASTER_KEY_HEX).unwrap(),
    ));

    let admin = register(&base, &format!("pl04adm_{}", uniq())).await;
    let alice = register(&base, &format!("pl04a_{}", uniq())).await;
    let bob = register(&base, &format!("pl04b_{}", uniq())).await;
    let carol = register(&base, &format!("pl04c_{}", uniq())).await;

    let (p1, m1) = create_provider_and_model(
        &base,
        &admin.access,
        "L04-P1",
        "openai_chat",
        "https://l04p1.example.com/v1",
        "sk-l04-p1",
        "gpt-l04-1",
        "llm",
        64_000,
    )
    .await;
    let (_p2, m2) = create_provider_and_model(
        &base,
        &admin.access,
        "L04-P2",
        "openai_chat",
        "https://l04p2.example.com/v1",
        "sk-l04-p2",
        "gpt-l04-2",
        "llm",
        64_000,
    )
    .await;

    // Alice 仅持有 m1 授权；Bob 在 personal_agents 中引用 m1（即使随后撤销授权，仍保留 primary_model_id = m1）；
    // Carol 仅持有 m2，与 p1/m1 完全无关。
    grant_models(&base, &admin.access, &alice.id, &[&m1]).await;
    grant_models(&base, &admin.access, &bob.id, &[&m1]).await;
    grant_models(&base, &admin.access, &carol.id, &[&m2]).await;

    assert_eq!(
        put_pa(
            &base,
            &bob.access,
            json!({ "enabled": true, "primary_model_id": &m1 }),
        )
        .await
        .0,
        200
    );
    assert_eq!(
        api_req(
            &base,
            Some(&admin.access),
            Method::DELETE,
            &format!("/v1/admin/personal-agent/users/{}/models/{m1}", bob.id),
            None,
        )
        .await
        .0,
        204
    );

    let mut ws_alice = open_ws(&base, &alice).await;
    let mut ws_bob = open_ws(&base, &bob).await;
    let mut ws_carol = open_ws(&base, &carol).await;

    async fn assert_pa_invalidate<S>(ws: &mut S, label: &str)
    where
        S: StreamExt<Item = Result<WsMsg, tokio_tungstenite::tungstenite::Error>> + Unpin,
    {
        let frame = tokio::time::timeout(Dur::from_secs(2), next_of(ws, "invalidate"))
            .await
            .unwrap_or_else(|_| panic!("{label} timed out waiting for invalidate"));
        assert_eq!(frame["what"], "personal_agent", "{label}: {frame}");
    }

    async fn assert_no_ws_frame<S>(ws: &mut S, label: &str)
    where
        S: StreamExt<Item = Result<WsMsg, tokio_tungstenite::tungstenite::Error>> + Unpin,
    {
        let got = tokio::time::timeout(Dur::from_millis(200), ws.next()).await;
        assert!(got.is_err(), "{label} unexpectedly received frame: {got:?}");
    }

    // 1. update_model -> 通知 Alice（grant）与 Bob（personal_agents.primary_model_id），不通知 Carol
    assert_eq!(
        api_req(
            &base,
            Some(&admin.access),
            Method::PUT,
            &format!("/v1/admin/personal-agent/models/{m1}"),
            Some(json!({ "display_name": "L04-Renamed-Model" })),
        )
        .await
        .0,
        200
    );
    assert_pa_invalidate(&mut ws_alice, "alice update_model").await;
    assert_pa_invalidate(&mut ws_bob, "bob update_model").await;
    assert_no_ws_frame(&mut ws_carol, "carol update_model").await;

    // 2. update_provider -> 通知 Alice 与 Bob，不通知 Carol
    assert_eq!(
        api_req(
            &base,
            Some(&admin.access),
            Method::PUT,
            &format!("/v1/admin/personal-agent/providers/{p1}"),
            Some(json!({ "name": "L04-P1-Renamed" })),
        )
        .await
        .0,
        200
    );
    assert_pa_invalidate(&mut ws_alice, "alice update_provider").await;
    assert_pa_invalidate(&mut ws_bob, "bob update_provider").await;
    assert_no_ws_frame(&mut ws_carol, "carol update_provider").await;

    // 3. delete_model -> 提交前收集受影响用户并在提交后通知 Alice 与 Bob（随后 ON DELETE CASCADE/SET NULL 清掉关联），不通知 Carol
    assert_eq!(
        api_req(
            &base,
            Some(&admin.access),
            Method::DELETE,
            &format!("/v1/admin/personal-agent/models/{m1}"),
            None,
        )
        .await
        .0,
        204
    );
    assert_pa_invalidate(&mut ws_alice, "alice delete_model").await;
    assert_pa_invalidate(&mut ws_bob, "bob delete_model").await;
    assert_no_ws_frame(&mut ws_carol, "carol delete_model").await;

    // 4. 在 p1 下新建 m3 并授权给 Alice + 设为 Bob summary_model_id（via m2 primary + m3 summary），验证 delete_provider
    let (c, m3_resp) = api_req(
        &base,
        Some(&admin.access),
        Method::POST,
        "/v1/admin/personal-agent/models",
        Some(json!({
            "provider_id": &p1,
            "model_id": "gpt-l04-3",
            "model_kind": "llm",
            "protocol": "openai_chat",
            "context_limit": 64_000,
        })),
    )
    .await;
    assert_eq!(c, 201, "{m3_resp}");
    let m3 = m3_resp["id"].as_str().unwrap().to_string();
    grant_models(&base, &admin.access, &alice.id, &[&m3]).await;
    assert_pa_invalidate(&mut ws_alice, "alice grant m3").await;
    grant_models(&base, &admin.access, &bob.id, &[&m3]).await;
    assert_pa_invalidate(&mut ws_bob, "bob grant m3").await;
    assert_eq!(
        put_pa(&base, &bob.access, json!({ "summary_model_id": &m3 }))
            .await
            .0,
        200
    );
    // put_pa 会广播 friends / conversations / personal_agent，先排空直到看到 personal_agent
    tokio::time::timeout(Dur::from_secs(2), async {
        loop {
            let frame = next_of(&mut ws_bob, "invalidate").await;
            if frame["what"] == "personal_agent" {
                break;
            }
        }
    })
    .await
    .expect("bob set summary m3 timed out waiting for personal_agent invalidate");
    // 撤销 Bob 的 m3 grant 后，仅靠 personal_agents.summary_model_id 仍应收到 delete_provider 通知
    assert_eq!(
        api_req(
            &base,
            Some(&admin.access),
            Method::DELETE,
            &format!("/v1/admin/personal-agent/users/{}/models/{m3}", bob.id),
            None,
        )
        .await
        .0,
        204
    );
    assert_pa_invalidate(&mut ws_bob, "bob revoke m3").await;

    assert_eq!(
        api_req(
            &base,
            Some(&admin.access),
            Method::DELETE,
            &format!("/v1/admin/personal-agent/providers/{p1}"),
            None,
        )
        .await
        .0,
        204
    );
    assert_pa_invalidate(&mut ws_alice, "alice delete_provider").await;
    assert_pa_invalidate(&mut ws_bob, "bob delete_provider").await;
    assert_no_ws_frame(&mut ws_carol, "carol delete_provider").await;
}

/// M-02：模型供应商 base_url（默认允许内网、PA_ALLOW_PRIVATE_MODEL_URLS=false 拒绝私网、
/// 元数据/特殊 IP/查询串/片段无条件拒绝）与 extra_config（16 KiB、深度<=8、嵌套敏感键、CRLF 请求头）校验。
#[tokio::test]
async fn personal_agent_provider_url_and_extra_config_hardening() {
    let (_guard, base, st) = spawn_named_state(&format!("chat_it_pa_m02_{}", uniq())).await;
    let admin = register(&base, &format!("pm02adm_{}", uniq())).await;

    // 默认允许私有/本地地址（兼容内网 Ollama/vLLM）
    assert!(st.allow_private_model_urls.load(std::sync::atomic::Ordering::Relaxed));
    let (code, local_ok) = api_req(
        &base,
        Some(&admin.access),
        Method::POST,
        "/v1/admin/personal-agent/providers",
        Some(json!({
            "name": "M02-Local",
            "protocol": "openai_chat",
            "base_url": "http://127.0.0.1:11434/v1/",
            "extra_config": {
                "headers": { "X-Custom-Header": "safe-value" },
                "reasoning_effort": "medium"
            }
        })),
    )
    .await;
    assert_eq!(code, 201, "{local_ok}");
    let local_id = local_ok["id"].as_str().unwrap().to_string();

    // 即使 allow_private_model_urls=true，以下地址也必须无条件拒绝
    for bad_url in [
        "https://api.example.com/v1?k=v",
        "https://api.example.com/v1#frag",
        "http://metadata.google.internal/computeMetadata/v1",
        "http://metadata.google.internal./computeMetadata/v1",
        "http://metadata.goog/v1",
        "http://instance-data./v1",
        "http://169.254.169.254/latest/meta-data",
        "http://[::ffff:169.254.169.254]/latest/meta-data",
        "http://[::ffff:0.0.0.0]/v1",
        "http://[fd00:ec2::254]/v1",
        "http://[fe80::1]/v1",
        "http://0.0.0.0/v1",
        "http://[::]/v1",
    ] {
        let (c, err) = api_req(
            &base,
            Some(&admin.access),
            Method::POST,
            "/v1/admin/personal-agent/providers",
            Some(json!({
                "name": "BadUrl",
                "protocol": "openai_chat",
                "base_url": bad_url,
            })),
        )
        .await;
        assert_eq!(c, 400, "url {bad_url} should be rejected: {err}");
    }

    // extra_config 校验：>16 KiB、深度 > 8、嵌套敏感键、CRLF header 均拒绝（create 与 update）
    let mut deep = json!("too-deep");
    for i in (1..=9).rev() {
        deep = json!({ format!("l{i}"): deep });
    }
    let bad_extras = vec![
        json!({ "blob": "x".repeat(17 * 1024) }),
        deep,
        json!({ "headers": { "X-Api-Key": "secret" } }),
        json!({ "headers": { "X-Goog-Api-Key": "secret" } }),
        json!({ "headers": { "X-Agent-Lease-Token": "secret" } }),
        json!({ "headers": { "Proxy-Authorization": "Basic abc" } }),
        json!({ "headers": { "Cookie": "sid=123" } }),
        json!({ "extra_body": { "nested": { "authorization": "Bearer xyz" } } }),
        json!({ "headers": { "X-Test": "v1\r\nX-Injected: v2" } }),
        json!({ "headers": { "X-Bad\nName": "v1" } }),
    ];
    for extra in bad_extras {
        let (c, err) = api_req(
            &base,
            Some(&admin.access),
            Method::POST,
            "/v1/admin/personal-agent/providers",
            Some(json!({
                "name": "BadExtra",
                "protocol": "openai_chat",
                "base_url": "https://api.example.com/v1",
                "extra_config": &extra,
            })),
        )
        .await;
        assert_eq!(c, 400, "create extra {extra} should fail: {err}");

        let (c_upd, err_upd) = api_req(
            &base,
            Some(&admin.access),
            Method::PUT,
            &format!("/v1/admin/personal-agent/providers/{local_id}"),
            Some(json!({ "extra_config": &extra })),
        )
        .await;
        assert_eq!(c_upd, 400, "update extra {extra} should fail: {err_upd}");
    }

    // 关闭 allow_private_model_urls 后，拒绝私网/回环/本地域名，仍允许公网 HTTPS
    st.allow_private_model_urls
        .store(false, std::sync::atomic::Ordering::Relaxed);
    for priv_url in [
        "http://127.0.0.1:11434/v1",
        "http://[::ffff:127.0.0.1]:11434/v1",
        "http://10.0.0.5:8000/v1",
        "http://ollama.local/v1",
        "http://vllm.internal/v1",
        "http://localhost:11434/v1",
    ] {
        let (c, err) = api_req(
            &base,
            Some(&admin.access),
            Method::POST,
            "/v1/admin/personal-agent/providers",
            Some(json!({
                "name": "PrivDenied",
                "protocol": "openai_chat",
                "base_url": priv_url,
            })),
        )
        .await;
        assert_eq!(c, 400, "private url {priv_url} should fail: {err}");
    }

    let (c_pub, pub_resp) = api_req(
        &base,
        Some(&admin.access),
        Method::PUT,
        &format!("/v1/admin/personal-agent/providers/{local_id}"),
        Some(json!({ "base_url": "https://api.openai.com/v1/" })),
    )
    .await;
    assert_eq!(c_pub, 200, "{pub_resp}");
    assert_eq!(pub_resp["base_url"], "https://api.openai.com/v1");
}

/// M-07：共群同一语音消息的转写按 (message_id, owner_id) 隔离，互不覆盖、互不泄漏，
/// 删除其中一个 owner 时仅级联清除该 owner 的转写而保留另一 owner 的转写。
#[tokio::test]
async fn personal_agent_shared_group_transcripts_isolated_per_owner() {
    let (_guard, base, st) = spawn_named_state(&format!("chat_it_pa_m07_{}", uniq())).await;
    let internal = spawn_pa_internal(st.clone(), TEST_SERVICE_TOKEN).await;

    let admin = register(&base, &format!("pm07adm_{}", uniq())).await;
    let alice = register(&base, &format!("pm07a_{}", uniq())).await;
    let bob = register(&base, &format!("pm07b_{}", uniq())).await;
    let carol = register(&base, &format!("pm07c_{}", uniq())).await;

    befriend(&base, &alice, &bob).await;
    befriend(&base, &alice, &carol).await;
    let grp = mk_group(&base, &alice, &[bob.id.clone(), carol.id.clone()]).await;

    let (_p_llm, m_llm) = create_provider_and_model(
        &base,
        &admin.access,
        "M07-LLM",
        "openai_chat",
        "https://m07llm.example.com/v1",
        "sk-m07-llm",
        "gpt-4o",
        "llm",
        64_000,
    )
    .await;
    let (_p_stt, m_stt) = create_provider_and_model(
        &base,
        &admin.access,
        "M07-STT",
        "openai_stt",
        "https://m07stt.example.com/v1",
        "sk-m07-stt",
        "whisper-1",
        "stt",
        0,
    )
    .await;
    grant_models(&base, &admin.access, &alice.id, &[&m_llm, &m_stt]).await;
    grant_models(&base, &admin.access, &bob.id, &[&m_llm, &m_stt]).await;

    let dm_a = put_pa(
        &base,
        &alice.access,
        json!({ "enabled": true, "primary_model_id": &m_llm, "stt_model_id": &m_stt }),
    )
    .await
    .1["dm_id"]
        .as_str()
        .unwrap()
        .to_string();
    let dm_b = put_pa(
        &base,
        &bob.access,
        json!({ "enabled": true, "primary_model_id": &m_llm, "stt_model_id": &m_stt }),
    )
    .await
    .1["dm_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Carol 在共群发一条语音消息
    let mut ws_c = open_ws(&base, &carol).await;
    let voice_att = upload_voice(&base, &grp, &carol.access, "3100").await;
    let shared_voice = ws_send(
        &mut ws_c,
        &grp,
        json!({ "client_msg_id": "m07-grp-voice", "content": "", "attachment_id": &voice_att }),
    )
    .await;
    let voice_msg_id = shared_voice["id"].as_str().unwrap().to_string();

    // Alice 与 Bob 分别在各自个人 Agent DM 发一条消息以获得活跃租约
    let mut ws_a = open_ws(&base, &alice).await;
    let mut ws_b = open_ws(&base, &bob).await;
    ws_send(
        &mut ws_a,
        &dm_a,
        json!({ "client_msg_id": "m07-a-1", "content": "查一下群里语音" }),
    )
    .await;
    ws_send(
        &mut ws_b,
        &dm_b,
        json!({ "client_msg_id": "m07-b-1", "content": "我也看下群里语音" }),
    )
    .await;

    let (ca, claim_a) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({ "worker_id": "m07-wa", "owner_id": &alice.id })),
    )
    .await;
    assert_eq!(ca, 200, "{claim_a}");
    let input_a = claim_a["job"]["lease"]["input_id"]
        .as_str()
        .unwrap()
        .to_string();
    let tok_a = claim_a["job"]["lease"]["token"]
        .as_str()
        .unwrap()
        .to_string();

    let (cb, claim_b) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({ "worker_id": "m07-wb", "owner_id": &bob.id })),
    )
    .await;
    assert_eq!(cb, 200, "{claim_b}");
    let input_b = claim_b["job"]["lease"]["input_id"]
        .as_str()
        .unwrap()
        .to_string();
    let tok_b = claim_b["job"]["lease"]["token"]
        .as_str()
        .unwrap()
        .to_string();

    // Alice 保存转写后，Bob 读取同一消息不应看到 Alice 的转写
    let (c, tr_a) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(&tok_a),
        Method::PUT,
        &format!("/internal/agent/inputs/{input_a}/messages/{voice_msg_id}/transcript"),
        Some(json!({ "transcript": "Alice 中文转写", "language": "zh", "model_id": &m_stt })),
    )
    .await;
    assert_eq!(c, 200, "{tr_a}");

    let (c, msg_b_before) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(&tok_b),
        Method::GET,
        &format!("/internal/agent/inputs/{input_b}/messages/{voice_msg_id}"),
        None,
    )
    .await;
    assert_eq!(c, 200, "{msg_b_before}");
    assert!(msg_b_before["transcript"].is_null(), "{msg_b_before}");

    // Bob 保存独立转写后，双方读取与搜索各自只看到自己的转写
    let (c, tr_b) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(&tok_b),
        Method::PUT,
        &format!("/internal/agent/inputs/{input_b}/messages/{voice_msg_id}/transcript"),
        Some(json!({ "transcript": "Bob English transcript", "language": "en", "model_id": &m_stt })),
    )
    .await;
    assert_eq!(c, 200, "{tr_b}");

    let (_, msg_a) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(&tok_a),
        Method::GET,
        &format!("/internal/agent/inputs/{input_a}/messages/{voice_msg_id}"),
        None,
    )
    .await;
    assert_eq!(msg_a["transcript"], "Alice 中文转写");

    let (_, msg_b) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(&tok_b),
        Method::GET,
        &format!("/internal/agent/inputs/{input_b}/messages/{voice_msg_id}"),
        None,
    )
    .await;
    assert_eq!(msg_b["transcript"], "Bob English transcript");

    let (_, search_a) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(&tok_a),
        Method::GET,
        &format!("/internal/agent/inputs/{input_a}/messages/search?conversation_id={grp}&kind=audio"),
        None,
    )
    .await;
    assert_eq!(search_a["messages"][0]["transcript"], "Alice 中文转写");

    let (_, search_b) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(&tok_b),
        Method::GET,
        &format!("/internal/agent/inputs/{input_b}/messages/search?conversation_id={grp}&kind=audio"),
        None,
    )
    .await;
    assert_eq!(search_b["messages"][0]["transcript"], "Bob English transcript");

    // 级联删除 Alice 的 personal_agents 行后，仅清理 Alice 的转写，Bob 的转写必须保留
    sqlx::query("DELETE FROM personal_agents WHERE owner_id = $1")
        .bind(Uuid::parse_str(&alice.id).unwrap())
        .execute(&st.pool)
        .await
        .unwrap();

    let remaining_rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT owner_id, transcript
           FROM agent_message_transcripts
          WHERE message_id = $1",
    )
    .bind(Uuid::parse_str(&voice_msg_id).unwrap())
    .fetch_all(&st.pool)
    .await
    .unwrap();
    assert_eq!(
        remaining_rows,
        vec![(
            Uuid::parse_str(&bob.id).unwrap(),
            "Bob English transcript".to_string()
        )]
    );

    let (_, msg_b_after_cascade) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(&tok_b),
        Method::GET,
        &format!("/internal/agent/inputs/{input_b}/messages/{voice_msg_id}"),
        None,
    )
    .await;
    assert_eq!(msg_b_after_cascade["transcript"], "Bob English transcript");
}
