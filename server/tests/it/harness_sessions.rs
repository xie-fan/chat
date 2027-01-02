use super::push::{fake_ntfy, push_on, ws_of, Ws};
use super::*;
use chat_server::state::SharedState;
use reqwest::Method;
use std::sync::atomic::Ordering;
use uuid::Uuid;

struct Api<'a> {
    base: &'a str,
    token: &'a str,
}

impl<'a> Api<'a> {
    fn new(base: &'a str, token: &'a str) -> Self {
        Self { base, token }
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        http()
            .request(method, format!("{}/v1/harness/{path}", self.base))
            .bearer_auth(self.token)
    }

    async fn get(&self, path: &str) -> Value {
        response(self.request(Method::GET, path), 200).await
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        response(self.request(Method::POST, path).json(&body), 200).await
    }

    async fn register(&self, name: &str) -> (Uuid, String) {
        let result = response(
            self.request(Method::POST, "machines")
                .json(&json!({"name":name})),
            201,
        )
        .await;
        let m = &result["machine"];
        assert_eq!(m["name"], name);
        assert_eq!(m["send_policy"], "auto");
        assert_eq!(m["online"], false);
        assert_eq!(m["is_present"], false);
        assert_eq!(m["message_count"], 0);
        assert_eq!(m["unread_count"], 0);
        assert!(m["last_message_at"].is_null());
        assert!(m["last_message_kind"].is_null());
        assert_eq!(m["last_message_preview"], "");
        assert!(m.get("token").is_none());
        let token = result["token"].as_str().unwrap();
        assert!(token.starts_with("ch_harn_"));
        (uuid(&m["id"]), token.to_owned())
    }

    async fn presence(&self, id: Option<Uuid>) -> Value {
        let req = self
            .request(Method::PUT, "presence")
            .json(&json!({"token_id":id}));
        let result = response(req, 200).await;
        assert_eq!(result["present_token_id"], json!(id));
        assert!(result["present_updated_at"].is_string());
        result
    }

    async fn policy(&self, id: Uuid, policy: &str) {
        let req = self
            .request(Method::PATCH, &format!("machines/{id}"))
            .json(&json!({"send_policy":policy}));
        assert_eq!(response(req, 200).await["send_policy"], policy);
    }

    async fn notify(&self, options: Value) -> Value {
        let mut body = json!({"project":"chat","title":"编译","content":"结果","harness":"Codex"});
        body.as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        self.post("client/notify", body).await
    }

    async fn gate(&self, options: Value, allowed: bool, reason: &str) -> Value {
        let check = self.post("client/preflight", options.clone()).await;
        assert_eq!(check["allowed"], allowed, "{check}");
        assert_eq!(check["reason"], reason);
        let result = self.notify(options).await;
        assert_eq!(result["skipped"], !allowed, "{result}");
        assert_eq!(result["machine"], check["machine"]);
        if !allowed {
            assert_eq!(result["reason"], reason);
            assert!(result["hint"].is_string());
            assert!(result.get("message").is_none());
        }
        result
    }

    async fn upload(&self, st: &SharedState) -> (Value, std::path::PathBuf) {
        let part = reqwest::multipart::Part::bytes(b"abcdef".to_vec())
            .file_name("test.txt")
            .mime_str("text/plain")
            .unwrap();
        let form = reqwest::multipart::Form::new().part("file", part);
        let file = response(
            self.request(Method::POST, "client/files").multipart(form),
            200,
        )
        .await;
        let path: String =
            sqlx::query_scalar("SELECT storage_path FROM harness_attachments WHERE id = $1")
                .bind(uuid(&file["id"]))
                .fetch_one(&st.pool)
                .await
                .unwrap();
        let path = std::path::Path::new(&st.cfg.files_dir).join(path);
        assert_eq!(std::fs::read(&path).unwrap(), b"abcdef");
        (file, path)
    }
}

fn uuid(value: &Value) -> Uuid {
    Uuid::parse_str(value.as_str().unwrap()).unwrap()
}

async fn response(req: reqwest::RequestBuilder, status: u16) -> Value {
    let res = req.send().await.unwrap();
    assert_eq!(res.status(), status, "{}", res.text().await.unwrap());
    if !res.status().is_success() || status == 204 {
        return Value::Null;
    }
    res.json().await.unwrap()
}

async fn event(ws: &mut Ws, name: &str) -> Value {
    let frame = tokio::time::timeout(Dur::from_secs(5), next_of(ws, "harness_event"))
        .await
        .unwrap();
    assert_eq!(frame["event"], name, "{frame}");
    frame["data"].clone()
}

async fn frame(ws: &mut Ws, data: Value) {
    ws.send(WsMsg::Text(data.to_string().into())).await.unwrap();
}

// 同一 WS 的 pong 排在已发送事件之后，避免靠 sleep 猜测是否还有事件。
async fn no_event(ws: &mut Ws) {
    frame(ws, json!({"type":"ping"})).await;
    tokio::time::timeout(Dur::from_secs(5), async {
        while let Some(msg) = ws.next().await {
            if let WsMsg::Text(data) = msg.unwrap() {
                let data: Value = serde_json::from_str(&data).unwrap();
                assert_ne!(data["type"], "harness_event", "{data}");
                assert_ne!(data["type"], "error", "{data}");
                if data["type"] == "pong" {
                    return;
                }
            }
        }
        panic!("WS closed before pong");
    })
    .await
    .unwrap();
}

async fn row_counts(st: &SharedState) -> (i64, i64, i64) {
    sqlx::query_as("SELECT (SELECT count(*) FROM harness_sessions),
                (SELECT count(*) FROM harness_messages), (SELECT count(*) FROM harness_attachments)")
        .fetch_one(&st.pool).await.unwrap()
}

#[tokio::test]
async fn removed_mcp_sessions_replies_and_token_endpoints_return_404() {
    let base = spawn().await;
    let api = Api::new(&base, "invalid");
    let id = Uuid::new_v4();
    for (method, route) in [
        (Method::POST, "mcp"),
        (Method::GET, "tokens"),
        (Method::POST, "tokens"),
        (Method::DELETE, "tokens/id"),
        (Method::GET, "sessions"),
        (Method::POST, "sessions/cleanup"),
        (Method::PATCH, "sessions/id"),
        (Method::DELETE, "sessions/id"),
        (Method::GET, "sessions/id/messages"),
        (Method::POST, "sessions/id/messages"),
        (Method::POST, "sessions/id/read"),
        (Method::POST, "files"),
        (Method::POST, "ext/sessions"),
        (Method::POST, "ext/sessions/id/messages"),
        (Method::GET, "ext/sessions/id/wait"),
        (Method::POST, "ext/files"),
        (Method::GET, "ext/files/id"),
    ] {
        response(
            api.request(method, &route.replace("/id", &format!("/{id}"))),
            404,
        )
        .await;
    }
}

#[tokio::test]
async fn machine_registration_jwt_ownership_and_settings() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_hm_{}", uniq())).await;
    let alice = register(&base, "machine_owner").await;
    let bob = register(&base, "machine_other").await;
    let user = Api::new(&base, &alice.access);
    let other = Api::new(&base, &bob.access);
    let mut ws = ws_of(&base, &alice).await;
    assert_eq!(
        user.get("machines").await,
        json!({
            "auto_cleanup_days":7, "present_token_id":null, "present_updated_at":null, "machines":[]
        })
    );
    let (a, token) = user.register("office").await;
    let data = event(&mut ws, "machine_upserted").await;
    assert_eq!(data["machine"]["id"], json!(a));
    assert!(!data.to_string().contains("ch_harn_"));
    let (b, _) = user.register("home").await;
    let list = user.get("machines").await;
    assert_eq!(list["machines"][0]["id"], json!(b));
    assert_eq!(list["machines"][1], data["machine"]);
    assert!(!list.to_string().contains("ch_harn_"));
    assert_eq!(user.get(&format!("machines/{a}/messages")).await, json!([]));
    assert_eq!(
        user.post(&format!("machines/{a}/read"), json!({})).await["unread_count"],
        0
    );
    assert_eq!(row_counts(&st).await, (0, 0, 0));

    let client = Api::new(&base, &token);
    response(client.request(Method::GET, "machines"), 401).await;
    response(user.request(Method::GET, "client/whoami"), 401).await;
    response(
        other
            .request(Method::PUT, "presence")
            .json(&json!({"token_id":a})),
        404,
    )
    .await;
    let path = format!("machines/{a}");
    response(other.request(Method::DELETE, &path), 404).await;
    response(
        other
            .request(Method::PATCH, &path)
            .json(&json!({"name":"x"})),
        404,
    )
    .await;
    response(other.request(Method::GET, &format!("{path}/messages")), 404).await;
    response(
        other.request(Method::DELETE, &format!("{path}/messages")),
        404,
    )
    .await;
    response(other.request(Method::POST, &format!("{path}/read")), 404).await;
    response(
        user.request(Method::PATCH, &path)
            .json(&json!({"send_policy":"bad"})),
        400,
    )
    .await;
    response(
        user.request(Method::PUT, "settings")
            .json(&json!({"auto_cleanup_days":4})),
        400,
    )
    .await;
    let sent = client.notify(json!({})).await;
    assert_eq!(sent["message"]["kind"], "done");
    let present = user.presence(Some(a)).await;
    for days in [0, 3, 7, 30] {
        let req = user
            .request(Method::PUT, "settings")
            .json(&json!({"auto_cleanup_days":days}));
        let settings = response(req, 200).await;
        assert_eq!(settings["present_token_id"], json!(a));
        assert_eq!(
            settings["present_updated_at"],
            present["present_updated_at"]
        );
        assert_eq!(settings["auto_cleanup_days"], days);
        assert_eq!(settings, user.get("settings").await);
    }
    let updated = response(
        user.request(Method::PATCH, &path)
            .json(&json!({"name":" work ", "send_policy":"always"})),
        200,
    )
    .await;
    assert_eq!(updated["name"], "work");
    assert_eq!(updated["is_present"], true);
    assert_eq!(updated["send_policy"], "always");
    assert!(updated["last_used_at"].is_string());
    assert_eq!(
        client.get("client/whoami").await,
        json!({
            "machine_id":a, "name":"work", "send_policy":"always", "present_token_id":a
        })
    );
    let name: String =
        sqlx::query_scalar("SELECT machine_name FROM harness_sessions WHERE token_id = $1")
            .bind(a)
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert_eq!(name, "work");
    response(user.request(Method::DELETE, &format!("machines/{b}")), 204).await;
    assert_eq!(user.get("machines").await["present_token_id"], json!(a));
    response(user.request(Method::DELETE, &path), 204).await;
    response(client.request(Method::GET, "client/whoami"), 401).await;
    assert!(user.get("settings").await["present_token_id"].is_null());
    assert_eq!(row_counts(&st).await, (0, 0, 0));
}

#[tokio::test]
async fn authoritative_policy_matrix_and_no_side_effects_on_skip() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_hg_{}", uniq())).await;
    let alice = register(&base, "gate_owner").await;
    let user = Api::new(&base, &alice.access);
    let (a, first) = user.register("office").await;
    let (b, second) = user.register("home").await;
    let office = Api::new(&base, &first);
    let home = Api::new(&base, &second);
    user.presence(Some(a)).await;
    let mut ws = ws_of(&base, &alice).await;
    for options in [
        json!({}),
        json!({"kind":"done"}),
        json!({"kind":"question"}),
    ] {
        office.gate(options, false, "user_present_on_machine").await;
    }
    assert_eq!(row_counts(&st).await, (0, 0, 0));
    assert_eq!(
        home.post("client/preflight", json!({})).await,
        json!({
            "allowed":true, "machine":"home", "present_machine":"office", "reason":"user_away_from_machine"
        })
    );
    let list = user.get("machines").await;
    assert!(list["machines"]
        .as_array()
        .unwrap()
        .iter()
        .all(|m| m["last_used_at"].is_null()));
    no_event(&mut ws).await;
    for kind in ["done", "question"] {
        let result = home
            .gate(json!({"kind":kind}), true, "user_away_from_machine")
            .await;
        assert_eq!(result["machine_id"], json!(b));
        let data = event(&mut ws, "message_created").await;
        assert_eq!(data["machine"]["id"], json!(b));
        assert_eq!(data["message"], result["message"]);
        assert_eq!(data["message"]["kind"], kind);
    }
    office
        .gate(json!({"kind":"approval"}), true, "approval")
        .await;
    office.gate(json!({"force":true}), true, "force").await;
    user.policy(a, "always").await;
    office.gate(json!({}), true, "policy_always").await;
    user.policy(a, "muted").await;
    office.gate(json!({}), false, "machine_muted").await;
    office
        .gate(json!({"kind":"question"}), false, "machine_muted")
        .await;
    office
        .gate(json!({"kind":"approval"}), true, "approval")
        .await;
    office
        .gate(json!({"kind":"approval","force":true}), true, "force")
        .await;
    office.gate(json!({"force":true}), true, "force").await;
    user.presence(None).await;
    office.gate(json!({}), false, "machine_muted").await;
    user.policy(a, "auto").await;
    for client in [&office, &home] {
        client.gate(json!({}), true, "user_away_from_machine").await;
        assert!(client.post("client/preflight", json!({})).await["present_machine"].is_null());
    }
    response(
        office
            .request(Method::POST, "client/preflight")
            .json(&json!({"kind":"bogus"})),
        400,
    )
    .await;
    response(
        office.request(Method::POST, "client/notify").json(
            &json!({"project":"chat","title":"test","content":"x","kind":"bogus","force":true}),
        ),
        400,
    )
    .await;
    assert_eq!(row_counts(&st).await, (2, 10, 0));
}

#[tokio::test]
async fn upload_race_ownership_and_machine_deletion() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_hf_{}", uniq())).await;
    let alice = register(&base, "file_owner").await;
    let bob = register(&base, "file_other").await;
    let user = Api::new(&base, &alice.access);
    let (a, token) = user.register("office").await;
    let (b, second) = user.register("home").await;
    let client = Api::new(&base, &token);
    let other = Api::new(&base, &second);
    assert_eq!(
        client.post("client/preflight", json!({})).await["allowed"],
        true
    );
    let (file, path) = client.upload(&st).await;
    assert_eq!(row_counts(&st).await, (1, 0, 1));
    user.presence(Some(b)).await;
    let skipped = other.notify(json!({"attachment_id": file["id"]})).await;
    assert_eq!(skipped["skipped"], true);
    assert!(path.exists());
    let foreign = json!({"project":"other","title":"x","content":"x","attachment_id":file["id"],"force":true});
    response(
        other.request(Method::POST, "client/notify").json(&foreign),
        400,
    )
    .await;
    assert_eq!(row_counts(&st).await, (1, 0, 1));

    user.presence(Some(a)).await;
    let mut ws = ws_of(&base, &alice).await;
    let skipped = client.notify(json!({"attachment_id":file["id"]})).await;
    assert_eq!(skipped["reason"], "user_present_on_machine");
    assert!(!path.exists());
    assert_eq!(row_counts(&st).await, (0, 0, 0));
    no_event(&mut ws).await;

    let (file, path) = client.upload(&st).await;
    let sent = client
        .notify(json!({"attachment_id":file["id"], "content":"", "kind":"approval"}))
        .await;
    assert_eq!(sent["message"]["attachment"], file);
    let data = event(&mut ws, "message_created").await;
    assert_eq!(data["machine"]["last_message_preview"], "[文件] test.txt");
    assert_eq!(data["message"], sent["message"]);
    let skipped = client.notify(json!({"attachment_id":file["id"]})).await;
    assert_eq!(skipped["skipped"], true);
    assert_eq!(row_counts(&st).await, (1, 1, 1));
    let download = format!("files/{}", file["id"].as_str().unwrap());
    let res = user
        .request(Method::GET, &download)
        .header("Range", "bytes=1-3")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 206);
    assert_eq!(res.text().await.unwrap(), "bcd");
    response(
        Api::new(&base, &bob.access).request(Method::GET, &download),
        404,
    )
    .await;
    response(client.request(Method::GET, &download), 401).await;
    let msgs = user.get(&format!("machines/{a}/messages")).await;
    assert_eq!(msgs[0], sent["message"]);
    frame(&mut ws, json!({"type":"harness_bind","token_id":a})).await;
    assert_eq!(
        event(&mut ws, "machine_upserted").await["machine"]["online"],
        true
    );
    response(user.request(Method::DELETE, &format!("machines/{a}")), 204).await;
    assert_eq!(
        event(&mut ws, "machine_deleted").await["machine_id"],
        json!(a)
    );
    let presence = event(&mut ws, "presence_updated").await;
    assert!(presence["present_token_id"].is_null());
    assert!(presence["present_updated_at"].is_string());
    assert!(!path.exists());
    assert_eq!(row_counts(&st).await, (0, 0, 0));
    assert!(st.harness_machine_conns.is_empty());
    assert!(st.harness_conn_machine.is_empty());
    response(user.request(Method::GET, &download), 404).await;
}

#[tokio::test]
async fn both_away_routes_compare_and_swap_and_only_broadcast_changes() {
    let (_db, base) = spawn_named_db(&format!("chat_t_ha_{}", uniq())).await;
    let alice = register(&base, "presence_owner").await;
    let user = Api::new(&base, &alice.access);
    let (a, first) = user.register("office").await;
    let (b, second) = user.register("home").await;
    let office = Api::new(&base, &first);
    let home = Api::new(&base, &second);
    let mut ws = ws_of(&base, &alice).await;
    let original = user.presence(Some(a)).await;
    assert_eq!(event(&mut ws, "presence_updated").await, original);
    for result in [
        user.post("presence/away", json!({"token_id":b})).await,
        home.post("client/away", json!({})).await,
    ] {
        assert_eq!(result["cleared"], false);
        assert_eq!(result["present_token_id"], json!(a));
        assert_eq!(result["present_updated_at"], original["present_updated_at"]);
    }
    no_event(&mut ws).await;
    let changed = response(office.request(Method::POST, "client/away"), 200).await;
    assert_eq!(changed["cleared"], true);
    assert!(changed["present_token_id"].is_null());
    assert_eq!(
        event(&mut ws, "presence_updated").await["present_updated_at"],
        changed["present_updated_at"]
    );
    let same = office.post("client/away", json!({})).await;
    assert_eq!(same["cleared"], false);
    assert_eq!(same["present_updated_at"], changed["present_updated_at"]);
    no_event(&mut ws).await;
    user.presence(Some(b)).await;
    event(&mut ws, "presence_updated").await;
    let changed = user.post("presence/away", json!({"token_id":b})).await;
    assert_eq!(changed["cleared"], true);
    assert!(event(&mut ws, "presence_updated").await["present_token_id"].is_null());
}

async fn online_event(ws: &mut Ws, id: Uuid, online: bool) -> Value {
    let data = event(ws, "machine_upserted").await;
    let machine = &data["machine"];
    assert_eq!(machine["id"], json!(id));
    assert_eq!(machine["online"], online);
    machine.clone()
}

#[tokio::test]
async fn ws_last_connection_rebind_reconnect_and_cas_timeout() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_hw_{}", uniq())).await;
    assert_eq!(
        st.harness_disconnect_grace_ms.load(Ordering::Relaxed),
        60_000
    );
    st.harness_disconnect_grace_ms.store(600, Ordering::Relaxed);
    let alice = register(&base, "ws_owner").await;
    let bob = register(&base, "ws_other").await;
    let user = Api::new(&base, &alice.access);
    let (a, _) = user.register("office").await;
    let (b, _) = user.register("home").await;
    let (foreign, _) = Api::new(&base, &bob.access).register("other").await;
    user.presence(Some(a)).await;
    let mut observer = ws_of(&base, &alice).await;
    let mut first = ws_of(&base, &alice).await;
    let mut second = ws_of(&base, &alice).await;
    let bind_a = json!({"type":"harness_bind","token_id":a});
    frame(
        &mut first,
        json!({"type":"harness_bind","token_id":foreign}),
    )
    .await;
    no_event(&mut first).await;
    assert!(st.harness_conn_machine.is_empty());
    frame(&mut first, bind_a.clone()).await;
    online_event(&mut observer, a, true).await;
    online_event(&mut second, a, true).await;
    online_event(&mut first, a, true).await;
    frame(
        &mut first,
        json!({"type":"harness_bind","token_id":"invalid"}),
    )
    .await;
    frame(&mut first, json!({"type":"harness_bind"})).await;
    no_event(&mut first).await;
    assert_eq!(st.harness_machine_conns.get(&a).unwrap().len(), 1);
    frame(&mut second, bind_a.clone()).await;
    no_event(&mut second).await;
    assert_eq!(st.harness_machine_conns.get(&a).unwrap().len(), 2);
    frame(&mut second, json!({"type":"harness_bind","token_id":b})).await;
    online_event(&mut observer, b, true).await;
    assert_eq!(st.harness_machine_conns.get(&a).unwrap().len(), 1);
    first.close(None).await.unwrap();
    online_event(&mut observer, a, false).await;
    let mut reconnected = ws_of(&base, &alice).await;
    frame(&mut reconnected, bind_a).await;
    online_event(&mut observer, a, true).await;
    tokio::time::sleep(Dur::from_millis(750)).await;
    assert_eq!(user.get("settings").await["present_token_id"], json!(a));
    assert!(user.get("machines").await["machines"]
        .as_array()
        .unwrap()
        .iter()
        .all(|m| m["online"] == true));

    frame(&mut second, json!({"type":"harness_unbind"})).await;
    online_event(&mut observer, b, false).await;
    tokio::time::sleep(Dur::from_millis(750)).await;
    assert_eq!(user.get("settings").await["present_token_id"], json!(a));
    no_event(&mut observer).await;
    reconnected.close(None).await.unwrap();
    assert_eq!(
        online_event(&mut observer, a, false).await["is_present"],
        true
    );
    assert_eq!(user.get("settings").await["present_token_id"], json!(a));
    assert!(event(&mut observer, "presence_updated").await["present_token_id"].is_null());
    assert_eq!(
        online_event(&mut observer, a, false).await["is_present"],
        false
    );
    assert!(st.harness_conn_machine.is_empty());
    assert!(st.harness_machine_conns.is_empty());
    assert!(user.get("settings").await["present_token_id"].is_null());
}

#[tokio::test]
async fn disconnect_during_maintenance_retries_after_grace_expires() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_hmaint_{}", uniq())).await;
    st.harness_disconnect_grace_ms.store(40, Ordering::Relaxed);
    let owner = register(&base, "maintenance_owner").await;
    let user = Api::new(&base, &owner.access);
    let (id, _) = user.register("PC").await;
    user.presence(Some(id)).await;
    let mut ws = ws_of(&base, &owner).await;
    frame(&mut ws, json!({"type":"harness_bind","token_id":id})).await;
    online_event(&mut ws, id, true).await;
    st.maintenance.store(true, Ordering::SeqCst);
    ws.close(None).await.unwrap();
    tokio::time::timeout(Dur::from_secs(5), async {
        while st.harness_machine_conns.contains_key(&id) {
            tokio::time::sleep(Dur::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Dur::from_millis(100)).await;
    let present: Option<Uuid> = sqlx::query_scalar("SELECT present_token_id FROM harness_settings")
        .fetch_one(&st.pool)
        .await
        .unwrap();
    assert_eq!(present, Some(id));
    st.maintenance.store(false, Ordering::SeqCst);
    tokio::time::timeout(Dur::from_secs(5), async {
        while !user.get("settings").await["present_token_id"].is_null() {
            tokio::time::sleep(Dur::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn concurrent_tasks_share_one_stream_with_cursors_read_and_clear() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_hs_{}", uniq())).await;
    let alice = register(&base, "stream_owner").await;
    let user = Api::new(&base, &alice.access);
    let (id, token) = user.register("office").await;
    user.register("empty").await;
    let client = Api::new(&base, &token);
    futures_util::future::join_all(
        (1..=6)
            .map(|i| client.notify(json!({"project": format!("P{i}"), "title":format!("T{i}")}))),
    )
    .await;
    assert_eq!(row_counts(&st).await, (1, 6, 0));
    let path = format!("machines/{id}/messages");
    for (query, expected) in [
        ("limit=2", vec![5, 6]),
        ("limit=2&before_seq=5", vec![3, 4]),
        ("limit=2&after_seq=1", vec![2, 3]),
    ] {
        let list = user.get(&format!("{path}?{query}")).await;
        let seqs: Vec<_> = list
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["seq"].as_i64().unwrap())
            .collect();
        assert_eq!(seqs, expected);
        assert_eq!(list[0]["machine_id"], json!(id));
        assert_eq!(list[0]["harness_name"], "Codex");
        assert!(list[0]["project_name"].as_str().unwrap().starts_with('P'));
        assert!(list[0]["task_title"].as_str().unwrap().starts_with('T'));
    }
    let list = user.get("machines").await;
    assert_eq!(list["machines"][0]["id"], json!(id));
    assert_eq!(list["machines"][0]["unread_count"], 6);
    let read = user.post(&format!("machines/{id}/read"), json!({})).await;
    assert_eq!(read["unread_count"], 0);
    assert_eq!(read["message_count"], 6);
    let (file, disk) = client.upload(&st).await;
    client
        .notify(json!({"attachment_id":file["id"],"kind":"question"}))
        .await;
    let mut ws = ws_of(&base, &alice).await;
    let cleared = response(user.request(Method::DELETE, &path), 200).await;
    assert_eq!(
        event(&mut ws, "machine_cleared").await["machine_id"],
        json!(id)
    );
    assert_eq!(event(&mut ws, "machine_upserted").await["machine"], cleared);
    assert_eq!(cleared["message_count"], 0);
    assert_eq!(cleared["unread_count"], 0);
    assert_eq!(cleared["last_message_preview"], "");
    assert!(cleared["last_message_at"].is_null());
    assert!(cleared["last_message_kind"].is_null());
    assert!(!disk.exists());
    assert_eq!(user.get(&path).await, json!([]));
    assert_eq!(client.notify(json!({})).await["message"]["seq"], 8);
    assert_eq!(user.get("machines").await["machines"][0]["unread_count"], 1);
}

#[tokio::test]
async fn push_slots_coalesce_independently_and_clear_in_order() {
    let (_db, base) = spawn_named_db(&format!("chat_t_hp_{}", uniq())).await;
    let alice = register(&base, "push_owner").await;
    let user = Api::new(&base, &alice.access);
    let (id, token) = user.register("office").await;
    let client = Api::new(&base, &token);
    let fake = fake_ntfy().await;
    assert_eq!(
        admin_put_settings(&base, &alice, json!({"push_ntfy_base":fake.base}))
            .await
            .status(),
        200
    );
    let topic = push_on(&base, &alice, json!({"enabled":true})).await;
    user.presence(Some(id)).await;
    client
        .gate(json!({}), false, "user_present_on_machine")
        .await;
    client.notify(json!({"kind":"approval"})).await;
    user.presence(None).await;
    for kind in ["done", "done", "question"] {
        client.notify(json!({"kind":kind})).await;
    }
    user.post(&format!("machines/{id}/read"), json!({})).await;
    let hits = fake.wait_hits(5, 5000).await;
    assert_eq!(hits.len(), 5, "{hits:?}");
    for i in [0, 2] {
        assert_eq!(hits[i]["priority"], 4);
        assert_eq!(hits[i]["sequence_id"], format!("{id}-urgent"));
    }
    assert_eq!(hits[1]["priority"], 3);
    assert_eq!(hits[1]["sequence_id"], id.to_string());
    assert_eq!(hits[3]["_path"], format!("/{topic}/{id}/clear"));
    assert_eq!(hits[4]["_path"], format!("/{topic}/{id}-urgent/clear"));
    client.notify(json!({})).await;
    response(
        user.request(Method::DELETE, &format!("machines/{id}/messages")),
        200,
    )
    .await;
    response(user.request(Method::DELETE, &format!("machines/{id}")), 204).await;
    let hits = fake.wait_hits(10, 5000).await;
    assert_eq!(hits[5]["sequence_id"], id.to_string());
    for i in [6, 8] {
        assert_eq!(hits[i]["_path"], hits[3]["_path"]);
        assert_eq!(hits[i + 1]["_path"], hits[4]["_path"]);
    }
}

#[tokio::test]
async fn cleanup_expires_messages_and_legacy_tasks_but_retains_registered_machines() {
    use chat_server::api::harness::sweep_expired_harness_sessions as sweep;
    let (_db, base, st) = spawn_named_state(&format!("chat_t_hc_{}", uniq())).await;
    let alice = register(&base, "cleanup_owner").await;
    let user = Api::new(&base, &alice.access);
    let (id, token) = user.register("office").await;
    let client = Api::new(&base, &token);
    let (file, path) = client.upload(&st).await;
    client.notify(json!({"attachment_id":file["id"]})).await;
    sqlx::query("UPDATE harness_messages SET created_at = now() - interval '5 days'")
        .execute(&st.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO harness_sessions (user_id,token_id,machine_name,project_name,session_name,last_message_at)
                 SELECT user_id,id,name,'legacy','task',now() - interval '8 days' FROM harness_tokens")
        .execute(&st.pool).await.unwrap();
    client
        .notify(json!({"kind":"approval","content":"latest"}))
        .await;
    for days in [0, 3] {
        response(
            user.request(Method::PUT, "settings")
                .json(&json!({"auto_cleanup_days":days})),
            200,
        )
        .await;
        let n = sweep(&st.pool, &st.cfg.files_dir).await.unwrap();
        if days == 0 {
            assert_eq!(n, 0);
            assert_eq!(row_counts(&st).await, (2, 2, 1));
            assert!(path.exists());
        } else {
            assert_eq!(row_counts(&st).await, (1, 1, 0));
            assert!(!path.exists());
        }
    }
    let list = user.get("machines").await;
    let m = &list["machines"][0];
    assert_eq!(m["id"], json!(id));
    assert_eq!(m["last_message_preview"], "latest");
    assert_eq!(m["last_message_kind"], "approval");
    assert_eq!(m["unread_count"], 1);
    sqlx::query("UPDATE harness_messages SET created_at = now() - interval '4 days'")
        .execute(&st.pool)
        .await
        .unwrap();
    sweep(&st.pool, &st.cfg.files_dir).await.unwrap();
    let list = user.get("machines").await;
    assert_eq!(list["machines"][0]["message_count"], 0);
    assert_eq!(list["machines"][0]["last_message_preview"], "");
    assert_eq!(client.get("client/whoami").await["machine_id"], json!(id));
}

#[tokio::test]
async fn m2_h07_harness_upload_shares_owner_quota_atomically() {
    let (_db, base, st) = spawn_named_state(&format!("chat_t_m2_hq_{}", uniq())).await;
    let alice = register(&base, &format!("m2hq_{}", uniq())).await;
    let alice_id = uuid(&json!(alice.id));
    let conv = self_conv(&base, &alice).await["id"].as_str().unwrap().to_string();
    let user = Api::new(&base, &alice.access);
    let (_mid, token) = user.register("office").await;
    let client = Api::new(&base, &token);

    assert_eq!(
        admin_put_settings(&base, &alice, json!({ "storage_quota_mb": 1 }))
            .await
            .status(),
        200
    );

    // Upload 600 KiB via /v1/files, then 600 KiB via /v1/harness/client/files -> 413.
    let (st1, att1) = upload_att(
        &base,
        &conv,
        &alice.access,
        "base.bin",
        "application/octet-stream",
        vec![0x11u8; 600 * 1024],
    )
    .await;
    assert_eq!(st1, 200);

    let part = reqwest::multipart::Part::bytes(vec![0x22u8; 600 * 1024])
        .file_name("over.bin")
        .mime_str("application/octet-stream")
        .unwrap();
    let resp = client
        .request(Method::POST, "client/files")
        .multipart(reqwest::multipart::Form::new().part("file", part))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 413);
    let body: Value = resp.json().await.unwrap();
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("存储空间已满"),
        "{body}"
    );
    assert_eq!(row_counts(&st).await.2, 0);

    // Delete unattached /v1/files upload -> frees quota, then run 4 concurrent 400 KiB uploads (2 files + 2 harness).
    assert_eq!(
        http()
            .delete(format!("{base}/v1/files/{}", att1["id"].as_str().unwrap()))
            .header("authorization", authz(&alice.access))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );

    let blob = vec![0x33u8; 400 * 1024];
    let mut futs = Vec::new();
    for i in 0..4 {
        let base = base.clone();
        let conv = conv.clone();
        let access = alice.access.clone();
        let tok = token.clone();
        let b = blob.clone();
        futs.push(async move {
            if i % 2 == 0 {
                let (s, _) = upload_att(
                    &base,
                    &conv,
                    &access,
                    "f.bin",
                    "application/octet-stream",
                    b,
                )
                .await;
                s
            } else {
                let p = reqwest::multipart::Part::bytes(b)
                    .file_name("h.bin")
                    .mime_str("application/octet-stream")
                    .unwrap();
                http()
                    .post(format!("{base}/v1/harness/client/files"))
                    .bearer_auth(tok)
                    .multipart(reqwest::multipart::Form::new().part("file", p))
                    .send()
                    .await
                    .unwrap()
                    .status()
                    .as_u16()
            }
        });
    }
    let statuses = futures_util::future::join_all(futs).await;
    assert_eq!(
        statuses.iter().filter(|&&s| s == 200).count(),
        2,
        "expected exactly 2 x 400 KiB uploads to fit in 1 MiB: {statuses:?}"
    );
    assert_eq!(
        statuses.iter().filter(|&&s| s == 413).count(),
        2,
        "{statuses:?}"
    );
    assert_eq!(
        chat_server::domain::storage_used(&st.pool, alice_id)
            .await
            .unwrap(),
        2 * 400 * 1024
    );
}

#[tokio::test]
async fn m2_c01_harness_slow_upload_aborts_immediately_on_restore() {
    let (_db, base, st, files_dir) = spawn_backup_env("m2_c01_harn").await;
    let admin = register(&base, &format!("c01h_{}", uniq())).await;
    let user = Api::new(&base, &admin.access);
    let (_mid, token) = user.register("office").await;

    let bk_name = create_and_wait_backup(&base, &admin.access).await;
    let bk_bytes = download_backup(&base, &admin.access, &bk_name).await;

    let boundary = "----M2HarnessC01";
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let upload_fut = tokio::spawn({
        let base = base.clone();
        let tok = token.clone();
        let boundary = boundary.to_string();
        async move {
            let r = http()
                .post(format!("{base}/v1/harness/client/files"))
                .bearer_auth(tok)
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(reqwest::Body::wrap_stream(stream))
                .send()
                .await
                .unwrap();
            let status = r.status().as_u16();
            let body: Value = r.json().await.unwrap_or(Value::Null);
            (status, body)
        }
    });

    let mut partial = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"slow.bin\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    partial.extend(std::iter::repeat_n(0x44u8, 64 * 1024));
    tx.send(Ok(partial)).await.unwrap();

    tokio::time::timeout(Dur::from_secs(3), async {
        loop {
            let has_part = std::fs::read_dir(&files_dir)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .any(|e| e.file_name().to_string_lossy().starts_with(".upload-"));
            if has_part {
                break;
            }
            tokio::time::sleep(Dur::from_millis(15)).await;
        }
    })
    .await
    .expect("harness slow upload did not create .upload-*.part temp file");

    let started = std::time::Instant::now();
    let restore_resp = restore_upload(&base, &admin.access, bk_bytes, Some("RESTORE")).await;
    assert_eq!(restore_resp.status().as_u16(), 200);
    assert!(started.elapsed() < Dur::from_secs(3));

    let (up_status, up_body) = tokio::time::timeout(Dur::from_secs(2), upload_fut)
        .await
        .expect("harness slow upload must abort immediately on restore")
        .unwrap();
    assert_eq!(up_status, 503, "{up_body}");
    assert_eq!(up_body["code"], "maintenance", "{up_body}");
    drop(tx);

    assert_eq!(row_counts(&st).await.2, 0);
    let leftover: Vec<_> = std::fs::read_dir(&files_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with(".upload-") || name.starts_with("harn-")
        })
        .collect();
    assert!(leftover.is_empty(), "temp/orphan files leaked: {leftover:?}");
}
