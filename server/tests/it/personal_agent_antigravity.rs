use super::*;
use crate::personal_agent::{
    api_req, create_provider_and_model, ensure_chat_host_binary, grant_models, internal_req,
    open_ws, put_pa, spawn_pa_internal, ChildGuard, TempDirGuard, TEST_SERVICE_TOKEN,
};
use reqwest::Method;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use uuid::Uuid;

const FAKE_LS_SOURCE: &str = r#"
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn main() {
    let exe = env::current_exe().expect("current_exe");
    let dir = exe.parent().expect("exe parent");
    let cfg = fs::read_to_string(dir.join("fake-agentapi.cfg")).expect("read fake-agentapi.cfg");
    let mut lines = cfg.lines();
    let meta_dir = PathBuf::from(lines.next().expect("meta_dir line").trim());
    let log_file = PathBuf::from(lines.next().expect("log_file line").trim());

    let raw_args: Vec<String> = env::args().skip(1).collect();
    let args: &[String] = if raw_args.first().map(String::as_str) == Some("agentapi") {
        &raw_args[1..]
    } else {
        &raw_args[..]
    };

    if args.is_empty() {
        eprintln!("missing subcommand");
        std::process::exit(2);
    }

    match args[0].as_str() {
        "get-conversation-metadata" => {
            let Some(id) = args.get(1) else {
                eprintln!("missing conversation_id");
                std::process::exit(2);
            };
            let path = meta_dir.join(format!("{id}.json"));
            match fs::read_to_string(&path) {
                Ok(content) => {
                    print!("{content}");
                    std::process::exit(0);
                }
                Err(_) => {
                    eprintln!("conversation not found: {id}");
                    std::process::exit(1);
                }
            }
        }
        "send-message" => {
            let mut f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_file)
                .expect("open log file");
            let items: Vec<String> = raw_args.iter().map(|a| json_escape(a)).collect();
            writeln!(f, "{{\"argv\":[{}]}}", items.join(",")).expect("write log");
            println!("{{\"ok\":true}}");
            std::process::exit(0);
        }
        other => {
            eprintln!("unexpected subcommand: {other}");
            std::process::exit(2);
        }
    }
}
"#;

fn ensure_fake_language_server_binary() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("chat-it-fake-ls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create fake ls build dir");
        let src = dir.join("fake_ls.rs");
        let exe_name = if cfg!(windows) {
            "fake_language_server.exe"
        } else {
            "fake_language_server"
        };
        let out = dir.join(exe_name);
        std::fs::write(&src, FAKE_LS_SOURCE).expect("write fake_ls.rs");
        let compiled = std::process::Command::new("rustc")
            .args([
                "--edition=2021",
                "-O",
                src.to_str().unwrap(),
                "-o",
                out.to_str().unwrap(),
            ])
            .output()
            .expect("compile fake language_server via rustc");
        assert!(
            compiled.status.success(),
            "rustc fake_ls failed: {}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        out
    })
    .clone()
}

fn resolve_node_bin() -> PathBuf {
    let node_name = if cfg!(windows) { "node.exe" } else { "node" };
    let path_env = std::env::var_os("PATH").expect("PATH must be set in test environment");
    for dir in std::env::split_paths(&path_env) {
        let cand = dir.join(node_name);
        if !cand.is_file() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let Ok(meta) = std::fs::metadata(&cand) else {
                continue;
            };
            if meta.permissions().mode() & 0o111 == 0 {
                continue;
            }
        }
        return cand.canonicalize().unwrap_or(cand);
    }
    panic!("could not find `{node_name}` in test environment PATH");
}

struct FakeAgentApiEnv {
    bat_dir: PathBuf,
    meta_dir: PathBuf,
    log_file: PathBuf,
}

impl FakeAgentApiEnv {
    fn setup(root: &Path) -> Self {
        let template_bin = ensure_fake_language_server_binary();
        let meta_dir = root.join("fake-meta");
        let log_file = root.join("fake-send-log.jsonl");
        let bat_dir = root.join("fake-agentapi-path");
        std::fs::create_dir_all(&meta_dir).unwrap();
        std::fs::create_dir_all(&bat_dir).unwrap();

        if cfg!(windows) {
            // Mirror official Antigravity Windows installation layout & exact 2-line agentapi.bat.
            let app_bin_dir = root.join("antigravity").join("resources").join("bin");
            std::fs::create_dir_all(&app_bin_dir).unwrap();
            let ls_exe = app_bin_dir.join("language_server.exe");
            std::fs::copy(&template_bin, &ls_exe).expect("copy fake language_server.exe");
            std::fs::write(
                app_bin_dir.join("fake-agentapi.cfg"),
                format!("{}\n{}\n", meta_dir.display(), log_file.display()),
            )
            .unwrap();
            let bat = format!("@echo off\r\n\"{}\" agentapi %*\r\n", ls_exe.display());
            std::fs::write(bat_dir.join("agentapi.bat"), bat).unwrap();
        } else {
            let native_bin = bat_dir.join("agentapi");
            std::fs::copy(&template_bin, &native_bin).expect("copy fake agentapi");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&native_bin, std::fs::Permissions::from_mode(0o755));
            }
            std::fs::write(
                bat_dir.join("fake-agentapi.cfg"),
                format!("{}\n{}\n", meta_dir.display(), log_file.display()),
            )
            .unwrap();
        }

        Self {
            bat_dir,
            meta_dir,
            log_file,
        }
    }

    fn set_metadata(&self, conversation_id: &str, meta: Value) {
        std::fs::write(
            self.meta_dir.join(format!("{conversation_id}.json")),
            meta.to_string(),
        )
        .unwrap();
    }

    fn remove_metadata(&self, conversation_id: &str) {
        let _ = std::fs::remove_file(self.meta_dir.join(format!("{conversation_id}.json")));
    }

    fn send_calls(&self) -> Vec<Vec<String>> {
        let Ok(raw) = std::fs::read_to_string(&self.log_file) else {
            return Vec::new();
        };
        raw.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let v: Value = serde_json::from_str(l).expect("valid fake log line");
                v["argv"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|x| x.as_str().unwrap().to_string())
                    .collect()
            })
            .collect()
    }
}

struct AntigravityE2EFixture {
    _db: testdb::TempDb,
    _work: TempDirGuard,
    base: String,
    internal: String,
    st: chat_server::state::SharedState,
    alice: TestUser,
    alice_dm: String,
    chat_host_bin: PathBuf,
    host_data_dir: PathBuf,
    home_dir: PathBuf,
    empty_cli_bin: PathBuf,
    repo_dir: PathBuf,
    host_id: Uuid,
    machine_id: Uuid,
    machine_token: String,
    fake_api: FakeAgentApiEnv,
}

impl AntigravityE2EFixture {
    async fn new(tag: &str) -> Self {
        let chat_host_bin = ensure_chat_host_binary();
        let work = TempDirGuard(
            std::env::temp_dir().join(format!("chat-pa-ag-{tag}-{}", Uuid::new_v4().simple())),
        );
        let host_data_dir = work.0.join("host-data");
        let home_dir = work.0.join("home");
        let empty_cli_bin = work.0.join("cli-bin");
        let repo_dir = work.0.join("repo");
        std::fs::create_dir_all(&host_data_dir).unwrap();
        std::fs::create_dir_all(&empty_cli_bin).unwrap();
        std::fs::create_dir_all(home_dir.join(".gemini/config")).unwrap();
        std::fs::create_dir_all(home_dir.join(".gemini/antigravity")).unwrap();
        std::fs::write(
            home_dir.join(".gemini/config/config.json"),
            r#"{"user_setting":"do-not-touch"}"#,
        )
        .unwrap();
        std::fs::create_dir_all(&repo_dir).unwrap();
        let fake_api = FakeAgentApiEnv::setup(&work.0);

        let (db, base, st) = spawn_named_state(&format!("chat_it_pa_ag_{tag}_{}", uniq())).await;
        let internal = spawn_pa_internal(st.clone(), TEST_SERVICE_TOKEN).await;
        chat_server::personal_agent::spawn_task_dispatcher(st.clone());

        let alice = register(&base, &format!("ag_{}", uniq())).await;
        let (_, model_id) = create_provider_and_model(
            &base,
            &alice.access,
            "OpenAI",
            "openai_chat",
            "http://127.0.0.1:1/v1",
            "sk-test-pa-ag",
            "gpt-4o",
            "llm",
            64_000,
        )
        .await;
        grant_models(&base, &alice.access, &alice.id, &[&model_id]).await;
        let (c, a_pa) = put_pa(
            &base,
            &alice.access,
            json!({ "enabled": true, "primary_model_id": &model_id }),
        )
        .await;
        assert_eq!(c, 200, "{a_pa}");

        let (c, code_resp) = api_req(
            &base,
            Some(&alice.access),
            Method::POST,
            "/v1/acp/hosts/pair-code",
            None,
        )
        .await;
        assert_eq!(c, 200, "{code_resp}");
        let pair_code = code_resp["code"].as_str().unwrap();

        let pair_out = tokio::process::Command::new(&chat_host_bin)
            .env("CHAT_HOST_DATA_DIR", &host_data_dir)
            .env("HOME", &home_dir)
            .env("USERPROFILE", &home_dir)
            .args([
                "--server",
                &base,
                "--pair",
                pair_code,
                "--name",
                &format!("AGHost-{tag}"),
                "--pa-home-dir",
                home_dir.to_str().unwrap(),
                "--pa-cli-path",
                empty_cli_bin.to_str().unwrap(),
                "--no-run",
            ])
            .output()
            .await
            .expect("pair chat-host");
        assert!(
            pair_out.status.success(),
            "pair failed: {}",
            String::from_utf8_lossy(&pair_out.stderr)
        );

        let (c, hosts) = api_req(
            &base,
            Some(&alice.access),
            Method::GET,
            "/v1/personal-agent/hosts",
            None,
        )
        .await;
        assert_eq!(c, 200, "{hosts}");
        let host_id = Uuid::parse_str(hosts[0]["host_id"].as_str().unwrap()).unwrap();

        // Bind a controlled Harness machine token to this host_id.
        let (c, m_resp) = api_req(
            &base,
            Some(&alice.access),
            Method::POST,
            "/v1/harness/machines",
            Some(json!({ "name": format!("AGMachine-{tag}") })),
        )
        .await;
        assert_eq!(c, 201, "{m_resp}");
        let machine_id = Uuid::parse_str(m_resp["machine"]["id"].as_str().unwrap()).unwrap();
        let machine_token = m_resp["token"].as_str().unwrap().to_string();

        let auth_json: Value =
            serde_json::from_str(&std::fs::read_to_string(host_data_dir.join("host-auth.json")).unwrap())
                .unwrap();
        let host_token = auth_json["host_token"].as_str().unwrap();
        let install_id = std::fs::read_to_string(host_data_dir.join("install-id"))
            .unwrap()
            .trim()
            .to_string();

        let (c, bind_resp) = api_req(
            &base,
            Some(&alice.access),
            Method::PUT,
            &format!("/v1/personal-agent/hosts/{host_id}/binding"),
            Some(json!({
                "machine_id": machine_id,
                "host_token": host_token,
                "install_id": install_id,
            })),
        )
        .await;
        assert_eq!(c, 200, "{bind_resp}");

        Self {
            _db: db,
            _work: work,
            base,
            internal,
            st,
            alice,
            alice_dm: a_pa["dm_id"].as_str().unwrap().to_string(),
            chat_host_bin,
            host_data_dir,
            home_dir,
            empty_cli_bin,
            repo_dir,
            host_id,
            machine_id,
            machine_token,
            fake_api,
        }
    }

    async fn configure_host(&self, extra_args: &[&str]) {
        let mut cmd = tokio::process::Command::new(&self.chat_host_bin);
        cmd.env("CHAT_HOST_DATA_DIR", &self.host_data_dir)
            .env("HOME", &self.home_dir)
            .env("USERPROFILE", &self.home_dir)
            .args([
                "--pa-home-dir",
                self.home_dir.to_str().unwrap(),
                "--pa-cli-path",
                self.empty_cli_bin.to_str().unwrap(),
            ])
            .args(extra_args)
            .arg("--no-run");
        let out = cmd.output().await.expect("configure chat-host");
        assert!(
            out.status.success(),
            "configure chat-host failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn start_host(&self) -> ChildGuard {
        let child = std::process::Command::new(&self.chat_host_bin)
            .env("CHAT_HOST_DATA_DIR", &self.host_data_dir)
            .env("HOME", &self.home_dir)
            .env("USERPROFILE", &self.home_dir)
            .args([
                "--pa-home-dir",
                self.home_dir.to_str().unwrap(),
                "--pa-cli-path",
                self.empty_cli_bin.to_str().unwrap(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn chat-host");
        ChildGuard(Some(child))
    }

    fn start_sidecar(&self) -> ChildGuard {
        let sidecar_dir = self
            .home_dir
            .join(".gemini/config/sidecars/chat-personal-agent");
        let script = sidecar_dir.join("chat-sidecar.mjs");
        assert!(script.is_file(), "sidecar script not installed: {script:?}");
        // Resolve node from the test environment PATH first so the isolated child can keep
        // PATH restricted strictly to fake_api.bat_dir on Unix without leaking real agentapi.
        let node_bin = resolve_node_bin();
        assert!(
            node_bin.is_absolute(),
            "resolved node path must be absolute: {node_bin:?}"
        );
        let child = std::process::Command::new(&node_bin)
            .current_dir(&sidecar_dir)
            .env("PATH", &self.fake_api.bat_dir)
            .arg("chat-sidecar.mjs")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn node chat-sidecar.mjs");
        ChildGuard(Some(child))
    }

    async fn wait_host_ready(&self) {
        for _ in 0..160 {
            let ready = self
                .st
                .acp_hosts
                .get(&self.host_id)
                .is_some_and(|c| c.personal_agent_v1 && c.pa_reconciled);
            if ready {
                return;
            }
            tokio::time::sleep(Dur::from_millis(50)).await;
        }
        panic!("chat-host did not become ready in time");
    }

    async fn wait_sidecar_state(&self, want_connected: bool, want_agentapi: bool) -> Value {
        let uid = Uuid::parse_str(&self.alice.id).unwrap();
        for _ in 0..120 {
            if let Ok(caps) =
                chat_server::personal_agent::query_host_capabilities(&self.st, uid, self.host_id)
                    .await
            {
                let sc = &caps["capabilities"]["antigravity_sidecar"];
                if sc["connected"] == json!(want_connected)
                    && sc["agentapi_available"] == json!(want_agentapi)
                {
                    return caps;
                }
            }
            tokio::time::sleep(Dur::from_millis(100)).await;
        }
        panic!(
            "sidecar did not reach connected={want_connected} agentapi={want_agentapi} in time"
        );
    }

    async fn post_hook(&self, body: Value) -> (u16, Value) {
        api_req(
            &self.base,
            Some(&self.machine_token),
            Method::POST,
            "/v1/harness/client/notify",
            Some(body),
        )
        .await
    }

    async fn claim_next(&self) -> Value {
        for _ in 0..120 {
            let (c, resp) = internal_req(
                &self.internal,
                Some(TEST_SERVICE_TOKEN),
                None,
                Method::POST,
                "/internal/agent/claim",
                Some(json!({ "worker_id": "it-pa-ag", "owner_id": self.alice.id })),
            )
            .await;
            assert_eq!(c, 200, "{resp}");
            if resp["claimed"] == true {
                return resp["job"].clone();
            }
            tokio::time::sleep(Dur::from_millis(50)).await;
        }
        panic!("no claimable input for alice");
    }

    async fn try_claim_once(&self) -> Option<Value> {
        let (c, resp) = internal_req(
            &self.internal,
            Some(TEST_SERVICE_TOKEN),
            None,
            Method::POST,
            "/internal/agent/claim",
            Some(json!({ "worker_id": "it-pa-ag", "owner_id": self.alice.id })),
        )
        .await;
        assert_eq!(c, 200, "{resp}");
        (resp["claimed"] == true).then(|| resp["job"].clone())
    }

    async fn finish_turn(&self, job: &Value, reply: &str) -> Value {
        let in_id = job["lease"]["input_id"].as_str().unwrap();
        let tok = job["lease"]["token"].as_str().unwrap();
        let hv = job["lease"]["history_version"].as_i64().unwrap();
        let (c, resp) = internal_req(
            &self.internal,
            Some(TEST_SERVICE_TOKEN),
            Some(tok),
            Method::POST,
            &format!("/internal/agent/inputs/{in_id}/finish"),
            Some(json!({
                "base_history_version": hv,
                "history_append": [],
                "reply": { "content": reply }
            })),
        )
        .await;
        assert_eq!(c, 200, "{resp}");
        resp
    }

    async fn get_task(&self, task_id: Uuid) -> Value {
        let (c, body) = api_req(
            &self.base,
            Some(&self.alice.access),
            Method::GET,
            &format!("/v1/personal-agent/tasks/{task_id}"),
            None,
        )
        .await;
        assert_eq!(c, 200, "{body}");
        body
    }

    async fn wait_op_status(&self, task_id: Uuid, op_id: Uuid, want: &str) -> Value {
        for _ in 0..200 {
            let t = self.get_task(task_id).await;
            if let Some(op) = t["operations"]
                .as_array()
                .and_then(|arr| arr.iter().find(|o| o["id"] == json!(op_id)))
            {
                if op["status"].as_str() == Some(want) {
                    return t;
                }
            }
            tokio::time::sleep(Dur::from_millis(50)).await;
        }
        let last = self.get_task(task_id).await;
        panic!("op {op_id} on task {task_id} did not reach status={want}, last={last}");
    }

    async fn wait_op_dispatched(&self, task_id: Uuid, op_id: Uuid) -> Value {
        for _ in 0..200 {
            let t = self.get_task(task_id).await;
            if let Some(op) = t["operations"]
                .as_array()
                .and_then(|arr| arr.iter().find(|o| o["id"] == json!(op_id)))
            {
                if op["status"] == "running" && op["receipt_status"] == "dispatched" {
                    return t;
                }
            }
            tokio::time::sleep(Dur::from_millis(50)).await;
        }
        let last = self.get_task(task_id).await;
        panic!("op {op_id} on task {task_id} did not reach running/dispatched, last={last}");
    }

    async fn raw_host_rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        let req_id = Uuid::new_v4();
        let (wait_tx, wait_rx) = tokio::sync::oneshot::channel();
        {
            let conn = self.st.acp_hosts.get(&self.host_id).expect("host online");
            self.st.acp_rpc_wait.insert(
                req_id,
                chat_server::state::PendingHostRpc {
                    host_id: self.host_id,
                    conn_id: conn.conn_id,
                    tx: wait_tx,
                },
            );
            conn.tx
                .try_send(chat_server::state::ConnMsg::Frame(
                    json!({
                        "type": "rpc_call",
                        "req_id": req_id,
                        "method": method,
                        "params": params,
                    })
                    .to_string(),
                ))
                .expect("send rpc_call");
        }
        tokio::time::timeout(Dur::from_secs(5), wait_rx)
            .await
            .expect("rpc timeout")
            .expect("rpc channel closed")
    }

    async fn upload_dm_png(&self, name: &str) -> String {
        let part = reqwest::multipart::Part::bytes(png_bytes())
            .file_name(name.to_string())
            .mime_str("image/png")
            .unwrap();
        let form = reqwest::multipart::Form::new()
            .text("conversation_id", self.alice_dm.clone())
            .part("file", part);
        let r = http()
            .post(format!("{}/v1/files", self.base))
            .header("authorization", authz(&self.alice.access))
            .multipart(form)
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        assert!(matches!(status, 200 | 201), "upload png status={status}");
        let v: Value = r.json().await.unwrap();
        v["id"].as_str().unwrap().to_string()
    }
}

async fn send_dm_frame<S>(ws: &mut S, conv: &str, mut frame: Value) -> Value
where
    S: StreamExt<Item = Result<WsMsg, tokio_tungstenite::tungstenite::Error>>
        + futures_util::Sink<WsMsg, Error = tokio_tungstenite::tungstenite::Error>
        + Unpin,
{
    let cmid = frame["client_msg_id"].as_str().unwrap().to_string();
    frame["type"] = json!("send_message");
    frame["conversation_id"] = json!(conv);
    ws.send(WsMsg::Text(frame.to_string().into()))
        .await
        .unwrap();
    for _ in 0..100 {
        let m = tokio::time::timeout(Dur::from_secs(5), ws.next())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for message_ack for {cmid}"))
            .unwrap()
            .unwrap();
        if let WsMsg::Text(t) = m {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["type"] == "message_ack"
                && v["client_msg_id"].as_str() == Some(cmid.as_str())
            {
                return v["message"].clone();
            }
            if v["type"] == "error" {
                panic!("ws error while sending {cmid}: {v}");
            }
        }
    }
    panic!("did not receive message_ack for {cmid}");
}

/// 1. 完整 Antigravity 桌面 App 接续闭环：
///    受控 Sidecar 安装（不碰 config.json）→ CLI/越界 Hook 拒绝 → create 标记尚未启动 →
///    无 Sidecar 启用拒绝 → 手动开 A/B 会话（在场静音也同步入库）→ 引用 A 精确追加原样文本（含前导 `-`、缩进、首尾空白、引号、换行）与受限原图 →
///    A 精确一次 / B 零次 → 派发回执保持 running/dispatched 不冒充完成 → 重放不双发 →
///    子会话保留子来源不提前关根操作 → 审批无回传协议返回 409 → 根 Hook 完成收口并清理临时附件 → 桌面续跑复用同一 TaskID。
#[tokio::test]
async fn personal_agent_antigravity_e2e_continue_ab_attachments_and_hook_lifecycle() {
    let fx = AntigravityE2EFixture::new("e2e").await;
    let repo_str = fx.repo_dir.to_string_lossy().to_string();
    let proj_json = json!({
        "id": "proj-chat",
        "name": "ChatRepo",
        "directories": [&repo_str],
        "native_harness": "antigravity",
        "native_project_id": "ag-proj-chat",
        "preferred_harness": "antigravity",
        "source": "manual"
    })
    .to_string();

    fx.configure_host(&[
        "--pa-account",
        &fx.alice.id,
        "--pa-allow-root",
        &repo_str,
        "--pa-harness",
        "antigravity=on",
        "--pa-project",
        &proj_json,
        "--install-antigravity-sidecar",
    ])
    .await;

    // 严禁修改 ~/.gemini/config/config.json
    assert_eq!(
        std::fs::read_to_string(fx.home_dir.join(".gemini/config/config.json")).unwrap(),
        r#"{"user_setting":"do-not-touch"}"#
    );

    let mut _host = fx.start_host();
    fx.wait_host_ready().await;

    let caps0 = chat_server::personal_agent::query_host_capabilities(
        &fx.st,
        Uuid::parse_str(&fx.alice.id).unwrap(),
        fx.host_id,
    )
    .await
    .unwrap();
    assert_eq!(
        caps0["capabilities"]["antigravity_sidecar"]["install_status"],
        "installed"
    );
    assert_eq!(
        caps0["capabilities"]["antigravity_sidecar"]["connected"],
        false
    );

    // 1. 外部越界目录 Hook 与 antigravity-cli Hook 绝不自动提权或绑定为桌面根会话。
    let (c, _) = fx
        .post_hook(json!({
            "project": "evil", "title": "未授权目录", "content": "ignored",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-unauth",
                "conversation_id": "conv-unauth",
                "workspace_paths": [fx._work.0.join("not-authorized").to_string_lossy()],
                "event_id": "ev-unauth"
            }
        }))
        .await;
    assert_eq!(c, 200);
    let (c, _) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "CLI 会话", "content": "cli output",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-cli-only",
                "conversation_id": "conv-cli-only",
                "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str],
                "source_runtime": "antigravity_cli",
                "event_id": "ev-cli-1"
            }
        }))
        .await;
    assert_eq!(c, 200);
    assert!(fx.try_claim_once().await.is_none());

    // 2. 新建 Antigravity 任务必须在执行前标记「尚未启动」（antigravity_create_unsupported），且不触碰 Sidecar。
    let mut ws = open_ws(&fx.base, &fx.alice).await;
    let _ = send_dm_frame(
        &mut ws,
        &fx.alice_dm,
        json!({
            "client_msg_id": format!("cm-create-{}", uniq()),
            "content": "在 ChatRepo 用 Antigravity 新开一个会话"
        }),
    )
    .await;
    let job_create = fx.claim_next().await;
    let in_create = job_create["lease"]["input_id"].as_str().unwrap();
    let tok_create = job_create["lease"]["token"].as_str().unwrap();
    let create_task_id = Uuid::new_v4();
    let create_op_id = Uuid::new_v4();
    let (c, created) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok_create),
        Method::POST,
        &format!("/internal/agent/inputs/{in_create}/tasks/operate"),
        Some(json!({
            "kind": "create",
            "task_id": create_task_id,
            "op_id": create_op_id,
            "task_kind": "harness",
            "host_id": fx.host_id,
            "executor": "antigravity",
            "project_id": "proj-chat",
            "instruction": "新建会话测试"
        })),
    )
    .await;
    assert_eq!(c, 200, "{created}");
    fx.finish_turn(&job_create, "已登记，等待宿主检查").await;

    let failed_create = fx.wait_op_status(create_task_id, create_op_id, "failed").await;
    assert_eq!(
        failed_create["events"][0]["payload"]["not_started"],
        json!(true)
    );
    assert_eq!(
        failed_create["events"][0]["payload"]["reason_code"],
        "antigravity_create_unsupported"
    );
    let ev_create = fx.claim_next().await;
    assert_eq!(
        ev_create["input"]["device_event"]["payload"]["reason_code"],
        "antigravity_create_unsupported"
    );
    fx.finish_turn(&ev_create, "Antigravity 当前不支持指定项目新建，请先在桌面打开会话").await;

    // 3. 模拟用户在场（旧机器频道跳过通知），手动在 Antigravity 桌面先后打开会话 A 与 B 并回报。
    let (c, _) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::PUT,
        "/v1/harness/presence",
        Some(json!({ "token_id": fx.machine_id })),
    )
    .await;
    assert_eq!(c, 200);

    let (c, h_a) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "桌面会话 A", "content": "会话 A 初始输出",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-root-a",
                "conversation_id": "conv-root-a",
                "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str],
                "source_runtime": "antigravity_desktop",
                "turn_id": "t-a-1",
                "event_id": "ev-a-1"
            }
        }))
        .await;
    assert_eq!(c, 200);
    assert_eq!(h_a["skipped"], true); // 旧机器频道在场静音，但个人 Agent 依然准确绑定！

    let job_ev_a = fx.claim_next().await;
    let task_a_id =
        Uuid::parse_str(job_ev_a["input"]["device_event"]["task_id"].as_str().unwrap()).unwrap();
    assert_eq!(
        job_ev_a["input"]["device_event"]["native_session_id"],
        "conv-root-a"
    );
    let fin_a = fx.finish_turn(&job_ev_a, "桌面会话 A 已汇报").await;
    let reply_msg_a = fin_a["reply_message_id"].as_str().unwrap().to_string();

    // 稍后开启并汇报同项目的会话 B（B 是最近会话，后续引用 A 绝不能串到 B！）
    let (c, _) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "桌面会话 B", "content": "会话 B 初始输出",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-root-b",
                "conversation_id": "conv-root-b",
                "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str],
                "source_runtime": "antigravity_desktop",
                "turn_id": "t-b-1",
                "event_id": "ev-b-1"
            }
        }))
        .await;
    assert_eq!(c, 200);
    let job_ev_b = fx.claim_next().await;
    let task_b_id =
        Uuid::parse_str(job_ev_b["input"]["device_event"]["task_id"].as_str().unwrap()).unwrap();
    assert_ne!(task_a_id, task_b_id);
    fx.finish_turn(&job_ev_b, "桌面会话 B 已汇报").await;

    // 4. Sidecar 尚未在 Automations 启用前尝试接续 A -> 明确未启动（antigravity_sidecar_not_enabled）。
    let _ = send_dm_frame(
        &mut ws,
        &fx.alice_dm,
        json!({
            "client_msg_id": format!("cm-nosidecar-{}", uniq()),
            "content": "继续 A",
            "reply_to_id": &reply_msg_a
        }),
    )
    .await;
    let job_no_sc = fx.claim_next().await;
    let ref_tasks = job_no_sc["input"]["referenced_tasks"].as_array().unwrap();
    assert_eq!(ref_tasks.len(), 1);
    assert_eq!(ref_tasks[0]["task_id"], json!(task_a_id));

    let op_no_sc = Uuid::new_v4();
    let (c, _) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(job_no_sc["lease"]["token"].as_str().unwrap()),
        Method::POST,
        &format!(
            "/internal/agent/inputs/{}/tasks/operate",
            job_no_sc["lease"]["input_id"].as_str().unwrap()
        ),
        Some(json!({
            "kind": "append",
            "task_id": task_a_id,
            "op_id": op_no_sc,
            "instruction": "在 Sidecar 启动前尝试"
        })),
    )
    .await;
    assert_eq!(c, 200);
    fx.finish_turn(&job_no_sc, "已登记").await;
    let t_no_sc = fx.wait_op_status(task_a_id, op_no_sc, "failed").await;
    assert_eq!(
        t_no_sc["events"].as_array().unwrap().last().unwrap()["payload"]["reason_code"],
        "antigravity_sidecar_not_enabled"
    );
    let ev_no_sc = fx.claim_next().await;
    assert_eq!(
        ev_no_sc["input"]["device_event"]["payload"]["not_started"],
        json!(true)
    );
    fx.finish_turn(&ev_no_sc, "Sidecar 尚未启用").await;

    // 5. 准备 fake agentapi 元数据并启动真实 chat-sidecar.mjs（经真实两行 agentapi.bat 直调 language_server.exe）。
    fx.fake_api.set_metadata(
        "conv-root-a",
        json!({
            "conversationId": "conv-root-a",
            "rootConversationId": "conv-root-a",
            "projectId": "ag-proj-chat",
            "workspacePaths": [&repo_str]
        }),
    );
    fx.fake_api.set_metadata(
        "conv-root-b",
        json!({
            "conversationId": "conv-root-b",
            "rootConversationId": "conv-root-b",
            "projectId": "ag-proj-chat",
            "workspacePaths": [&repo_str]
        }),
    );
    let mut _sidecar = fx.start_sidecar();
    let caps_ready = fx.wait_sidecar_state(true, true).await;
    assert_eq!(
        caps_ready["capabilities"]["antigravity_sidecar"]["supports_continue"],
        json!(true)
    );

    // 6. 引用 A 附原图与原样文本（含前导 `-`、首尾空白、缩进、引号、特殊字符、换行）接续：
    let att_png = fx.upload_dm_png("ui-bug.png").await;
    let verbatim_text = "  - --flag \"keep\" '%PATH%' & calc\n    indented line  \n";
    let _ = send_dm_frame(
        &mut ws,
        &fx.alice_dm,
        json!({
            "client_msg_id": format!("cm-cont-a-{}", uniq()),
            "content": verbatim_text,
            "reply_to_id": &reply_msg_a,
            "attachment_id": &att_png
        }),
    )
    .await;
    let job_cont_a = fx.claim_next().await;
    let op_a_id = Uuid::new_v4();
    let (c, _) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(job_cont_a["lease"]["token"].as_str().unwrap()),
        Method::POST,
        &format!(
            "/internal/agent/inputs/{}/tasks/operate",
            job_cont_a["lease"]["input_id"].as_str().unwrap()
        ),
        Some(json!({
            "kind": "append",
            "task_id": task_a_id,
            "op_id": op_a_id,
            "instruction": verbatim_text,
            "verbatim": true,
            "attachment_ids": [&att_png]
        })),
    )
    .await;
    assert_eq!(c, 200);
    fx.finish_turn(&job_cont_a, "已登记接续指令").await;

    // 派发回执只推进到 running + receipt_status=dispatched，绝不冒充 completed！
    let dispatched_t = fx.wait_op_dispatched(task_a_id, op_a_id).await;
    assert_eq!(dispatched_t["status"], "running");

    // 核对真实 fake language_server.exe 收到的 argv：A 精确一次，B 零次，原样文本与原图字节完好！
    let calls = fx.fake_api.send_calls();
    assert_eq!(calls.len(), 1, "A must receive exactly once: {calls:?}");
    let argv = &calls[0];
    let sub_pos = argv.iter().position(|a| a == "send-message").unwrap();
    assert_eq!(argv[sub_pos + 1], "--as-user");
    assert_eq!(argv[sub_pos + 2], "--");
    assert_eq!(argv[sub_pos + 3], "conv-root-a");
    let delivered = &argv[sub_pos + 4];
    assert!(
        delivered.starts_with(verbatim_text),
        "verbatim text altered: {delivered:?}"
    );
    let staged_line = delivered
        .lines()
        .find(|l| l.contains(".chat-pa-tmp"))
        .expect("staged attachment path missing in delivered content");
    let staged_path = staged_line.rsplit_once(": ").unwrap().1.trim();
    assert_eq!(
        std::fs::read(staged_path).unwrap(),
        png_bytes(),
        "staged original PNG bytes mismatch"
    );

    // 7. 重放同一 pa_op_submit 绝不重复向 Sidecar 发送。
    let grants_ver = sqlx::query_scalar::<_, i64>("SELECT grants_version FROM acp_hosts WHERE id = $1")
        .bind(fx.host_id)
        .fetch_one(&fx.st.pool)
        .await
        .unwrap();
    let replay_res = fx
        .raw_host_rpc(
            "pa_op_submit",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": fx.host_id,
                "requester_user_id": fx.alice.id,
                "grants_version": grants_ver,
                "task_id": task_a_id,
                "operation_id": op_a_id,
                "kind": "append",
                "task_kind": "harness",
                "executor": "antigravity",
                "project_id": "proj-chat",
                "native_project_id": "ag-proj-chat",
                "work_dir": dispatched_t["work_dir"],
                "native_session_id": "conv-root-a",
                "instruction": verbatim_text,
                "params": { "verbatim": true },
                "attachment_ids": [&att_png]
            }),
        )
        .await
        .unwrap();
    assert_eq!(replay_res["replayed"], true);
    assert_eq!(fx.fake_api.send_calls().len(), 1);

    // 8. 子会话完成 Hook 保留子来源为 progress，不提前结束根操作。
    let (c, _) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "子会话完成", "content": "子代理搜索完成",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-root-a",
                "conversation_id": "conv-child-1",
                "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str],
                "event_id": "ev-child-done"
            }
        }))
        .await;
    assert_eq!(c, 200);
    let after_child = fx.get_task(task_a_id).await;
    assert_eq!(after_child["status"], "running");
    assert!(after_child["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["kind"] == "progress"
            && e["payload"]["is_child_session"] == json!(true)
            && e["payload"]["child_conversation_id"] == "conv-child-1"));

    // 9. 审批 Hook 将任务转为 waiting 并提示原界面处理；客户端尝试远程 approve 返回 409 approval_callback_unsupported。
    let (c, _) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "需要审批 · Bash", "content": "允许执行测试？",
            "harness": "Antigravity", "kind": "approval",
            "native": {
                "root_conversation_id": "conv-root-a",
                "conversation_id": "conv-root-a",
                "project_id": "ag-proj-chat",
                "approval_id": "apr-ag-1",
                "event_id": "ev-a-apr"
            }
        }))
        .await;
    assert_eq!(c, 200);
    let waiting_t = fx.wait_op_status(task_a_id, op_a_id, "waiting").await;
    assert_eq!(waiting_t["status"], "waiting");
    let ev_apr = fx.claim_next().await;
    assert_eq!(
        ev_apr["input"]["device_event"]["payload"]["approval_callback_supported"],
        json!(false)
    );
    assert_eq!(
        ev_apr["input"]["device_event"]["payload"]["native_ui_required"],
        json!(true)
    );
    fx.finish_turn(&ev_apr, "请在 Antigravity 桌面端处理审批").await;

    let (c, apr_err) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        &format!("/v1/personal-agent/tasks/{task_a_id}/actions"),
        Some(json!({
            "action": "approve",
            "operation_id": op_a_id,
            "approval_id": Uuid::new_v4()
        })),
    )
    .await;
    assert_eq!(c, 409, "{apr_err}");
    assert_eq!(apr_err["code"], "approval_callback_unsupported");

    // 10. 根会话完成 Hook 真正结束操作，汇报完整结果，并触发宿主机清理 .chat-pa-tmp 临时原图！
    let full_done = format!("修复完成：{}", "结论".repeat(120));
    let (c, _) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "完成", "content": "摘要",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-root-a",
                "conversation_id": "conv-root-a",
                "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str],
                "turn_id": "t-a-2",
                "event_id": "ev-a-done-2",
                "full_text": &full_done
            }
        }))
        .await;
    assert_eq!(c, 200);

    let done_t = fx.wait_op_status(task_a_id, op_a_id, "completed").await;
    assert_eq!(done_t["status"], "completed");
    let ev_done = fx.claim_next().await;
    assert_eq!(ev_done["input"]["device_event"]["content"], full_done);
    fx.finish_turn(&ev_done, "A 任务已完成").await;

    // 终态清理：等待宿主处理 pa_op_settled 并删光临时目录
    for _ in 0..80 {
        if !fx.repo_dir.join(".chat-pa-tmp").exists() {
            break;
        }
        tokio::time::sleep(Dur::from_millis(50)).await;
    }
    assert!(
        !fx.repo_dir.join(".chat-pa-tmp").exists(),
        "staged attachment temp dir must be cleaned up on terminal completion"
    );

    // 11. 在桌面端手动续跑 A 的下一轮仍归属同一 TaskID，且重复 Hook event_id 幂等去重。
    for _ in 0..2 {
        let (c, _) = fx
            .post_hook(json!({
                "project": "ChatRepo", "title": "桌面续跑", "content": "第二轮手动输出",
                "harness": "Antigravity", "kind": "done",
                "native": {
                    "root_conversation_id": "conv-root-a",
                    "conversation_id": "conv-root-a",
                    "project_id": "ag-proj-chat",
                    "turn_id": "t-a-3",
                    "event_id": "ev-a-manual-3"
                }
            }))
            .await;
        assert_eq!(c, 200);
    }
    let ev_manual = fx.claim_next().await;
    assert_eq!(
        ev_manual["input"]["device_event"]["task_id"],
        json!(task_a_id)
    );
    assert_eq!(ev_manual["input"]["device_event"]["content"], "第二轮手动输出");
    fx.finish_turn(&ev_manual, "收到桌面续跑结果").await;
    assert!(fx.try_claim_once().await.is_none());
}

/// 2. 边界与安全回归：
///    同目录两个原生项目（带 projectId 隔离、冲突拒收、缺 projectId 标歧义不乱猜）、
///    元数据冲突/缺失/CLI 会话拒发（全部 not_started 且零 send-message）、
///    附件撤回/未授权宿主下载失败（not_started 且零残留临时文件）、
///    篡改 Windows agentapi.bat 拒绝经 cmd.exe 执行、移除 Sidecar 与关闭本地 antigravity 开关阻断。
#[tokio::test]
async fn personal_agent_antigravity_conflicts_same_dir_projects_tampered_bat_attachments_and_disable() {
    let fx = AntigravityE2EFixture::new("guards").await;
    let shared_str = fx.repo_dir.to_string_lossy().to_string();
    let proj_alpha = json!({
        "id": "proj-alpha",
        "name": "AlphaProj",
        "directories": [&shared_str],
        "native_harness": "antigravity",
        "native_project_id": "ag-alpha",
        "source": "manual"
    })
    .to_string();
    let proj_beta = json!({
        "id": "proj-beta",
        "name": "BetaProj",
        "directories": [&shared_str],
        "native_harness": "antigravity",
        "native_project_id": "ag-beta",
        "source": "manual"
    })
    .to_string();

    fx.configure_host(&[
        "--pa-account",
        &fx.alice.id,
        "--pa-harness",
        "antigravity=on",
        "--pa-project",
        &proj_alpha,
        "--pa-project",
        &proj_beta,
        "--install-antigravity-sidecar",
    ])
    .await;

    let mut _host = fx.start_host();
    fx.wait_host_ready().await;
    let mut _sidecar = fx.start_sidecar();
    fx.wait_sidecar_state(true, true).await;

    // 1. 同目录两个原生项目：带 projectId 各自独立绑定，冲突 Hook 被拒收；缺 projectId 标记歧义供澄清。
    let (c, _) = fx
        .post_hook(json!({
            "project": "Alpha", "title": "Alpha 会话", "content": "alpha ok",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-alpha",
                "conversation_id": "conv-alpha",
                "project_id": "ag-alpha",
                "workspace_paths": [&shared_str],
                "event_id": "ev-alpha-1"
            }
        }))
        .await;
    assert_eq!(c, 200);
    let ev_alpha = fx.claim_next().await;
    let task_alpha =
        Uuid::parse_str(ev_alpha["input"]["device_event"]["task_id"].as_str().unwrap()).unwrap();
    assert_eq!(
        ev_alpha["input"]["device_event"]["native_project_id"],
        "ag-alpha"
    );
    fx.finish_turn(&ev_alpha, "alpha reported").await;

    let (c, _) = fx
        .post_hook(json!({
            "project": "Beta", "title": "Beta 会话", "content": "beta ok",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-beta",
                "conversation_id": "conv-beta",
                "project_id": "ag-beta",
                "workspace_paths": [&shared_str],
                "event_id": "ev-beta-1"
            }
        }))
        .await;
    assert_eq!(c, 200);
    let ev_beta = fx.claim_next().await;
    let task_beta =
        Uuid::parse_str(ev_beta["input"]["device_event"]["task_id"].as_str().unwrap()).unwrap();
    assert_ne!(task_alpha, task_beta);
    assert_eq!(
        ev_beta["input"]["device_event"]["native_project_id"],
        "ag-beta"
    );
    fx.finish_turn(&ev_beta, "beta reported").await;

    // 冲突 Hook：携带 conv-alpha 但声称属于 ag-beta -> 必须拒收不污染 task_alpha！
    let (c, _) = fx
        .post_hook(json!({
            "project": "Beta", "title": "串项目", "content": "bad",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-alpha",
                "conversation_id": "conv-alpha",
                "project_id": "ag-beta",
                "event_id": "ev-alpha-conflict"
            }
        }))
        .await;
    assert_eq!(c, 200);
    assert!(fx.try_claim_once().await.is_none());

    // 缺少 projectId 的同目录 Hook -> 不猜测，明确标记 project_ambiguous + candidate_projects。
    let (c, _) = fx
        .post_hook(json!({
            "project": "Shared", "title": "歧义会话", "content": "ambig ok",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-ambig",
                "conversation_id": "conv-ambig",
                "workspace_paths": [&shared_str],
                "event_id": "ev-ambig-1"
            }
        }))
        .await;
    assert_eq!(c, 200);
    let ev_ambig = fx.claim_next().await;
    let task_ambig =
        Uuid::parse_str(ev_ambig["input"]["device_event"]["task_id"].as_str().unwrap()).unwrap();
    assert_eq!(
        ev_ambig["input"]["device_event"]["payload"]["project_ambiguous"],
        json!(true)
    );
    assert_eq!(
        ev_ambig["input"]["device_event"]["payload"]["candidate_projects"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    fx.finish_turn(&ev_ambig, "请澄清目标项目").await;

    // 2. 表驱动：元数据项目冲突 / 同目录缺 projectId / 会话不存在 / CLI 数据目录会话 -> 全部 not_started 且 0 次 send-message！
    let mut ws = open_ws(&fx.base, &fx.alice).await;
    let meta_cases: &[(&str, Uuid, Option<Value>, &str)] = &[
        (
            "conv-alpha",
            task_alpha,
            Some(json!({
                "conversationId": "conv-alpha",
                "rootConversationId": "conv-alpha",
                "projectId": "ag-beta",
                "workspacePaths": [&shared_str]
            })),
            "antigravity_project_conflict",
        ),
        (
            "conv-ambig",
            task_ambig,
            Some(json!({
                "conversationId": "conv-ambig",
                "rootConversationId": "conv-ambig",
                "workspacePaths": [&shared_str]
            })),
            "antigravity_metadata_unverified",
        ),
        ("conv-beta", task_beta, None, "antigravity_session_not_found"),
        (
            "conv-beta",
            task_beta,
            Some(json!({
                "conversationId": "conv-beta",
                "rootConversationId": "conv-beta",
                "projectId": "ag-beta",
                "transcriptPath": "C:\\Users\\alice\\.gemini\\antigravity-cli\\brain\\conv-beta\\t.jsonl"
            })),
            "antigravity_cli_session_rejected",
        ),
    ];

    for (conv_id, tid, meta_opt, want_code) in meta_cases {
        match meta_opt {
            Some(m) => fx.fake_api.set_metadata(conv_id, m.clone()),
            None => fx.fake_api.remove_metadata(conv_id),
        }
        let _ = send_dm_frame(
            &mut ws,
            &fx.alice_dm,
            json!({
                "client_msg_id": format!("cm-meta-{}", uniq()),
                "content": format!("check {want_code}")
            }),
        )
        .await;
        let job = fx.claim_next().await;
        let op_id = Uuid::new_v4();
        let (c, _) = internal_req(
            &fx.internal,
            Some(TEST_SERVICE_TOKEN),
            Some(job["lease"]["token"].as_str().unwrap()),
            Method::POST,
            &format!(
                "/internal/agent/inputs/{}/tasks/operate",
                job["lease"]["input_id"].as_str().unwrap()
            ),
            Some(json!({
                "kind": "append",
                "task_id": tid,
                "op_id": op_id,
                "instruction": format!("test {want_code}")
            })),
        )
        .await;
        assert_eq!(c, 200);
        fx.finish_turn(&job, "ok").await;
        let failed = fx.wait_op_status(*tid, op_id, "failed").await;
        let ev = failed["events"].as_array().unwrap().last().unwrap();
        assert_eq!(ev["payload"]["not_started"], json!(true), "case={want_code}");
        assert_eq!(ev["payload"]["reason_code"], *want_code, "case={want_code}");
        let dev = fx.claim_next().await;
        fx.finish_turn(&dev, "not started").await;
    }
    assert_eq!(fx.fake_api.send_calls().len(), 0);

    // 3. 附件已撤回 / 文件丢失 -> 宿主受限下载失败 -> not_started 且无残留临时目录、未触发 send-message。
    fx.fake_api.set_metadata(
        "conv-alpha",
        json!({
            "conversationId": "conv-alpha",
            "rootConversationId": "conv-alpha",
            "projectId": "ag-alpha",
            "workspacePaths": [&shared_str]
        }),
    );
    let att_vanish = fx.upload_dm_png("vanish.png").await;
    // 删除底层存储文件模拟附件损坏/丢失（仍能过 operate 登记，但在宿主受限下载时明确失败并清理）
    let storage_path = sqlx::query_scalar::<_, String>(
        "SELECT storage_path FROM attachments WHERE id = $1",
    )
    .bind(Uuid::parse_str(&att_vanish).unwrap())
    .fetch_one(&fx.st.pool)
    .await
    .unwrap();
    let _ = std::fs::remove_file(Path::new(&fx.st.cfg.files_dir).join(&storage_path));

    let _ = send_dm_frame(
        &mut ws,
        &fx.alice_dm,
        json!({
            "client_msg_id": format!("cm-attfail-{}", uniq()),
            "content": "带丢失附件继续"
        }),
    )
    .await;
    let job_att = fx.claim_next().await;
    let op_att = Uuid::new_v4();
    let (c, _) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(job_att["lease"]["token"].as_str().unwrap()),
        Method::POST,
        &format!(
            "/internal/agent/inputs/{}/tasks/operate",
            job_att["lease"]["input_id"].as_str().unwrap()
        ),
        Some(json!({
            "kind": "append",
            "task_id": task_alpha,
            "op_id": op_att,
            "instruction": "查看丢失原图",
            "attachment_ids": [&att_vanish]
        })),
    )
    .await;
    assert_eq!(c, 200);
    fx.finish_turn(&job_att, "queued").await;

    let failed_att = fx.wait_op_status(task_alpha, op_att, "failed").await;
    let ev_att = failed_att["events"].as_array().unwrap().last().unwrap();
    assert_eq!(ev_att["payload"]["not_started"], json!(true));
    assert_eq!(ev_att["payload"]["reason_code"], "attachment_unavailable");
    assert!(!fx.repo_dir.join(".chat-pa-tmp").exists());
    assert_eq!(fx.fake_api.send_calls().len(), 0);
    let dev_att = fx.claim_next().await;
    fx.finish_turn(&dev_att, "附件无法送达").await;

    // 4. Windows 篡改 agentapi.bat -> Sidecar 校验拒绝，绝不调用 cmd.exe，返回 agentapi_wrapper_untrusted。
    #[cfg(windows)]
    {
        let marker = fx._work.0.join("pwned-by-bat.txt");
        std::fs::write(
            fx.fake_api.bat_dir.join("agentapi.bat"),
            format!("@echo off\r\necho pwned > \"{}\"\r\n", marker.display()),
        )
        .unwrap();
        let caps_bad = fx.wait_sidecar_state(true, false).await;
        assert_eq!(
            caps_bad["capabilities"]["antigravity_sidecar"]["agentapi_error"],
            "agentapi_wrapper_untrusted"
        );
        let _ = send_dm_frame(
            &mut ws,
            &fx.alice_dm,
            json!({
                "client_msg_id": format!("cm-badbat-{}", uniq()),
                "content": "篡改 bat 测试"
            }),
        )
        .await;
        let job_bat = fx.claim_next().await;
        let op_bat = Uuid::new_v4();
        let (c, _) = internal_req(
            &fx.internal,
            Some(TEST_SERVICE_TOKEN),
            Some(job_bat["lease"]["token"].as_str().unwrap()),
            Method::POST,
            &format!(
                "/internal/agent/inputs/{}/tasks/operate",
                job_bat["lease"]["input_id"].as_str().unwrap()
            ),
            Some(json!({
                "kind": "append",
                "task_id": task_alpha,
                "op_id": op_bat,
                "instruction": "不应执行"
            })),
        )
        .await;
        assert_eq!(c, 200);
        fx.finish_turn(&job_bat, "queued").await;
        let failed_bat = fx.wait_op_status(task_alpha, op_bat, "failed").await;
        let ev_bat = failed_bat["events"].as_array().unwrap().last().unwrap();
        assert_eq!(ev_bat["payload"]["not_started"], json!(true));
        assert_eq!(ev_bat["payload"]["reason_code"], "agentapi_wrapper_untrusted");
        assert!(!marker.exists(), "tampered agentapi.bat MUST NEVER execute");
        let dev_bat = fx.claim_next().await;
        fx.finish_turn(&dev_bat, "包装校验失败").await;
    }

    // 5. 移除 Sidecar 文件 -> 立即阻断并报告 antigravity_sidecar_not_installed。
    drop(_sidecar);
    let sidecar_dir = fx
        .home_dir
        .join(".gemini/config/sidecars/chat-personal-agent");
    let _ = std::fs::remove_file(sidecar_dir.join("sidecar.json"));
    let _ = std::fs::remove_file(sidecar_dir.join("chat-sidecar.mjs"));

    let _ = send_dm_frame(
        &mut ws,
        &fx.alice_dm,
        json!({
            "client_msg_id": format!("cm-uninst-{}", uniq()),
            "content": "未安装 Sidecar 测试"
        }),
    )
    .await;
    let job_uninst = fx.claim_next().await;
    let op_uninst = Uuid::new_v4();
    let (c, _) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(job_uninst["lease"]["token"].as_str().unwrap()),
        Method::POST,
        &format!(
            "/internal/agent/inputs/{}/tasks/operate",
            job_uninst["lease"]["input_id"].as_str().unwrap()
        ),
        Some(json!({
            "kind": "append",
            "task_id": task_alpha,
            "op_id": op_uninst,
            "instruction": "卸载后尝试"
        })),
    )
    .await;
    assert_eq!(c, 200);
    fx.finish_turn(&job_uninst, "queued").await;
    let failed_uninst = fx.wait_op_status(task_alpha, op_uninst, "failed").await;
    let ev_uninst = failed_uninst["events"].as_array().unwrap().last().unwrap();
    assert_eq!(ev_uninst["payload"]["not_started"], json!(true));
    assert_eq!(
        ev_uninst["payload"]["reason_code"],
        "antigravity_sidecar_not_installed"
    );
    let dev_uninst = fx.claim_next().await;
    fx.finish_turn(&dev_uninst, "未安装 Sidecar").await;

    // 6. 本地关闭 antigravity 开关后：重启宿主刷新快照 -> 新 Hook 不自动提权，且 append 被 403 harness_disabled 拒绝。
    drop(_host);
    for _ in 0..100 {
        if !fx.st.acp_hosts.contains_key(&fx.host_id) {
            break;
        }
        tokio::time::sleep(Dur::from_millis(50)).await;
    }
    fx.configure_host(&[
        "--pa-account",
        &fx.alice.id,
        "--pa-harness",
        "antigravity=off",
    ])
    .await;
    let mut _host2 = fx.start_host();
    fx.wait_host_ready().await;
    let _ = chat_server::personal_agent::query_host_capabilities(
        &fx.st,
        Uuid::parse_str(&fx.alice.id).unwrap(),
        fx.host_id,
    )
    .await
    .unwrap();

    // 关闭后新手动 Hook 绝不建任务或重新启用
    let (c, _) = fx
        .post_hook(json!({
            "project": "Alpha", "title": "关闭后新会话", "content": "should ignore",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-after-disable",
                "conversation_id": "conv-after-disable",
                "project_id": "ag-alpha",
                "workspace_paths": [&shared_str],
                "event_id": "ev-after-disable"
            }
        }))
        .await;
    assert_eq!(c, 200);
    assert!(fx.try_claim_once().await.is_none());

    let _ = send_dm_frame(
        &mut ws,
        &fx.alice_dm,
        json!({
            "client_msg_id": format!("cm-dis-{}", uniq()),
            "content": "禁用后追加"
        }),
    )
    .await;
    let job_dis = fx.claim_next().await;
    let (c, dis_err) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(job_dis["lease"]["token"].as_str().unwrap()),
        Method::POST,
        &format!(
            "/internal/agent/inputs/{}/tasks/operate",
            job_dis["lease"]["input_id"].as_str().unwrap()
        ),
        Some(json!({
            "kind": "append",
            "task_id": task_alpha,
            "op_id": Uuid::new_v4(),
            "instruction": "禁用后不应允许"
        })),
    )
    .await;
    assert_eq!(c, 403, "{dis_err}");
    assert_eq!(dis_err["code"], "harness_disabled");
    fx.finish_turn(&job_dis, "Antigravity 入口已关闭").await;
    assert_eq!(fx.fake_api.send_calls().len(), 0);
}
