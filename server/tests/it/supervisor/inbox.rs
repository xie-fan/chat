use super::*;
use chat_server::domain::{ensure_dm, post_message, PostMessage};
use chat_server::state::{SharedState, CONN_QUEUE};
use chat_server::supervisor::relay::dispatch_chat_message;

struct Inbox {
    _db: testdb::TempDb,
    st: SharedState,
    base: String,
    owner: TestUser,
    host: Uuid,
    install: Uuid,
    token: String,
    bot: Uuid,
    dm: Uuid,
}

impl Inbox {
    async fn offline() -> Self {
        let (_db, base, st, _files) = spawn_backup_env("inbox").await;
        let owner = register(&base, &format!("owner_{}", uniq())).await;
        let (host, install, token, mut ws) =
            pair_and_connect_host(&base, &owner, "Inbox", &["host_first_v1"]).await;
        let (bot, dm) = create_sup(&base, &owner, host, &format!("in_{}", &uniq()[..8])).await;
        disconnect_host(&mut ws, &st, host).await;
        Self {
            _db,
            st,
            base,
            owner,
            host,
            install,
            token,
            bot,
            dm,
        }
    }

    async fn connect(&self) -> WsConn {
        let mut ws = reconnect_host(
            &self.base,
            self.install,
            &self.token,
            "Inbox",
            &["host_first_v1"],
        )
        .await;
        recv_type(&mut ws, "supervisor_config_sync").await;
        ws
    }

    async fn seed(&self, conv: Uuid, sender: &TestUser, count: i64, mention: bool) -> i64 {
        sqlx::query_scalar(
            "WITH batch AS (
                 UPDATE conversations SET last_seq = last_seq + $2 WHERE id = $1 RETURNING last_seq
             ), inserted AS (
                 INSERT INTO messages (conversation_id, seq, sender_id, content, kind)
                 SELECT $1, n, $3, 'offline-' || n, 'text'
                   FROM batch, generate_series(last_seq - $2 + 1, last_seq) n
                 RETURNING id
             ), mentions AS (
                 INSERT INTO message_mentions (message_id, user_id)
                 SELECT id, $4 FROM inserted WHERE $5
             )
             SELECT last_seq FROM batch",
        )
        .bind(conv)
        .bind(count)
        .bind(Uuid::parse_str(&sender.id).unwrap())
        .bind(self.bot)
        .bind(mention)
        .fetch_one(&self.st.pool)
        .await
        .unwrap()
    }

    async fn delivered(&self, conv: Uuid) -> i64 {
        sqlx::query_scalar(
            "SELECT delivered_seq FROM memberships WHERE conversation_id = $1 AND user_id = $2",
        )
        .bind(conv)
        .bind(self.bot)
        .fetch_one(&self.st.pool)
        .await
        .unwrap()
    }

    async fn expect_cursor(&self, conv: Uuid, seq: i64) {
        tokio::time::timeout(Dur::from_secs(5), async {
            while self.delivered(conv).await < seq {
                tokio::time::sleep(Dur::from_millis(10)).await;
            }
        })
        .await
        .expect("ACK did not reach the database");
        assert_eq!(self.delivered(conv).await, seq);
    }

    async fn expect_dm(&self, ws: &mut WsConn, first: i64, last: i64) {
        for seq in first..=last {
            let frame = recv_type(ws, "supervisor_inbox_msg").await;
            assert_eq!(frame["conversation_id"], self.dm.to_string());
            assert_eq!(frame["seq"], seq);
        }
        ack(ws, self.dm, last).await;
        self.expect_cursor(self.dm, last).await;
    }
}

async fn ack(ws: &mut WsConn, conv: Uuid, seq: i64) {
    ws.send(WsMsg::Text(
        json!({"type": "supervisor_inbox_ack", "conversation_id": conv, "seq": seq})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
}

// A Pong proves that the host session processed every preceding ACK on this socket.
pub(super) async fn ack_barrier(ws: &mut WsConn) {
    ws.send(WsMsg::Ping(b"barrier".to_vec().into()))
        .await
        .unwrap();
    tokio::time::timeout(Dur::from_secs(5), async {
        loop {
            match ws.next().await.unwrap().unwrap() {
                WsMsg::Pong(data) if data.as_ref() == b"barrier" => break,
                WsMsg::Text(text) => assert_ne!(
                    serde_json::from_str::<Value>(&text).unwrap()["type"],
                    "supervisor_inbox_msg"
                ),
                _ => {}
            }
        }
    })
    .await
    .expect("catchup blocked the WebSocket read loop");
}

#[tokio::test]
async fn reconnect_drains_exact_page_page_plus_one_and_more_than_queue_capacity() {
    let f = Inbox::offline().await;
    let mut first = 1;
    for count in [200, 201, CONN_QUEUE as i64 + 17] {
        let last = f.seed(f.dm, &f.owner, count, false).await;
        assert_eq!(last, first + count - 1);
        let mut ws = f.connect().await;
        f.expect_dm(&mut ws, first, last).await;
        disconnect_host(&mut ws, &f.st, f.host).await;
        first = last + 1;
    }
}

#[tokio::test]
async fn live_403_and_premature_ack_cannot_overtake_offline_402() {
    let f = Inbox::offline().await;
    f.seed(f.dm, &f.owner, 201, false).await;
    let mut ws = f.connect().await;
    f.expect_dm(&mut ws, 1, 201).await;
    disconnect_host(&mut ws, &f.st, f.host).await;
    f.seed(f.dm, &f.owner, 201, false).await;

    // Block the first SELECT until we own the whole output queue. The WS loop
    // must continue accepting ACKs and pings while catchup waits for capacity.
    let mut gate = f.st.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE message_mentions IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *gate)
        .await
        .unwrap();
    let mut ws = f.connect().await;
    let tx = f.st.acp_hosts.get(&f.host).unwrap().tx.clone();
    let held = tx.try_reserve_many(CONN_QUEUE).unwrap();
    gate.commit().await.unwrap();
    let posted = post_message(
        &f.st.pool,
        PostMessage::text(f.dm, f.owner.id.parse().unwrap(), "live"),
    )
    .await
    .unwrap();
    assert_eq!(posted.message.seq, 403);
    dispatch_chat_message(&f.st, f.dm, &posted).await;
    ack(&mut ws, f.dm, 403).await;
    ack_barrier(&mut ws).await;
    assert_eq!(f.delivered(f.dm).await, 201);
    drop(held);
    f.expect_dm(&mut ws, 202, 403).await;
    ack_barrier(&mut ws).await;
}

#[tokio::test]
async fn full_live_queue_and_reversed_callbacks_resume_in_order() {
    let f = Inbox::offline().await;
    let mut ws = f.connect().await;
    let post = |text| {
        post_message(
            &f.st.pool,
            PostMessage::text(f.dm, f.owner.id.parse().unwrap(), text),
        )
    };
    let first = post("one").await.unwrap();
    dispatch_chat_message(&f.st, f.dm, &first).await;
    f.expect_dm(&mut ws, 1, 1).await;
    let tx = f.st.acp_hosts.get(&f.host).unwrap().tx.clone();
    let held = tx.try_reserve_many(CONN_QUEUE).unwrap();
    let second = post("two").await.unwrap();
    dispatch_chat_message(&f.st, f.dm, &second).await;
    let third = post("three").await.unwrap();
    dispatch_chat_message(&f.st, f.dm, &third).await;
    ack(&mut ws, f.dm, 3).await;
    ack_barrier(&mut ws).await;
    assert_eq!(f.delivered(f.dm).await, 1);
    drop(held);
    f.expect_dm(&mut ws, 2, 3).await;

    let fourth = post("four").await.unwrap();
    let fifth = post("five").await.unwrap();
    dispatch_chat_message(&f.st, f.dm, &fifth).await;
    dispatch_chat_message(&f.st, f.dm, &fourth).await;
    f.expect_dm(&mut ws, 4, 5).await;
}

#[tokio::test]
async fn interleaved_dms_and_groups_keep_independent_cursors() {
    let f = Inbox::offline().await;
    let bob = register(&f.base, &format!("bob_{}", uniq())).await;
    befriend(&f.base, &f.owner, &bob).await;
    let mut tx = f.st.pool.begin().await.unwrap();
    let dm2 = ensure_dm(&mut tx, f.bot, bob.id.parse().unwrap())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    sqlx::query(
        "UPDATE supervisors SET trigger_policy = 'allowlist', allowed_sender_ids = $2
          WHERE host_id = $1",
    )
    .bind(f.host)
    .bind(json!([bob.id]))
    .execute(&f.st.pool)
    .await
    .unwrap();
    let members = [bob.id.clone(), f.bot.to_string()];
    let group1 = mk_group(&f.base, &f.owner, &members).await.parse().unwrap();
    let group2 = mk_group(&f.base, &f.owner, &members).await.parse().unwrap();
    let mut expected = std::collections::HashMap::new();
    for _ in 0..3 {
        for (conv, sender, mention) in [
            (f.dm, &f.owner, false),
            (group1, &bob, true),
            (dm2, &bob, false),
            (group2, &f.owner, true),
        ] {
            let last = f.seed(conv, sender, 37, mention).await;
            expected.entry(conv).or_insert((last - 37, last)).1 = last;
        }
    }
    let mut ws = f.connect().await;
    let total: i64 = expected.values().map(|(start, end)| end - start).sum();
    for _ in 0..total {
        let frame = recv_type(&mut ws, "supervisor_inbox_msg").await;
        let conv = Uuid::parse_str(frame["conversation_id"].as_str().unwrap()).unwrap();
        let (seq, _) = expected.get_mut(&conv).unwrap();
        *seq += 1;
        assert_eq!(frame["seq"], *seq);
    }
    for (conv, (received, last)) in expected {
        assert_eq!(received, last);
        ack(&mut ws, conv, last).await;
        f.expect_cursor(conv, last).await;
    }
}

#[tokio::test]
async fn filtered_pages_do_not_hide_mentions_or_advance_past_an_unacked_trigger() {
    let f = Inbox::offline().await;
    let bob = register(&f.base, &format!("bob_{}", uniq())).await;
    befriend(&f.base, &f.owner, &bob).await;
    let group = mk_group(&f.base, &f.owner, &[bob.id.clone(), f.bot.to_string()])
        .await
        .parse()
        .unwrap();
    let prefix = f.seed(group, &bob, 211, true).await;
    f.seed(group, &f.owner, 20, false).await;
    let first = f.seed(group, &f.owner, 1, true).await;
    f.seed(group, &bob, 209, true).await;
    let last = f.seed(group, &f.owner, 1, true).await;
    let mut ws = f.connect().await;
    for seq in [first, last] {
        let frame = recv_type(&mut ws, "supervisor_inbox_msg").await;
        assert_eq!(frame["seq"], seq);
    }
    f.expect_cursor(group, prefix).await;
    ack(&mut ws, group, last).await;
    f.expect_cursor(group, last).await;
}

#[tokio::test]
async fn disconnect_during_backlog_replays_only_unacked_messages_with_stable_ids() {
    let f = Inbox::offline().await;
    let last = f.seed(f.dm, &f.owner, CONN_QUEUE as i64 + 401, false).await;
    let mut ws = f.connect().await;
    f.expect_dm(&mut ws, 1, 25).await;
    let unacked = recv_type(&mut ws, "supervisor_inbox_msg").await;
    assert_eq!(unacked["seq"], 26);
    // Even if the OS buffered the entire initial backlog, keep an ordered scan
    // blocked on this connection while disconnecting. Its permits stay held.
    let tx = f.st.acp_hosts.get(&f.host).unwrap().tx.clone();
    let held = tokio::time::timeout(Dur::from_secs(5), tx.reserve_many(CONN_QUEUE))
        .await
        .unwrap()
        .unwrap();
    let tail = post_message(
        &f.st.pool,
        PostMessage::text(f.dm, f.owner.id.parse().unwrap(), "tail"),
    )
    .await
    .unwrap();
    dispatch_chat_message(&f.st, f.dm, &tail).await;
    disconnect_host(&mut ws, &f.st, f.host).await;
    let mut ws = f.connect().await;
    let replay = recv_type(&mut ws, "supervisor_inbox_msg").await;
    assert_eq!(replay["seq"], 26);
    assert_eq!(replay["message_id"], unacked["message_id"]);
    f.expect_dm(&mut ws, 27, last + 1).await;
    drop(held);
}

#[tokio::test]
async fn control_sync_bypasses_full_inbox_and_overflow_disconnects_host() {
    use chat_server::state::{ConnMsg, HOST_CONTROL_QUEUE};
    use chat_server::supervisor::relay::{
        notify_host_control_frame, push_host_grants_sync, push_supervisor_config_sync,
    };

    let f = Inbox::offline().await;
    let mut ws = f.connect().await;
    // Hold every data slot without handing the writer a frame it can consume.
    let tx = f.st.acp_hosts.get(&f.host).unwrap().tx.clone();
    let _slots = tx.try_reserve_many(CONN_QUEUE).unwrap();
    assert_eq!(tx.capacity(), 0);
    push_host_grants_sync(&f.st, f.host, true).await;
    push_supervisor_config_sync(&f.st, f.host).await;
    let grants = recv_type(&mut ws, "host_grants_sync").await;
    assert_eq!(grants["grants"][0]["user_id"], f.owner.id);
    let config = recv_type(&mut ws, "supervisor_config_sync").await;
    assert_eq!(config["supervisor"]["bot_user_id"], f.bot.to_string());
    assert_eq!(tx.capacity(), 0);

    let ctrl = f.st.acp_hosts.get(&f.host).unwrap().ctrl_tx.clone();
    let _control_slots = ctrl.try_reserve_many(HOST_CONTROL_QUEUE).unwrap();
    assert!(matches!(
        ctrl.try_send(ConnMsg::Frame(String::new())),
        Err(tokio::sync::mpsc::error::TrySendError::Full(_))
    ));
    assert!(!notify_host_control_frame(
        &f.st,
        f.host,
        &json!({"type":"delegation_cancel"})
    ));
    tokio::time::timeout(Dur::from_secs(5), async {
        tx.closed().await;
        while f.st.acp_hosts.contains_key(&f.host) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("control overflow must tear down the stalled host session");
}
