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

#[tokio::test]
async fn admin_rejects_non_human_admin_and_protects_last_human_admin() {
    let (_guard, base, st) =
        spawn_named_state(&format!("chat_t_adm_nonhuman_{}", uniq())).await;
    let c = http();

    let admin = register(&base, &format!("ad_nh_{}", uniq())).await;

    // 1) 创建个人 Agent（bot）、普通机器人（bot）、以及 supervisor 账号
    let pa: Value = c
        .put(format!("{base}/v1/personal-agent"))
        .header("authorization", authz(&admin.access))
        .json(&json!({"enabled": true, "display_name": "AgentNonHuman"}))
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
            "username": format!("bot_nh_{}", uniq()),
            "display_name": "BotNonHuman",
            "webhook_url": ""
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bot_res.status(), 200);
    let bot: Value = bot_res.json().await.unwrap();
    let bot_id = bot["id"].as_str().unwrap().to_string();

    let sup_id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO users (id, username, display_name, password_hash, account_kind)
         VALUES ($1, $2, 'SupNonHuman', '!', 'supervisor')",
    )
    .bind(sup_id)
    .bind(format!("sup_nh_{}", uniq()))
    .execute(&st.pool)
    .await
    .unwrap();

    // 2) 非人类账号不能被任命为管理员 → 400
    for non_human_id in [&pa_user_id, &bot_id, &sup_id.to_string()] {
        let r = c
            .post(format!("{base}/v1/admin/users/{non_human_id}/role"))
            .header("authorization", authz(&admin.access))
            .json(&json!({"role": "admin"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400);
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["error"], "非人类账号不能设为管理员");
    }

    // 3) 模拟历史异常数据：bot 与 supervisor 被直接标成 role='admin'，且另有 1 名已禁用人类 admin
    let bot_uuid = uuid::Uuid::parse_str(&bot_id).unwrap();
    sqlx::query("UPDATE users SET role = 'admin' WHERE id = ANY($1)")
        .bind(&[bot_uuid, sup_id])
        .execute(&st.pool)
        .await
        .unwrap();

    let disabled_human = register(&base, &format!("ad_dis_{}", uniq())).await;
    let disabled_uuid = uuid::Uuid::parse_str(&disabled_human.id).unwrap();
    sqlx::query("UPDATE users SET role = 'admin', disabled_at = now() WHERE id = $1")
        .bind(disabled_uuid)
        .execute(&st.pool)
        .await
        .unwrap();

    // admin_overview 只统计人类 admin（含已禁用人类共 2 名，不计入 bot/supervisor）
    let ov: Value = c
        .get(format!("{base}/v1/admin/overview"))
        .header("authorization", authz(&admin.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ov["admin_count"], 2);

    // require_admin 门禁必须拒绝持有 token 的非人类 admin
    for non_human_uuid in [bot_uuid, sup_id] {
        let (forged_access, _) =
            chat_server::auth::mint_access(non_human_uuid, 0, None, &st.cfg.jwt_secret).unwrap();
        let r = c
            .get(format!("{base}/v1/admin/overview"))
            .header("authorization", authz(&forged_access))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403);
    }

    // 4) 仅剩 1 名可用人类管理员时，即使存在 bot/supervisor admin，也不允许降权最后一名人类管理员
    let r = c
        .post(format!("{base}/v1/admin/users/{}/role", admin.id))
        .header("authorization", authz(&admin.access))
        .json(&json!({"role": "user"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["error"], "至少保留一名可用管理员");

    // 5) 允许管理员把历史异常的非人类 admin 降回 user（204）
    for non_human_uuid in [bot_uuid, sup_id] {
        let r = c
            .post(format!("{base}/v1/admin/users/{non_human_uuid}/role"))
            .header("authorization", authz(&admin.access))
            .json(&json!({"role": "user"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 204);

        let role: String = sqlx::query_scalar("SELECT role FROM users WHERE id = $1")
            .bind(non_human_uuid)
            .fetch_one(&st.pool)
            .await
            .unwrap();
        assert_eq!(role, "user");
    }
}

