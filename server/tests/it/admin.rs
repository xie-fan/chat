use super::*;

// ---------- 管理员/账号角色 ----------

#[tokio::test]
async fn admin_rules() {
    let (_guard, base) = spawn_named_db(&format!("chat_t_adm_{}", uniq())).await;
    let c = http();

    // 首个注册用户 = admin；其余为 user
    let a = register(&base, &format!("ad_{}", uniq())).await;
    let b = register(&base, &format!("bu_{}", uniq())).await;
    let c3 = register(&base, &format!("cu_{}", uniq())).await;
    assert_eq!(me(&base, &a).await["role"], "admin");
    assert_eq!(me(&base, &b).await["role"], "user");

    // 普通用户访问 admin API → 403
    let r = c
        .get(format!("{base}/v1/admin/overview"))
        .header("authorization", authz(&b.access))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);

    // admin overview
    let r = c
        .get(format!("{base}/v1/admin/overview"))
        .header("authorization", authz(&a.access))
        .send()
        .await
        .unwrap();
    let st_code = r.status();
    let ov: Value = r.json().await.unwrap();
    eprintln!("overview -> {st_code} body={ov}");
    assert_eq!(st_code, 200);
    assert_eq!(ov["user_count"], 3);
    assert_eq!(ov["admin_count"], 1);

    // 任命 c3 为管理员 → 管理员账号不可禁用
    let r = c
        .post(format!("{base}/v1/admin/users/{}/role", c3.id))
        .header("authorization", authz(&a.access))
        .json(&json!({"role": "admin"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let r = c
        .post(format!("{base}/v1/admin/users/{}/disable", c3.id))
        .header("authorization", authz(&a.access))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);

    // 禁用 b → 立即全线拒绝（REST/登录/搜索排除），数据保留
    let r = c
        .post(format!("{base}/v1/admin/users/{}/disable", b.id))
        .header("authorization", authz(&a.access))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let r = c
        .get(format!("{base}/v1/users/me"))
        .header("authorization", authz(&b.access))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = c
        .post(format!("{base}/v1/auth/login"))
        .json(&json!({"username": b.username, "password": "secret123"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    // ws ticket 也被拒
    let r = c
        .get(format!("{base}/v1/ws/ticket"))
        .header("authorization", authz(&b.access))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    // 搜索排除
    let found: Value = c
        .get(format!("{base}/v1/users/search?q={}", b.username))
        .header("authorization", authz(&a.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(found.as_array().unwrap().len(), 0);

    // 启用 → 账号恢复，但旧 token 已在禁用时随 session_version 作废，必须重新登录
    let r = c
        .post(format!("{base}/v1/admin/users/{}/enable", b.id))
        .header("authorization", authz(&a.access))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let r = c
        .get(format!("{base}/v1/users/me"))
        .header("authorization", authz(&b.access))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = c
        .post(format!("{base}/v1/auth/login"))
        .json(&json!({"username": b.username, "password": "secret123"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // 撤销 a 的管理员（还有 c3）→ 成功；a 失去 admin 访问权
    let r = c
        .post(format!("{base}/v1/admin/users/{}/role", a.id))
        .header("authorization", authz(&a.access))
        .json(&json!({"role": "user"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let r = c
        .get(format!("{base}/v1/admin/overview"))
        .header("authorization", authz(&a.access))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);

    // 末位保护：c3 是最后一个管理员，撤销自己 → 400
    let r = c
        .post(format!("{base}/v1/admin/users/{}/role", c3.id))
        .header("authorization", authz(&c3.access))
        .json(&json!({"role": "user"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);

    // 重置密码：旧密码死、新密码活
    let r = c
        .post(format!("{base}/v1/admin/users/{}/password", b.id))
        .header("authorization", authz(&c3.access))
        .json(&json!({"password": "newpass999"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let r = c
        .post(format!("{base}/v1/auth/login"))
        .json(&json!({"username": b.username, "password": "secret123"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = c
        .post(format!("{base}/v1/auth/login"))
        .json(&json!({"username": b.username, "password": "newpass999"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
}

#[tokio::test]
async fn admin_users_human_only_filter() {
    let (_guard, base) = spawn_named_db(&format!("chat_t_adm_human_{}", uniq())).await;
    let c = http();

    // 顺序：admin -> 个人 Agent（bot）-> 普通机器人（bot）-> bob（human），确保非真人账号夹在分页中间
    let admin = register(&base, &format!("ad_h_{}", uniq())).await;
    let pa: Value = c
        .put(format!("{base}/v1/personal-agent"))
        .header("authorization", authz(&admin.access))
        .json(&json!({"enabled": true, "display_name": "AgentFilterTarget"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pa_user_id = pa["agent_user_id"].as_str().unwrap().to_string();

    let bot_res = c
        .post(format!("{base}/v1/bots"))
        .header("authorization", authz(&admin.access))
        .json(&json!({
            "username": format!("bot_h_{}", uniq()),
            "display_name": "BotFilterTarget",
            "webhook_url": ""
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bot_res.status(), 200);
    let bot: Value = bot_res.json().await.unwrap();
    let bot_id = bot["id"].as_str().unwrap().to_string();

    let bob = register(&base, &format!("bob_h_{}", uniq())).await;

    // 默认查询保留原有约定：返回全部账号（含个人 Agent 与机器人）
    let all: Vec<Value> = c
        .get(format!("{base}/v1/admin/users"))
        .header("authorization", authz(&admin.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let all_ids: Vec<&str> = all.iter().map(|u| u["id"].as_str().unwrap()).collect();
    assert_eq!(
        all_ids,
        vec![
            admin.id.as_str(),
            pa_user_id.as_str(),
            bot_id.as_str(),
            bob.id.as_str()
        ]
    );

    // human_only=true / 1：仅返回真人账号，先过滤再分页
    for param in ["human_only=true", "human_only=1"] {
        let humans: Vec<Value> = c
            .get(format!("{base}/v1/admin/users?{param}"))
            .header("authorization", authz(&admin.access))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ids: Vec<&str> = humans.iter().map(|u| u["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec![admin.id.as_str(), bob.id.as_str()]);
    }

    // 分页：无 human_only 时 offset=1 落在个人 Agent；加 human_only=true 时 offset=1 落在 bob
    let page_all: Vec<Value> = c
        .get(format!("{base}/v1/admin/users?offset=1"))
        .header("authorization", authz(&admin.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page_all[0]["id"].as_str().unwrap(), pa_user_id);

    let page_human: Vec<Value> = c
        .get(format!("{base}/v1/admin/users?offset=1&human_only=true"))
        .header("authorization", authz(&admin.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let page_human_ids: Vec<&str> = page_human
        .iter()
        .map(|u| u["id"].as_str().unwrap())
        .collect();
    assert_eq!(page_human_ids, vec![bob.id.as_str()]);

    // 搜索路径同样遵循 human_only 先过滤再分页
    let search_all: Vec<Value> = c
        .get(format!("{base}/v1/admin/users?q=FilterTarget"))
        .header("authorization", authz(&admin.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(search_all.len(), 2);

    let search_human_none: Vec<Value> = c
        .get(format!(
            "{base}/v1/admin/users?q=FilterTarget&human_only=true"
        ))
        .header("authorization", authz(&admin.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(search_human_none.is_empty());

    let search_human_bob: Vec<Value> = c
        .get(format!(
            "{base}/v1/admin/users?q={}&human_only=true",
            bob.username
        ))
        .header("authorization", authz(&admin.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(search_human_bob.len(), 1);
    assert_eq!(search_human_bob[0]["id"].as_str().unwrap(), bob.id);
}
