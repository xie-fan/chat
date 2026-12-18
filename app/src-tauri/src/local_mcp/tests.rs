use super::*;
use axum::{extract::State as AxumState, http::HeaderMap, routing::post, Json, Router};
use reqwest::{Client, StatusCode};
use tokio::net::TcpListener;

type Calls = Arc<Mutex<Vec<(String, Value)>>>;

async fn setup() -> (tempfile::TempDir, LocalMcp, String, Calls) {
    let calls = Calls::default();
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let remote = format!("http://{}", server.local_addr().unwrap());
    let api = Router::new()
        .route("/v1/harness/client/preflight", post(|AxumState(calls): AxumState<Calls>, Json(body): Json<Value>| async move {
            calls.lock().unwrap().push(("preflight".into(), body.clone()));
            Json(json!({"allowed":body["force"] == true,"reason":"machine_muted","machine":"PC"}))
        }))
        .route("/v1/harness/client/files", post(|AxumState(calls): AxumState<Calls>, bytes: axum::body::Bytes| async move {
            assert!(String::from_utf8_lossy(&bytes).contains("proof-of-upload"));
            calls.lock().unwrap().push(("files".into(), Value::Null));
            Json(json!({"id":"attached"}))
        }))
        .route("/v1/harness/client/notify", post(|AxumState(calls): AxumState<Calls>, headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["authorization"], "Bearer ch_harn_machine");
            calls.lock().unwrap().push(("notify".into(), body.clone()));
            Json(json!({"skipped":body["content"] == "skip", "received":body}))
        }))
        .route("/v1/harness/client/away", post(|AxumState(calls): AxumState<Calls>| async move {
            calls.lock().unwrap().push(("away".into(), Value::Null));
            Json(json!({"cleared":true}))
        }))
        .with_state(calls.clone());
    tokio::spawn(async move { axum::serve(server, api).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let state = LocalMcp::new(dir.path().join("mcp.json")).unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    {
        let mut rt = state.inner.lock().unwrap();
        let account = Account {
            server_url: remote,
            user_id: Uuid::new_v4(),
        };
        rt.config.port = port;
        rt.config.bindings.insert(
            account.key(),
            AccountMachineBinding {
                machine_id: Uuid::new_v4(),
                machine_name: "PC".into(),
                machine_token: "ch_harn_machine".into(),
                enabled: true,
                auto_away_on_lock: true,
                auto_present_on_focus: true,
            },
        );
        rt.active = Some(account);
    }
    let router = http::router(state.clone());
    tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
    (dir, state, format!("http://127.0.0.1:{port}"), calls)
}

fn request(state: &LocalMcp, url: &str) -> reqwest::RequestBuilder {
    Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(url)
        .bearer_auth(&state.inner.lock().unwrap().config.local_secret)
}

#[test]
fn corrupted_config_is_a_managed_error_and_is_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp.json");
    std::fs::write(&path, "{invalid").unwrap();
    let service = McpService(LocalMcp::new(path.clone()));
    let error = service.get().err().unwrap();
    assert!(!error.is_empty());
    assert_eq!(service.get().err().unwrap(), error);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "{invalid");
}

#[tokio::test]
async fn config_is_stable_private_and_keeps_tokens_out_of_views() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.json");
    let state = LocalMcp::new(path.clone()).unwrap();
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = socket.local_addr().unwrap().port();
    let secret = {
        let mut rt = state.inner.lock().unwrap();
        assert_eq!(rt.config.port, 17420);
        assert!(rt.config.local_secret.len() >= 32);
        rt.update(|cfg| cfg.port = port).unwrap();
        rt.config.local_secret.clone()
    };
    assert!(state
        .set_port(port)
        .await
        .unwrap_err()
        .contains(&port.to_string()));
    assert!(state.inner.lock().unwrap().error.is_some());
    drop(socket);
    let view = state.set_port(port).await.unwrap();
    assert_eq!(view["running"], true);
    assert!(view["error"].is_null());
    assert_eq!(state.set_port(port).await.unwrap(), view);
    state.inner.lock().unwrap().error = Some("retry".into());
    assert_eq!(state.set_port(port).await.unwrap(), view);
    let conflict = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let other = conflict.local_addr().unwrap().port();
    assert!(state.set_port(other).await.is_err());
    let current = state.inner.lock().unwrap().view();
    assert_eq!(current, view);
    let res = request(&state, &format!("http://127.0.0.1:{port}/mcp"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let reloaded = Config::load(&path).unwrap();
    assert_eq!(reloaded.local_secret, secret);
    assert_eq!(reloaded.port, port);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    drop(conflict);
    // 原配置文件不能用作目录。模拟新端口可用，但原子替换配置失败。
    state.inner.lock().unwrap().path = path.join("invalid");
    assert!(state.set_port(other).await.is_err());
    assert_eq!(state.inner.lock().unwrap().view(), view);
    assert_eq!(Config::load(&path).unwrap().port, port);
    assert!(std::net::TcpListener::bind(("127.0.0.1", other)).is_ok());
    let response = request(&state, &format!("http://127.0.0.1:{port}/mcp"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    state.inner.lock().unwrap().path = path;
    state.set_port(other).await.unwrap();
    state.set_port(port).await.unwrap();
    assert!(std::net::TcpListener::bind(("127.0.0.1", other)).is_ok());
    let listener = state.inner.lock().unwrap().listener.take().unwrap();
    listener.shutdown().await;
    assert!(std::net::TcpListener::bind(("127.0.0.1", port)).is_ok());
}

#[tokio::test]
async fn binding_mutations_require_the_owner_and_exact_machine() {
    let (_dir, state, _url, _calls) = setup().await;
    let rt = state.inner.lock().unwrap();
    let owner = rt.active.clone().unwrap();
    let id = rt.binding().unwrap().machine_id;
    assert_eq!(rt.view()["account"], json!(owner));
    assert!(rt.check_binding(&owner, id).is_ok());
    assert!(rt.check_binding(&owner, Uuid::new_v4()).is_err());
    let mut different = owner.clone();
    different.user_id = Uuid::new_v4();
    assert!(rt.check_binding(&different, id).is_err());
    different = owner;
    different.server_url = "http://localhost:9999".into();
    assert!(rt.check_binding(&different, id).is_err());
}

#[tokio::test]
async fn loopback_guards_account_isolation_and_away_toggle() {
    let (_dir, state, base, calls) = setup().await;
    assert!(!state
        .inner
        .lock()
        .unwrap()
        .view()
        .to_string()
        .contains("ch_harn_"));
    for path in ["/mcp", "/hook/notify"] {
        let url = format!("{base}{path}");
        for (header, value) in [
            ("Host", "evil.test"),
            ("Host", "localhost:1"),
            ("Origin", "null"),
            ("Origin", "https://example.org"),
        ] {
            let res = request(&state, &url)
                .header(header, value)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
        }
        let res = Client::new()
            .post(&url)
            .bearer_auth("wrong")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }
    state.away().await.unwrap();
    {
        let mut rt = state.inner.lock().unwrap();
        let key = rt.active.as_ref().unwrap().key();
        rt.config.bindings.get_mut(&key).unwrap().auto_away_on_lock = false;
    }
    state.away().await.unwrap();
    assert_eq!(calls.lock().unwrap().len(), 1);
    for mode in ["disabled", "other-user", "logged-out"] {
        {
            let mut rt = state.inner.lock().unwrap();
            match mode {
                "disabled" => rt.config.bindings.values_mut().next().unwrap().enabled = false,
                "other-user" => {
                    rt.config.bindings.values_mut().next().unwrap().enabled = true;
                    rt.active.as_mut().unwrap().user_id = Uuid::new_v4();
                }
                _ => rt.active = None,
            }
        }
        for path in ["/mcp", "/hook/notify"] {
            let res = request(&state, &format!("{base}{path}"))
                .json(&json!({"content":"test"}))
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::CONFLICT);
            assert!(res.text().await.unwrap().contains(NOT_ENABLED));
        }
    }
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn mcp_sessions_hook_defaults_and_preflight_before_file_access() {
    let (dir, state, base, calls) = setup().await;
    let url = format!("{base}/mcp");
    let rpc = |method: &str, params: Value| {
        request(&state, &url)
            .header("origin", "http://localhost:3333")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
    };
    let init = rpc("initialize", json!({"clientInfo":{"name":"Codex"}}))
        .send()
        .await
        .unwrap();
    let key = init.headers()["mcp-session-id"].clone();
    let init = init.json::<Value>().await.unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "chat-desktop");
    assert!(init["result"]["instructions"]
        .as_str()
        .unwrap()
        .contains("do not retry"));
    assert_eq!(
        rpc("notifications/initialized", json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        202
    );
    let list = rpc("tools/list", json!({}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(list["result"]["tools"][0]["name"], "chat_notify");
    let call = |args: Value| rpc("tools/call", json!({"name":"chat_notify","arguments":args}));
    let skipped = call(
        json!({"project":"P","title":"T","content":"x","file_path":dir.path().join("missing")}),
    )
    .send()
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap();
    assert_eq!(skipped["result"]["isError"], false);
    assert_eq!(skipped["result"]["structuredContent"]["skipped"], true);
    assert!(skipped["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("machine_muted"));
    assert_eq!(calls.lock().unwrap().len(), 1);

    let args = json!({"project":"P","title":"T","content":"skip"});
    let result = call(args.clone())
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(result["result"]["isError"], false);
    assert_eq!(result["result"]["structuredContent"]["skipped"], true);
    assert_eq!(calls.lock().unwrap()[1].1["harness"], "Codex");
    rpc("initialize", json!({"clientInfo":{"name":"Pi"}}))
        .send()
        .await
        .unwrap();
    let file = dir.path().join("proof.txt");
    std::fs::write(&file, "proof-of-upload").unwrap();
    let result =
        call(json!({"project":"P","title":"T","content":"x","force":true,"file_path":file}))
            .header("mcp-session-id", key.clone())
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
    assert_eq!(result["result"]["isError"], false);
    assert_eq!(result["result"]["structuredContent"]["skipped"], false);
    assert_eq!(
        result["result"]["structuredContent"],
        serde_json::from_str::<Value>(result["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap()
    );
    let hook = request(&state, &format!("{base}/hook/notify"))
        .json(&json!({"content":"review"}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(hook["received"]["project"], "Hook");
    assert_eq!(hook["received"]["title"], "需要审批");
    assert_eq!(hook["received"]["kind"], "approval");
    state.inner.lock().unwrap().reset_sessions();
    assert_eq!(
        call(args)
            .header("mcp-session-id", key)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    let calls = calls.lock().unwrap();
    assert_eq!(
        calls.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(),
        [
            "preflight",
            "notify",
            "preflight",
            "files",
            "notify",
            "notify"
        ]
    );
    assert_eq!(calls[4].1["harness"], "Codex");
    assert_eq!(calls[4].1["attachment_id"], "attached");
    assert!(calls[4].1.get("file_path").is_none());
}

#[tokio::test]
async fn stale_initialize_issues_new_session_and_fifo_termination_is_scoped() {
    let (_dir, state, base, _) = setup().await;
    let url = format!("{base}/mcp");
    let port = state.inner.lock().unwrap().config.port;
    let initialize = || {
        request(&state, &url)
            .header("Host", format!("LOCALHOST:{port}"))
            .header("Mcp-Session-Id", "stale")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize"}))
    };
    let init = initialize().send().await.unwrap();
    assert_eq!(init.status(), 200);
    let first = init.headers()["mcp-session-id"].to_str().unwrap();
    assert_ne!(first, "stale");
    {
        let mut rt = state.inner.lock().unwrap();
        for n in 1..128 {
            rt.sessions.push_back((format!("session-{n}"), "Pi".into()));
        }
    }
    let second = initialize().send().await.unwrap();
    let next = second.headers()["mcp-session-id"].to_str().unwrap();
    assert_ne!(first, next);
    let ping = |key: &str| {
        request(&state, &url)
            .header("Mcp-Session-Id", key)
            .json(&json!({"jsonrpc":"2.0","id":2,"method":"ping"}))
    };
    assert_eq!(ping(first).send().await.unwrap().status(), 404);
    assert_eq!(ping("session-1").send().await.unwrap().status(), 200);
    let client = Client::builder().no_proxy().build().unwrap();
    let secret = state.inner.lock().unwrap().config.local_secret.clone();
    let delete = || client.delete(&url).bearer_auth(&secret);
    assert_eq!(client.delete(&url).send().await.unwrap().status(), 401);
    assert_eq!(delete().send().await.unwrap().status(), 400);
    assert_eq!(
        delete()
            .header("Mcp-Session-Id", next)
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    assert_eq!(ping(next).send().await.unwrap().status(), 404);
    assert_eq!(
        delete()
            .header("Mcp-Session-Id", next)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(ping("session-1").send().await.unwrap().status(), 200);
}
