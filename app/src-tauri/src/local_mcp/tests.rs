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
                host_id: None,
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
    assert_eq!(view["config_path"], json!(path));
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
    state.inner.lock().unwrap().path = path.clone();
    assert_eq!(state.inner.lock().unwrap().view(), view);
    assert_eq!(Config::load(&path).unwrap().port, port);
    assert!(std::net::TcpListener::bind(("127.0.0.1", other)).is_ok());
    let response = request(&state, &format!("http://127.0.0.1:{port}/mcp"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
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

async fn post_hook(state: &LocalMcp, base: &str, query: &str, payload: Value) -> Value {
    let response = request(state, &format!("{base}/hook/notify{query}"))
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

#[tokio::test]
async fn native_hook_fields_and_legacy_overrides() {
    let (dir, state, base, calls) = setup().await;
    for (query, body, expected) in [
        (
            "?harness=Codex",
            json!({
                "hook_event_name":"Stop", "cwd":"C:\\work\\项目\\", "session_id":"extra",
                "last_assistant_message":"第一行\n第二行", "message":"ignored", "prompt":"  发布\n  版本 "
            }),
            json!({"project":"项目", "harness":"Codex", "title":"发布 版本", "content":"第一行\n第二行", "kind":"done"}),
        ),
        (
            "?harness=Claude%20Code",
            json!({
                "hook_event_name":"PermissionRequest", "cwd":"/tmp/chat///", "tool_name":"Bash",
                "tool_input":{"command":"pwd"}, "message":"审批命令"
            }),
            json!({"title":"需要审批 · Bash", "harness":"Claude Code","project":"chat","content":"审批命令","kind":"approval"}),
        ),
        (
            "?harness=Antigravity",
            json!({
                "cwd":"C:\\", "workspacePaths":["/code/agent/", "/ignored"], "hookEventName":"Stop",
                "terminationReason":"ERROR", "error":"失败"
            }),
            json!({"project":"agent","title":"执行出错","kind":"done","content":"失败"}),
        ),
        (
            "?event=Stop",
            json!({
                "cwd":"C:\\", "lastUserInput":"\n   问题 1 \r\n  和问题 2 ", "terminationReason":"SUCCESS"
            }),
            json!({"title":"问题 1 和问题 2","content":"任务已完成：问题 1 和问题 2","project":"Hook"}),
        ),
        (
            "?harness=Pi",
            json!({"hook_event_name":"agent_end", "last_assistant_message":"执行结果", "cwd":"/"}),
            json!({"kind":"done","title":"执行完成","content":"执行结果","project":"Hook"}),
        ),
        (
            "?harness=DeepSeek+Harness",
            json!({"hook_event_name":"turn/end", "reason":{"kind":"error","error":{"message":"失败详情"}}}),
            json!({"kind":"done","title":"执行出错","content":"失败详情","harness":"DeepSeek Harness"}),
        ),
        (
            "?kind=question&harness=Pi",
            json!({"hook_event_name":"Stop", "harness":" ", "project":"  ", "title":"", "cwd":"D:/a/b"}),
            json!({"project":"b","title":"等待确认","content":"需要确认","kind":"question","harness":"Pi"}),
        ),
        (
            "?harness=Pi",
            json!({"hookEventName":"tool_approval_requested","toolName":"Edit","reason":"确认写入"}),
            json!({"title":"需要审批 · Edit","content":"确认写入","kind":"approval"}),
        ),
        (
            "",
            json!({"hook_event_name":"Notification"}),
            json!({"kind":"approval","content":"Hook 正在等待审批"}),
        ),
        (
            "",
            json!({"hook_event_name":"approval/request"}),
            json!({"kind":"approval","title":"需要审批"}),
        ),
        (
            "?kind=done",
            json!({}),
            json!({"content":"任务 已完成本轮执行"}),
        ),
    ] {
        let result = post_hook(&state, &base, query, body).await;
        for (field, value) in expected.as_object().unwrap() {
            assert_eq!(&result["received"][field], value, "{query} {field}");
        }
    }
    let file = dir.path().join("legacy.txt");
    std::fs::write(&file, "proof-of-upload").unwrap();
    let direct = post_hook(
        &state,
        &base,
        "?kind=approval&harness=Pi",
        json!({
            "project":"legacy", "title":"标题", "content":"正文", "harness":"Codex",
            "file_path":file, "kind":"done", "force":true, "last_assistant_message":"other"
        }),
    )
    .await;
    assert_eq!(
        direct["received"],
        json!({
            "project":"legacy", "title":"标题", "content":"正文", "harness":"Codex",
            "attachment_id":"attached", "kind":"done", "force":true
        })
    );
    let count = calls.lock().unwrap().len();
    for (query, body) in [
        ("", json!([])),
        ("", Value::Null),
        ("", json!({"kind":"invalid"})),
        ("", json!({"kind":null})),
        ("", json!({"kind":{"done":null},"canceled":true})),
        ("?kind=unexpected", json!({})),
    ] {
        let res = request(&state, &format!("{base}/hook/notify{query}"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 400);
    }
    assert_eq!(calls.lock().unwrap().len(), count);
}

fn call_notify(state: &LocalMcp, base: &str, arguments: Value) -> reqwest::RequestBuilder {
    request(state, &format!("{base}/mcp")).json(&json!({
        "jsonrpc":"2.0", "id":1, "method":"tools/call",
        "params":{"name":"chat_notify","arguments":arguments}
    }))
}

#[tokio::test]
async fn hook_truncation_preserves_unicode_and_mcp_remains_strict() {
    let (_dir, state, base, calls) = setup().await;
    let long = "🚀".repeat(16_005);
    let response = post_hook(
        &state,
        &base,
        "?kind=done",
        json!({
            "project":long, "title":long, "last_assistant_message":long, "harness":long
        }),
    )
    .await;
    for (field, limit) in [
        ("project", 80),
        ("title", 120),
        ("harness", 60),
        ("content", 16_000),
    ] {
        assert_eq!(response["received"][field], "🚀".repeat(limit));
    }
    let prompt = post_hook(
        &state,
        &base,
        "?kind=done",
        json!({"prompt":long,
        "last_assistant_message":format!("{}结尾", " ".repeat(16_001))}),
    )
    .await;
    assert_eq!(prompt["received"]["title"], "🚀".repeat(80));
    assert_eq!(prompt["received"]["content"], "结尾");
    let tool = post_hook(&state, &base, "", json!({"toolName":long})).await;
    assert_eq!(
        tool["received"]["title"].as_str().unwrap().chars().count(),
        120
    );
    let response = call_notify(
        &state,
        &base,
        json!({"project":"X","title":"T","content":"C","cwd":"/extra"}),
    )
    .send()
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap();
    assert_eq!(response["error"]["code"], -32602);
    assert_eq!(calls.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn hook_guardrails_skip_locally_even_with_an_attachment() {
    let (dir, state, base, calls) = setup().await;
    for (mut body, reason) in [
        (json!({"stop_hook_active":true}), "stop_hook_active"),
        (json!({"continuationActive":true}), "continuation_active"),
        (
            json!({"terminationReason":"USER_CANCELED"}),
            "user_canceled",
        ),
        (json!({"reason":"aborted"}), "user_canceled"),
        (json!({"reason":{"kind":"aborted"}}), "user_canceled"),
        (json!({"canceled":true}), "user_canceled"),
        (json!({"cancelled":true}), "user_canceled"),
        (json!({"is_subagent":true}), "subagent"),
        (json!({"isSubagent":true}), "subagent"),
        (json!({"origin":"subagent"}), "subagent"),
        (json!({"agentKind":"sub"}), "subagent"),
        (json!({"parent_session":"one"}), "subagent"),
        (json!({"parentSession":"one"}), "subagent"),
        (json!({"reason":{"kind":"interrupted"}}), "non_terminal"),
        (json!({"reason":{"kind":"forked"}}), "non_terminal"),
    ] {
        body["file_path"] = json!(dir.path().join("missing"));
        let result = post_hook(&state, &base, "?kind=done", body).await;
        assert_eq!(result, json!({"skipped":true,"reason":reason}));
    }
    assert!(calls.lock().unwrap().is_empty());
    let error = post_hook(
        &state,
        &base,
        "?kind=done",
        json!({
            "parentSession":" ", "stop_hook_active":false, "error":"something broke"
        }),
    )
    .await;
    assert_eq!(error["received"]["title"], "执行出错");
    assert_eq!(error["received"]["content"], "something broke");
}

#[tokio::test]
async fn failed_hooks_use_error_details_or_a_failure_summary() {
    let (_dir, state, base, _calls) = setup().await;
    for (body, expected) in [
        (
            json!({"terminationReason":"ERROR","error":"","lastUserInput":" 部署\n 版本 "}),
            "任务执行出错：部署 版本",
        ),
        (
            json!({"terminationReason":"ERROR","error":" "}),
            "Antigravity 执行出错",
        ),
        (
            json!({"reason":{"kind":"error","error":{"message":"","code":"AUTH"}}}),
            "AUTH",
        ),
        (
            json!({"reason":{"kind":"error","error":{"message":"登录失败","code":"AUTH"}}}),
            "登录失败",
        ),
        (
            json!({"reason":{"kind":"error","error":{"code":"AUTH"}},"error":"凭据无效"}),
            "凭据无效",
        ),
    ] {
        let result = post_hook(&state, &base, "?kind=done&harness=Antigravity", body).await;
        assert_eq!(result["received"]["title"], "执行出错");
        assert_eq!(result["received"]["content"], expected);
    }
}

#[tokio::test]
async fn dedup_recognizes_mcp_client_families_without_changing_display_names() {
    let (_dir, state, base, calls) = setup().await;
    for (index, (client, hook, duplicate)) in [
        ("codex-mcp-client", "Codex", true),
        ("codex_cli", "Codex", true),
        ("Codex Desktop", "Codex", true),
        ("claude-code", "Claude Code", true),
        ("ClaudeCode", "Claude Code", true),
        ("antigravity-cli", "Antigravity", true),
        ("antigravity-client", "Antigravity", true),
        ("dsh", "DeepSeek Harness", true),
        ("dsh-desktop", "DeepSeek Harness", true),
        ("deepseek-mcp", "DeepSeek Harness", true),
        ("pi_agent", "Pi", true),
        ("acme-pi-client", "Pi", true),
        ("copilot", "Pi", false),
        ("pilot", "Pi", false),
        ("codexplain", "Codex", false),
        ("codex-mcp-client", "Claude Code", false),
        ("Other_Client", "other_client", true),
    ]
    .into_iter()
    .enumerate()
    {
        let init = request(&state, &format!("{base}/mcp"))
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":client}}}))
            .send().await.unwrap();
        let project = format!("repo-{index}");
        let result = call_notify(
            &state,
            &base,
            json!({"project":project,"title":"T","content":"ok"}),
        )
        .header("mcp-session-id", &init.headers()["mcp-session-id"])
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
        assert_eq!(
            result["result"]["structuredContent"]["received"]["harness"],
            client
        );
        let before = calls.lock().unwrap().len();
        let query = format!("?kind=done&harness={}", hook.replace(' ', "%20"));
        let response = post_hook(&state, &base, &query, json!({"project":project})).await;
        assert_eq!(response["skipped"], duplicate, "{client} vs {hook}");
        if duplicate {
            assert_eq!(response["reason"], "recent_mcp_notify");
            assert_eq!(calls.lock().unwrap().len(), before);
        } else {
            assert_eq!(response["received"]["harness"], hook);
        }
    }
}

#[tokio::test]
async fn dedup_only_matches_successful_recent_mcp_completions() {
    let (_dir, state, base, calls) = setup().await;
    for (kind, content) in [("done", "skip"), ("question", "ask"), ("approval", "wait")] {
        call_notify(
            &state,
            &base,
            json!({"project":"Chat","title":"T","kind":kind,"content":content}),
        )
        .send()
        .await
        .unwrap();
    }
    assert!(state.inner.lock().unwrap().recent_mcp_done.is_empty());
    call_notify(
        &state,
        &base,
        json!({"project":" Chat ","title":"T","content":"ok","harness":" Codex "}),
    )
    .send()
    .await
    .unwrap();
    for query in ["?kind=done&harness=CODEX", "?event=Stop"] {
        let result = post_hook(&state, &base, query, json!({"cwd":"/work/chat"})).await;
        assert_eq!(result, json!({"skipped":true,"reason":"recent_mcp_notify"}));
    }
    assert_eq!(calls.lock().unwrap().len(), 4);
    for body in [
        json!({"project":"Chat","kind":"approval"}),
        json!({"project":"Chat","kind":"question"}),
        json!({"project":"Chat","force":true}),
        json!({"project":"other"}),
        json!({"project":"Chat","harness":"Pi"}),
    ] {
        assert_eq!(
            post_hook(&state, &base, "?kind=done", body).await["skipped"],
            false
        );
    }
    assert_eq!(calls.lock().unwrap().len(), 9);
    state.inner.lock().unwrap().recent_mcp_done[0].2 -= Duration::from_secs(6);
    let body = json!({"project":"Chat","harness":"Pi","kind":"done"});
    assert_eq!(
        post_hook(
            &state,
            &base,
            "?harness=Codex&kind=done",
            json!({"project":"Chat"})
        )
        .await["skipped"],
        false
    );
    assert!(state.inner.lock().unwrap().recent_mcp_done.is_empty());
    call_notify(
        &state,
        &base,
        json!({"project":"Chat","title":"T","content":"ok"}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        post_hook(&state, &base, "", body.clone()).await["reason"],
        "recent_mcp_notify"
    );
    {
        let mut rt = state.inner.lock().unwrap();
        for index in 0..65 {
            rt.record_mcp_done("pi".into(), index.to_string());
        }
        assert_eq!(rt.recent_mcp_done.len(), 64);
        assert_eq!(rt.recent_mcp_done.front().unwrap().1, "1");
        rt.reset_sessions();
        assert!(rt.recent_mcp_done.is_empty());
    }
    assert_eq!(post_hook(&state, &base, "", body).await["skipped"], false);
}

async fn run_node(dir: &Path, args: &[&str], stdin: &str) -> String {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let mut child = tokio::process::Command::new("node")
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .await
        .unwrap();
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
async fn managed_helper_fails_open_and_reloads_the_loopback_credentials() {
    let (dir, state, _, calls) = setup().await;
    let home = dir.path().join("fake home");
    let config = dir.path().join("Chat 配置");
    hooks::change(&config, &home, "antigravity", true).unwrap();
    let args = [
        "Chat 配置/chat-hook-notify.mjs",
        "--harness",
        "Antigravity",
        "--kind",
        "done",
        "--event",
        "Stop",
        "--antigravity",
    ];
    run_node(dir.path(), &["--check", args[0]], "").await;
    assert_eq!(run_node(dir.path(), &args, "not-json").await, "{}\n");
    let file = config.join("local-mcp.json");
    let mut settings = state.inner.lock().unwrap().config.clone();
    let secret = settings.local_secret.clone();
    settings.local_secret = "wrong".into();
    settings.save(&file).unwrap();
    assert_eq!(run_node(dir.path(), &args, "").await, "{}\n");
    assert!(calls.lock().unwrap().is_empty());
    settings.local_secret = secret.clone();
    settings.save(&file).unwrap();
    let input = json!({"workspacePaths":["C:\\repo\\app"], "lastUserInput":"检查", "last_assistant_message":"完成"});
    assert_eq!(
        run_node(dir.path(), &args, &input.to_string()).await,
        "{}\n"
    );
    let config_json = std::fs::read_to_string(home.join(".gemini/config/hooks.json")).unwrap();
    assert!(!config_json.contains(&secret));
    assert!(!config_json.contains(&format!(":{}", settings.port)));
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let mut received = calls[0].1.clone();
    let auto_event_id = received["native"]["event_id"]
        .as_str()
        .expect("notify.mjs must assign stable event_id before POST")
        .to_owned();
    assert!(auto_event_id.starts_with("hk-"), "{auto_event_id}");
    received["native"]
        .as_object_mut()
        .unwrap()
        .remove("event_id");
    assert_eq!(
        received,
        json!({
            "kind":"done","harness":"Antigravity","project":"app","title":"检查","content":"完成","force":false,
            "native":{"workspace_paths":["C:\\repo\\app"]}
        })
    );
}

#[tokio::test]
async fn helper_omits_absent_and_valueless_cli_options() {
    let (dir, state, _, calls) = setup().await;
    let config = dir.path().join("config");
    hooks::change(&config, &dir.path().join("home"), "codex", true).unwrap();
    state
        .inner
        .lock()
        .unwrap()
        .config
        .save(&config.join("local-mcp.json"))
        .unwrap();
    let script = "config/chat-hook-notify.mjs";
    run_node(dir.path(), &[script], r#"{"hook_event_name":"Stop"}"#).await;
    run_node(
        dir.path(),
        &[script, "--harness", "--kind", "--event", "Stop"],
        "{}",
    )
    .await;
    run_node(
        dir.path(),
        &[script, "--event", "--harness", "Claude Code", "--kind"],
        "{}",
    )
    .await;
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    for (_, body) in &calls[..2] {
        assert!(body["harness"].is_null());
        assert_eq!(body["kind"], "done");
    }
    assert_eq!(calls[2].1["harness"], "Claude Code");
    assert_eq!(calls[2].1["kind"], "approval");
}

#[tokio::test]
async fn command_hooks_quote_paths_and_harness_names_in_the_native_shell() {
    let (dir, state, _, calls) = setup().await;
    let home = dir.path().join("home");
    let config = dir.path().join("Chat config with spaces");
    hooks::change(&config, &home, "claude", true).unwrap();
    let settings = state.inner.lock().unwrap().config.clone();
    settings.save(&config.join("local-mcp.json")).unwrap();
    let exercise = r#"
        import { execSync, execFileSync } from "node:child_process";
        import { readFileSync } from "node:fs";
        const { hooks } = JSON.parse(readFileSync(".claude/settings.json", "utf8"));
        const command = hooks.PermissionRequest[0].hooks[0].command;
        const options = { input: '{"tool_name":"Bash"}', timeout: 4500 };
        execSync(command, options);
        if (process.platform === "win32") {
          execFileSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", command], options);
        }
    "#;
    run_node(&home, &["--input-type=module", "-e", exercise], "").await;
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), if cfg!(windows) { 2 } else { 1 });
    for (_, body) in calls.iter() {
        assert_eq!(body["harness"], "Claude Code");
        assert_eq!(body["kind"], "approval");
        assert_eq!(body["title"], "需要审批 · Bash");
    }
}

#[tokio::test]
async fn deepseek_observes_approvals_before_the_desktop_answerer_and_uses_current_cwd() {
    let (dir, state, _, _) = setup().await;
    let home = dir.path().join("home");
    let config = dir.path().join("config");
    hooks::change(&config, &home, "deepseek", true).unwrap();
    state
        .inner
        .lock()
        .unwrap()
        .config
        .save(&config.join("local-mcp.json"))
        .unwrap();
    let exercise = r#"
        import assert from "node:assert/strict";
        import { apply } from "./.dsh/chat-notify.mjs";
        import { promises as fs } from "node:fs";
        const sent = [];
        globalThis.fetch = async (_, { body }) => {
          sent.push(JSON.parse(body));
          return {};
        };
        const read = fs.readFile;
        let reads = 0;
        fs.readFile = (...args) => { reads++; return read(...args); };
        let cwd = "/repo/before";
        const session = { id: "main", header: { cwd: "/repo/original" } };
        const result = Promise.resolve("allowed-once");
        let answered = 0;
        // The existing desktop answerer owns the result and never calls next().
        const listeners = [() => { answered++; return result; }];
        let emit;
        apply({
          on(event, listener, options) {
            if (event === "session/event") emit = (type, data) => listener(session, { type, data });
            if (event === "approval/request") {
              if (options?.prepend) listeners.unshift(listener);
              else listeners.push(listener);
            }
          },
          get: name => name === "workingDirectory" ? { get: current => current.id === session.id ? cwd : null } : null,
        });
        function approve(toolName) {
          const expected = answered + 1;
          const request = { toolName, get agent() {
            assert.equal(answered, expected);
            return { session: { ...session } };
          }};
          const dispatch = index => listeners[index](request, () => dispatch(index + 1));
          assert.equal(dispatch(0), result);
          assert.equal(answered, expected);
        }
        emit("turn/start");
        emit("user/message", { source: { kind: "ds-bot" } });
        approve("internal");
        emit("user/message", { source: { kind: "user" } });
        cwd = "/repo/approval";
        approve("Edit");
        cwd = "/repo/end";
        emit("turn/end", { reason: { kind: "error", error: { code: "AUTH" } } });
        process.once("beforeExit", () => {
          const approval = sent.find(item => item.hook_event_name === "approval/request");
          assert.equal(approval?.tool_name, "Edit");
          assert.equal(approval.cwd, "/repo/approval");
          const end = sent.find(item => item.hook_event_name === "turn/end");
          assert.equal(end.cwd, "/repo/end");
          assert.equal(end.error, "AUTH");
          assert.equal(sent.length, 2);
          assert.equal(reads, 2);
        });
    "#;
    run_node(&home, &["--input-type=module", "-e", exercise], "").await;
}

#[tokio::test]
async fn pi_preserves_assistant_text_and_flushes_only_on_shutdown() {
    let (dir, state, _, calls) = setup().await;
    let home = dir.path().join("home");
    let config = dir.path().join("config");
    hooks::change(&config, &home, "pi", true).unwrap();
    state
        .inner
        .lock()
        .unwrap()
        .config
        .save(&config.join("local-mcp.json"))
        .unwrap();
    std::fs::copy(
        home.join(".pi/agent/extensions/chat-notify.ts"),
        home.join("pi.mjs"),
    )
    .unwrap();
    let exercise = r#"
        import assert from "node:assert/strict";
        import extension from "./pi.mjs";
        const post = globalThis.fetch;
        let delivered = 0;
        globalThis.fetch = async (...args) => {
          const response = await post(...args);
          if (response.ok) delivered++;
          return response;
        };
        const pi = {};
        extension({ on: (name, callback) => pi[name] = callback });
        const ctx = { cwd: "/repo/pi", sessionManager: { getSessionId: () => "main" } };
        const assistant = content => ({ role: "assistant", content });
        const toolCall = assistant([{ type: "toolCall", name: "Read" }]);
        const send = message => pi.message_end({ message }, ctx);
        const end = event => assert.equal(pi.agent_end(event, ctx), undefined);
        pi.agent_start({}, ctx);
        send(assistant("continued"));
        end({ willContinue: true });
        end({});
        pi.agent_start({}, ctx);
        send(assistant("before tool"));
        send({ ...toolCall, stopReason: "error", errorMessage: "tool failed" });
        end({});
        pi.agent_start({}, ctx);
        send(toolCall);
        end({ messages: [
          assistant("older"), assistant([{ type: "text", text: "from " }, { type: "text", text: "history" }]),
          toolCall, { role: "user", content: "ignored" },
        ] });
        send(assistant("aborted"));
        send({ ...toolCall, stopReason: "aborted" });
        end({});
        assert.equal(pi.tool_approval_requested({ toolName: "Read" }, ctx), undefined);
        assert.equal(delivered, 0);
        await pi.session_shutdown({ reason: "quit" }, ctx);
        // Check before Node drains any remaining work on its own.
        assert.equal(delivered, 4);
        assert.deepEqual(await pi.session_shutdown({ reason: "quit" }, ctx), []);
    "#;
    run_node(&home, &["--input-type=module", "-e", exercise], "").await;
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 4, "{calls:?}");
    for (title, content) in [
        ("执行完成", "continued"),
        ("执行出错", "before tool"),
        ("执行完成", "from history"),
        ("需要审批 · Read", "需要审批 · Read"),
    ] {
        assert!(
            calls
                .iter()
                .any(|(_, body)| body["title"] == title && body["content"] == content),
            "{calls:?}"
        );
    }
}

#[tokio::test]
async fn pi_one_shot_can_exit_immediately_after_shutdown() {
    let (dir, state, _, calls) = setup().await;
    let home = dir.path().join("home");
    let config = dir.path().join("config");
    hooks::change(&config, &home, "pi", true).unwrap();
    state
        .inner
        .lock()
        .unwrap()
        .config
        .save(&config.join("local-mcp.json"))
        .unwrap();
    std::fs::copy(
        home.join(".pi/agent/extensions/chat-notify.ts"),
        home.join("pi.mjs"),
    )
    .unwrap();
    let exercise = r#"
        import extension from "./pi.mjs";
        const pi = {};
        extension({ on: (name, callback) => pi[name] = callback });
        const ctx = { cwd: "/repo/one-shot" };
        pi.agent_end({ messages: [{ role: "assistant", content: "one-shot reply" }] }, ctx);
        await pi.session_shutdown({ reason: "quit" }, ctx);
        process.exit(0);
    "#;
    run_node(&home, &["--input-type=module", "-e", exercise], "").await;
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1["content"], "one-shot reply");
}

#[tokio::test]
async fn generated_extensions_filter_background_turns_and_delegate_approval() {
    let (dir, state, _, calls) = setup().await;
    let home = dir.path().join("home");
    let config = dir.path().join("Chat 配置");
    for id in ["pi", "deepseek"] {
        hooks::change(&config, &home, id, true).unwrap();
    }
    let settings = state.inner.lock().unwrap().config.clone();
    settings.save(&config.join("local-mcp.json")).unwrap();
    // Pi 模板使用 TypeScript 的 JS 子集，复制后可直接交给 Node 18 运行。
    std::fs::copy(
        home.join(".pi/agent/extensions/chat-notify.ts"),
        home.join("pi.mjs"),
    )
    .unwrap();
    for file in ["pi.mjs", ".dsh/chat-notify.mjs"] {
        run_node(&home, &["--check", file], "").await;
        assert!(!std::fs::read_to_string(home.join(file))
            .unwrap()
            .contains(&settings.local_secret));
    }
    let exercise = r#"
        import assert from "node:assert/strict";
        import piExtension from "./pi.mjs";
        import { apply, name, inject } from "./.dsh/chat-notify.mjs";
        const pi = {};
        piExtension({ on: (event, cb) => pi[event] = cb });
        const ctx = { cwd: "/repo/pi", sessionManager: { getSessionId: () => "pi" } };
        const parts = [{ type: "text", text: "A" }, { type: "thinking", text: "private" }, { type: "text", text: "B" }];
        pi.before_agent_start({}, ctx);
        pi.message_end({ message: { role: "assistant", content: "old" } }, ctx);
        pi.agent_end({ willContinue: true }, ctx);
        pi.agent_start({}, ctx);
        pi.message_end({ message: { role: "assistant", content: parts } }, ctx);
        pi.message_end({ message: { role: "user", content: "ignored" } }, ctx);
        assert.equal(pi.agent_end({}, ctx), undefined);
        pi.agent_end({ aborted: true }, ctx);
        pi.agent_end({}, { ...ctx, agentKind: "sub" });
        pi.tool_approval_requested({}, { sessionManager: { getHeader: () => ({ parentSession: "parent" }) } });
        pi.tool_approval_requested({ toolName: "Edit" }, ctx);

        assert.equal(name, "chat-notify");
        assert.deepEqual(inject, []);
        const ds = {};
        apply({ on: (event, cb) => ds[event] = cb });
        const session = { id: "main", header: { cwd: "/repo/dsh" } };
        const emit = (type, data, target = session) => ds["session/event"](target, { type, data });
        emit("turn/start");
        emit("user/message", { source: { kind: "ds-bot" } });
        emit("turn/end");
        for (const kind of ["aborted", "interrupted", "forked"]) emit("turn/end", { reason: { kind } });
        for (const meta of [{ origin: "subagent" }, { parentSession: "p" }, { delegationDepth: 1 }])
          emit("turn/end", {}, { meta });
        emit("turn/start");
        emit("user/message", { source: { kind: "system" } });
        emit("user/message", { source: { kind: "user" } });
        emit("assistant/message", { message: { content: "old" } });
        emit("assistant/message", { message: { content: parts } });
        emit("turn/end", { reason: { kind: "completed" } });
        emit("turn/start");
        emit("turn/end", { reason: { kind: "error", error: { message: "broken" } } });
        const result = Promise.resolve("prompt");
        for (const target of [session, { header: { origin: "subagent" } }]) {
          let delegated = 0;
          const req = { get agent() { assert.equal(delegated, 1); return { session: target }; }, toolName: "Read" };
          assert.equal(ds["approval/request"](req, () => { delegated++; return result; }), result);
          assert.equal(delegated, 1);
        }
    "#;
    run_node(&home, &["--input-type=module", "-e", exercise], "").await;
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 5, "{calls:?}");
    for (project, kind, title, content) in [
        ("pi", "done", "执行完成", "AB"),
        ("pi", "approval", "需要审批 · Edit", "需要审批 · Edit"),
        ("dsh", "done", "执行完成", "AB"),
        ("dsh", "done", "执行出错", "broken"),
        ("dsh", "approval", "需要审批 · Read", "需要审批 · Read"),
    ] {
        assert!(
            calls.iter().any(|(_, body)| body["project"] == project
                && body["kind"] == kind
                && body["title"] == title
                && body["content"] == content),
            "{calls:?}"
        );
    }
}

#[tokio::test]
async fn hook_extracts_latest_reply_from_jsonl_transcript_and_stops_at_user_turn() {
    let (dir, state, base, _calls) = setup().await;
    let antigravity = dir.path().join("antigravity.jsonl");
    std::fs::write(
        &antigravity,
        [
            json!({"type":"PLANNER_RESPONSE","content":"上一轮回复"}).to_string(),
            json!({"type":"USER_INPUT","source":"USER_EXPLICIT","content":"本轮提问"}).to_string(),
            json!({"type":"PLANNER_RESPONSE","content":"中间进度"}).to_string(),
            json!({"type":"GENERIC","content":"工具输出"}).to_string(),
            json!({"type":"PLANNER_RESPONSE","content":"最终简短结论"}).to_string(),
        ]
        .join("\n"),
    )
    .unwrap();
    let res = post_hook(
        &state,
        &base,
        "?harness=Antigravity&kind=done",
        json!({
            "workspacePaths": ["C:\\repo\\chat"],
            "lastUserInput": "本轮提问",
            "transcriptPath": antigravity,
            "terminationReason": "NO_TOOL_CALL"
        }),
    )
    .await;
    assert_eq!(res["received"]["project"], "chat");
    assert_eq!(res["received"]["title"], "本轮提问");
    assert_eq!(res["received"]["content"], "最终简短结论");

    // 遇到本轮 USER_INPUT 即停止，不能把上一轮回复带进来。
    let empty_turn = dir.path().join("empty_turn.jsonl");
    std::fs::write(
        &empty_turn,
        [
            json!({"type":"PLANNER_RESPONSE","content":"上一轮旧回复"}).to_string(),
            json!({"type":"USER_INPUT","content":"新提问"}).to_string(),
            json!({"type":"PLANNER_RESPONSE","content":"  "}).to_string(),
        ]
        .join("\n"),
    )
    .unwrap();
    let res = post_hook(
        &state,
        &base,
        "?harness=Antigravity&kind=done",
        json!({
            "lastUserInput": "新提问",
            "transcriptPath": empty_turn
        }),
    )
    .await;
    assert_eq!(res["received"]["content"], "任务已完成：新提问");

    // 兼容 Claude / Codex transcript_path，且拒绝非 .jsonl 文件与错误结束回退。
    let claude = dir.path().join("claude.jsonl");
    std::fs::write(
        &claude,
        [
            json!({"type":"user","message":{"role":"user","content":"检查"}}).to_string(),
            json!({"type":"assistant","message":{"content":[{"type":"thinking","text":"隐藏"},{"type":"text","text":"Claude 回复"}]}}).to_string(),
        ]
        .join("\n"),
    )
    .unwrap();
    let res = post_hook(
        &state,
        &base,
        "?harness=Claude%20Code&kind=done",
        json!({"transcript_path": claude}),
    )
    .await;
    assert_eq!(res["received"]["content"], "Claude 回复");

    let secret = dir.path().join("secret.json");
    std::fs::write(
        &secret,
        json!({"type":"PLANNER_RESPONSE","content":"不应读取"}).to_string(),
    )
    .unwrap();
    let res = post_hook(
        &state,
        &base,
        "?harness=Antigravity&kind=done",
        json!({"transcriptPath": secret}),
    )
    .await;
    assert_eq!(res["received"]["content"], "Antigravity 已完成本轮执行");

    let res = post_hook(
        &state,
        &base,
        "?harness=Antigravity&kind=done",
        json!({"transcriptPath": antigravity, "terminationReason": "ERROR", "lastUserInput": "失败任务"}),
    )
    .await;
    assert_eq!(res["received"]["title"], "执行出错");
    assert_eq!(res["received"]["content"], "任务执行出错：失败任务");
}

#[tokio::test]
async fn antigravity_native_routing_isolation_and_secret_scrubbing() {
    let (_dir, state, base, calls) = setup().await;
    // 未授权 MCP 与伪造 native 字段均拒绝，且正常 MCP 上报绝不携带 native。
    let unauth = Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("{base}/mcp"))
        .bearer_auth("wrong")
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"chat_notify","arguments":{"project":"chat","title":"B","content":"x"}}}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    for forged in [
        json!({"project":"chat","title":"B","content":"x","rootConversationId":"conv-a"}),
        json!({"project":"chat","title":"B","content":"x","native":{"root_conversation_id":"conv-a"}}),
    ] {
        let res = call_notify(&state, &base, forged).send().await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(res["error"]["code"], -32602);
    }
    let mcp_b = call_notify(
        &state,
        &base,
        json!({"project":"chat","title":"B","content":"via mcp","harness":"Antigravity"}),
    )
    .send()
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap();
    assert!(mcp_b["result"]["structuredContent"]["received"].get("native").is_none());

    // 同项目不同会话：B 的 MCP 通知不得吞掉 A 的 Hook，且 A/B、同目录双项目、根子会话、无项目均独立保留。
    let cases = [
        (
            "?harness=Antigravity&kind=done",
            json!({"projectId":"ag-proj-chat","rootConversationId":"conv-a","conversationId":"conv-a","workspacePaths":["C:\\repo\\chat"],"cwd":"C:\\repo\\chat","turnId":"t-a","eventId":"e-a","last_assistant_message":"A"}),
            json!({"project_id":"ag-proj-chat","root_conversation_id":"conv-a","conversation_id":"conv-a","workspace_paths":["C:\\repo\\chat"],"cwd":"C:\\repo\\chat","turn_id":"t-a","event_id":"e-a"}),
        ),
        (
            "?harness=Antigravity&kind=done",
            json!({"projectId":"ag-proj-chat","rootConversationId":"conv-b","conversationId":"conv-b","workspacePaths":["C:\\repo\\chat"],"last_assistant_message":"B"}),
            json!({"project_id":"ag-proj-chat","root_conversation_id":"conv-b","conversation_id":"conv-b","workspace_paths":["C:\\repo\\chat"]}),
        ),
        (
            "?harness=Antigravity&kind=done",
            json!({"projectId":"ag-alpha","rootConversationId":"c-alpha","conversationId":"c-alpha","workspacePaths":["C:\\repo\\chat","C:\\repo\\chat"],"last_assistant_message":"alpha"}),
            json!({"project_id":"ag-alpha","root_conversation_id":"c-alpha","conversation_id":"c-alpha","workspace_paths":["C:\\repo\\chat"]}),
        ),
        (
            "?harness=Antigravity&kind=done",
            json!({"project_id":"ag-beta","root_conversation_id":"c-beta","conversation_id":"c-beta","workspace_paths":["C:\\repo\\chat"],"lastAssistantMessage":"beta"}),
            json!({"project_id":"ag-beta","root_conversation_id":"c-beta","conversation_id":"c-beta","workspace_paths":["C:\\repo\\chat"]}),
        ),
        (
            "?harness=Antigravity",
            json!({
                "hookEventName":"PermissionRequest","projectId":"ag-proj-1","rootConversationId":"conv-root","conversationId":"conv-child",
                "turnId":7,"eventId":"evt-9","approvalRequestId":"apr-1","toolName":"Bash","message":"允许？",
                "authorization":"Bearer top-secret","apiKey":"sk-leak","tool_input":{"cmd":"echo SECRET"},"env":{"TOKEN":"x"},"transcriptPath":"C:\\private.jsonl"
            }),
            json!({"project_id":"ag-proj-1","root_conversation_id":"conv-root","conversation_id":"conv-child","turn_id":"7","event_id":"evt-9","approval_id":"apr-1"}),
        ),
        (
            "?harness=Antigravity&kind=done",
            json!({"project":"chat","title":"标题","session_id":"channel-id","conversation_id":"conv-solo","root_conversation_id":"x".repeat(300),"project_id":"bad\nid","cwd":"C:\\repo\\chat\\app","last_assistant_message":"solo"}),
            json!({"conversation_id":"conv-solo","cwd":"C:\\repo\\chat\\app"}),
        ),
    ];
    for (query, body, expected_native) in cases {
        let res = post_hook(&state, &base, query, body).await;
        assert_eq!(res["skipped"], false);
        assert_eq!(res["received"]["native"], expected_native);
        let raw = res["received"].to_string();
        for forbidden in ["top-secret", "sk-leak", "SECRET", "private.jsonl", "tool_input"] {
            assert!(!raw.contains(forbidden), "leaked {forbidden}");
        }
    }
    assert_eq!(calls.lock().unwrap().len(), 7);
}

#[tokio::test]
async fn antigravity_long_text_summary_only_and_legacy_compat() {
    let (dir, state, base, calls) = setup().await;
    let long = format!("{}END", "测".repeat(19_997));
    let direct = post_hook(
        &state,
        &base,
        "?harness=Antigravity&kind=done",
        json!({"rootConversationId":"c1","conversationId":"c1","last_assistant_message":long}),
    )
    .await;
    assert_eq!(direct["received"]["content"].as_str().unwrap().chars().count(), 16_000);
    assert_eq!(direct["received"]["native"]["full_text"], long);
    assert!(direct["received"]["native"].get("text_status").is_none());

    let transcript = dir.path().join("long.jsonl");
    std::fs::write(&transcript, json!({"type":"PLANNER_RESPONSE","content":long}).to_string()).unwrap();
    let from_file = post_hook(
        &state,
        &base,
        "?harness=Antigravity&kind=done",
        json!({"rootConversationId":"c2","conversationId":"c2","transcriptPath":transcript}),
    )
    .await;
    assert_eq!(from_file["received"]["native"]["full_text"], long);
    assert!(!from_file["received"].to_string().contains("long.jsonl"));

    let huge = post_hook(
        &state,
        &base,
        "?harness=Antigravity&kind=done",
        json!({"rootConversationId":"c3","conversationId":"c3","last_assistant_message":"🚀".repeat(65_000)}),
    )
    .await;
    assert_eq!(huge["received"]["content"], "🚀".repeat(16_000));
    assert_eq!(huge["received"]["native"]["full_text"], "🚀".repeat(64_000));
    assert_eq!(huge["received"]["native"]["text_status"], "truncated");

    let summary_only = post_hook(
        &state,
        &base,
        "?harness=Antigravity&kind=done",
        json!({"rootConversationId":"c4","conversationId":"c4","lastUserInput":"检查构建"}),
    )
    .await;
    assert_eq!(summary_only["received"]["content"], "任务已完成：检查构建");
    assert_eq!(summary_only["received"]["native"]["text_status"], "summary_only");
    assert!(summary_only["received"]["native"].get("full_text").is_none());

    // 旧通知不附带 native 且沿用项目级 MCP 去重。
    let legacy = post_hook(
        &state,
        &base,
        "?harness=Antigravity&kind=done",
        json!({"project":"legacy-app","title":"旧任务","content":"旧正文"}),
    )
    .await;
    assert!(legacy["received"].get("native").is_none());
    call_notify(&state, &base, json!({"project":"legacy-app","title":"T","content":"ok","harness":"Antigravity"}))
        .send()
        .await
        .unwrap();
    let count = calls.lock().unwrap().len();
    assert_eq!(
        post_hook(&state, &base, "?harness=Antigravity&kind=done", json!({"project":"legacy-app"})).await,
        json!({"skipped":true,"reason":"recent_mcp_notify"})
    );
    assert_eq!(calls.lock().unwrap().len(), count);
}

#[tokio::test]
async fn antigravity_distinguishes_desktop_vs_cli_data_dir_and_marks_failed_hook() {
    let (_dir, state, base, _calls) = setup().await;
    let cases = [
        (
            json!({
                "rootConversationId": "conv-cli-1",
                "conversationId": "conv-cli-1",
                "transcriptPath": "C:\\Users\\alice\\.gemini\\antigravity-cli\\brain\\conv-cli-1\\transcript.jsonl",
                "last_assistant_message": "cli output"
            }),
            Some("antigravity_cli"),
            None,
        ),
        (
            json!({
                "rootConversationId": "conv-desk-1",
                "conversationId": "conv-desk-1",
                "transcriptPath": "/home/alice/.gemini/antigravity/brain/conv-desk-1/transcript.jsonl",
                "last_assistant_message": "desktop output"
            }),
            Some("antigravity_desktop"),
            None,
        ),
        (
            json!({
                "rootConversationId": "conv-desk-err",
                "conversationId": "conv-desk-err",
                "transcriptPath": "C:\\Users\\alice\\.gemini\\antigravity\\brain\\conv-desk-err\\transcript.jsonl",
                "terminationReason": "ERROR",
                "error": "build failed"
            }),
            Some("antigravity_desktop"),
            Some(true),
        ),
    ];
    for (body, want_runtime, want_failed) in cases {
        let res = post_hook(&state, &base, "?harness=Antigravity&kind=done", body).await;
        assert_eq!(res["skipped"], false);
        assert_eq!(
            res["received"]["native"]["source_runtime"].as_str(),
            want_runtime
        );
        assert_eq!(res["received"]["native"]["failed"].as_bool(), want_failed);
        assert!(
            !res["received"].to_string().contains("transcript.jsonl"),
            "transcriptPath must never leak"
        );
    }
}

#[tokio::test]
async fn cli_stop_hooks_extract_native_session_identity_for_codex_pi_dsh_and_claude() {
    let (_dir, state, base, _calls) = setup().await;

    let codex_tid = "11111111-1111-4111-8111-111111111111";
    let res_codex = post_hook(
        &state,
        &base,
        "?harness=Codex&kind=done",
        json!({
            "thread-id": codex_tid,
            "turn-id": "turn-42",
            "cwd": "C:\\work\\repo",
            "last-assistant-message": "Codex completed"
        }),
    )
    .await;
    assert_eq!(res_codex["received"]["content"], "Codex completed");
    assert_eq!(res_codex["received"]["native"]["conversation_id"], codex_tid);
    assert_eq!(res_codex["received"]["native"]["turn_id"], "turn-42");

    let claude_sid = "44444444-4444-4444-8444-444444444444";
    let res_claude = post_hook(
        &state,
        &base,
        "?harness=Claude%20Code&kind=done",
        json!({
            "session_id": claude_sid,
            "cwd": "C:\\work\\repo",
            "last_assistant_message": "Claude completed"
        }),
    )
    .await;
    assert_eq!(res_claude["received"]["native"]["conversation_id"], claude_sid);

    let dsh_sid = "session-33333333-3333-4333-8333-333333333333";
    let res_dsh = post_hook(
        &state,
        &base,
        "?harness=DeepSeek%20Harness&kind=done",
        json!({
            "session_id": dsh_sid,
            "turn_id": "t-9",
            "cwd": "C:\\work\\repo",
            "last_assistant_message": "DSH completed"
        }),
    )
    .await;
    assert_eq!(res_dsh["received"]["native"]["conversation_id"], dsh_sid);
    assert_eq!(res_dsh["received"]["native"]["turn_id"], "t-9");

    // 校验 managed_task_id / managed_op_id / presented_on_native 透传与非法 UUID 过滤。
    let mtid = Uuid::new_v4().to_string();
    let moid = Uuid::new_v4().to_string();
    let res_managed = post_hook(
        &state,
        &base,
        "?harness=Claude%20Code&kind=approval",
        json!({
            "session_id": claude_sid,
            "cwd": "C:\\work\\repo",
            "tool_name": "Bash",
            "managed_task_id": &mtid,
            "managed_op_id": &moid,
            "presented_on_native": true
        }),
    )
    .await;
    assert_eq!(res_managed["received"]["native"]["managed_task_id"], mtid);
    assert_eq!(res_managed["received"]["native"]["managed_op_id"], moid);
    assert_eq!(
        res_managed["received"]["native"]["presented_on_native"],
        true
    );

    let res_bad_managed = post_hook(
        &state,
        &base,
        "?harness=Claude%20Code&kind=approval",
        json!({
            "session_id": claude_sid,
            "cwd": "C:\\work\\repo",
            "tool_name": "Bash",
            "managed_task_id": "not-a-uuid",
            "managed_op_id": "also-bad"
        }),
    )
    .await;
    assert!(res_bad_managed["received"]["native"]
        .get("managed_task_id")
        .is_none());
    assert!(res_bad_managed["received"]["native"]
        .get("managed_op_id")
        .is_none());
}

#[tokio::test]
async fn managed_cli_hooks_suppress_done_keep_approval_correlation_and_reuse_event_id_on_retry() {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let (dir, state, _, calls) = setup().await;
    let home = dir.path().join("home");
    let config = dir.path().join("config");
    for h in ["codex", "claude", "pi", "deepseek"] {
        hooks::change(&config, &home, h, true).unwrap();
    }
    state
        .inner
        .lock()
        .unwrap()
        .config
        .save(&config.join("local-mcp.json"))
        .unwrap();

    let mtid = Uuid::new_v4().to_string();
    let moid = Uuid::new_v4().to_string();
    let helper = config.join("chat-hook-notify.mjs");
    let sid = "55555555-5555-4555-8555-555555555555";

    // 1. 主动派发标记下，Codex/Claude 的 done Hook 在源头静默抑制（0 次上报），但 approval 仍放行并附带非敏感关联 ID。
    for (harness, exec_id) in [("Codex", "codex"), ("Claude Code", "claude")] {
        let mut child = tokio::process::Command::new("node")
            .current_dir(dir.path())
            .args([
                helper.to_str().unwrap(),
                "--harness",
                harness,
                "--kind",
                "done",
            ])
            .env("CHAT_PA_MANAGED_EXEC", "1")
            .env("CHAT_PA_MANAGED_EXECUTOR", exec_id)
            .env("CHAT_PA_MANAGED_TASK_ID", &mtid)
            .env("CHAT_PA_MANAGED_OP_ID", &moid)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                json!({"session_id": sid, "cwd": "C:\\repo", "last_assistant_message": "done"})
                    .to_string()
                    .as_bytes(),
            )
            .await
            .unwrap();
        assert!(child.wait_with_output().await.unwrap().status.success());
    }
    assert!(
        calls.lock().unwrap().is_empty(),
        "managed CLI done hooks must be suppressed at source"
    );

    // 同一托管环境变量下，Claude PermissionRequest (approval) 不得被抑制，且自动带上 managed_task_id / managed_op_id 与稳定 event_id。
    let mut child = tokio::process::Command::new("node")
        .current_dir(dir.path())
        .args([
            helper.to_str().unwrap(),
            "--harness",
            "Claude Code",
            "--kind",
            "approval",
        ])
        .env("CHAT_PA_MANAGED_EXEC", "1")
        .env("CHAT_PA_MANAGED_EXECUTOR", "claude")
        .env("CHAT_PA_MANAGED_TASK_ID", &mtid)
        .env("CHAT_PA_MANAGED_OP_ID", &moid)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            json!({"session_id": sid, "cwd": "C:\\repo", "tool_name": "Bash"})
                .to_string()
                .as_bytes(),
        )
        .await
        .unwrap();
    assert!(child.wait_with_output().await.unwrap().status.success());
    {
        let c = calls.lock().unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].1["kind"], "approval");
        assert_eq!(c[0].1["native"]["managed_task_id"], mtid);
        assert_eq!(c[0].1["native"]["managed_op_id"], moid);
        assert!(c[0].1["native"]["event_id"]
            .as_str()
            .is_some_and(|s| s.starts_with("hk-")));
    }

    // 2. 验证 DSH / Pi 插件同样在受管 done 源头抑制、非受管手动回合分配稳定 event_id 并在 503 重试时复用同一 event_id。
    let exercise = r#"
        import assert from "node:assert/strict";
        import { apply } from "./.dsh/chat-notify.mjs";

        const attempts = [];
        globalThis.fetch = async (_url, { body }) => {
          const parsed = JSON.parse(body);
          attempts.push(parsed);
          if (attempts.length === 1) return { ok: false, status: 503, body: { cancel: async () => {} } };
          return { ok: true, status: 200, body: { cancel: async () => {} } };
        };

        let emit;
        const session = { id: "session-66666666-6666-4666-8666-666666666666", header: { cwd: "/repo/dsh" } };
        apply({
          on(ev, fn) {
            if (ev === "session/event") emit = (type, data) => fn(session, { type, data });
          },
        });

        // 受管模式下的 DSH turn/end (done) 应被源头抑制
        process.env.CHAT_PA_MANAGED_EXEC = "1";
        process.env.CHAT_PA_MANAGED_EXECUTOR = "deepseek";
        process.env.CHAT_PA_MANAGED_TASK_ID = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        process.env.CHAT_PA_MANAGED_OP_ID = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        emit("turn/start", {});
        emit("user/message", { source: { kind: "user" } });
        emit("assistant/message", { message: { content: "managed" } });
        emit("turn/end", { reason: { kind: "done" } });
        await new Promise((r) => setTimeout(r, 80));
        assert.equal(attempts.length, 0, "managed DSH done must be suppressed");

        // 清除受管标记后（手动会话），无 turn_id/event_id 时应在首次上报前分配 event_id，并在 503 重试时复用同一 event_id
        delete process.env.CHAT_PA_MANAGED_EXEC;
        delete process.env.CHAT_PA_MANAGED_EXECUTOR;
        delete process.env.CHAT_PA_MANAGED_TASK_ID;
        delete process.env.CHAT_PA_MANAGED_OP_ID;
        emit("turn/start", {});
        emit("user/message", { source: { kind: "user" } });
        emit("assistant/message", { message: { content: "manual reply" } });
        emit("turn/end", { reason: { kind: "done" } });
        await new Promise((r) => setTimeout(r, 150));
        assert.equal(attempts.length, 2, "503 retry must send twice");
        assert.ok(typeof attempts[0].event_id === "string" && attempts[0].event_id.startsWith("hk-"));
        assert.equal(attempts[0].event_id, attempts[1].event_id, "retry must reuse the exact same event_id");
    "#;
    run_node(&home, &["--input-type=module", "-e", exercise], "").await;
}

#[tokio::test]
async fn hook_preserves_short_raw_content_spaces_and_crlf() {
    let (_dir, state, base, _calls) = setup().await;
    let raw = "  第一行\r\n第二行  ";
    let res = post_hook(
        &state,
        &base,
        "?harness=Antigravity&kind=done",
        json!({
            "rootConversationId": "conv-raw-crlf",
            "conversationId": "conv-raw-crlf",
            "last_assistant_message": raw
        }),
    )
    .await;
    assert_eq!(res["skipped"], false);
    assert_eq!(res["received"]["content"], raw);
    assert!(res["received"]["native"].get("full_text").is_none());
}

#[tokio::test]
async fn hook_project_discovery_isolation_lifecycle_restart_and_security() {
    use host_runtime::personal_agent::{
        normalized_dir_key, HarnessTogglePatch, LocalAccountScope, PersonalAgentLocalSettingsPatch,
        PersonalAgentProject,
    };
    use host_runtime::{HostRuntime, HostRuntimeOptions};

    let calls = Calls::default();
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let remote = format!("http://{}", server.local_addr().unwrap());
    let api = Router::new()
        .route(
            "/v1/harness/client/notify",
            post(|AxumState(calls): AxumState<Calls>, Json(body): Json<Value>| async move {
                calls.lock().unwrap().push(("notify".into(), body.clone()));
                Json(json!({"skipped": false, "received": body}))
            }),
        )
        .with_state(calls.clone());
    tokio::spawn(async move { axum::serve(server, api).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let fake_home = dir.path().join("home");
    let config_dir = dir.path().join("config");
    let host_data_dir = dir.path().join("host-data");
    let proj_a = fake_home.join("work").join("proj-a");
    let proj_b = fake_home.join("work").join("proj-b");
    let proj_shared = fake_home.join("work").join("shared");
    let proj_extra = fake_home.join("work").join("extra");
    let ssh_dir = fake_home.join(".ssh");
    for d in [&proj_a, &proj_b, &proj_shared, &proj_extra, &ssh_dir, &config_dir] {
        std::fs::create_dir_all(d).unwrap();
    }

    let make_rt = |data: PathBuf, home: PathBuf| {
        let rt = HostRuntime::with_data_dir(
            data,
            HostRuntimeOptions {
                desktop_account_scoped: true,
                home_dir_override: Some(home),
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();
        rt.set_cloud_control(false).unwrap();
        rt
    };

    let rt_slot: Arc<Mutex<Option<HostRuntime>>> =
        Arc::new(Mutex::new(Some(make_rt(host_data_dir.clone(), fake_home.clone()))));
    let provider: HostRuntimeProvider = {
        let slot = rt_slot.clone();
        Arc::new(move || slot.lock().unwrap().clone())
    };
    let state = LocalMcp::new_with_provider(
        config_dir.join("local-mcp.json"),
        provider,
        Some(fake_home.clone()),
    )
    .unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let user_a = Uuid::new_v4();
    let user_b = Uuid::new_v4();
    let host_a = Uuid::new_v4();
    let host_b = Uuid::new_v4();
    let machine_a = Uuid::new_v4();
    let machine_b = Uuid::new_v4();
    let account_a = Account {
        server_url: remote.clone(),
        user_id: user_a,
    };
    let account_b = Account {
        server_url: remote.clone(),
        user_id: user_b,
    };
    {
        let mut rt = state.inner.lock().unwrap();
        rt.config.port = port;
        rt.config.bindings.insert(
            account_a.key(),
            AccountMachineBinding {
                machine_id: machine_a,
                machine_name: "PC-A".into(),
                machine_token: "ch_harn_machine_a".into(),
                enabled: true,
                auto_away_on_lock: true,
                auto_present_on_focus: true,
                host_id: None, // unbound initially
            },
        );
        rt.config.bindings.insert(
            account_b.key(),
            AccountMachineBinding {
                machine_id: machine_b,
                machine_name: "PC-B".into(),
                machine_token: "ch_harn_machine_b".into(),
                enabled: true,
                auto_away_on_lock: true,
                auto_present_on_focus: true,
                host_id: Some(host_b),
            },
        );
        rt.active = Some(account_a.clone());
    }
    let router = http::router(state.clone());
    tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
    let service = McpService(Ok(state.clone()));

    let rt = rt_slot.lock().unwrap().clone().unwrap();
    rt.pair_local_for_account(
        &remote,
        &host_a.to_string(),
        "chost_a_secret",
        Some("PC-A"),
        Some(&user_a.to_string()),
    )
    .unwrap();
    let scope_a = rt.resolve_personal_agent_scope(None, None).unwrap();

    // 1. Unbound (binding.host_id = None): Hook one-way notify STILL works, 0 candidates collected.
    post_hook(
        &state,
        &base,
        "?harness=Codex&kind=done",
        json!({"cwd": proj_a.to_string_lossy(), "last_assistant_message": "standalone"}),
    )
    .await;
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert!(rt.store.list_discovered_projects(&scope_a).unwrap().is_empty());

    // 2. Bind host_a, but Codex is STILL disabled -> standalone notify works, 0 candidates collected.
    service
        .set_binding_host_id(&account_a, machine_a, Some(host_a))
        .unwrap();
    assert!(service.has_valid_binding_for(&remote, &user_a.to_string(), &host_a.to_string()));
    post_hook(
        &state,
        &base,
        "?harness=Codex&kind=done",
        json!({"cwd": proj_a.to_string_lossy(), "last_assistant_message": "disabled"}),
    )
    .await;
    assert_eq!(calls.lock().unwrap().len(), 2);
    assert!(rt.store.list_discovered_projects(&scope_a).unwrap().is_empty());

    // 3. Enable Codex + Antigravity; verify discovery, dedupe, bad-path filtering, agy_cli exclusion,
    //    and distinct native project IDs sharing one directory.
    let settings = rt
        .update_personal_agent_settings(
            &scope_a,
            PersonalAgentLocalSettingsPatch {
                harnesses: Some(vec![
                    HarnessTogglePatch {
                        id: "codex".into(),
                        enabled: Some(true),
                        ..Default::default()
                    },
                    HarnessTogglePatch {
                        id: "antigravity".into(),
                        enabled: Some(true),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            },
        )
        .unwrap();

    // Valid dir + network/sensitive/config_dir -> only proj_a captured; repeat hook dedupes.
    for _ in 0..2 {
        post_hook(
            &state,
            &base,
            "?harness=Codex&kind=done",
            json!({
                "cwd": proj_a.to_string_lossy(),
                "workspacePaths": [
                    "\\\\fileserver\\share\\repo",
                    "https://evil.test/repo",
                    ssh_dir.to_string_lossy(),
                    config_dir.to_string_lossy(),
                ],
                "last_assistant_message": "ok"
            }),
        )
        .await;
    }
    // Antigravity CLI (agy) must NOT be captured as user's Antigravity desktop project.
    post_hook(
        &state,
        &base,
        "?harness=Antigravity&kind=done",
        json!({
            "projectId": "agy-cli-ignored",
            "cwd": proj_b.to_string_lossy(),
            "transcriptPath": "C:\\Users\\demo\\.gemini\\antigravity-cli\\t.jsonl",
            "last_assistant_message": "cli"
        }),
    )
    .await;
    // Two distinct Antigravity desktop projects sharing the exact same directory.
    for (pid, name) in [("ag-1", "Shared Alpha"), ("ag-2", "Shared Beta")] {
        post_hook(
            &state,
            &base,
            "?harness=Antigravity&kind=done",
            json!({
                "projectId": pid,
                "project": name,
                "workspacePaths": [proj_shared.to_string_lossy()],
                "last_assistant_message": "ag"
            }),
        )
        .await;
    }

    let blocked = vec![config_dir.clone()];
    let views = rt
        .list_discovered_projects_for_scope(&scope_a, &settings, &blocked, false)
        .unwrap();
    assert_eq!(views.len(), 3, "{views:?}");
    assert!(views.iter().all(|v| v.native_project_id.as_deref() != Some("agy-cli-ignored")));
    assert!(views.iter().any(|v| v.native_project_id.as_deref() == Some("ag-1")));
    assert!(views.iter().any(|v| v.native_project_id.as_deref() == Some("ag-2")));
    assert!(views.iter().any(|v| v.harness == "codex" && v.native_project_id.is_none()));
    // Candidates must NEVER become authorized roots automatically!
    assert!(settings.authorized_roots().is_empty());

    // 4. Confirm ag-1 as manual with custom name/alias/pref; then Hook reports a NEW dir proj_extra
    //    for ag-1 -> manual project must NOT elevate proj_extra or lose its name/alias/pref.
    rt.update_personal_agent_settings(
            &scope_a,
            PersonalAgentLocalSettingsPatch {
                projects: Some(vec![PersonalAgentProject {
                    id: "manual-ag-1".into(),
                    name: "My Hand Name".into(),
                    aliases: vec!["hand-alias".into()],
                    directories: vec![proj_shared.to_string_lossy().into_owned()],
                    native_harness: Some("antigravity".into()),
                    native_project_id: Some("ag-1".into()),
                    preferred_harness: Some("antigravity".into()),
                    source: "manual".into(),
                }]),
                ..Default::default()
            },
        )
        .unwrap();
    post_hook(
        &state,
        &base,
        "?harness=Antigravity&kind=done",
        json!({
            "projectId": "ag-1",
            "project": "Hook Renamed",
            "workspacePaths": [proj_shared.to_string_lossy(), proj_extra.to_string_lossy()],
            "last_assistant_message": "new root"
        }),
    )
    .await;
    let settings_after = rt.get_personal_agent_settings(&scope_a).unwrap();
    assert_eq!(settings_after.projects.len(), 1);
    assert_eq!(settings_after.projects[0].name, "My Hand Name");
    assert_eq!(settings_after.projects[0].aliases, vec!["hand-alias"]);
    assert_eq!(settings_after.projects[0].directories.len(), 1);
    assert!(!settings_after
        .authorized_roots()
        .contains(&proj_extra.canonicalize().unwrap()));
    let views = rt
        .list_discovered_projects_for_scope(&scope_a, &settings_after, &blocked, false)
        .unwrap();
    let ag1_extra = views
        .iter()
        .find(|v| v.native_project_id.as_deref() == Some("ag-1"))
        .unwrap();
    assert_eq!(ag1_extra.matched_project_id.as_deref(), Some("manual-ag-1"));
    assert_eq!(ag1_extra.directories.len(), 1);
    assert_eq!(
        normalized_dir_key(&ag1_extra.directories[0]),
        normalized_dir_key(&proj_extra.to_string_lossy())
    );
    // Remote sync_frame stays free of discovered candidates
    assert!(settings_after
        .sync_frame(&scope_a.host_id, &scope_a.account_user_id)
        .get("discovered_projects")
        .is_none());

    // 5. Disabling Codex hides Codex candidates immediately and blocks new Codex collection.
    let settings_no_codex = rt
        .update_personal_agent_settings(
            &scope_a,
            PersonalAgentLocalSettingsPatch {
                harnesses: Some(vec![HarnessTogglePatch {
                    id: "codex".into(),
                    enabled: Some(false),
                    ..Default::default()
                }]),
                ..Default::default()
            },
        )
        .unwrap();
    post_hook(
        &state,
        &base,
        "?harness=Codex&kind=done",
        json!({"cwd": proj_b.to_string_lossy(), "last_assistant_message": "codex off"}),
    )
    .await;
    let views_no_codex = rt
        .list_discovered_projects_for_scope(&scope_a, &settings_no_codex, &blocked, false)
        .unwrap();
    assert!(views_no_codex.iter().all(|v| v.harness != "codex"));

    // 6. Account switch A -> B -> A isolates discovered projects completely.
    {
        let mut guard = state.inner.lock().unwrap();
        guard.active = Some(account_b.clone());
        guard.reset_sessions();
    }
    rt.pair_local_for_account(
        &remote,
        &host_b.to_string(),
        "chost_b_secret",
        Some("PC-B"),
        Some(&user_b.to_string()),
    )
    .unwrap();
    let scope_b = rt.resolve_personal_agent_scope(None, None).unwrap();
    let settings_b = rt
        .update_personal_agent_settings(
            &scope_b,
            PersonalAgentLocalSettingsPatch {
                harnesses: Some(vec![HarnessTogglePatch {
                    id: "codex".into(),
                    enabled: Some(true),
                    ..Default::default()
                }]),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(rt
        .list_discovered_projects_for_scope(&scope_b, &settings_b, &blocked, false)
        .unwrap()
        .is_empty());
    post_hook(
        &state,
        &base,
        "?harness=Codex&kind=done",
        json!({"cwd": proj_b.to_string_lossy(), "last_assistant_message": "user-b"}),
    )
    .await;
    assert_eq!(
        rt.list_discovered_projects_for_scope(&scope_b, &settings_b, &blocked, false)
            .unwrap()
            .len(),
        1
    );

    // Switch back to User A and simulate full process restart (reopen HostRuntime on same data_dir)
    {
        let mut guard = state.inner.lock().unwrap();
        guard.active = Some(account_a.clone());
        guard.reset_sessions();
    }
    *rt_slot.lock().unwrap() = None;
    rt.shutdown_all().await;
    drop(rt);
    // Let SupervisorEngine's background task observe stop_rx and release host-runtime.lock.
    let mut rt2_opt = None;
    for _ in 0..40 {
        match HostRuntime::with_data_dir(
            host_data_dir.clone(),
            HostRuntimeOptions {
                desktop_account_scoped: true,
                home_dir_override: Some(fake_home.clone()),
                ..HostRuntimeOptions::default()
            },
        ) {
            Ok(reopened) => {
                reopened.set_cloud_control(false).unwrap();
                rt2_opt = Some(reopened);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
    let rt2 = rt2_opt.expect("reopening HostRuntime after shutdown must succeed");
    *rt_slot.lock().unwrap() = Some(rt2.clone());
    rt2.set_active_account(Some(
        LocalAccountScope::new(&remote, &user_a.to_string()).unwrap(),
    ))
    .unwrap();
    let settings_restarted = rt2.get_personal_agent_settings(&scope_a).unwrap();
    // Delete proj_extra on disk, then run manual rediscover (prune_stale=true)
    std::fs::remove_dir_all(&proj_extra).unwrap();
    let views_restarted = rt2
        .list_discovered_projects_for_scope(&scope_a, &settings_restarted, &blocked, true)
        .unwrap();
    // ag-1's extra dir is pruned (so ag-1 is now fully confirmed), ag-2 survives restart, B's proj_b not visible!
    assert_eq!(views_restarted.len(), 1, "{views_restarted:?}");
    assert_eq!(views_restarted[0].native_project_id.as_deref(), Some("ag-2"));

    // 7. Unbind host_a -> clears persisted candidates; rebinding host_a does NOT resurrect stale ones.
    service
        .set_binding_host_id(&account_a, machine_a, None)
        .unwrap();
    assert!(!service.has_valid_binding_for(&remote, &user_a.to_string(), &host_a.to_string()));
    service
        .set_binding_host_id(&account_a, machine_a, Some(host_a))
        .unwrap();
    assert!(rt2
        .list_discovered_projects_for_scope(&scope_a, &settings_restarted, &blocked, false)
        .unwrap()
        .is_empty());

    *rt_slot.lock().unwrap() = None;
    rt2.shutdown_all().await;
}

#[tokio::test]
async fn outdated_hook_upgrade_fixes_managed_codex_double_report_and_preserves_custom_hooks() {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    let (dir, state, _, calls) = setup().await;
    let home = dir.path().join("home");
    let config = dir.path().join("config");
    let repo_dir = dir.path().join("sample-repo");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&repo_dir).unwrap();
    state
        .inner
        .lock()
        .unwrap()
        .config
        .save(&config.join("local-mcp.json"))
        .unwrap();

    // Seed old v0.15.3 Codex hook (Chat-managed, missing CHAT_PA_MANAGED_* suppression) + user hook
    hooks::change(&config, &home, "codex", true).unwrap();
    let codex_cfg_path = home.join(".codex/hooks.json");
    let mut codex_cfg: Value =
        serde_json::from_str(&std::fs::read_to_string(&codex_cfg_path).unwrap()).unwrap();
    codex_cfg["hooks"]["Stop"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"matcher":"custom","hooks":[{"type":"command","command":"ai-memory"}]}));
    std::fs::write(&codex_cfg_path, serde_json::to_string_pretty(&codex_cfg).unwrap()).unwrap();

    let helper = config.join("chat-hook-notify.mjs");
    let legacy_notify = r#"// Included in each standalone hook.
async function notify(harness, kind, payload, event = "") {
  const { port, local_secret } = JSON.parse(readConfig());
  const url = new URL("http://127.0.0.1:" + port + "/hook/notify");
  if (harness) url.searchParams.set("harness", harness);
  if (kind) url.searchParams.set("kind", kind);
  if (event) url.searchParams.set("event", event);
  const res = await fetch(url, {
    method: "POST",
    headers: { Authorization: "Bearer " + local_secret, "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  });
  await res.body?.cancel();
}
"#;
    let legacy_helper = format!(
        "{}\n{legacy_notify}",
        include_str!("hooks/chat-hook-notify.mjs")
    )
    .replace("\r\n", "\n");
    std::fs::write(&helper, &legacy_helper).unwrap();

    // Claude: NOT installed (only user custom hook). Pi: user custom non-Chat file.
    let claude_cfg = home.join(".claude/settings.json");
    std::fs::create_dir_all(claude_cfg.parent().unwrap()).unwrap();
    let claude_before = json!({"hooks":{"Stop":[{"matcher":"","hooks":[{"type":"command","command":"user-only"}]}]}}).to_string();
    std::fs::write(&claude_cfg, &claude_before).unwrap();

    let pi_file = home.join(".pi/agent/extensions/chat-notify.ts");
    std::fs::create_dir_all(pi_file.parent().unwrap()).unwrap();
    let pi_before = "// user custom pi extension\nexport default function() {}\n";
    std::fs::write(&pi_file, pi_before).unwrap();

    let mtid = Uuid::new_v4().to_string();
    let moid = Uuid::new_v4().to_string();
    let sid = "77777777-7777-4777-8777-777777777777";
    let run_helper = |kind: &str, managed: bool, payload: Value| {
        let helper = helper.clone();
        let dir_path = dir.path().to_path_buf();
        let mtid = mtid.clone();
        let moid = moid.clone();
        let kind = kind.to_string();
        async move {
            let mut cmd = tokio::process::Command::new("node");
            cmd.current_dir(&dir_path)
                .args([helper.to_str().unwrap(), "--harness", "Codex", "--kind", &kind])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if managed {
                cmd.env("CHAT_PA_MANAGED_EXEC", "1")
                    .env("CHAT_PA_MANAGED_EXECUTOR", "codex")
                    .env("CHAT_PA_MANAGED_TASK_ID", &mtid)
                    .env("CHAT_PA_MANAGED_OP_ID", &moid);
            } else {
                cmd.env_remove("CHAT_PA_MANAGED_EXEC")
                    .env_remove("CHAT_PA_MANAGED_EXECUTOR")
                    .env_remove("CHAT_PA_MANAGED_TASK_ID")
                    .env_remove("CHAT_PA_MANAGED_OP_ID");
            }
            let mut child = cmd.spawn().unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(payload.to_string().as_bytes())
                .await
                .unwrap();
            assert!(child.wait_with_output().await.unwrap().status.success());
        }
    };

    // 1. Before upgrade: legacy script fires duplicate done notification even under CHAT_PA_MANAGED_*!
    let before_list = hooks::list(&config, &home);
    assert_eq!(before_list.iter().find(|h| h.id == "codex").unwrap().status, "outdated");
    assert_eq!(before_list.iter().find(|h| h.id == "claude").unwrap().status, "not_installed");
    assert_eq!(before_list.iter().find(|h| h.id == "pi").unwrap().status, "error");
    run_helper(
        "done",
        true,
        json!({"session_id": sid, "cwd": repo_dir.to_string_lossy(), "last_assistant_message": "legacy-dup"}),
    )
    .await;
    assert_eq!(calls.lock().unwrap().len(), 1, "legacy script reproduces duplicate done report");
    calls.lock().unwrap().clear();

    // 2. Enabling harnesses upgrades ONLY Chat-managed outdated hooks and preserves custom/uninstalled state.
    let results = hooks::upgrade_outdated(
        &config,
        &home,
        &["codex".into(), "claude".into(), "pi".into()],
    );
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].action, "upgraded");
    assert_eq!(results[0].status, "installed");
    assert!(results[0].error.is_none());
    assert_eq!(results[1].action, "skipped_not_installed");
    assert_eq!(results[1].status, "not_installed");
    assert_eq!(results[2].action, "error");
    assert_eq!(results[2].status, "error");
    assert!(results[2].error.as_deref().unwrap_or("").contains("托管"));

    // Custom entries & non-Chat files stay intact.
    assert_eq!(std::fs::read_to_string(&claude_cfg).unwrap(), claude_before);
    assert_eq!(std::fs::read_to_string(&pi_file).unwrap(), pi_before);
    let codex_after: Value =
        serde_json::from_str(&std::fs::read_to_string(&codex_cfg_path).unwrap()).unwrap();
    assert_eq!(codex_after["hooks"]["Stop"][0]["matcher"], "custom");

    // 3. After upgrade: managed Codex done is suppressed (0 reports); managed approval carries exact
    //    managed_task_id/managed_op_id; unmanaged Codex with identical title/path has NO TaskID guessed.
    run_helper(
        "done",
        true,
        json!({"session_id": sid, "cwd": repo_dir.to_string_lossy(), "title": "Fix bug", "last_assistant_message": "suppressed"}),
    )
    .await;
    assert!(calls.lock().unwrap().is_empty(), "upgraded script must suppress managed done");

    run_helper(
        "approval",
        true,
        json!({"session_id": sid, "cwd": repo_dir.to_string_lossy(), "tool_name": "Shell"}),
    )
    .await;
    run_helper(
        "done",
        false,
        json!({"session_id": sid, "cwd": repo_dir.to_string_lossy(), "title": "Fix bug", "last_assistant_message": "manual done"}),
    )
    .await;
    {
        let c = calls.lock().unwrap();
        assert_eq!(c.len(), 2, "{c:?}");
        assert_eq!(c[0].1["kind"], "approval");
        assert_eq!(c[0].1["native"]["managed_task_id"], mtid);
        assert_eq!(c[0].1["native"]["managed_op_id"], moid);
        assert_eq!(c[1].1["kind"], "done");
        assert!(c[1].1["native"].get("managed_task_id").is_none());
        assert!(c[1].1["native"].get("managed_op_id").is_none());
    }

    // 4. Non-Chat helper file in config_dir is also protected from silent overwrite.
    std::fs::write(&helper, "// user custom helper\n").unwrap();
    let unmanaged_res = hooks::upgrade_outdated(&config, &home, &["codex".into()]);
    assert_eq!(unmanaged_res[0].action, "error");
    assert_eq!(unmanaged_res[0].status, "error");
    assert_eq!(std::fs::read_to_string(&helper).unwrap(), "// user custom helper\n");
}

#[tokio::test]
async fn local_mcp_set_account_rejects_stale_a_after_b_or_clear_post_acp() {
    let dir = tempfile::tempdir().unwrap();
    let state = LocalMcp::new(dir.path().join("local-mcp.json")).unwrap();
    let user_a = Uuid::new_v4();
    let user_b = Uuid::new_v4();
    let acc_a = Account {
        server_url: "http://127.0.0.1:18090".into(),
        user_id: user_a,
    };
    let acc_b = Account {
        server_url: "http://127.0.0.1:18090".into(),
        user_id: user_b,
    };
    let service = McpService(Ok(state.clone()));

    // 1. Slow set_account(A) paused in ACP sync while set_account(B) completes -> A must be rejected.
    let (acp_a_entered_tx, acp_a_entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (acp_a_release_tx, acp_a_release_rx) = tokio::sync::oneshot::channel::<()>();
    let svc_a = &service;
    let acc_a_clone = acc_a.clone();
    let task_a = tokio::spawn({
        let service = McpService(Ok(state.clone()));
        async move {
            set_account_with_acp_sync(
                &service,
                acc_a_clone,
                |_url_ok, _srv, _uid| async move {
                    let _ = acp_a_entered_tx.send(());
                    let _ = acp_a_release_rx.await;
                },
                |_, _| None,
            )
            .await
        }
    });
    acp_a_entered_rx.await.unwrap();

    // Switch to B concurrently while A is awaiting ACP sync.
    let view_b = set_account_with_acp_sync(
        svc_a,
        acc_b.clone(),
        |_url_ok, _srv, _uid| async {},
        |_, _| None,
    )
    .await
    .unwrap();
    assert_eq!(view_b["account"]["user_id"], json!(user_b));

    let _ = acp_a_release_tx.send(());
    let res_a = task_a.await.unwrap();
    assert_eq!(res_a.unwrap_err(), "当前账号已切换");
    assert_eq!(
        state.inner.lock().unwrap().active.as_ref().map(|a| a.user_id),
        Some(user_b)
    );

    // 2. Slow set_account(A) paused in ACP sync while clear_account runs -> A must be rejected & active remains None.
    let (acp_a2_entered_tx, acp_a2_entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (acp_a2_release_tx, acp_a2_release_rx) = tokio::sync::oneshot::channel::<()>();
    let task_a2 = tokio::spawn({
        let service = McpService(Ok(state.clone()));
        let acc_a_clone = acc_a.clone();
        async move {
            set_account_with_acp_sync(
                &service,
                acc_a_clone,
                |_url_ok, _srv, _uid| async move {
                    let _ = acp_a2_entered_tx.send(());
                    let _ = acp_a2_release_rx.await;
                },
                |_, _| None,
            )
            .await
        }
    });
    acp_a2_entered_rx.await.unwrap();
    clear_account(&service).unwrap();
    let _ = acp_a2_release_tx.send(());
    let res_a2 = task_a2.await.unwrap();
    assert_eq!(res_a2.unwrap_err(), "当前账号已切换");
    assert!(state.inner.lock().unwrap().active.is_none());
}

#[tokio::test]
async fn local_mcp_set_account_rejects_stale_a_after_b_or_clear_post_whoami() {
    use axum::routing::get;

    let entered_tx: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>> = Default::default();
    let release_rx: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<StatusCode>>>> =
        Default::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let remote = format!("http://{}", listener.local_addr().unwrap());

    let entered_srv = entered_tx.clone();
    let release_srv = release_rx.clone();
    let api = Router::new().route(
        "/v1/harness/client/whoami",
        get(move |headers: HeaderMap| {
            let entered_srv = entered_srv.clone();
            let release_srv = release_srv.clone();
            async move {
                if headers["authorization"] == "Bearer ch_harn_slow_a" {
                    if let Some(tx) = entered_srv.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let rx = release_srv.lock().unwrap().take();
                    if let Some(rx) = rx {
                        let code = rx.await.unwrap_or(StatusCode::OK);
                        return (code, Json(json!({})));
                    }
                }
                (StatusCode::OK, Json(json!({})))
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let state = LocalMcp::new(dir.path().join("local-mcp.json")).unwrap();
    let user_a = Uuid::new_v4();
    let user_b = Uuid::new_v4();
    let machine_a = Uuid::new_v4();
    let acc_a = Account {
        server_url: remote.clone(),
        user_id: user_a,
    };
    let acc_b = Account {
        server_url: remote.clone(),
        user_id: user_b,
    };
    {
        let mut rt = state.inner.lock().unwrap();
        rt.config.bindings.insert(
            acc_a.key(),
            AccountMachineBinding {
                enabled: true,
                machine_id: machine_a,
                machine_name: "PC-A".into(),
                machine_token: "ch_harn_slow_a".into(),
                auto_present_on_focus: true,
                auto_away_on_lock: true,
                host_id: None,
            },
        );
    }
    let service = McpService(Ok(state.clone()));

    // 1. Slow whoami(A) returning 401 after set_account(B) -> must fail with 当前账号已切换 and keep A's binding + B active.
    let (e_tx, e_rx) = tokio::sync::oneshot::channel();
    let (r_tx, r_rx) = tokio::sync::oneshot::channel();
    *entered_tx.lock().unwrap() = Some(e_tx);
    *release_rx.lock().unwrap() = Some(r_rx);
    let task_a = tokio::spawn({
        let service = McpService(Ok(state.clone()));
        let acc_a = acc_a.clone();
        async move {
            set_account_with_acp_sync(&service, acc_a, |_, _, _| async {}, |_, _| None).await
        }
    });
    e_rx.await.unwrap();

    set_account_with_acp_sync(&service, acc_b.clone(), |_, _, _| async {}, |_, _| None)
        .await
        .unwrap();
    let _ = r_tx.send(StatusCode::UNAUTHORIZED);
    assert_eq!(task_a.await.unwrap().unwrap_err(), "当前账号已切换");
    {
        let rt = state.inner.lock().unwrap();
        assert_eq!(rt.active.as_ref().map(|a| a.user_id), Some(user_b));
        assert!(rt.config.bindings.contains_key(&acc_a.key()));
    }

    // 2. Slow whoami(A) returning after clear_account -> must fail with 当前账号已切换 and keep active = None.
    let (e_tx, e_rx) = tokio::sync::oneshot::channel();
    let (r_tx, r_rx) = tokio::sync::oneshot::channel();
    *entered_tx.lock().unwrap() = Some(e_tx);
    *release_rx.lock().unwrap() = Some(r_rx);
    let task_a2 = tokio::spawn({
        let service = McpService(Ok(state.clone()));
        let acc_a = acc_a.clone();
        async move {
            set_account_with_acp_sync(&service, acc_a, |_, _, _| async {}, |_, _| None).await
        }
    });
    e_rx.await.unwrap();

    clear_account(&service).unwrap();
    let _ = r_tx.send(StatusCode::OK);
    assert_eq!(task_a2.await.unwrap().unwrap_err(), "当前账号已切换");
    assert!(state.inner.lock().unwrap().active.is_none());

    // 3. Binding generation bump during whoami(A) also rejects stale whoami without reverting host_id.
    let new_host_id = Uuid::new_v4();
    let (e_tx, e_rx) = tokio::sync::oneshot::channel();
    let (r_tx, r_rx) = tokio::sync::oneshot::channel();
    *entered_tx.lock().unwrap() = Some(e_tx);
    *release_rx.lock().unwrap() = Some(r_rx);
    let task_a3 = tokio::spawn({
        let service = McpService(Ok(state.clone()));
        let acc_a = acc_a.clone();
        async move {
            set_account_with_acp_sync(&service, acc_a, |_, _, _| async {}, |_, _| None).await
        }
    });
    e_rx.await.unwrap();

    service
        .set_binding_host_id(&acc_a, machine_a, Some(new_host_id))
        .unwrap();
    let _ = r_tx.send(StatusCode::UNAUTHORIZED);
    assert_eq!(task_a3.await.unwrap().unwrap_err(), "当前账号已切换");
    assert_eq!(
        state
            .inner
            .lock()
            .unwrap()
            .config
            .bindings
            .get(&acc_a.key())
            .and_then(|b| b.host_id),
        Some(new_host_id)
    );
}

#[tokio::test]
async fn local_mcp_set_account_corrupted_config_syncs_acp_and_queries_paired_host_after_whoami() {
    use axum::routing::get;

    let user_a = Uuid::new_v4();
    let acc_corrupted = Account {
        server_url: "http://127.0.0.1:18091".into(),
        user_id: user_a,
    };
    let corrupted_service = McpService(Err("local-mcp.json 损坏".into()));
    let acp_synced = Arc::new(Mutex::new(None::<(bool, String, String)>));
    let acp_synced_clone = acp_synced.clone();
    let err = set_account_with_acp_sync(
        &corrupted_service,
        acc_corrupted,
        move |url_ok, srv, uid| {
            let acp_synced_clone = acp_synced_clone.clone();
            async move {
                *acp_synced_clone.lock().unwrap() = Some((url_ok, srv, uid));
            }
        },
        |_, _| None,
    )
    .await
    .unwrap_err();
    assert_eq!(err, "local-mcp.json 损坏");
    assert_eq!(
        *acp_synced.lock().unwrap(),
        Some((true, "http://127.0.0.1:18091".into(), user_a.to_string()))
    );

    // Verify paired_host_lookup runs AFTER whoami completes so mid-whoami pairing is observed.
    let machine_id = Uuid::new_v4();
    let host_id = Uuid::new_v4();
    let paired_during_whoami = Arc::new(Mutex::new(None::<Uuid>));
    let paired_srv = paired_during_whoami.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let remote = format!("http://{}", listener.local_addr().unwrap());
    let api = Router::new().route(
        "/v1/harness/client/whoami",
        get(move || {
            let paired_srv = paired_srv.clone();
            async move {
                *paired_srv.lock().unwrap() = Some(host_id);
                Json(json!({ "machine_id": machine_id, "host_id": host_id }))
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let state = LocalMcp::new(dir.path().join("local-mcp.json")).unwrap();
    let acc = Account {
        server_url: remote,
        user_id: user_a,
    };
    {
        let mut rt = state.inner.lock().unwrap();
        rt.config.bindings.insert(
            acc.key(),
            AccountMachineBinding {
                enabled: true,
                machine_id,
                machine_name: "PC".into(),
                machine_token: "ch_harn_ok".into(),
                auto_present_on_focus: true,
                auto_away_on_lock: true,
                host_id: None,
            },
        );
    }
    let service = McpService(Ok(state.clone()));
    let paired_lookup_ref = paired_during_whoami.clone();
    let view = set_account_with_acp_sync(
        &service,
        acc,
        |_, _, _| async {},
        move |_, _| Some(*paired_lookup_ref.lock().unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(view["binding"]["host_id"], json!(host_id));
}

#[tokio::test]
async fn hook_notify_runs_discovery_concurrently_and_bounds_slow_discovery_and_remote_timeout() {
    use std::sync::atomic::{AtomicU64, Ordering};

    let calls = Calls::default();
    let remote_delay_ms = Arc::new(AtomicU64::new(300));
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let remote = format!("http://{}", server.local_addr().unwrap());
    let api = Router::new()
        .route(
            "/v1/harness/client/notify",
            post({
                let calls = calls.clone();
                let remote_delay_ms = remote_delay_ms.clone();
                move |Json(body): Json<Value>| {
                    let calls = calls.clone();
                    let remote_delay_ms = remote_delay_ms.clone();
                    async move {
                        let d = remote_delay_ms.load(Ordering::Relaxed);
                        if d > 0 {
                            tokio::time::sleep(Duration::from_millis(d)).await;
                        }
                        calls.lock().unwrap().push(("notify".into(), body.clone()));
                        Json(json!({"skipped": false, "received": body}))
                    }
                }
            }),
        );
    tokio::spawn(async move { axum::serve(server, api).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let state = LocalMcp::new(dir.path().join("mcp.json")).unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let user_id = Uuid::new_v4();
    {
        let mut rt = state.inner.lock().unwrap();
        let account = Account {
            server_url: remote,
            user_id,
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
                host_id: None,
            },
        );
        rt.active = Some(account);
    }
    let router = http::router(state.clone());
    tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
    let base = format!("http://127.0.0.1:{port}");

    // 1. Slow discovery (1500ms) is bounded at 500ms and runs concurrently with remote notify (300ms):
    //    /hook/notify must complete remote delivery in < 1000ms rather than 1800ms.
    http::set_test_discovery_delay(user_id, Some(Duration::from_millis(1500)));
    let started = Instant::now();
    let res = post_hook(
        &state,
        &base,
        "?harness=Codex&kind=done",
        json!({"project":"slow-disc","last_assistant_message":"ok"}),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(res["received"]["project"], "slow-disc");
    assert!(
        elapsed < Duration::from_millis(1100),
        "slow discovery must be bounded at 500ms concurrently with notify, elapsed={elapsed:?}"
    );
    assert_eq!(calls.lock().unwrap().len(), 1);

    // 2. recent_mcp_done dedup runs BEFORE discovery: even with 1500ms discovery delay,
    //    matching recent_mcp_done returns immediately without waiting for discovery.
    {
        let mut rt = state.inner.lock().unwrap();
        rt.record_mcp_done("codex".into(), "dedup-proj".into());
    }
    let dedup_started = Instant::now();
    let dedup_res = post_hook(
        &state,
        &base,
        "?harness=Codex&kind=done",
        json!({"project":"dedup-proj"}),
    )
    .await;
    assert_eq!(dedup_res, json!({"skipped":true,"reason":"recent_mcp_notify"}));
    assert!(
        dedup_started.elapsed() < Duration::from_millis(250),
        "recent_mcp_done dedup must happen before discovery"
    );
    assert_eq!(calls.lock().unwrap().len(), 1);

    // 3. Hanging remote server (> 2800ms) must trigger send()'s 2800ms timeout and return 502
    //    strictly before notify.mjs's 4000ms per-attempt AbortController timeout.
    http::set_test_discovery_delay(user_id, None);
    remote_delay_ms.store(4500, Ordering::Relaxed);
    let timeout_started = Instant::now();
    let timeout_res = request(&state, &format!("{base}/hook/notify?harness=Codex&kind=done"))
        .json(&json!({"project":"slow-remote","last_assistant_message":"wait"}))
        .send()
        .await
        .unwrap();
    let timeout_elapsed = timeout_started.elapsed();
    assert_eq!(timeout_res.status(), StatusCode::BAD_GATEWAY);
    assert!(
        timeout_elapsed >= Duration::from_millis(2500)
            && timeout_elapsed < Duration::from_millis(3700),
        "send() timeout should fire near 2800ms (< 4000ms), elapsed={timeout_elapsed:?}"
    );
}

async fn run_node_output(
    dir: &Path,
    args: &[&str],
    stdin: &str,
    timeout: Duration,
) -> (std::process::ExitStatus, String, String) {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    let mut child = tokio::process::Command::new("node")
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .await
        .unwrap();
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    (
        output.status,
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[tokio::test]
async fn notify_mjs_separates_budgets_retries_and_distinguishes_timeout_vs_5xx_on_stderr() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let config = dir.path().join("config");
    hooks::change(&config, &home, "antigravity", true).unwrap();

    // Syntax check both raw notify.mjs and generated chat-hook-notify.mjs.
    let notify_mjs = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/local_mcp/hooks/notify.mjs");
    let (status, _, stderr) = run_node_output(
        dir.path(),
        &["--check", notify_mjs.to_str().unwrap()],
        "",
        Duration::from_secs(5),
    )
    .await;
    assert!(status.success(), "{stderr}");

    let helper = config.join("chat-hook-notify.mjs");
    let (status, _, stderr) = run_node_output(
        dir.path(),
        &["--check", helper.to_str().unwrap()],
        "",
        Duration::from_secs(5),
    )
    .await;
    assert!(status.success(), "{stderr}");

    let helper_args = [
        helper.to_str().unwrap(),
        "--harness",
        "Antigravity",
        "--kind",
        "done",
        "--antigravity",
    ];
    let payload = json!({"cwd":"C:\\repo\\app","last_assistant_message":"ok"}).to_string();

    // 1. Missing local-mcp.json: silent, exit 0, stdout "{}\n".
    let (status, stdout, stderr) =
        run_node_output(dir.path(), &helper_args, &payload, Duration::from_secs(5)).await;
    assert!(status.success());
    assert_eq!(stdout, "{}\n");
    assert!(stderr.is_empty(), "missing config must be silent: {stderr}");

    // 2. ECONNREFUSED (closed port): silent, exit 0, stdout "{}\n".
    let closed_socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = closed_socket.local_addr().unwrap().port();
    drop(closed_socket);
    let cfg = Config {
        port: closed_port,
        local_secret: "secret_123456789012345678901234567890".into(),
        bindings: HashMap::new(),
    };
    cfg.save(&config.join("local-mcp.json")).unwrap();
    let (status, stdout, stderr) =
        run_node_output(dir.path(), &helper_args, &payload, Duration::from_secs(5)).await;
    assert!(status.success());
    assert_eq!(stdout, "{}\n");
    assert!(stderr.is_empty(), "ECONNREFUSED must be silent: {stderr}");

    // 3. HTTP 502 on both attempts: exit 0, stdout "{}\n", concise 5xx stderr warning (not timeout).
    let attempt_counter = Arc::new(AtomicUsize::new(0));
    let seen_event_ids = Arc::new(Mutex::new(Vec::<String>::new()));
    let mode = Arc::new(Mutex::new("always_502"));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_port = listener.local_addr().unwrap().port();
    let app = Router::new().route(
        "/hook/notify",
        post({
            let attempt_counter = attempt_counter.clone();
            let seen_event_ids = seen_event_ids.clone();
            let mode = mode.clone();
            move |Json(body): Json<Value>| {
                let attempt_counter = attempt_counter.clone();
                let seen_event_ids = seen_event_ids.clone();
                let mode = mode.clone();
                async move {
                    let n = attempt_counter.fetch_add(1, Ordering::SeqCst);
                    if let Some(eid) = body["event_id"].as_str() {
                        seen_event_ids.lock().unwrap().push(eid.to_owned());
                    }
                    let cur_mode = *mode.lock().unwrap();
                    match cur_mode {
                        "always_502" => (StatusCode::BAD_GATEWAY, Json(json!({"error":"502"}))),
                        "503_then_200" => {
                            if n == 0 {
                                (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":"503"})))
                            } else {
                                (StatusCode::OK, Json(json!({"ok":true})))
                            }
                        }
                        "hang1_then_200" => {
                            if n == 0 {
                                tokio::time::sleep(Duration::from_millis(4500)).await;
                            }
                            (StatusCode::OK, Json(json!({"ok":true})))
                        }
                        _ => (StatusCode::OK, Json(json!({"ok":true}))),
                    }
                }
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = Config {
        port: mock_port,
        local_secret: "secret_123456789012345678901234567890".into(),
        bindings: HashMap::new(),
    };
    cfg.save(&config.join("local-mcp.json")).unwrap();

    let (status, stdout, stderr) =
        run_node_output(dir.path(), &helper_args, &payload, Duration::from_secs(5)).await;
    assert!(status.success());
    assert_eq!(stdout, "{}\n");
    assert_eq!(attempt_counter.load(Ordering::SeqCst), 2);
    {
        let ids = seen_event_ids.lock().unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], ids[1]);
    }
    assert!(
        stderr.contains("502") && !stderr.contains("AbortError"),
        "expected concise 5xx warning, got: {stderr}"
    );

    // 4. HTTP 503 on attempt 1 -> 200 on attempt 2: silent, exit 0, stdout "{}\n".
    attempt_counter.store(0, Ordering::SeqCst);
    seen_event_ids.lock().unwrap().clear();
    *mode.lock().unwrap() = "503_then_200";
    let (status, stdout, stderr) =
        run_node_output(dir.path(), &helper_args, &payload, Duration::from_secs(5)).await;
    assert!(status.success());
    assert_eq!(stdout, "{}\n");
    assert_eq!(attempt_counter.load(Ordering::SeqCst), 2);
    assert!(stderr.is_empty(), "recovered retry must be silent: {stderr}");

    // 5. Real per-attempt 4000ms AbortController timeout on attempt 1 followed by fresh 4000ms
    //    budget succeeding on attempt 2.
    attempt_counter.store(0, Ordering::SeqCst);
    seen_event_ids.lock().unwrap().clear();
    *mode.lock().unwrap() = "hang1_then_200";
    let (status, stdout, stderr) =
        run_node_output(dir.path(), &helper_args, &payload, Duration::from_secs(12)).await;
    assert!(status.success());
    assert_eq!(stdout, "{}\n");
    assert_eq!(attempt_counter.load(Ordering::SeqCst), 2);
    {
        let ids = seen_event_ids.lock().unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], ids[1]);
    }
    assert!(
        stderr.is_empty(),
        "recovered timeout retry must be silent: {stderr}"
    );

    // 6. Double AbortError timeout emits concise AbortError stderr warning (distinct from 5xx)
    //    and preserves exit 0 + "{}\n" via deepseek/pi/notify module check.
    hooks::change(&config, &home, "deepseek", true).unwrap();
    let timeout_harness = format!(
        r#"
        import assert from "node:assert/strict";
        import fs from "node:fs";
        const src = fs.readFileSync({notify_path:?}, "utf8");
        let calls = 0;
        let lastTimeout = 0;
        globalThis.fetch = async (_url, init) => {{
          calls++;
          assert.ok(init.signal instanceof AbortSignal);
          throw new DOMException("The operation was aborted", "AbortError");
        }};
        const readConfig = async (signal) => {{
          assert.ok(signal instanceof AbortSignal);
          return JSON.stringify({{ port: {mock_port}, local_secret: "secret_123456789012345678901234567890" }});
        }};
        const notifyFn = new Function("readConfig", src + "\nreturn notify;")(readConfig);
        await notifyFn("Antigravity", "done", {{ cwd: "/repo/app", last_assistant_message: "hi" }});
        assert.equal(calls, 2);
        "#,
        notify_path = notify_mjs.to_string_lossy(),
        mock_port = mock_port,
    );
    let (status, _stdout, stderr) = run_node_output(
        dir.path(),
        &["--input-type=module", "-e", &timeout_harness],
        "",
        Duration::from_secs(5),
    )
    .await;
    assert!(status.success(), "{stderr}");
    assert!(
        stderr.contains("AbortError") && !stderr.contains("HTTP 5"),
        "expected AbortError timeout warning on stderr, got: {stderr}"
    );
}

#[test]
fn antigravity_hook_upgrade_validation_surfaces_errors_and_allows_non_error_states() {
    for (action, status) in [
        ("skipped_installed", "installed"),
        ("upgraded", "installed"),
        ("skipped_not_installed", "not_installed"),
    ] {
        let ok = vec![OutdatedHookRefresh {
            harness: "antigravity".into(),
            action: action.into(),
            status: status.into(),
            error: None,
        }];
        assert!(
            validate_hook_upgrade_results(&ok).is_ok(),
            "{action}/{status} must succeed"
        );
    }

    let err_status = vec![OutdatedHookRefresh {
        harness: "antigravity".into(),
        action: "error".into(),
        status: "error".into(),
        error: Some("hooks.json 中的 chat-notify 不是 Chat 托管配置，已保留原配置".into()),
    }];
    let msg = validate_hook_upgrade_results(&err_status).unwrap_err();
    assert!(msg.contains("chat-notify"), "{msg}");

    let err_action_only = vec![OutdatedHookRefresh {
        harness: "antigravity".into(),
        action: "error".into(),
        status: "outdated".into(),
        error: Some("写入 hooks.json 失败".into()),
    }];
    assert_eq!(
        validate_hook_upgrade_results(&err_action_only).unwrap_err(),
        "写入 hooks.json 失败"
    );

    // End-to-end check with real unmanaged hooks.json on disk
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let config = dir.path().join("config");
    std::fs::create_dir_all(home.join(".gemini/config")).unwrap();
    std::fs::write(
        home.join(".gemini/config/hooks.json"),
        json!({"chat-notify":{"Stop":[{"type":"command","command":"custom-user-hook"}]}})
            .to_string(),
    )
    .unwrap();
    let results = hooks::upgrade_outdated(&config, &home, &["antigravity".to_string()]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].status, "error");
    assert!(validate_hook_upgrade_results(&results).is_err());
}
