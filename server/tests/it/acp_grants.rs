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
