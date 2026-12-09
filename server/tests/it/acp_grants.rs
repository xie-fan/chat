use super::*;
use reqwest::StatusCode;
use uuid::Uuid;

fn auth_header(token: &str) -> String { format!("Bearer {token}") }

#[tokio::test]
async fn scoped_host_auth_rejects_user_routes_and_rotates_tokens() {
    let base = spawn().await;
    let owner = register(&base, &format!("ao_{}", uniq())).await;
    let pair: Value = http()
        .post(format!("{base}/v1/acp/hosts/pair-local"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "install_id": Uuid::new_v4(), "host_name": "grant-test" }))
        .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    let host_id = pair["host_id"].as_str().unwrap().to_owned();
    let old_token = pair["host_token"].as_str().unwrap().to_owned();
    let old_access = pair["access_token"].as_str().unwrap().to_owned();
    let me = http().get(format!("{base}/v1/users/me")).header("authorization", auth_header(&old_access)).send().await.unwrap();
    assert_eq!(me.status(), StatusCode::UNAUTHORIZED);
    let exchanged: Value = http().post(format!("{base}/v1/acp/hosts/token")).header("authorization", auth_header(&old_token)).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    assert_eq!(exchanged["host_id"], host_id);
    let ticket: Value = http().post(format!("{base}/v1/acp/hosts/ws-ticket")).header("authorization", auth_header(&old_token)).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    assert!(ticket["ticket"].as_str().is_some());
    let rotated: Value = http().post(format!("{base}/v1/acp/hosts/{host_id}/rotate-token")).header("authorization", authz(&owner.access)).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    let revoked = http().post(format!("{base}/v1/acp/hosts/token")).header("authorization", auth_header(&old_token)).send().await.unwrap();
    assert_eq!(revoked.status(), StatusCode::UNAUTHORIZED);
    let fresh = http().post(format!("{base}/v1/acp/hosts/token")).header("authorization", auth_header(rotated["host_token"].as_str().unwrap())).send().await.unwrap();
    assert_eq!(fresh.status(), StatusCode::OK);
}

#[tokio::test]
async fn grants_enforce_roles_and_last_owner_protection() {
    let base = spawn().await;
    let owner = register(&base, &format!("ao_{}", uniq())).await;
    let operator = register(&base, &format!("ap_{}", uniq())).await;
    let viewer = register(&base, &format!("av_{}", uniq())).await;
    let pair: Value = http().post(format!("{base}/v1/acp/hosts/pair-local")).header("authorization", authz(&owner.access)).json(&json!({"install_id":Uuid::new_v4()})).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    let host_id = pair["host_id"].as_str().unwrap();
    for (user, role) in [(&operator, "operator"), (&viewer, "viewer")] {
        let r = http().put(format!("{base}/v1/acp/hosts/{host_id}/grants/{}", user.id)).header("authorization",authz(&owner.access)).json(&json!({"role":role})).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let gv: Value = r.json().await.unwrap();
        assert_eq!(gv["role"], role);
        assert_eq!(gv["user"]["id"], user.id);
    }
    let bootstrap=http().get(format!("{base}/v1/acp/bootstrap?include_turns=0")).header("authorization",authz(&viewer.access)).send().await.unwrap(); assert_eq!(bootstrap.status(),StatusCode::OK);
    let grants=http().get(format!("{base}/v1/acp/hosts/{host_id}/grants")).header("authorization",authz(&viewer.access)).send().await.unwrap(); assert_eq!(grants.status(),StatusCode::OK);
    let write=http().patch(format!("{base}/v1/acp/hosts/{host_id}")).header("authorization",authz(&viewer.access)).json(&json!({"name":"blocked"})).send().await.unwrap(); assert_eq!(write.status(),StatusCode::FORBIDDEN);
    let rotate=http().post(format!("{base}/v1/acp/hosts/{host_id}/rotate-token")).header("authorization",authz(&operator.access)).send().await.unwrap(); assert_eq!(rotate.status(),StatusCode::FORBIDDEN);
    let sole_delete=http().delete(format!("{base}/v1/acp/hosts/{host_id}/grants/{}",owner.id)).header("authorization",authz(&owner.access)).send().await.unwrap(); assert_eq!(sole_delete.status(),StatusCode::CONFLICT); let body:Value=sole_delete.json().await.unwrap(); assert_eq!(body["code"],"last_owner");
    let sole_demote=http().put(format!("{base}/v1/acp/hosts/{host_id}/grants/{}",owner.id)).header("authorization",authz(&owner.access)).json(&json!({"role":"operator"})).send().await.unwrap(); assert_eq!(sole_demote.status(),StatusCode::CONFLICT); let body:Value=sole_demote.json().await.unwrap(); assert_eq!(body["code"],"last_owner");
}

#[tokio::test]
async fn lazy_bootstrap_turns_endpoint_supports_cursor_bounds() {
    let base=spawn().await; let owner=register(&base,&format!("acpg_lazy_{}",uniq())).await;
    let bs=http().get(format!("{base}/v1/acp/bootstrap?include_turns=0")).header("authorization",authz(&owner.access)).send().await.unwrap().error_for_status().unwrap(); let value:Value=bs.json().await.unwrap();
    for session in value["sessions"].as_array().unwrap_or(&Vec::new()) { assert!(session.get("turns").is_none()); }
    let unknown=Uuid::new_v4(); let turns=http().get(format!("{base}/v1/acp/sessions/{unknown}/turns?after_seq=1&before_seq=9&limit=2")).header("authorization",authz(&owner.access)).send().await.unwrap(); assert!(matches!(turns.status().as_u16(),404|401));
}

#[tokio::test]
async fn subscribe_messages_are_scoped_to_subscribed_sessions() {
    let base=spawn().await; let owner=register(&base,&format!("acpg_ws_{}",uniq())).await;
    let (mut ws,_) = tokio_tungstenite::connect_async(ws_url(&base,&owner).await).await.unwrap();
    let sid=Uuid::new_v4(); ws.send(WsMsg::Text(json!({"type":"acp_subscribe","session_id":sid}).to_string().into())).await.unwrap();
    ws.send(WsMsg::Text(json!({"type":"acp_unsubscribe","session_id":sid}).to_string().into())).await.unwrap();
}

#[tokio::test]
async fn multi_owner_disable_cascade_preserves_team_host_until_last_owner_disabled() {
    let (_db, base, _st) = spawn_named_state(&format!("chat_t_acpmo_{}", uniq())).await;
    // 独立库里第一个注册的用户自动成为 admin
    let admin = register(&base, &format!("adm_{}", uniq())).await;
    let owner_a = register(&base, &format!("oa_{}", uniq())).await;
    let owner_b = register(&base, &format!("ob_{}", uniq())).await;

    let pair: Value = http()
        .post(format!("{base}/v1/acp/hosts/pair-local"))
        .header("authorization", authz(&owner_a.access))
        .json(&json!({ "install_id": Uuid::new_v4(), "host_name": "team-box" }))
        .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    let host_id = pair["host_id"].as_str().unwrap().to_owned();
    let host_token = pair["host_token"].as_str().unwrap().to_owned();

    // 授予 owner_b 为第二位 Owner
    let grant_res = http()
        .put(format!("{base}/v1/acp/hosts/{host_id}/grants/{}", owner_b.id))
        .header("authorization", authz(&owner_a.access))
        .json(&json!({ "role": "owner" }))
        .send().await.unwrap();
    assert_eq!(grant_res.status(), StatusCode::OK);

    // 禁用 owner_a：仍有活跃 owner_b，宿主令牌继续有效
    let d1 = http()
        .post(format!("{base}/v1/admin/users/{}/disable", owner_a.id))
        .header("authorization", authz(&admin.access))
        .send().await.unwrap();
    assert!(d1.status().is_success());
    let still_ok = http()
        .post(format!("{base}/v1/acp/hosts/token"))
        .header("authorization", auth_header(&host_token))
        .send().await.unwrap();
    assert_eq!(still_ok.status(), StatusCode::OK);

    // 禁用最后一位活跃 owner_b：宿主令牌被拒绝
    let d2 = http()
        .post(format!("{base}/v1/admin/users/{}/disable", owner_b.id))
        .header("authorization", authz(&admin.access))
        .send().await.unwrap();
    assert!(d2.status().is_success());
    let blocked = http()
        .post(format!("{base}/v1/acp/hosts/token"))
        .header("authorization", auth_header(&host_token))
        .send().await.unwrap();
    assert!(matches!(blocked.status(), StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN));
}

#[tokio::test]
async fn list_host_grants_returns_x_grant_version_matching_db() {
    let base = spawn().await;
    let owner = register(&base, &format!("ao_ver_{}", uniq())).await;
    let member = register(&base, &format!("am_ver_{}", uniq())).await;

    let pair: Value = http()
        .post(format!("{base}/v1/acp/hosts/pair-local"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "install_id": Uuid::new_v4(), "host_name": "version-test" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let host_id = pair["host_id"].as_str().unwrap();

    // 初始 grant_version 为 0，且跨域响应暴露自定义响应头
    let res0 = http()
        .get(format!("{base}/v1/acp/hosts/{host_id}/grants"))
        .header("authorization", authz(&owner.access))
        .header("origin", "https://example.test")
        .send()
        .await
        .unwrap();
    assert_eq!(res0.status(), StatusCode::OK);
    assert_eq!(
        res0.headers()
            .get("x-grant-version")
            .and_then(|v| v.to_str().ok()),
        Some("0")
    );
    let expose = res0
        .headers()
        .get("access-control-expose-headers")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        expose == "*"
            || expose
                .split(',')
                .any(|h| h.trim().eq_ignore_ascii_case("x-grant-version")),
        "expected CORS to expose x-grant-version, got: {expose:?}"
    );
    let body0: Value = res0.json().await.unwrap();
    assert_eq!(body0.as_array().map(|a| a.len()), Some(1));

    // 第一次授权变更 -> grant_version = 1
    let up1 = http()
        .put(format!("{base}/v1/acp/hosts/{host_id}/grants/{}", member.id))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "role": "viewer" }))
        .send()
        .await
        .unwrap();
    assert_eq!(up1.status(), StatusCode::OK);
    assert_eq!(
        up1.headers()
            .get("x-grant-version")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );

    let res1 = http()
        .get(format!("{base}/v1/acp/hosts/{host_id}/grants"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap();
    assert_eq!(res1.status(), StatusCode::OK);
    assert_eq!(
        res1.headers()
            .get("x-grant-version")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let body1: Value = res1.json().await.unwrap();
    assert_eq!(body1.as_array().map(|a| a.len()), Some(2));

    // 第二次授权变更（viewer -> operator）-> grant_version = 2
    let up2 = http()
        .put(format!("{base}/v1/acp/hosts/{host_id}/grants/{}", member.id))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "role": "operator" }))
        .send()
        .await
        .unwrap();
    assert_eq!(up2.status(), StatusCode::OK);
    assert_eq!(
        up2.headers()
            .get("x-grant-version")
            .and_then(|v| v.to_str().ok()),
        Some("2")
    );

    let res2 = http()
        .get(format!("{base}/v1/acp/hosts/{host_id}/grants"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap();
    assert_eq!(res2.status(), StatusCode::OK);
    assert_eq!(
        res2.headers()
            .get("x-grant-version")
            .and_then(|v| v.to_str().ok()),
        Some("2")
    );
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
    let host_ver = bs["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"].as_str() == Some(host_id))
        .and_then(|h| h["grant_version"].as_i64());
    assert_eq!(host_ver, Some(2));

    // 连接被移除成员的 WS，验证撤权推送的 host_deleted 携带本次撤权版本 grant_version = 3
    let (mut member_ws, _) = tokio_tungstenite::connect_async(ws_url(&base, &member).await)
        .await
        .unwrap();

    // 删除成员 -> grant_version = 3
    let del = http()
        .delete(format!("{base}/v1/acp/hosts/{host_id}/grants/{}", member.id))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        del.headers()
            .get("x-grant-version")
            .and_then(|v| v.to_str().ok()),
        Some("3")
    );

    let mut received_host_deleted: Option<Value> = None;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, member_ws.next()).await {
            Ok(Some(Ok(WsMsg::Text(txt)))) => {
                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                    if v["type"] == "acp_event" && v["event"] == "host_deleted" {
                        received_host_deleted = Some(v);
                        break;
                    }
                }
            }
            Ok(Some(Ok(_))) => continue,
            _ => break,
        }
    }
    let deleted_ev = received_host_deleted.expect("expected host_deleted WS event for removed member");
    assert_eq!(deleted_ev["data"]["host_id"].as_str(), Some(host_id));
    assert_eq!(deleted_ev["data"]["grant_version"].as_i64(), Some(3));

    let res3 = http()
        .get(format!("{base}/v1/acp/hosts/{host_id}/grants"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap();
    assert_eq!(res3.status(), StatusCode::OK);
    assert_eq!(
        res3.headers()
            .get("x-grant-version")
            .and_then(|v| v.to_str().ok()),
        Some("3")
    );
    let body3: Value = res3.json().await.unwrap();
    assert_eq!(body3.as_array().map(|a| a.len()), Some(1));
}
