use super::*;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

struct Fixture {
    rt: HostRuntime,
    listener: TcpListener,
    auth: HostAuthStore,
    _dir: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = HostRuntime::with_data_dir(dir.path().into(), Default::default()).unwrap();
        rt.reply_retry_override = Some(Duration::from_millis(10));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let auth = HostAuthStore {
            server_url: format!("http://{}", listener.local_addr().unwrap()),
            host_id: Some("host".into()),
            host_token: Some("test-token".into()),
            host_name: None,
            access_token: String::new(),
            refresh_token: None,
        };
        rt.set_auth(auth.clone());
        rt.status.lock().unwrap().online = true;
        Self {
            rt,
            listener,
            auth,
            _dir: dir,
        }
    }

    fn approval(&self, synced: bool) -> ApprovalRequest {
        let item = ApprovalRequest {
            id: "local".into(),
            server_approval_id: synced.then(|| "remote".into()),
            conversation_id: "dm".into(),
            status: "pending".into(),
            ..Default::default()
        };
        self.rt.store.upsert_approval(&item).unwrap();
        item
    }

    fn current(&self) -> ApprovalRequest {
        self.rt.store.get_approval("local").unwrap().unwrap()
    }

    async fn assert_wakeups(&self, expected: usize) {
        // 同一会话按 FIFO 执行，等待标记落库后可精确统计此前所有审批唤醒。
        let marker = self.rt.engine.trigger_wakeup(WakeupRequest {
            conversation_id: "dm".into(),
            trigger_kind: "test_marker".into(),
            ..Default::default()
        });
        wait_until(|| self.rt.store.get_brain_run(&marker).unwrap().is_some()).await;
        let runs = self.rt.store.list_brain_runs(Some("dm"), 10).unwrap();
        assert_eq!(
            runs.iter()
                .filter(|r| r.trigger_kind == "approval_resolved")
                .count(),
            expected
        );
    }

    async fn frame(&self, frame: Value) {
        let (tx, _rx) = mpsc::channel(16);
        self.rt
            .handle_frame(&frame.to_string(), &self.auth, &tx)
            .await;
    }

    async fn request(&self, path: &str) -> (TcpStream, Vec<u8>) {
        timeout(Duration::from_secs(4), async {
            let (socket, _) = self.listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(line.trim(), format!("{path} HTTP/1.1"));
            let mut len = 0;
            let mut authorized = false;
            loop {
                line.clear();
                assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                let header = line.trim().to_ascii_lowercase();
                if let Some(n) = header.strip_prefix("content-length: ") {
                    len = n.parse().unwrap();
                }
                authorized |= header == "authorization: bearer test-token";
            }
            assert!(authorized);
            let mut body = vec![0; len];
            stream.read_exact(&mut body).await.unwrap();
            (stream.into_inner(), body)
        })
        .await
        .expect("expected host HTTP request")
    }

    fn reply(&self, status: &str) -> PendingReply {
        let reply = PendingReply {
            id: "reply".into(),
            conversation_id: "dm".into(),
            source_client_msg_id: "source".into(),
            reply_client_msg_id: "stable-key".into(),
            status: status.into(),
            content: "ok".into(),
            ..Default::default()
        };
        self.rt.store.insert_pending_reply(&reply).unwrap();
        reply
    }

    fn stored_reply(&self) -> PendingReply {
        self.rt.store.get_pending_reply("reply").unwrap().unwrap()
    }

    async fn assert_no_request(&self) {
        assert!(timeout(Duration::from_millis(80), self.listener.accept())
            .await
            .is_err());
    }
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    timeout(Duration::from_secs(4), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

async fn respond(socket: TcpStream, status: u16, body: Value) {
    respond_raw(socket, status, &body.to_string()).await;
}

async fn respond_raw(mut socket: TcpStream, status: u16, body: &str) {
    let response = format!(
        "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
}

#[tokio::test]
async fn offline_synced_approval_stays_pending() {
    let f = Fixture::new().await;
    f.approval(true);
    f.rt.status.lock().unwrap().online = false;
    assert!(f
        .rt
        .resolve_approval_local("local", "allow_once", None)
        .await
        .is_err());
    f.rt.status.lock().unwrap().online = true;
    f.rt.auth.lock().unwrap().as_mut().unwrap().host_token = None;
    assert!(f
        .rt
        .resolve_approval_local("local", "allow_once", None)
        .await
        .is_err());
    *f.rt.auth.lock().unwrap() = None;
    assert!(f
        .rt
        .resolve_approval_local("local", "allow_once", None)
        .await
        .is_err());
    assert_eq!(f.current().status, "pending");
    f.assert_wakeups(0).await;
}

#[tokio::test]
async fn offline_unsynced_dm_resolves_once() {
    let f = Fixture::new().await;
    f.approval(false);
    f.rt.status.lock().unwrap().online = false;
    let result =
        f.rt.resolve_approval_local("local", "allow_once", Some("Alice".into()))
            .await
            .unwrap();
    assert_eq!(result["status"], "allow_once");
    assert_eq!(result["decided_by_name"], "Alice");
    assert!(f
        .rt
        .resolve_approval_local("local", "allow_once", None)
        .await
        .unwrap_err()
        .starts_with("already_resolved"));
    f.assert_wakeups(1).await;
}

#[tokio::test]
async fn resolve_errors_keep_synced_approval_pending() {
    let f = Fixture::new().await;
    f.approval(true);
    for code in [503, 500, 429, 401, 403, 404, 0, 409] {
        let (result, _) = tokio::join!(
            f.rt.resolve_approval_local("remote", "allow_always", None),
            async {
                let (socket, _) = f
                    .request("POST /v1/host-runtime/approvals/remote/resolve")
                    .await;
                if code != 0 {
                    respond(socket, code, json!({})).await;
                }
            }
        );
        let error = result.unwrap_err();
        if code != 0 && code != 409 {
            assert!(error.contains(&code.to_string()));
        }
        assert_eq!(f.current().status, "pending");
        assert!(f.current().decided_at.is_none());
    }
    f.assert_wakeups(0).await;
}

#[tokio::test]
async fn invalid_success_never_applies_local_approval() {
    let f = Fixture::new().await;
    f.approval(true);
    for (code, body) in [
        (204, ""),
        (200, "<html>proxy error</html>"),
        (200, "{}"),
        (200, r#"{"approval":{"id":"remote"}}"#),
        (200, r#"{"approval":{"status":"allow_always"}}"#),
        (
            200,
            r#"{"approval":{"id":"other","status":"allow_always"}}"#,
        ),
        (200, r#"{"approval":{"id":"remote","status":"pending"}}"#),
        (200, r#"{"approval":{"id":"remote","status":"unknown"}}"#),
    ] {
        let (result, _) = tokio::join!(
            f.rt.resolve_approval_local("local", "allow_always", None),
            async {
                let (socket, _) = f
                    .request("POST /v1/host-runtime/approvals/remote/resolve")
                    .await;
                respond_raw(socket, code, body).await;
            }
        );
        assert!(result.is_err(), "accepted {code} {body}");
        assert_eq!(f.current().status, "pending");
        assert!(f.rt.store.list_permission_rules().unwrap().is_empty());
    }
    f.assert_wakeups(0).await;
}

#[tokio::test]
async fn server_winner_applies_once() {
    for code in [200, 409] {
        let f = Fixture::new().await;
        f.approval(true);
        let (result, _) = tokio::join!(
            f.rt.resolve_approval_local("local", "allow_once", Some("Alice".into())),
            async {
                let (socket, body) = f
                    .request("POST /v1/host-runtime/approvals/remote/resolve")
                    .await;
                assert_eq!(
                    serde_json::from_slice::<Value>(&body).unwrap()["decision"],
                    "allow_once"
                );
                respond(
                    socket,
                    code,
                    json!({"approval":{"id":"remote","status":"reject_once","decided_by_name":"Bob"}}),
                )
                .await;
            }
        );
        if code == 409 {
            assert!(result.unwrap_err().starts_with("already_resolved"));
        } else {
            assert_eq!(result.unwrap()["status"], f.current().status);
        }
        let (status, actor) = ("reject_once", "Bob");
        assert_eq!(f.current().status, status);
        assert_eq!(f.current().decided_by.as_deref(), Some(actor));
        assert!(f
            .rt
            .resolve_approval_local("remote", status, None)
            .await
            .unwrap_err()
            .starts_with("already_resolved"));
        f.assert_wakeups(1).await;
    }
}

#[tokio::test]
async fn reconnect_recovers_offline_winner_once() {
    let f = Fixture::new().await;
    f.approval(true);
    f.rt.stop_ws_only();
    assert!(f
        .rt
        .resolve_approval_local("local", "allow_once", None)
        .await
        .is_err());
    f.frame(json!({"type":"host_ready"})).await;
    // 只观察审批唤醒，避免未配置 Agent 的错误回复发往测试服务。
    f.rt.engine.set_bridge(EngineBridge::default());
    let (socket, _) = f.request("GET /v1/host-runtime/approvals?ids=remote").await;
    f.rt.stop_ws_only();
    f.frame(json!({"type":"host_ready"})).await;
    f.rt.engine.set_bridge(EngineBridge::default());
    let (second, _) = f.request("GET /v1/host-runtime/approvals?ids=remote").await;
    let winner = json!([{"id":"remote","status":"reject_once","decided_by_name":"Bob"}]);
    respond(second, 200, winner.clone()).await;
    wait_until(|| f.current().status == "reject_once").await;
    assert_eq!(f.current().decided_by.as_deref(), Some("Bob"));
    let decided_at = f.current().decided_at;
    f.frame(json!({"type":"approval_resolved","approval_id":"remote","status":"reject_once"}))
        .await;
    respond(socket, 200, winner).await;
    f.rt.reconcile_synced_approvals().await;
    assert_eq!(f.current().decided_at, decided_at);
    f.assert_wakeups(1).await;
    f.rt.stop_ws_only();
}

#[tokio::test]
async fn reconciliation_batches_only_synced_pending_ids() {
    let f = Fixture::new().await;
    f.approval(false);
    for i in 0..101 {
        f.rt.store
            .upsert_approval(&ApprovalRequest {
                id: format!("local-{i}"),
                server_approval_id: Some(Uuid::new_v4().to_string()),
                subagent_run_id: Some("run".into()),
                status: "pending".into(),
                ..Default::default()
            })
            .unwrap();
    }
    let ids: Vec<_> =
        f.rt.store
            .list_approvals(None, true)
            .unwrap()
            .into_iter()
            .filter_map(|a| a.server_approval_id)
            .collect();
    tokio::join!(f.rt.reconcile_synced_approvals(), async {
        for batch in ids.chunks(100) {
            let path = format!("GET /v1/host-runtime/approvals?ids={}", batch.join("%2C"));
            let (socket, _) = f.request(&path).await;
            respond(
                socket,
                200,
                json!([
                    {"id":batch[0],"status":"cancelled"},
                    {"id":"local","status":"allow_once"}
                ]),
            )
            .await;
        }
    });
    assert_eq!(f.current().status, "pending");
    assert_eq!(f.rt.store.list_approvals(None, true).unwrap().len(), 100);
    for id in [&ids[0], &ids[100]] {
        assert_eq!(
            f.rt.store
                .get_approval_by_server_id(id)
                .unwrap()
                .unwrap()
                .status,
            "cancelled"
        );
    }
}

#[tokio::test]
async fn create_binding_closes_stale_local_decision_path() {
    let f = Fixture::new().await;
    let item = f.approval(false);
    f.rt.store
        .attach_server_approval_id(&item.id, "remote")
        .unwrap();
    assert!(f
        .rt
        .engine
        .commit_approval_decision(&item.id, "allow_once", None, true)
        .is_err());
    assert_eq!(f.current().status, "pending");
    f.assert_wakeups(0).await;
}

#[tokio::test]
async fn successful_resolve_after_matching_ws_is_still_successful() {
    let f = Fixture::new().await;
    f.approval(true);
    let (result, _) = tokio::join!(
        f.rt.resolve_approval_local("local", "allow_once", None),
        async {
            let (socket, _) = f
                .request("POST /v1/host-runtime/approvals/remote/resolve")
                .await;
            f.frame(json!({"type":"approval_resolved","approval_id":"remote","status":"allow_once","decided_by_name":"Alice"})).await;
            respond(
                socket,
                200,
                json!({"approval":{"id":"remote","status":"allow_once","decided_by_name":"Alice"}}),
            )
            .await;
        }
    );
    assert_eq!(result.unwrap()["decided_by_name"], "Alice");
    f.assert_wakeups(1).await;
}

#[tokio::test]
async fn create_then_duplicate_ws_or_resolved_replay_wakes_once() {
    for decision in ["allow_once", "reject_once"] {
        for replay in [false, true] {
            let f = Fixture::new().await;
            let item = f.approval(false);
            let status = if replay { decision } else { "pending" };
            tokio::join!(f.rt.sync_approval_to_server(item), async {
                let (socket, _) = f.request("POST /v1/host-runtime/approvals").await;
                respond(
                    socket,
                    if replay { 200 } else { 201 },
                    json!({"approval":{"id":"remote","status":status,"decided_by_name":"Alice"}}),
                )
                .await;
            });
            assert_eq!(f.current().status, status);
            assert_eq!(f.current().server_approval_id.as_deref(), Some("remote"));
            let frame = json!({"type":"approval_resolved","approval_id":"remote","status":decision,"decided_by_name":"Bob"});
            f.frame(frame.clone()).await;
            let first = f.current();
            f.frame(frame).await;
            assert_eq!(f.current().status, decision);
            assert_eq!(f.current().decided_at, first.decided_at);
            assert_eq!(
                f.current().decided_by.as_deref(),
                Some(if replay { "Alice" } else { "Bob" })
            );
            f.assert_wakeups(1).await;
        }
    }
}

#[tokio::test]
async fn late_create_preserves_ws_winner() {
    let f = Fixture::new().await;
    let item = f.approval(false);
    let (_, winner) = tokio::join!(f.rt.sync_approval_to_server(item), async {
        let (socket, _) = f.request("POST /v1/host-runtime/approvals").await;
        f.frame(json!({"type":"approval_resolved","approval_id":"local",
            "status":"reject_once","decided_by_name":"Bob"}))
            .await;
        let winner = f.current();
        respond(
            socket,
            201,
            json!({"approval":{"id":"remote","status":"pending"}}),
        )
        .await;
        winner
    });
    let saved = f.current();
    assert_eq!(saved.server_approval_id.as_deref(), Some("remote"));
    assert_eq!(saved.status, "reject_once");
    assert_eq!(saved.decided_by.as_deref(), Some("Bob"));
    assert!(winner.decided_at.is_some());
    assert_eq!(saved.decided_at, winner.decided_at);
    f.assert_wakeups(1).await;
}

#[tokio::test]
async fn online_reply_retries_transient_failures() {
    for code in [429, 500, 0] {
        let f = Fixture::new().await;
        let reply = f.reply("ready");
        let mut messages = HashSet::new();
        let (_, first) = tokio::join!(f.rt.sync_pending_reply(reply), async {
            let (socket, body) = f.request("POST /v1/host-runtime/messages").await;
            if code == 0 {
                // 服务端已提交，响应在传输中丢失。
                let payload: Value = serde_json::from_slice(&body).unwrap();
                messages.insert(payload["client_msg_id"].as_str().unwrap().to_owned());
            } else {
                respond(socket, code, json!({})).await;
            }
            body
        });
        assert_eq!(f.stored_reply().status, "ready");
        assert_eq!(f.stored_reply().attempts, 1);
        let (socket, body) = f.request("POST /v1/host-runtime/messages").await;
        assert_eq!(body, first);
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["client_msg_id"], "stable-key");
        messages.insert(payload["client_msg_id"].as_str().unwrap().to_owned());
        assert_eq!(messages.len(), 1);
        respond(socket, 200, json!({"id":"message"})).await;
        wait_until(|| f.stored_reply().status == "synced").await;
        assert_eq!(f.stored_reply().attempts, 2);
        assert_eq!(f.stored_reply().server_msg_id.as_deref(), Some("message"));
        f.assert_no_request().await;
    }
}

#[tokio::test]
async fn permanent_failures_and_unbound_echo_are_never_retried() {
    for code in [400, 403, 404, 413] {
        let f = Fixture::new().await;
        let reply = f.reply("ready");
        tokio::join!(f.rt.sync_pending_reply(reply.clone()), async {
            let (socket, _) = f.request("POST /v1/host-runtime/messages").await;
            respond(socket, code, json!({})).await;
        });
        f.rt.flush_ready_replies().await;
        f.rt.sync_pending_reply(reply).await;
        f.assert_no_request().await;
        assert_eq!(f.stored_reply().status, "local_only");
        assert_eq!(f.stored_reply().attempts, 1);
    }
    let f = Fixture::new().await;
    let waiting = f.reply("waiting_echo");
    f.rt.sync_pending_reply(waiting).await;
    f.rt.flush_ready_replies().await;
    f.assert_no_request().await;
    assert_eq!(f.stored_reply().attempts, 0);
    assert_eq!(f.stored_reply().status, "waiting_echo");
}

#[tokio::test]
async fn duplicate_echo_does_not_bypass_backoff() {
    let mut f = Fixture::new().await;
    f.rt.reply_retry_override = Some(Duration::from_secs(60));
    f.reply("waiting_echo");
    f.rt.store
        .record_processed_message(&ProcessedMessage {
            dedupe_key: "source".into(),
            conversation_id: "dm".into(),
            client_msg_id: Some("source".into()),
            ..Default::default()
        })
        .unwrap();
    let echo = || {
        f.rt.try_handle_inbox_echo_or_dedupe("dm", "server-source", 1, Some("source"))
    };
    let (first, _) = tokio::join!(echo(), async {
        let (socket, body) = f.request("POST /v1/host-runtime/messages").await;
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap()["reply_to_id"],
            "server-source"
        );
        respond(socket, 429, json!({})).await;
    });
    assert!(first.unwrap().unwrap().1);
    assert!(
        timeout(Duration::from_secs(1), echo())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .1
    );
    f.assert_no_request().await;
    assert_eq!(f.stored_reply().attempts, 1);
    assert_eq!(f.stored_reply().status, "ready");
}

#[tokio::test]
async fn retry_upload_then_reuse_attachment_after_message_failure() {
    let f = Fixture::new().await;
    let file =
        f.rt.stage_local_attachment("test.txt", "text/plain", b"hello")
            .unwrap();
    let reply = PendingReply {
        id: "reply".into(),
        conversation_id: "dm".into(),
        reply_client_msg_id: "stable-key".into(),
        status: "ready".into(),
        attachment_path: file.local_path,
        ..Default::default()
    };
    f.rt.store.insert_pending_reply(&reply).unwrap();
    tokio::join!(f.rt.sync_pending_reply(reply), async {
        let (socket, _) = f.request("POST /v1/host-runtime/files").await;
        respond(socket, 503, json!({})).await;
    });
    let (socket, _) = f.request("POST /v1/host-runtime/files").await;
    respond(socket, 200, json!({"id":"file"})).await;
    for code in [500, 200] {
        let (socket, body) = f.request("POST /v1/host-runtime/messages").await;
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["attachment_id"], "file");
        assert_eq!(payload["client_msg_id"], "stable-key");
        respond(socket, code, json!({"id":"message"})).await;
    }
    wait_until(|| f.stored_reply().status == "synced").await;
    assert_eq!(f.stored_reply().attempts, 3);
}

#[tokio::test]
async fn reconnect_and_timer_share_one_in_flight_send() {
    let f = Fixture::new().await;
    let reply = f.reply("ready");
    tokio::join!(f.rt.sync_pending_reply(reply), async {
        let (socket, _) = f.request("POST /v1/host-runtime/messages").await;
        respond(socket, 429, json!({})).await;
    });
    let stale = f.stored_reply();
    f.frame(json!({"type":"host_ready"})).await;
    let (socket, _) = f.request("POST /v1/host-runtime/messages").await;
    tokio::join!(
        f.rt.flush_ready_replies(),
        f.rt.sync_pending_reply(stale.clone())
    );
    f.assert_no_request().await;
    respond(socket, 200, json!({"id":"message"})).await;
    wait_until(|| f.stored_reply().status == "synced").await;
    f.rt.sync_pending_reply(stale).await;
    f.assert_no_request().await;
    assert_eq!(f.stored_reply().attempts, 2);
    f.rt.stop_ws_only();
}

#[tokio::test]
async fn reconnect_bypasses_backoff_and_cancelled_send_releases_guard() {
    let mut f = Fixture::new().await;
    f.rt.reply_retry_override = Some(Duration::from_secs(60));
    let reply = f.reply("ready");
    tokio::join!(f.rt.sync_pending_reply(reply), async {
        let (socket, _) = f.request("POST /v1/host-runtime/messages").await;
        respond(socket, 503, json!({})).await;
    });
    let rt = f.rt.clone();
    let interrupted = tokio::spawn(async move { rt.flush_ready_replies().await });
    let (socket, _) = f.request("POST /v1/host-runtime/messages").await;
    interrupted.abort();
    assert!(interrupted.await.unwrap_err().is_cancelled());
    drop(socket);
    f.frame(json!({"type":"host_ready"})).await;
    let (socket, _) = f.request("POST /v1/host-runtime/messages").await;
    respond(socket, 200, json!({"id":"message"})).await;
    wait_until(|| f.stored_reply().status == "synced").await;
    f.rt.stop_ws_only();
}

#[test]
fn exponential_backoff_honors_bounded_retry_after() {
    assert_eq!(
        [1, 2, 3, 4, 5, 6, 100].map(|n| reply_retry_delay(n, None).as_secs()),
        [2, 4, 8, 16, 32, 60, 60]
    );
    assert_eq!(reply_retry_delay(1, Some(17)).as_secs(), 17);
    assert_eq!(reply_retry_delay(1, Some(u64::MAX)).as_secs(), 60);
}

#[derive(Default)]
struct ApprovalEvents(Mutex<Vec<Value>>);

impl HostCallbacks for ApprovalEvents {
    fn on_status(&self, _: bool, _: Option<String>) {}
    fn on_local_event(&self, event: Value) {
        self.0.lock().unwrap().push(event);
    }
    fn confirm_exec(&self, _: crate::auth::ExecConfirmRequest) -> BoxFuture<'static, bool> {
        unreachable!()
    }
    fn request_legacy_ticket(&self) -> BoxFuture<'static, Result<String, String>> {
        unreachable!()
    }
}

#[tokio::test]
async fn approval_view_and_binding_event_expose_server_id() {
    let f = Fixture::new().await;
    let item = f.approval(false);
    let before = approval_to_view(&item, "host", None);
    assert_eq!(before.get("server_approval_id"), Some(&Value::Null));
    let events = Arc::new(ApprovalEvents::default());
    f.rt.set_callbacks(events.clone());
    tokio::join!(f.rt.sync_approval_to_server(item), async {
        let (socket, _) = f.request("POST /v1/host-runtime/approvals").await;
        respond(
            socket,
            201,
            json!({"approval":{"id":"remote","status":"pending"}}),
        )
        .await;
    });
    let after = approval_to_view(&f.current(), &f.rt.engine.host_id(), None);
    assert_eq!(after["server_approval_id"], "remote");
    assert_eq!(after["local_id"], "local");
    assert_eq!(
        *events.0.lock().unwrap(),
        vec![json!({
            "type":"approval_updated", "conversation_id":"dm", "approval":after
        })]
    );
}

async fn assert_sync_blocked(f: &Fixture) {
    let error =
        f.rt.resolve_approval_local("local", "allow_always", None)
            .await
            .unwrap_err();
    assert!(error.starts_with("approval_sync_in_progress"), "{error}");
    assert_eq!(f.current().status, "pending");
    assert!(f.rt.store.list_permission_rules().unwrap().is_empty());
    f.assert_wakeups(0).await;
}

#[tokio::test]
async fn in_flight_create_blocks_local_decision_until_server_wins() {
    let f = Fixture::new().await;
    let item = f.approval(false);
    assert_sync_blocked(&f).await;
    tokio::join!(f.rt.sync_approval_to_server(item), async {
        let (socket, _) = f.request("POST /v1/host-runtime/approvals").await;
        f.rt.status.lock().unwrap().online = false;
        assert_sync_blocked(&f).await;
        assert!(f
            .rt
            .engine
            .commit_approval_decision("local", "allow_always", None, true)
            .is_err());
        respond(
            socket,
            200,
            json!({"approval":{"id":"local","status":"reject_once"}}),
        )
        .await;
    });
    assert_eq!(f.current().status, "reject_once");
    assert!(!f.current().sync_uncertain);
    f.assert_wakeups(1).await;
}

#[tokio::test]
async fn uncertain_create_survives_restart_and_reconciles_on_reconnect() {
    for code in [0, 503] {
        let f = Fixture::new().await;
        let item = f.approval(false);
        tokio::join!(f.rt.sync_approval_to_server(item), async {
            let (socket, _) = f.request("POST /v1/host-runtime/approvals").await;
            if code != 0 {
                respond(socket, code, json!({})).await;
            }
        });
        drop(f.rt);
        let f = Fixture {
            rt: HostRuntime::with_data_dir(f._dir.path().into(), Default::default()).unwrap(),
            ..f
        };
        f.rt.set_auth(f.auth.clone());
        assert!(!f.rt.status().online);
        assert_sync_blocked(&f).await;
        f.frame(json!({"type":"host_ready"})).await;
        f.rt.engine.set_bridge(EngineBridge::default());
        let (socket, _) = f.request("GET /v1/host-runtime/approvals?ids=local").await;
        respond(socket, 200, json!([{"id":"local","status":"reject_once"}])).await;
        wait_until(|| f.current().status == "reject_once").await;
        assert_eq!(f.current().server_approval_id.as_deref(), Some("local"));
        assert!(!f.current().sync_uncertain);
        f.assert_wakeups(1).await;
        f.rt.stop_ws_only();
    }
}

#[tokio::test]
async fn definitive_create_rejection_allows_offline_decision() {
    for code in [400, 403, 404] {
        let f = Fixture::new().await;
        let item = f.approval(false);
        tokio::join!(f.rt.sync_approval_to_server(item), async {
            let (socket, _) = f.request("POST /v1/host-runtime/approvals").await;
            respond(socket, code, json!({})).await;
        });
        f.rt.status.lock().unwrap().online = false;
        f.rt.resolve_approval_local("local", "allow_once", None)
            .await
            .unwrap();
        assert_eq!(f.current().status, "allow_once");
    }
}

#[tokio::test]
async fn inbox_prefetch_bounds_downloads_and_staging_until_head_commits() {
    let f = Fixture::new().await;
    let total = MAX_CONV_READY_COMMITS + 8;
    let (tx, mut rx) = mpsc::channel(total);
    let dispatch = |seq: usize, attachment: &str| {
        f.rt.dispatch_inbox_message(
            json!({
                "conversation_id":"dm", "message_id":format!("msg-{seq}"), "seq":seq,
                "content":format!("message {seq}"), "sender_id":"alice",
                "attachment":{"id":attachment,"file_name":"file.txt","size":2}
            }),
            tx.clone(),
        );
    };
    dispatch(1, "head");
    let (head, _) = f.request("GET /v1/host-runtime/files/head").await;
    for seq in 2..=total {
        dispatch(seq, "tail");
    }
    let mut active = Vec::new();
    for _ in 1..MAX_INBOX_PREPARE_CONCURRENCY {
        active.push(f.request("GET /v1/host-runtime/files/tail").await.0);
    }
    f.assert_no_request().await;
    for socket in active {
        respond_raw(socket, 200, "ok").await;
    }
    for _ in MAX_INBOX_PREPARE_CONCURRENCY..MAX_CONV_READY_COMMITS {
        let (socket, _) = f.request("GET /v1/host-runtime/files/tail").await;
        respond_raw(socket, 200, "ok").await;
    }
    wait_until(|| {
        f.rt.inbox_pipeline.lock().unwrap().convs["dm"]
            .ready_commits
            .len()
            == MAX_CONV_READY_COMMITS - 1
    })
    .await;
    f.assert_no_request().await;
    assert!(rx.try_recv().is_err());
    assert!(f
        .rt
        .store
        .list_cached_messages("dm", total)
        .unwrap()
        .is_empty());
    respond_raw(head, 200, "ok").await;
    for _ in MAX_CONV_READY_COMMITS..total {
        let (socket, _) = f.request("GET /v1/host-runtime/files/tail").await;
        respond_raw(socket, 200, "ok").await;
    }
    timeout(Duration::from_secs(5), async {
        let mut last = 0;
        while last < total as u64 {
            let ack = rx.recv().await.unwrap();
            let seq = ack["seq"].as_u64().unwrap();
            assert!(seq > last);
            last = seq;
        }
    })
    .await
    .unwrap();
    let messages = f.rt.store.list_cached_messages("dm", total).unwrap();
    assert_eq!(
        messages.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
        (1..=total)
            .map(|seq| format!("msg-{seq}"))
            .collect::<Vec<_>>()
    );
}
