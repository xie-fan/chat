use super::*;
use uuid::Uuid;

#[tokio::test]
async fn bootstrap_auth_rejects_unauthenticated_revoked_and_disabled() {
    let base = spawn().await;
    let c = http();

    // Unauthenticated
    let r = c.get(format!("{base}/v1/bootstrap")).send().await.unwrap();
    assert_eq!(r.status(), 401);

    // Invalid token
    let r = c
        .get(format!("{base}/v1/bootstrap"))
        .header("authorization", "Bearer not-a-jwt")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    // Register admin (first user or promote) and normal user
    let admin = register(&base, &format!("bsadm_{}", uniq())).await;
    let pool = PgPoolOptions::new().connect(&test_db_url()).await.unwrap();
    sqlx::query("UPDATE users SET role = 'admin' WHERE id = $1::uuid")
        .bind(&admin.id)
        .execute(&pool)
        .await
        .unwrap();

    let u = register(&base, &format!("bsu_{}", uniq())).await;

    // Revoke session via logout -> access token for that session must be rejected
    let r = c
        .post(format!("{base}/v1/auth/logout"))
        .json(&json!({ "refresh_token": u.refresh }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let r = c
        .get(format!("{base}/v1/bootstrap"))
        .header("authorization", authz(&u.access))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    // Disabled user -> 403
    let u2 = register(&base, &format!("bsu2_{}", uniq())).await;
    let r = c
        .post(format!("{base}/v1/admin/users/{}/disable", u2.id))
        .header("authorization", authz(&admin.access))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let r = c
        .get(format!("{base}/v1/bootstrap"))
        .header("authorization", authz(&u2.access))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
}

#[tokio::test]
async fn bootstrap_matches_individual_endpoints_and_filters_acp_and_authz() {
    let base = spawn().await;
    let c = http();
    let alice = register(&base, &format!("bsa_{}", uniq())).await;
    let bob = register(&base, &format!("bsb_{}", uniq())).await;
    let charlie = register(&base, &format!("bsc_{}", uniq())).await;

    // Alice and Bob become friends; Charlie sends pending request to Alice
    befriend(&base, &alice, &bob).await;
    let req_resp = c
        .post(format!("{base}/v1/friends/requests"))
        .header("authorization", authz(&charlie.access))
        .json(&json!({ "username": alice.username, "message": "hello from charlie" }))
        .send()
        .await
        .unwrap();
    assert_eq!(req_resp.status(), 200);

    // Alice pairs a local ACP host and creates a supervisor on it
    let pair: Value = c
        .post(format!("{base}/v1/acp/hosts/pair-local"))
        .header("authorization", authz(&alice.access))
        .json(&json!({ "install_id": Uuid::new_v4(), "host_name": "AliceMac" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let host_id = pair["host_id"].as_str().unwrap();

    let sup_resp = c
        .post(format!("{base}/v1/acp/hosts/{host_id}/supervisor"))
        .header("authorization", authz(&alice.access))
        .json(&json!({ "username": format!("sup_{}", &uniq()[..6]), "display_name": "Alice Sup" }))
        .send()
        .await
        .unwrap();
    assert_eq!(sup_resp.status(), 201);

    // Fetch individual endpoints for Alice
    let me: Value = c
        .get(format!("{base}/v1/users/me"))
        .header("authorization", authz(&alice.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let convs: Value = c
        .get(format!("{base}/v1/conversations"))
        .header("authorization", authz(&alice.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let friends: Value = c
        .get(format!("{base}/v1/friends"))
        .header("authorization", authz(&alice.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let requests: Value = c
        .get(format!("{base}/v1/friends/requests"))
        .header("authorization", authz(&alice.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let supervisors: Value = c
        .get(format!("{base}/v1/supervisors"))
        .header("authorization", authz(&alice.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let acp_bs: Value = c
        .get(format!("{base}/v1/acp/bootstrap?include_turns=0"))
        .header("authorization", authz(&alice.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // 1. Default GET /v1/bootstrap (no include_acp) omits acp and matches all other endpoints
    let boot_default: Value = c
        .get(format!("{base}/v1/bootstrap"))
        .header("authorization", authz(&alice.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(boot_default.get("acp").is_none(), "acp must be omitted by default");
    assert_eq!(boot_default["me"], me);
    assert_eq!(boot_default["conversations"], convs);
    assert_eq!(boot_default["friends"], friends);
    assert_eq!(boot_default["requests"], requests);
    assert_eq!(boot_default["supervisors"], supervisors);
    assert_eq!(boot_default["supervisors"].as_array().unwrap().len(), 1);
    assert_eq!(boot_default["requests"]["incoming"].as_array().unwrap().len(), 1);

    // 2. include_acp=0 also omits acp
    let boot_no_acp: Value = c
        .get(format!("{base}/v1/bootstrap?include_acp=0"))
        .header("authorization", authz(&alice.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(boot_no_acp.get("acp").is_none());

    // 3. include_acp=1 includes acp matching /v1/acp/bootstrap?include_turns=0
    let boot_desktop: Value = c
        .get(format!("{base}/v1/bootstrap?include_acp=1"))
        .header("authorization", authz(&alice.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(boot_desktop["acp"], acp_bs);
    assert_eq!(boot_desktop["acp"]["hosts"].as_array().unwrap().len(), 1);
    for sess in boot_desktop["acp"]["sessions"].as_array().unwrap() {
        assert!(sess.get("turns").is_none(), "bootstrap acp sessions must omit turns");
    }

    // 4. Authorization isolation: Charlie cannot see Alice's friends, conversations, supervisors, or ACP hosts
    let boot_charlie: Value = c
        .get(format!("{base}/v1/bootstrap?include_acp=1"))
        .header("authorization", authz(&charlie.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(boot_charlie["me"]["id"], charlie.id);
    assert_eq!(boot_charlie["friends"].as_array().unwrap().len(), 0);
    assert_eq!(boot_charlie["requests"]["outgoing"].as_array().unwrap().len(), 1);
    assert_eq!(boot_charlie["requests"]["incoming"].as_array().unwrap().len(), 0);
    assert_eq!(boot_charlie["supervisors"].as_array().unwrap().len(), 0);
    assert_eq!(boot_charlie["acp"]["hosts"].as_array().unwrap().len(), 0);
    assert!(boot_charlie.get("degraded").is_none());
}

#[tokio::test]
async fn bootstrap_core_catalog_uses_consistent_snapshot_during_friend_accept() {
    let base = spawn().await;
    let c = http();
    let alice = register(&base, &format!("snap_a_{}", uniq())).await;

    // Repeatedly race friend-request accept against concurrent GET /v1/bootstrap reads.
    // Because /v1/bootstrap reads me/conversations/friends/requests inside a single
    // REPEATABLE READ READ ONLY transaction, a peer must never appear in both
    // `friends` and pending `requests.incoming`, and if present in `friends`
    // must also have the corresponding DM conversation.
    for round in 0..8 {
        let peer = register(&base, &format!("snap_p{round}_{}", uniq())).await;
        let req_resp: Value = c
            .post(format!("{base}/v1/friends/requests"))
            .header("authorization", authz(&peer.access))
            .json(&json!({ "username": alice.username, "message": "hi" }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let req_id = req_resp["id"].as_str().unwrap().to_string();

        let accept_fut = {
            let c = c.clone();
            let base = base.clone();
            let token = alice.access.clone();
            async move {
                let r = c
                    .post(format!("{base}/v1/friends/requests/{req_id}/accept"))
                    .header("authorization", authz(&token))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(r.status(), 200);
            }
        };

        let poll_fut = {
            let c = c.clone();
            let base = base.clone();
            let token = alice.access.clone();
            let peer_id = peer.id.clone();
            async move {
                for _ in 0..6 {
                    let bs: Value = c
                        .get(format!("{base}/v1/bootstrap"))
                        .header("authorization", authz(&token))
                        .send()
                        .await
                        .unwrap()
                        .error_for_status()
                        .unwrap()
                        .json()
                        .await
                        .unwrap();

                    let in_friends = bs["friends"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|f| f["user"]["id"].as_str() == Some(peer_id.as_str()));
                    let in_pending = bs["requests"]["incoming"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|r| r["user"]["id"].as_str() == Some(peer_id.as_str()));
                    let has_dm = bs["conversations"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|cv| cv["peer"]["id"].as_str() == Some(peer_id.as_str()));

                    assert!(
                        !(in_friends && in_pending),
                        "torn snapshot: peer {peer_id} appeared in both friends and pending requests"
                    );
                    if in_friends {
                        assert!(
                            has_dm,
                            "torn snapshot: peer {peer_id} appeared in friends without DM conversation"
                        );
                    }
                }
            }
        };

        tokio::join!(accept_fut, poll_fut);
    }
}
