//! Slimmed Host Pairing & Bootstrap integration tests.
//!
//! External ACP CLI agents/workspaces/sessions/prompts/permissions were removed in v0.15.0
//! (replaced by built-in Host-First Supervisor Agent + lightweight Harness sessions).
//! Role-based host grants & token rotation are covered in `acp_grants.rs`.

use super::*;
use reqwest::StatusCode;
use uuid::Uuid;

#[tokio::test]
async fn host_pair_code_rename_delete_bootstrap_and_removed_acp_routes() {
    let base = spawn().await;
    let owner = register(&base, &format!("host_{}", uniq())).await;
    let c = http();

    // 1. Issue pair code and exchange it for a host token bundle
    let pc: Value = c
        .post(format!("{base}/v1/acp/hosts/pair-code"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let code = pc["code"].as_str().unwrap().to_string();
    assert!(!code.is_empty());

    let install_id = Uuid::new_v4();
    let paired: Value = c
        .post(format!("{base}/v1/acp/hosts/pair"))
        .json(&json!({
            "code": code,
            "install_id": install_id,
            "host_name": "DevBox",
            "os": "Linux",
            "roots": ["/srv"],
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let host_id = paired["host_id"].as_str().unwrap().to_string();
    let host_token = paired["host_token"].as_str().unwrap().to_string();
    assert!(!host_token.is_empty());

    // 2. Host token can mint a WS ticket
    let tick = c
        .post(format!("{base}/v1/acp/hosts/ws-ticket"))
        .header("authorization", format!("Bearer {host_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(tick.status(), StatusCode::OK);

    // 3. Bootstrap returns the paired host
    let bs: Value = c
        .get(format!("{base}/v1/acp/bootstrap"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bs["hosts"].as_array().unwrap().len(), 1);
    assert_eq!(bs["hosts"][0]["name"], "DevBox");

    // 4. Rename host
    let renamed: Value = c
        .patch(format!("{base}/v1/acp/hosts/{host_id}"))
        .header("authorization", authz(&owner.access))
        .json(&json!({ "name": "ProdBox" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(renamed["name"], "ProdBox");

    // 5. Removed external ACP harness routes return 404
    for (method, path) in [
        ("POST", "/v1/acp/agents"),
        ("POST", "/v1/acp/workspaces"),
        ("POST", "/v1/acp/sessions"),
        ("PUT", "/v1/acp/settings"),
    ] {
        let req = match method {
            "POST" => c.post(format!("{base}{path}")).json(&json!({})),
            "PUT" => c.put(format!("{base}{path}")).json(&json!({})),
            _ => unreachable!(),
        };
        let r = req
            .header("authorization", authz(&owner.access))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{method} {path}");
    }

    // 6. Delete host removes it from bootstrap
    let del_r = c
        .delete(format!("{base}/v1/acp/hosts/{host_id}"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap();
    assert_eq!(del_r.status(), StatusCode::NO_CONTENT);

    let bs2: Value = c
        .get(format!("{base}/v1/acp/bootstrap"))
        .header("authorization", authz(&owner.access))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(bs2["hosts"].as_array().unwrap().is_empty());
}
