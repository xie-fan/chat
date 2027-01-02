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

#[tokio::test]
async fn personal_agent_t11a_dedup_scope_toggle_and_no_legacy_pollution() {
    let fx = AntigravityE2EFixture::new("t11a_dedup").await;
    let repo_str = fx.repo_dir.to_string_lossy().to_string();
    let alice_uid = Uuid::parse_str(&fx.alice.id).unwrap();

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
    let _host = fx.start_host();
    fx.wait_host_ready().await;

    let _sidecar = fx.start_sidecar();
    fx.wait_sidecar_state(true, true).await;
    for conv in ["conv-a", "conv-b"] {
        fx.fake_api.set_metadata(
            conv,
            json!({
                "conversationId": conv,
                "rootConversationId": conv,
                "projectId": "ag-proj-chat",
                "workspacePaths": [&repo_str]
            }),
        );
    }

    // 1. 同机桌面手动打开 A、B，B 最后回报；旧 harness_messages 必须为 0 条。
    for (conv, tid, eid, text) in [
        ("conv-a", "t-init-a", "ev-init-a", "会话 A 初始回报"),
        ("conv-b", "t-init-b", "ev-init-b", "会话 B 最后回报"),
    ] {
        let (c, body) = fx
            .post_hook(json!({
                "project": "ChatRepo", "title": conv, "content": text,
                "harness": "Antigravity", "kind": "done",
                "native": {
                    "root_conversation_id": conv,
                    "conversation_id": conv,
                    "project_id": "ag-proj-chat",
                    "workspace_paths": [&repo_str],
                    "turn_id": tid,
                    "event_id": eid
                }
            }))
            .await;
        assert_eq!(c, 200, "{body}");
        assert_eq!(body["routed"], "personal_agent");
    }
    let job_a0 = fx.claim_next().await;
    let task_a =
        Uuid::parse_str(job_a0["input"]["device_event"]["task_id"].as_str().unwrap()).unwrap();
    let fin_a0 = fx.finish_turn(&job_a0, "A 已汇报").await;
    let msg_a0 = fin_a0["reply_message_id"].as_str().unwrap().to_string();
    let job_b0 = fx.claim_next().await;
    fx.finish_turn(&job_b0, "B 已汇报").await;

    let legacy_cnt: i64 = sqlx::query_scalar("SELECT count(*) FROM harness_messages")
        .fetch_one(&fx.st.pool)
        .await
        .unwrap();
    assert_eq!(
        legacy_cnt, 0,
        "controlled PA hooks must never pollute harness_messages"
    );

    // 2. 引用 A 发起 append #1 (op1 -> running) 并在运行中 append #2 (op2 -> queued)。
    let mut ws = open_ws(&fx.base, &fx.alice).await;
    let _ = send_dm_frame(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": format!("cm-op1-{}", uniq()), "content": "第1轮追加", "reply_to_id": &msg_a0 }),
    )
    .await;
    let j1 = fx.claim_next().await;
    let op1 = Uuid::new_v4();
    let (c, r1) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(j1["lease"]["token"].as_str().unwrap()),
        Method::POST,
        &format!("/internal/agent/inputs/{}/tasks/operate", j1["lease"]["input_id"].as_str().unwrap()),
        Some(json!({ "kind": "append", "task_id": task_a, "op_id": op1, "instruction": "第1轮指令" })),
    )
    .await;
    assert_eq!(c, 200, "{r1}");
    fx.finish_turn(&j1, "第1轮已派发").await;
    fx.wait_op_status(task_a, op1, "running").await;

    let _ = send_dm_frame(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": format!("cm-op2-{}", uniq()), "content": "第2轮追加", "reply_to_id": &msg_a0 }),
    )
    .await;
    let j2 = fx.claim_next().await;
    let op2 = Uuid::new_v4();
    let (c, r2) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(j2["lease"]["token"].as_str().unwrap()),
        Method::POST,
        &format!("/internal/agent/inputs/{}/tasks/operate", j2["lease"]["input_id"].as_str().unwrap()),
        Some(json!({ "kind": "append", "task_id": task_a, "op_id": op2, "instruction": "第2轮指令" })),
    )
    .await;
    assert_eq!(c, 200, "{r2}");
    fx.finish_turn(&j2, "第2轮已排队").await;
    let t_queued = fx.get_task(task_a).await;
    assert_eq!(
        t_queued["operations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["id"] == op2.to_string())
            .unwrap()["status"],
        "queued"
    );

    // 3. 第 1 轮 Stop 到达 -> op1 completed，op2 自动派发变为 running。
    let (c, s1) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "轮1", "content": "同一段测试结论",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-a",
                "conversation_id": "conv-a",
                "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str],
                "turn_id": "turn-1",
                "event_id": "ev-chan1-t1"
            }
        }))
        .await;
    assert_eq!(c, 200, "{s1}");
    assert_eq!(s1["duplicate"], false);
    assert_eq!(s1["operation_id"], op1.to_string());
    fx.wait_op_status(task_a, op1, "completed").await;
    fx.wait_op_status(task_a, op2, "running").await;
    let ev_j1 = fx.claim_next().await;
    assert_eq!(
        ev_j1["input"]["device_event"]["operation_id"],
        op1.to_string()
    );
    fx.finish_turn(&ev_j1, "第1轮结果已回报").await;

    // 4. 同一第 1 轮的 Stop 经新通道重生 event_id 再次到达（顺带上传同一轮截图）：
    //    必须命中原生回合幂等合并截图、绝不把 op2 误置成 completed、绝不发第二次私聊！
    let form = reqwest::multipart::Form::new().part(
        "file",
        reqwest::multipart::Part::bytes(b"fake-png-turn1".to_vec())
            .file_name("turn1.png")
            .mime_str("image/png")
            .unwrap(),
    );
    let up_resp: Value = http()
        .post(format!("{}/v1/harness/client/files", fx.base))
        .header("authorization", authz(&fx.machine_token))
        .multipart(form)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let att_id = up_resp["id"].as_str().unwrap().to_string();

    let (c, dup_s1) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "轮1重投", "content": "同一段测试结论（带完整补充）",
            "harness": "Antigravity", "kind": "done",
            "attachment_id": &att_id,
            "native": {
                "root_conversation_id": "conv-a",
                "conversation_id": "conv-a",
                "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str],
                "turn_id": "turn-1",
                "event_id": "ev-chan2-regenerated-t1"
            }
        }))
        .await;
    assert_eq!(c, 200, "{dup_s1}");
    assert_eq!(dup_s1["duplicate"], true);
    assert_eq!(dup_s1["operation_id"], op1.to_string());
    assert!(
        fx.try_claim_once().await.is_none(),
        "duplicate turn-1 stop must not enqueue second DM reply"
    );

    // 子会话事件同样不得关闭正在运行的 op2。
    let (c, child_ev) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "子会话", "content": "子代理搜索完成",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-a",
                "conversation_id": "conv-child-99",
                "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str],
                "turn_id": "turn-child-1",
                "event_id": "ev-child-99"
            }
        }))
        .await;
    assert_eq!(c, 200, "{child_ev}");

    let mid_task = fx.get_task(task_a).await;
    assert_eq!(
        mid_task["operations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["id"] == op2.to_string())
            .unwrap()["status"],
        "running",
        "op2 must remain running after duplicate turn-1 and child session hooks"
    );
    let t1_ev = mid_task["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["native_turn_id"] == "turn-1")
        .unwrap();
    assert_eq!(
        t1_ev["artifacts"].as_array().unwrap().len(),
        1,
        "same-turn screenshot must merge into turn-1 event artifacts"
    );

    // 5. 真正第 2 轮 Stop 到达（相同正文内容，不同 turn_id）-> 正常绑定 op2 并完成！
    let (c, s2) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "轮2", "content": "同一段测试结论",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-a",
                "conversation_id": "conv-a",
                "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str],
                "turn_id": "turn-2",
                "event_id": "ev-chan1-t2"
            }
        }))
        .await;
    assert_eq!(c, 200, "{s2}");
    assert_eq!(s2["duplicate"], false);
    assert_eq!(s2["operation_id"], op2.to_string());
    fx.wait_op_status(task_a, op2, "completed").await;
    let ev_j2 = fx.claim_next().await;
    assert_eq!(
        ev_j2["input"]["device_event"]["operation_id"],
        op2.to_string()
    );
    fx.finish_turn(&ev_j2, "第2轮结果已回报").await;

    let legacy_cnt_after: i64 = sqlx::query_scalar("SELECT count(*) FROM harness_messages")
        .fetch_one(&fx.st.pool)
        .await
        .unwrap();
    assert_eq!(legacy_cnt_after, 0, "still zero harness_messages pollution");

    // 6. 已完成旧会话收到全授权外目录的 Hook -> 必须拒绝进入任务，不送主模型！
    let events_before = fx.get_task(task_a).await["events"]
        .as_array()
        .unwrap()
        .len();
    let (c, unauth_old) = fx
        .post_hook(json!({
            "project": "Outside", "title": "越界目录", "content": "OUTSIDE_SECRET",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-a",
                "conversation_id": "conv-a",
                "project_id": "ag-proj-chat",
                "cwd": fx._work.0.join("not-authorized").to_string_lossy(),
                "workspace_paths": [fx._work.0.join("not-authorized").to_string_lossy()],
                "turn_id": "turn-3-unauth",
                "event_id": "ev-t3-unauth"
            }
        }))
        .await;
    assert_eq!(c, 200, "{unauth_old}");
    assert!(fx.try_claim_once().await.is_none());
    assert_eq!(
        fx.get_task(task_a).await["events"]
            .as_array()
            .unwrap()
            .len(),
        events_before,
        "out-of-bounds hook on completed task must not append event"
    );

    // 7. 发起 op3 在途运行，然后明确关闭 antigravity=off 并刷新快照：
    //    在途 op3 收尾释放（不送停用后外部内容给主模型），之后已完成旧会话的新 Hook 被彻底拒绝，可读历史仍在。
    let _ = send_dm_frame(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": format!("cm-op3-{}", uniq()), "content": "第3轮在途", "reply_to_id": &msg_a0 }),
    )
    .await;
    let j3 = fx.claim_next().await;
    let op3 = Uuid::new_v4();
    let (c, _) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(j3["lease"]["token"].as_str().unwrap()),
        Method::POST,
        &format!("/internal/agent/inputs/{}/tasks/operate", j3["lease"]["input_id"].as_str().unwrap()),
        Some(json!({ "kind": "append", "task_id": task_a, "op_id": op3, "instruction": "第3轮指令" })),
    )
    .await;
    assert_eq!(c, 200);
    fx.finish_turn(&j3, "第3轮已派发").await;
    fx.wait_op_status(task_a, op3, "running").await;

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
    let _host2 = fx.start_host();
    fx.wait_host_ready().await;
    let _ = chat_server::personal_agent::query_host_capabilities(&fx.st, alice_uid, fx.host_id)
        .await
        .unwrap();
    // 宿主在 op3 运行中重启可能先触发一次 host_restarted_uncertain 核对输入，先消费干净，再验证停用后的 Hook 绝不送主模型。
    while let Some(reconcile_job) = fx.try_claim_once().await {
        assert_eq!(
            reconcile_job["input"]["device_event"]["payload"]["reconcile_reason"],
            "host_restarted_uncertain"
        );
        fx.finish_turn(&reconcile_job, "宿主重启核对中").await;
    }

    // 在途 op3 的 Stop -> 收尾释放，但不把停用后外部文本送入 agent_inputs / 主模型！
    let (c, _) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "停用后在途收尾", "content": "POST_DISABLE_LEAK_GUARD",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-a",
                "conversation_id": "conv-a",
                "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str],
                "turn_id": "turn-4-settle",
                "event_id": "ev-t4-settle"
            }
        }))
        .await;
    assert_eq!(c, 200);
    assert!(
        fx.try_claim_once().await.is_none(),
        "post-disable settlement must NOT forward external content to main model"
    );
    let settled_task = fx.wait_op_status(task_a, op3, "completed").await;
    let settled_ev_cnt = settled_task["events"].as_array().unwrap().len();
    assert!(
        settled_task["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["payload"]["settled_after_revoke"] == json!(true)),
        "in-flight op must be cleanly settled with settled_after_revoke"
    );
    assert!(
        !settled_task["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["content"]
                .as_str()
                .unwrap_or("")
                .contains("POST_DISABLE_LEAK_GUARD")),
        "post-disable external content must not be stored into task event"
    );

    // 停用后已完成会话再收新 Hook -> 0 新增事件、0 主模型输入。
    let (c, _) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "停用后第5轮", "content": "should stay out of PA",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-a",
                "conversation_id": "conv-a",
                "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str],
                "turn_id": "turn-5-disabled",
                "event_id": "ev-t5-disabled"
            }
        }))
        .await;
    assert_eq!(c, 200);
    assert!(fx.try_claim_once().await.is_none());
    assert_eq!(
        fx.get_task(task_a).await["events"]
            .as_array()
            .unwrap()
            .len(),
        settled_ev_cnt
    );

    // 8. 跨用户/未知来源保护：Bob 伪造 Alice 的 managed_task_id/managed_op_id 绝不能影响 Alice 任务。
    let bob = register(&fx.base, &format!("bob_{}", uniq())).await;
    let (c, bob_m) = api_req(
        &fx.base,
        Some(&bob.access),
        Method::POST,
        "/v1/harness/machines",
        Some(json!({ "name": "BobPC" })),
    )
    .await;
    assert_eq!(c, 201, "{bob_m}");
    let bob_tok = bob_m["token"].as_str().unwrap();
    let (c, _) = api_req(
        &fx.base,
        Some(bob_tok),
        Method::POST,
        "/v1/harness/client/notify",
        Some(json!({
            "project": "ChatRepo", "title": "越权试探", "content": "spoof",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-a",
                "managed_task_id": task_a,
                "managed_op_id": op2,
                "event_id": "ev-bob-spoof"
            }
        })),
    )
    .await;
    assert_eq!(c, 200);
    assert_eq!(
        fx.get_task(task_a).await["events"]
            .as_array()
            .unwrap()
            .len(),
        settled_ev_cnt
    );
}

#[tokio::test]
async fn personal_agent_t11a_unified_notify_policy_and_deferred_away_reminder() {
    let fx = AntigravityE2EFixture::new("t11a_notify").await;
    let repo_str = fx.repo_dir.to_string_lossy().to_string();
    let alice_uid = Uuid::parse_str(&fx.alice.id).unwrap();

    // 配置 fake ntfy 并为 Alice 开启推送
    let ntfy = crate::push::fake_ntfy().await;
    let put_cfg =
        admin_put_settings(&fx.base, &fx.alice, json!({ "push_ntfy_base": &ntfy.base })).await;
    assert_eq!(put_cfg.status(), 200);
    fx.st
        .push_coalesce_ms
        .store(0, std::sync::atomic::Ordering::Relaxed);
    let (c, _) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::PUT,
        "/v1/users/me/push",
        Some(json!({ "enabled": true, "preview": true })),
    )
    .await;
    assert_eq!(c, 200);
    let (c, _) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        "/v1/users/me/push/devices",
        Some(json!({ "name": "AlicePhone" })),
    )
    .await;
    assert_eq!(c, 200);

    // 创建第二台机器 B（验证 B 在场绝不能让 A 静默）
    let (c, mb_resp) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        "/v1/harness/machines",
        Some(json!({ "name": "MachineB" })),
    )
    .await;
    assert_eq!(c, 201, "{mb_resp}");
    let machine_b_id = Uuid::parse_str(mb_resp["machine"]["id"].as_str().unwrap()).unwrap();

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
    ])
    .await;
    let _host = fx.start_host();
    fx.wait_host_ready().await;
    let _ = chat_server::personal_agent::query_host_capabilities(&fx.st, alice_uid, fx.host_id)
        .await
        .unwrap();

    let mut ws = open_ws(&fx.base, &fx.alice).await;
    async fn next_ws_of<S>(ws: &mut S, want_type: &str) -> Value
    where
        S: StreamExt<Item = Result<WsMsg, tokio_tungstenite::tungstenite::Error>> + Unpin,
    {
        let deadline = std::time::Instant::now() + Dur::from_secs(5);
        loop {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            let item = tokio::time::timeout(rem, ws.next())
                .await
                .unwrap_or_else(|_| panic!("timeout waiting ws frame {want_type}"))
                .unwrap()
                .unwrap();
            if let WsMsg::Text(t) = item {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["type"] == want_type {
                    return v;
                }
            }
        }
    }
    async fn next_ws_message_id<S>(ws: &mut S, want_id: &str) -> Value
    where
        S: StreamExt<Item = Result<WsMsg, tokio_tungstenite::tungstenite::Error>> + Unpin,
    {
        let deadline = std::time::Instant::now() + Dur::from_secs(5);
        loop {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            let item = tokio::time::timeout(rem, ws.next())
                .await
                .unwrap_or_else(|_| panic!("timeout waiting ws message {want_id}"))
                .unwrap()
                .unwrap();
            if let WsMsg::Text(t) = item {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["type"] == "message" && v["message"]["id"] == want_id {
                    return v;
                }
            }
        }
    }

    // 1. 本机 A 在场（auto）：preflight 不得丢弃受控事件与附件；落库后 DM WS 带 notify_silent=true，0 次 ntfy；
    //    历史接口同样带 notify_silent=true，撤回后掩去；普通闲聊仍正常提醒。
    let (c, _) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::PUT,
        "/v1/harness/presence",
        Some(json!({ "token_id": fx.machine_id })),
    )
    .await;
    assert_eq!(c, 200);

    let (c, pre) = api_req(
        &fx.base,
        Some(&fx.machine_token),
        Method::POST,
        "/v1/harness/client/preflight",
        Some(json!({ "kind": "done", "harness": "Antigravity" })),
    )
    .await;
    assert_eq!(c, 200, "{pre}");
    assert_eq!(pre["allowed"], true);
    assert_eq!(pre["route"], "personal_agent");
    assert_eq!(pre["notify_allowed"], false);

    // 上传附件并在在场静默态发 Hook -> 附件必须保留在事件 artifacts 中。
    let form = reqwest::multipart::Form::new().part(
        "file",
        reqwest::multipart::Part::bytes(b"present-shot".to_vec())
            .file_name("shot.png")
            .mime_str("image/png")
            .unwrap(),
    );
    let up: Value = http()
        .post(format!("{}/v1/harness/client/files", fx.base))
        .header("authorization", authz(&fx.machine_token))
        .multipart(form)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let (c, h1) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "本机在场完成", "content": "ok",
            "harness": "Antigravity", "kind": "done",
            "attachment_id": up["id"],
            "native": {
                "root_conversation_id": "conv-pol-1",
                "conversation_id": "conv-pol-1",
                "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str],
                "turn_id": "p-t1",
                "event_id": "ev-pol-1"
            }
        }))
        .await;
    assert_eq!(c, 200, "{h1}");
    assert_eq!(h1["notify_silent"], true);
    let task_pol = Uuid::parse_str(h1["task_id"].as_str().unwrap()).unwrap();
    assert_eq!(
        fx.get_task(task_pol).await["events"][0]["artifacts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let j1 = fx.claim_next().await;
    let f1 = fx.finish_turn(&j1, "在场静默回报").await;
    let silent_msg_id = f1["reply_message_id"].as_str().unwrap().to_string();
    let ws_m1 = next_ws_of(&mut ws, "message").await;
    assert_eq!(ws_m1["message"]["id"], silent_msg_id);
    assert_eq!(ws_m1["message"]["notify_silent"], true);
    tokio::time::sleep(Dur::from_millis(200)).await;
    assert!(
        ntfy.wait_hits(1, 200).await.is_empty(),
        "silent reply must suppress ntfy"
    );

    // 历史拉取保留 notify_silent=true，撤回后掩去。
    let agent_uid: Uuid =
        sqlx::query_scalar("SELECT agent_user_id FROM personal_agents WHERE owner_id = $1")
            .bind(alice_uid)
            .fetch_one(&fx.st.pool)
            .await
            .unwrap();
    let (c, hist) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::GET,
        &format!("/v1/conversations/{}/messages?limit=10", fx.alice_dm),
        None,
    )
    .await;
    assert_eq!(c, 200);
    let hist_m1 = hist["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == silent_msg_id)
        .unwrap();
    assert_eq!(hist_m1["notify_silent"], true);
    let recalled = chat_server::domain::recall_message(
        &fx.st.pool,
        Uuid::parse_str(&silent_msg_id).unwrap(),
        agent_uid,
        3600,
    )
    .await
    .unwrap();
    let recalled_json = serde_json::to_value(recalled.row.into_view(alice_uid)).unwrap();
    assert!(recalled_json.get("notify_silent").is_none());

    // 普通闲聊回复（非 device_event）即使本机在场仍正常推送、无 notify_silent。
    let _ = send_dm_frame(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": format!("cm-chat-{}", uniq()), "content": "普通闲聊" }),
    )
    .await;
    let j_chat = fx.claim_next().await;
    let f_chat = fx.finish_turn(&j_chat, "正常闲聊回复").await;
    let ws_chat = next_ws_message_id(&mut ws, f_chat["reply_message_id"].as_str().unwrap()).await;
    assert!(ws_chat["message"].get("notify_silent").is_none());
    let hits_chat = ntfy.wait_hits(1, 2000).await;
    assert_eq!(hits_chat.len(), 1);
    let mut expected_ntfy = 1usize;

    // 2. 始终通知 (always)、始终静默 (muted)、另一台机器 B 在场（不得让 A 静默）。
    let (c, _) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::PATCH,
        &format!("/v1/harness/machines/{}", fx.machine_id),
        Some(json!({ "send_policy": "always" })),
    )
    .await;
    assert_eq!(c, 200);
    let (c, _) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "始终通知", "content": "always ok",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-pol-1", "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str], "turn_id": "p-t2", "event_id": "ev-pol-2"
            }
        }))
        .await;
    assert_eq!(c, 200);
    let j2 = fx.claim_next().await;
    let f2 = fx.finish_turn(&j2, "always 应响铃").await;
    let ws_m2 = next_ws_message_id(&mut ws, f2["reply_message_id"].as_str().unwrap()).await;
    assert!(ws_m2["message"].get("notify_silent").is_none());
    expected_ntfy += 1;
    assert_eq!(
        ntfy.wait_hits(expected_ntfy, 2000).await.len(),
        expected_ntfy
    );

    // 机器 A 设为 muted 且用户离开 -> 常规事件仍静默。
    let (c, _) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::PUT,
        "/v1/harness/presence",
        Some(json!({ "token_id": null })),
    )
    .await;
    assert_eq!(c, 200);
    let (c, _) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::PATCH,
        &format!("/v1/harness/machines/{}", fx.machine_id),
        Some(json!({ "send_policy": "muted" })),
    )
    .await;
    assert_eq!(c, 200);
    let (c, _) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "机器静音", "content": "muted ok",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-pol-1", "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str], "turn_id": "p-t3", "event_id": "ev-pol-3"
            }
        }))
        .await;
    assert_eq!(c, 200);
    let j3 = fx.claim_next().await;
    let f3 = fx.finish_turn(&j3, "muted 静默").await;
    let ws_m3 = next_ws_message_id(&mut ws, f3["reply_message_id"].as_str().unwrap()).await;
    assert_eq!(ws_m3["message"]["notify_silent"], true);
    tokio::time::sleep(Dur::from_millis(200)).await;
    assert_eq!(
        ntfy.wait_hits(expected_ntfy + 1, 200).await.len(),
        expected_ntfy
    );

    // 切回 auto，用户在机器 B 在场（非 A）-> A 的常规事件仍提醒！
    let (c, _) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::PATCH,
        &format!("/v1/harness/machines/{}", fx.machine_id),
        Some(json!({ "send_policy": "auto" })),
    )
    .await;
    assert_eq!(c, 200);
    let (c, _) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::PUT,
        "/v1/harness/presence",
        Some(json!({ "token_id": machine_b_id })),
    )
    .await;
    assert_eq!(c, 200);
    let (c, _) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "另一台机器在场", "content": "notify A",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-pol-1", "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str], "turn_id": "p-t4", "event_id": "ev-pol-4"
            }
        }))
        .await;
    assert_eq!(c, 200);
    let j4 = fx.claim_next().await;
    let f4 = fx.finish_turn(&j4, "B 在场不影响 A 提醒").await;
    let ws_m4 = next_ws_message_id(&mut ws, f4["reply_message_id"].as_str().unwrap()).await;
    assert!(ws_m4["message"].get("notify_silent").is_none());
    expected_ntfy += 1;
    assert_eq!(
        ntfy.wait_hits(expected_ntfy, 2000).await.len(),
        expected_ntfy
    );

    // 3. 原生待审批在目标机 A 在场时静默 -> 离开 A 时按权威 message_id 补提醒一次，绝不新发聊天消息；再离开不补第二次！
    let (c, _) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::PUT,
        "/v1/harness/presence",
        Some(json!({ "token_id": fx.machine_id })),
    )
    .await;
    assert_eq!(c, 200);
    let (c, h_apr) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "需要审批", "content": "允许运行命令？",
            "harness": "Antigravity", "kind": "approval",
            "native": {
                "root_conversation_id": "conv-pol-1", "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str], "approval_id": "apr-away-once",
                "presented_on_native": true, "event_id": "ev-apr-1"
            }
        }))
        .await;
    assert_eq!(c, 200, "{h_apr}");
    assert_eq!(h_apr["notify_silent"], true);
    let j_apr = fx.claim_next().await;
    let f_apr = fx.finish_turn(&j_apr, "请在桌面审批：允许运行命令？").await;
    let apr_msg_id = f_apr["reply_message_id"].as_str().unwrap().to_string();
    let ws_apr = next_ws_message_id(&mut ws, &apr_msg_id).await;
    assert_eq!(ws_apr["message"]["notify_silent"], true);
    let dm_count_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE conversation_id = $1")
            .bind(Uuid::parse_str(&fx.alice_dm).unwrap())
            .fetch_one(&fx.st.pool)
            .await
            .unwrap();

    // 离开机器 A -> 触发唯一一次 personal_agent_reminder（带权威 message_id）+ 1 次 ntfy，DM 消息总数不变！
    let (c, away_res) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        "/v1/harness/presence/away",
        Some(json!({ "token_id": fx.machine_id })),
    )
    .await;
    assert_eq!(c, 200, "{away_res}");
    assert_eq!(away_res["cleared"], true);
    let rem = next_ws_of(&mut ws, "personal_agent_reminder").await;
    assert_eq!(rem["conversation_id"], fx.alice_dm);
    assert_eq!(rem["message_id"], apr_msg_id);
    assert_eq!(rem["task_id"], task_pol.to_string());
    assert_eq!(rem["reason"], "away_pending_approval");
    expected_ntfy += 1;
    assert_eq!(
        ntfy.wait_hits(expected_ntfy, 2000).await.len(),
        expected_ntfy
    );
    let dm_count_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE conversation_id = $1")
            .bind(Uuid::parse_str(&fx.alice_dm).unwrap())
            .fetch_one(&fx.st.pool)
            .await
            .unwrap();
    assert_eq!(
        dm_count_after, dm_count_before,
        "deferred reminder must never post a duplicate chat message"
    );

    // 再次回到 A 再离开 -> 已补发过，绝不补第二次！
    let _ = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::PUT,
        "/v1/harness/presence",
        Some(json!({ "token_id": fx.machine_id })),
    )
    .await;
    let _ = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        "/v1/harness/presence/away",
        Some(json!({ "token_id": fx.machine_id })),
    )
    .await;
    tokio::time::sleep(Dur::from_millis(200)).await;
    assert_eq!(
        ntfy.wait_hits(expected_ntfy + 1, 200).await.len(),
        expected_ntfy
    );

    // 4. 已解决的原生审批离开后绝不补提醒！
    let _ = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::PUT,
        "/v1/harness/presence",
        Some(json!({ "token_id": fx.machine_id })),
    )
    .await;
    let (c, _) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "审批后即解决", "content": "允许？",
            "harness": "Antigravity", "kind": "approval",
            "native": {
                "root_conversation_id": "conv-pol-1", "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str], "approval_id": "apr-resolved",
                "presented_on_native": true, "event_id": "ev-apr-res"
            }
        }))
        .await;
    assert_eq!(c, 200);
    let j_res = fx.claim_next().await;
    let f_res = fx.finish_turn(&j_res, "待审批（马上解决）").await;
    let _ = next_ws_message_id(&mut ws, f_res["reply_message_id"].as_str().unwrap()).await;
    // 在原生界面完成该回合 -> 收敛待补提醒
    let (c, _) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "已完成", "content": "已通过并完成",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-pol-1", "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str], "turn_id": "p-t5-res", "event_id": "ev-pol-5"
            }
        }))
        .await;
    assert_eq!(c, 200);
    let j_res_done = fx.claim_next().await;
    let f_res_done = fx.finish_turn(&j_res_done, "已完成").await;
    let _ = next_ws_message_id(&mut ws, f_res_done["reply_message_id"].as_str().unwrap()).await;
    let _ = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        "/v1/harness/presence/away",
        Some(json!({ "token_id": fx.machine_id })),
    )
    .await;
    tokio::time::sleep(Dur::from_millis(200)).await;
    assert_eq!(
        ntfy.wait_hits(expected_ntfy + 1, 200).await.len(),
        expected_ntfy,
        "resolved approval must not remind on away"
    );

    // 4b. 已撤回的原生审批消息，离开后同样不得补提醒。
    let _ = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::PUT,
        "/v1/harness/presence",
        Some(json!({ "token_id": fx.machine_id })),
    )
    .await;
    let (c, _) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "待撤回审批", "content": "允许？",
            "harness": "Antigravity", "kind": "approval",
            "native": {
                "root_conversation_id": "conv-pol-1", "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str], "approval_id": "apr-recalled",
                "presented_on_native": true, "event_id": "ev-apr-rec"
            }
        }))
        .await;
    assert_eq!(c, 200);
    let j_rec = fx.claim_next().await;
    let f_rec = fx.finish_turn(&j_rec, "待撤回的审批消息").await;
    let rec_msg_id = f_rec["reply_message_id"].as_str().unwrap();
    let _ = next_ws_message_id(&mut ws, rec_msg_id).await;
    chat_server::domain::recall_message(
        &fx.st.pool,
        Uuid::parse_str(rec_msg_id).unwrap(),
        agent_uid,
        3600,
    )
    .await
    .unwrap();
    let _ = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        "/v1/harness/presence/away",
        Some(json!({ "token_id": fx.machine_id })),
    )
    .await;
    tokio::time::sleep(Dur::from_millis(200)).await;
    assert_eq!(
        ntfy.wait_hits(expected_ntfy + 1, 200).await.len(),
        expected_ntfy,
        "recalled approval message must not remind on away"
    );

    // 5. 无法定位原会话的授权通知（无原生 ID）-> 仅在 DM 显示来源提示（静默遵循在场、0 agent_tasks、0 agent_inputs、0 harness_messages），重试幂等。
    let _ = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::PUT,
        "/v1/harness/presence",
        Some(json!({ "token_id": fx.machine_id })),
    )
    .await;
    let (c, unloc1) = fx
        .post_hook(json!({
            "project": "LegacyTool", "title": "构建完成", "content": "产物已就绪",
            "harness": "CustomCLI", "kind": "done",
            "native": { "event_id": "ev-unloc-1" }
        }))
        .await;
    assert_eq!(c, 200, "{unloc1}");
    assert_eq!(unloc1["routed"], "personal_agent_notice");
    assert_eq!(unloc1["notify_silent"], true);
    assert_eq!(unloc1["duplicate"], false);
    assert!(
        fx.try_claim_once().await.is_none(),
        "unlocatable notice must not invoke main model"
    );
    let ws_unloc = next_ws_message_id(&mut ws, unloc1["message_id"].as_str().unwrap()).await;
    assert_eq!(ws_unloc["message"]["notify_silent"], true);
    assert!(ws_unloc["message"]["content"]
        .as_str()
        .unwrap()
        .contains("未绑定可接续会话"));

    let (c, unloc2) = fx
        .post_hook(json!({
            "project": "LegacyTool", "title": "构建完成", "content": "产物已就绪",
            "harness": "CustomCLI", "kind": "done",
            "native": { "event_id": "ev-unloc-1" }
        }))
        .await;
    assert_eq!(c, 200, "{unloc2}");
    assert_eq!(unloc2["duplicate"], true);
    assert_eq!(unloc2["message_id"], unloc1["message_id"]);

    let legacy_total: i64 = sqlx::query_scalar("SELECT count(*) FROM harness_messages")
        .fetch_one(&fx.st.pool)
        .await
        .unwrap();
    assert_eq!(legacy_total, 0);
}

#[tokio::test]
async fn personal_agent_t11a2_attachment_ownership_raw_text_and_no_24h_expiry() {
    let fx = AntigravityE2EFixture::new("t11a2_fix").await;
    let repo_str = fx.repo_dir.to_string_lossy().to_string();
    let alice_uid = Uuid::parse_str(&fx.alice.id).unwrap();

    // 配置 fake ntfy 并开启推送以验收离开补提醒无 24h 限制与显式 expires_at。
    let ntfy = crate::push::fake_ntfy().await;
    let put_cfg =
        admin_put_settings(&fx.base, &fx.alice, json!({ "push_ntfy_base": &ntfy.base })).await;
    assert_eq!(put_cfg.status(), 200);
    fx.st
        .push_coalesce_ms
        .store(0, std::sync::atomic::Ordering::Relaxed);
    let (c, _) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::PUT,
        "/v1/users/me/push",
        Some(json!({ "enabled": true, "preview": true })),
    )
    .await;
    assert_eq!(c, 200);
    let (c, _) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        "/v1/users/me/push/devices",
        Some(json!({ "name": "AlicePhone" })),
    )
    .await;
    assert_eq!(c, 200);

    // 同一主人 Alice 的另一台机器 B（用于上传跨机附件）
    let (c, mb_resp) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        "/v1/harness/machines",
        Some(json!({ "name": "MachineB" })),
    )
    .await;
    assert_eq!(c, 201, "{mb_resp}");
    let machine_b_token = mb_resp["token"].as_str().unwrap().to_string();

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
    let _host = fx.start_host();
    fx.wait_host_ready().await;
    let _sidecar = fx.start_sidecar();
    fx.wait_sidecar_state(true, true).await;
    fx.fake_api.set_metadata(
        "conv-t11a2",
        json!({
            "conversationId": "conv-t11a2",
            "rootConversationId": "conv-t11a2",
            "projectId": "ag-proj-chat",
            "workspacePaths": [&repo_str]
        }),
    );
    let _ = chat_server::personal_agent::query_host_capabilities(&fx.st, alice_uid, fx.host_id)
        .await
        .unwrap();

    async fn upload_machine_file(
        base: &str,
        token: &str,
        name: &str,
        mime: &str,
        body: &[u8],
    ) -> Uuid {
        let form = reqwest::multipart::Form::new().part(
            "file",
            reqwest::multipart::Part::bytes(body.to_vec())
                .file_name(name.to_string())
                .mime_str(mime)
                .unwrap(),
        );
        let resp = http()
            .post(format!("{base}/v1/harness/client/files"))
            .header("authorization", authz(token))
            .multipart(form)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let v: Value = resp.json().await.unwrap();
        Uuid::parse_str(v["id"].as_str().unwrap()).unwrap()
    }

    let att_b = upload_machine_file(
        &fx.base,
        &machine_b_token,
        "b-secret.png",
        "image/png",
        b"machine-b",
    )
    .await;
    let att_a1 = upload_machine_file(
        &fx.base,
        &fx.machine_token,
        "shot.png",
        "image/png",
        b"a-image",
    )
    .await;
    let att_a2 = upload_machine_file(
        &fx.base,
        &fx.machine_token,
        "report.txt",
        "text/plain",
        b"a-doc",
    )
    .await;
    let att_a3 = upload_machine_file(
        &fx.base,
        &fx.machine_token,
        "notice.txt",
        "text/plain",
        b"a-notice",
    )
    .await;
    let dm_uuid = Uuid::parse_str(&fx.alice_dm).unwrap();

    // 1a. 首次新建任务引用 B 机附件 -> 400 回滚：0 任务、0 输入、B 机附件完好。
    let (c, err1) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "越权跨机附件", "content": "should fail",
            "harness": "Antigravity", "kind": "done",
            "attachment_id": att_b,
            "native": {
                "root_conversation_id": "conv-t11a2",
                "conversation_id": "conv-t11a2",
                "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str],
                "turn_id": "t-bad-1",
                "event_id": "ev-bad-1"
            }
        }))
        .await;
    assert_eq!(c, 400, "{err1}");
    let task_cnt: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_tasks WHERE owner_id = $1")
        .bind(alice_uid)
        .fetch_one(&fx.st.pool)
        .await
        .unwrap();
    assert_eq!(
        task_cnt, 0,
        "invalid attachment must roll back task creation"
    );
    assert!(fx.try_claim_once().await.is_none());
    let b_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM harness_attachments WHERE id = $1)")
            .bind(att_b)
            .fetch_one(&fx.st.pool)
            .await
            .unwrap();
    assert!(b_exists, "Machine B attachment must stay untouched");

    // 1b. 来源提示引用 B 机附件 -> 400 回滚：DM 消息数不变、B 机附件完好。
    let dm_cnt_0: i64 =
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE conversation_id = $1")
            .bind(dm_uuid)
            .fetch_one(&fx.st.pool)
            .await
            .unwrap();
    let (c, err_src) = fx
        .post_hook(json!({
            "project": "Tool", "title": "旧来源", "content": "hello",
            "harness": "CustomCLI", "kind": "done",
            "attachment_id": att_b,
            "native": { "event_id": "ev-src-bad" }
        }))
        .await;
    assert_eq!(c, 400, "{err_src}");
    let dm_cnt_after_bad: i64 =
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE conversation_id = $1")
            .bind(dm_uuid)
            .fetch_one(&fx.st.pool)
            .await
            .unwrap();
    assert_eq!(dm_cnt_after_bad, dm_cnt_0);

    // 2. 合法短 Hook（不带 native.full_text，首尾各两个空格 + CRLF）+ 本机附件 att_a1：
    //    保留完整原文、保留原附件 UUID、网络重试幂等、同回合第二 event_id 补 att_a2 合并双文件且只触发 1 次主回报。
    let raw_short = "  第一行\r\n第二行  ";
    let (c, h1) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "短原文保留", "content": raw_short,
            "harness": "Antigravity", "kind": "done",
            "attachment_id": att_a1,
            "native": {
                "root_conversation_id": "conv-t11a2",
                "conversation_id": "conv-t11a2",
                "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str],
                "turn_id": "turn-raw-1",
                "event_id": "ev-raw-1"
            }
        }))
        .await;
    assert_eq!(c, 200, "{h1}");
    assert_eq!(h1["created_task"], true);
    assert_eq!(h1["duplicate"], false);
    let task_id = Uuid::parse_str(h1["task_id"].as_str().unwrap()).unwrap();

    let (stored_content, stored_summary): (String, String) =
        sqlx::query_as("SELECT content, summary FROM agent_events WHERE task_id = $1")
            .bind(task_id)
            .fetch_one(&fx.st.pool)
            .await
            .unwrap();
    assert_eq!(
        stored_content, raw_short,
        "leading/trailing spaces and CRLF must be preserved"
    );
    assert!(stored_summary.contains("第一行"));
    assert!(!stored_summary.starts_with(' '));
    let a1_in_chat: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM attachments WHERE id = $1 AND conv_id = $2 AND recalled_at IS NULL)",
    )
    .bind(att_a1)
    .bind(dm_uuid)
    .fetch_one(&fx.st.pool)
    .await
    .unwrap();
    assert!(a1_in_chat, "transferred attachment must keep original UUID");

    // 同一 event_id + 同一已转入 att_a1 网络重试 -> 200 幂等成功，附件不被删除。
    let (c, h1_retry) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "短原文保留", "content": raw_short,
            "harness": "Antigravity", "kind": "done",
            "attachment_id": att_a1,
            "native": {
                "root_conversation_id": "conv-t11a2",
                "conversation_id": "conv-t11a2",
                "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str],
                "turn_id": "turn-raw-1",
                "event_id": "ev-raw-1"
            }
        }))
        .await;
    assert_eq!(c, 200, "{h1_retry}");
    assert_eq!(h1_retry["duplicate"], true);
    assert_eq!(h1_retry["event_id"], h1["event_id"]);

    // 同一 event_id 混入 B 机 att_b -> 400；混入 A 机另一未引用 att_a2 -> 409，两者都不被误删。
    let (c, _) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "短原文保留", "content": raw_short,
            "harness": "Antigravity", "kind": "done",
            "attachment_id": att_b,
            "native": {
                "root_conversation_id": "conv-t11a2", "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str], "turn_id": "turn-raw-1", "event_id": "ev-raw-1"
            }
        }))
        .await;
    assert_eq!(c, 400);
    let (c, _) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "短原文保留", "content": raw_short,
            "harness": "Antigravity", "kind": "done",
            "attachment_id": att_a2,
            "native": {
                "root_conversation_id": "conv-t11a2", "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str], "turn_id": "turn-raw-1", "event_id": "ev-raw-1"
            }
        }))
        .await;
    assert_eq!(c, 409);

    // 第二个 event_id + 同一 native_turn_id 补本机有效产物 att_a2 -> 200 合并，保留双文件，只触发 1 次主回报。
    let (c, h2) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "补文档产物", "content": raw_short,
            "harness": "Antigravity", "kind": "done",
            "attachment_id": att_a2,
            "native": {
                "root_conversation_id": "conv-t11a2", "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str], "turn_id": "turn-raw-1", "event_id": "ev-raw-2"
            }
        }))
        .await;
    assert_eq!(c, 200, "{h2}");
    assert_eq!(h2["duplicate"], true);
    assert_eq!(h2["event_id"], h1["event_id"]);

    // 重试 ev-raw-2 + att_a2 -> 200 幂等；ev-raw-3 同回合混入 B 机 att_b -> 400 回滚。
    let (c, h2_retry) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "补文档产物", "content": raw_short,
            "harness": "Antigravity", "kind": "done",
            "attachment_id": att_a2,
            "native": {
                "root_conversation_id": "conv-t11a2", "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str], "turn_id": "turn-raw-1", "event_id": "ev-raw-2"
            }
        }))
        .await;
    assert_eq!(c, 200, "{h2_retry}");
    assert_eq!(h2_retry["duplicate"], true);
    let (c, _) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "越权合并", "content": raw_short,
            "harness": "Antigravity", "kind": "done",
            "attachment_id": att_b,
            "native": {
                "root_conversation_id": "conv-t11a2", "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str], "turn_id": "turn-raw-1", "event_id": "ev-raw-3"
            }
        }))
        .await;
    assert_eq!(c, 400);

    let tv = fx.get_task(task_id).await;
    assert_eq!(tv["events"].as_array().unwrap().len(), 1);
    let arts = tv["events"][0]["artifacts"].as_array().unwrap();
    assert_eq!(arts.len(), 2, "{arts:?}");
    let art_ids: Vec<&str> = arts
        .iter()
        .filter_map(|a| a["attachment_id"].as_str())
        .collect();
    assert!(art_ids.contains(&att_a1.to_string().as_str()));
    assert!(art_ids.contains(&att_a2.to_string().as_str()));
    let chat_att_cnt: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM attachments WHERE id = ANY($1) AND conv_id = $2 AND recalled_at IS NULL",
    )
    .bind(vec![att_a1, att_a2])
    .bind(dm_uuid)
    .fetch_one(&fx.st.pool)
    .await
    .unwrap();
    assert_eq!(chat_att_cnt, 2);

    // 仅触发 1 次主模型 device_event 输入与汇报。
    let j1 = fx.claim_next().await;
    let f1 = fx.finish_turn(&j1, "收到图文两个产物").await;
    let msg_t1 = f1["reply_message_id"].as_str().unwrap().to_string();
    assert!(fx.try_claim_once().await.is_none());

    // 新回合（不同 turn_id）复用已绑定 att_a1 -> 409 回滚；引用 B 机 att_b -> 400 回滚。
    for (aid, want_status, eid) in [(att_a1, 409, "ev-reuse-1"), (att_b, 400, "ev-cross-2")] {
        let (c, resp) = fx
            .post_hook(json!({
                "project": "ChatRepo", "title": "新回合坏附件", "content": "nope",
                "harness": "Antigravity", "kind": "done",
                "attachment_id": aid,
                "native": {
                    "root_conversation_id": "conv-t11a2", "project_id": "ag-proj-chat",
                    "workspace_paths": [&repo_str], "turn_id": "turn-raw-2", "event_id": eid
                }
            }))
            .await;
        assert_eq!(c, want_status, "{resp}");
    }
    assert_eq!(
        fx.get_task(task_id).await["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(fx.try_claim_once().await.is_none());

    // 受管 append 在途期间收到带 B 机 att_b 的回报 -> 400 回滚，不改在途 op 状态。
    let mut ws = open_ws(&fx.base, &fx.alice).await;
    let _ = send_dm_frame(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": format!("cm-t11a2-ap-{}", uniq()), "content": "继续检查", "reply_to_id": &msg_t1 }),
    )
    .await;
    let j_ap = fx.claim_next().await;
    let op_id = Uuid::new_v4();
    let (c, ap) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(j_ap["lease"]["token"].as_str().unwrap()),
        Method::POST,
        &format!(
            "/internal/agent/inputs/{}/tasks/operate",
            j_ap["lease"]["input_id"].as_str().unwrap()
        ),
        Some(json!({ "kind": "append", "task_id": task_id, "op_id": op_id, "instruction": "继续检查" })),
    )
    .await;
    assert_eq!(c, 200, "{ap}");
    let _ = fx.finish_turn(&j_ap, "已派发继续检查").await;
    fx.wait_op_status(task_id, op_id, "running").await;
    let (c, err_mgd) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "受管坏附件", "content": "bad",
            "harness": "Antigravity", "kind": "done",
            "attachment_id": att_b,
            "native": {
                "root_conversation_id": "conv-t11a2", "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str], "turn_id": "turn-mgd-1", "event_id": "ev-mgd-bad",
                "managed_task_id": task_id, "managed_op_id": op_id
            }
        }))
        .await;
    assert_eq!(c, 400, "{err_mgd}");
    let op_status_after: String =
        sqlx::query_scalar("SELECT status FROM agent_operations WHERE id = $1")
            .bind(op_id)
            .fetch_one(&fx.st.pool)
            .await
            .unwrap();
    assert_eq!(op_status_after, "running");
    assert!(fx.try_claim_once().await.is_none());
    // 正常完成受管 op 以供后续测试。
    let (c, _) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "受管完成", "content": "done",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-t11a2", "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str], "turn_id": "turn-mgd-1", "event_id": "ev-mgd-ok",
                "managed_task_id": task_id, "managed_op_id": op_id
            }
        }))
        .await;
    assert_eq!(c, 200);
    let j_mgd = fx.claim_next().await;
    let _ = fx.finish_turn(&j_mgd, "受管完成").await;

    // 1c. 来源提示正常附件 att_a3 -> 200 保留 UUID + 同一 event_id 重试幂等 + 另一 event_id 复用报 409。
    let (c, src1) = fx
        .post_hook(json!({
            "project": "Tool", "title": "来源附件", "content": raw_short,
            "harness": "CustomCLI", "kind": "done",
            "attachment_id": att_a3,
            "native": { "event_id": "ev-src-a3" }
        }))
        .await;
    assert_eq!(c, 200, "{src1}");
    assert_eq!(src1["duplicate"], false);
    let src_msg_id = Uuid::parse_str(src1["message_id"].as_str().unwrap()).unwrap();
    let src_att: Option<Uuid> =
        sqlx::query_scalar("SELECT attachment_id FROM messages WHERE id = $1")
            .bind(src_msg_id)
            .fetch_one(&fx.st.pool)
            .await
            .unwrap();
    assert_eq!(src_att, Some(att_a3));
    let (c, src1_retry) = fx
        .post_hook(json!({
            "project": "Tool", "title": "来源附件", "content": raw_short,
            "harness": "CustomCLI", "kind": "done",
            "attachment_id": att_a3,
            "native": { "event_id": "ev-src-a3" }
        }))
        .await;
    assert_eq!(c, 200, "{src1_retry}");
    assert_eq!(src1_retry["duplicate"], true);
    let (c, _) = fx
        .post_hook(json!({
            "project": "Tool", "title": "复用失败", "content": "reuse",
            "harness": "CustomCLI", "kind": "done",
            "attachment_id": att_a3,
            "native": { "event_id": "ev-src-a3-reuse" }
        }))
        .await;
    assert_eq!(c, 409);

    // 确认 B 机附件全程完好无损。
    let b_still_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM harness_attachments WHERE id = $1)")
            .bind(att_b)
            .fetch_one(&fx.st.pool)
            .await
            .unwrap();
    assert!(
        b_still_exists,
        "Machine B attachment must never be deleted by Machine A replays"
    );

    // 3. 审批离开补提醒无自设 24h 时限（超过 48h 仍待处理照常补提醒），但遵守原生显式 expires_at。
    let hits_before = ntfy.wait_hits(100, 150).await.len();

    let (c, _) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::PUT,
        "/v1/harness/presence",
        Some(json!({ "token_id": fx.machine_id })),
    )
    .await;
    assert_eq!(c, 200);
    let (c, h_old_apr) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "48h 前待审批", "content": "允许继续？",
            "harness": "Antigravity", "kind": "approval",
            "native": {
                "root_conversation_id": "conv-t11a2", "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str], "approval_id": "apr-48h-still-pending",
                "presented_on_native": true, "event_id": "ev-apr-48h"
            }
        }))
        .await;
    assert_eq!(c, 200, "{h_old_apr}");
    let old_apr_ev_id = Uuid::parse_str(h_old_apr["event_id"].as_str().unwrap()).unwrap();
    let j_old = fx.claim_next().await;
    let f_old = fx.finish_turn(&j_old, "48小时前待审批，现仍有效").await;
    let old_msg_id = f_old["reply_message_id"].as_str().unwrap().to_string();

    // 把 occurred_at / created_at 拨回 48 小时前，验证没有人为 24h 过期限制。
    sqlx::query(
        "UPDATE agent_events
            SET occurred_at = now() - interval '48 hours',
                created_at = now() - interval '48 hours'
          WHERE id = $1",
    )
    .bind(old_apr_ev_id)
    .execute(&fx.st.pool)
    .await
    .unwrap();

    let (c, away_res) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        "/v1/harness/presence/away",
        Some(json!({ "token_id": fx.machine_id })),
    )
    .await;
    assert_eq!(c, 200, "{away_res}");
    assert_eq!(away_res["cleared"], true);

    let deadline = std::time::Instant::now() + Dur::from_secs(5);
    let rem = loop {
        let rem_t = deadline.saturating_duration_since(std::time::Instant::now());
        let item = tokio::time::timeout(rem_t, ws.next())
            .await
            .expect("expected personal_agent_reminder for >48h pending approval")
            .unwrap()
            .unwrap();
        if let WsMsg::Text(t) = item {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["type"] == "personal_agent_reminder" {
                break v;
            }
        }
    };
    assert_eq!(rem["message_id"], old_msg_id);
    assert_eq!(rem["event_id"], old_apr_ev_id.to_string());
    assert_eq!(
        ntfy.wait_hits(hits_before + 1, 2000).await.len(),
        hits_before + 1,
        "pending approval older than 24h must still remind on away"
    );

    // 若原生显式提供了已过期的 payload.expires_at，离开后不得补提醒。
    let _ = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::PUT,
        "/v1/harness/presence",
        Some(json!({ "token_id": fx.machine_id })),
    )
    .await;
    let (c, h_exp_apr) = fx
        .post_hook(json!({
            "project": "ChatRepo", "title": "显式过期审批", "content": "允许？",
            "harness": "Antigravity", "kind": "approval",
            "native": {
                "root_conversation_id": "conv-t11a2", "project_id": "ag-proj-chat",
                "workspace_paths": [&repo_str], "approval_id": "apr-explicit-exp",
                "presented_on_native": true, "event_id": "ev-apr-exp"
            }
        }))
        .await;
    assert_eq!(c, 200, "{h_exp_apr}");
    let exp_apr_ev_id = Uuid::parse_str(h_exp_apr["event_id"].as_str().unwrap()).unwrap();
    let j_exp = fx.claim_next().await;
    let _ = fx.finish_turn(&j_exp, "带显式 expires_at 的审批").await;
    sqlx::query(
        "UPDATE agent_events
            SET payload_json = payload_json || jsonb_build_object(
                'expires_at', to_char(now() AT TIME ZONE 'UTC' - interval '1 minute', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')
            )
          WHERE id = $1",
    )
    .bind(exp_apr_ev_id)
    .execute(&fx.st.pool)
    .await
    .unwrap();
    let _ = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        "/v1/harness/presence/away",
        Some(json!({ "token_id": fx.machine_id })),
    )
    .await;
    tokio::time::sleep(Dur::from_millis(200)).await;
    assert_eq!(
        ntfy.wait_hits(hits_before + 2, 200).await.len(),
        hits_before + 1,
        "approval with explicit expired expires_at must not remind"
    );
}

/// Antigravity 真实 Sidecar 实发指令（含 [Chat Attachments]）留痕、短 Hook 原文逐字保留、
/// 同回合先图后文档（含摘要已送达后的迟到第 2 产物）静默分条送达、零二次唤醒、重试幂等、
/// 防止 sweep_unattached_attachments 误清与跨用户附件隔离。
#[tokio::test]
async fn personal_agent_antigravity_delivered_instruction_short_hook_and_late_artifacts() {
    // 最小有效 1x1 PNG，验证真实原图尺寸解析与标准附件留存。
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    let fx = AntigravityE2EFixture::new("t11b_ag").await;
    let bob = register(&fx.base, &format!("ag_bob_{}", uniq())).await;
    let repo_str = fx.repo_dir.to_string_lossy().to_string();
    fx.fake_api.set_metadata(
        "conv-ag-t11b",
        json!({
            "conversationId": "conv-ag-t11b",
            "projectId": "ag-proj-t11b",
            "workspacePaths": [&repo_str]
        }),
    );
    fx.configure_host(&[
        "--pa-account",
        &fx.alice.id,
        "--pa-allow-root",
        &repo_str,
        "--pa-harness",
        "antigravity=on",
        "--pa-project",
        &json!({
            "id": "proj-ag-t11b",
            "name": "ChatAG",
            "directories": [&repo_str],
            "native_harness": "antigravity",
            "native_project_id": "ag-proj-t11b",
            "preferred_harness": "antigravity",
            "source": "manual"
        })
        .to_string(),
        "--install-antigravity-sidecar",
    ])
    .await;

    let mut host = fx.start_host();
    fx.wait_host_ready().await;
    let mut sidecar = fx.start_sidecar();
    fx.wait_sidecar_state(true, true).await;

    // 1. 先通过受控 Hook 建立 Antigravity 桌面根会话绑定，同时验证短 Hook 原文逐字保留。
    let short_verbatim = "  短 Hook 原文\r\n第二行  ";
    let (c, h_init) = fx
        .post_hook(json!({
            "project": "ChatAG",
            "title": "初始化桌面会话",
            "content": short_verbatim,
            "harness": "Antigravity",
            "kind": "done",
            "native": {
                "root_conversation_id": "conv-ag-t11b",
                "conversation_id": "conv-ag-t11b",
                "project_id": "ag-proj-t11b",
                "workspace_paths": [&repo_str],
                "turn_id": "ag-init-t1",
                "event_id": "ag-init-e1",
                "full_text": short_verbatim
            }
        }))
        .await;
    assert_eq!(c, 200, "{h_init}");
    let task_id = Uuid::parse_str(h_init["task_id"].as_str().unwrap()).unwrap();
    let j_init = fx.claim_next().await;
    let f_init = fx.finish_turn(&j_init, "已收到初始化回报").await;
    let init_reply_id = f_init["reply_message_id"].as_str().unwrap().to_string();

    let (c, d_init) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::GET,
        &format!("/v1/personal-agent/messages/{init_reply_id}/detail"),
        None,
    )
    .await;
    assert_eq!(c, 200, "{d_init}");
    assert_eq!(d_init["event"]["content"].as_str().unwrap(), short_verbatim);
    assert_eq!(d_init["target"]["native_session_id"], "conv-ag-t11b");

    // 2. 向 Antigravity 续发带原图的原样指令：验证 Sidecar 的 res.delivered_instruction（含 [Chat Attachments]）
    //    完整留痕并仅在主人详情中可见，普通消息不泄漏宿主机本地路径。
    let form_up = reqwest::multipart::Form::new()
        .text("conversation_id", fx.alice_dm.clone())
        .part(
            "file",
            reqwest::multipart::Part::bytes(TINY_PNG.to_vec())
                .file_name("ui.png")
                .mime_str("image/png")
                .unwrap(),
        );
    let up_img: Value = http()
        .post(format!("{}/v1/files", fx.base))
        .header("authorization", authz(&fx.alice.access))
        .multipart(form_up)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ui_att_id = up_img["id"].as_str().unwrap().to_string();

    let mut ws = open_ws(&fx.base, &fx.alice).await;
    let src_m = ws_send(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": uniq(), "content": "请对照截图修改", "attachment_id": &ui_att_id }),
    )
    .await;
    let src_m_id = src_m["id"].as_str().unwrap().to_string();
    let j_app = fx.claim_next().await;
    let in_app = j_app["lease"]["input_id"].as_str().unwrap();
    let tok_app = j_app["lease"]["token"].as_str().unwrap();
    let op_app = Uuid::new_v4();
    let ag_instr = "  请按原图调整布局\r\n保留尾部空格  ";
    let (c, reg_app) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok_app),
        Method::POST,
        &format!("/internal/agent/inputs/{in_app}/tasks/operate"),
        Some(json!({
            "kind": "append",
            "task_id": task_id,
            "op_id": op_app,
            "source_message_id": &src_m_id,
            "instruction": ag_instr,
            "attachment_ids": [&ui_att_id],
            "verbatim": true
        })),
    )
    .await;
    assert_eq!(c, 200, "{reg_app}");
    let f_app = fx.finish_turn(&j_app, "已排入 Antigravity 执行").await;
    let app_reply_id = f_app["reply_message_id"].as_str().unwrap().to_string();

    // 等待 Sidecar 投递完成并回传 dispatched 事件（带 delivered_instruction）。
    let mut got_delivered = None;
    for _ in 0..200 {
        let (c, d) = api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::GET,
            &format!("/v1/personal-agent/messages/{app_reply_id}/detail"),
            None,
        )
        .await;
        if c == 200 {
            if let Some(di) = d["operation"]["delivered_instruction"].as_str() {
                got_delivered = Some((di.to_string(), d));
                break;
            }
        }
        tokio::time::sleep(Dur::from_millis(50)).await;
    }
    let (delivered_str, d_app) =
        got_delivered.expect("Antigravity dispatched event must record delivered_instruction");
    assert!(delivered_str.starts_with(ag_instr));
    assert!(delivered_str.contains("\n\n[Chat Attachments]\n- ui.png (image/png): "));
    assert_eq!(
        d_app["operation"]["delivered_attachments"][0]["delivery"],
        "prompt_attachment_block"
    );
    // 核对 fake agentapi 实收参数与 detail 中 delivered_instruction 逐字一致。
    let calls = fx.fake_api.send_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].last().unwrap(), &delivered_str);

    // 3. 同一原生回合先图后文档（含第 2 产物在摘要已送达后以不同 event_id 迟到补上）：
    let upload_hook_file = |name: &'static str, mime: &'static str, bytes: Vec<u8>| {
        let base = fx.base.clone();
        let tok = fx.machine_token.clone();
        async move {
            let form = reqwest::multipart::Form::new().part(
                "file",
                reqwest::multipart::Part::bytes(bytes)
                    .file_name(name)
                    .mime_str(mime)
                    .unwrap(),
            );
            let r: Value = http()
                .post(format!("{base}/v1/harness/client/files"))
                .header("authorization", authz(&tok))
                .multipart(form)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            r["id"].as_str().unwrap().to_string()
        }
    };

    let shot1_id = upload_hook_file("result_shot.png", "image/png", TINY_PNG.to_vec()).await;
    let pdf_bytes = b"%PDF-1.4\nfinal report payload\n".to_vec();
    let doc2_id = upload_hook_file("report.pdf", "application/pdf", pdf_bytes.clone()).await;

    // Hook #1（截图）到达，入队 device_event。
    let (c, hk1) = fx
        .post_hook(json!({
            "project": "ChatAG",
            "title": "本轮修改完成",
            "content": "截图与报告已生成",
            "harness": "Antigravity",
            "kind": "done",
            "attachment_id": &shot1_id,
            "native": {
                "root_conversation_id": "conv-ag-t11b",
                "conversation_id": "conv-ag-t11b",
                "project_id": "ag-proj-t11b",
                "workspace_paths": [&repo_str],
                "turn_id": "late-t1",
                "event_id": "ev-late-1"
            }
        }))
        .await;
    assert_eq!(c, 200, "{hk1}");

    // 在摘要未发前运行 sweep_unattached_attachments(0s)：不得误清挂起产物！
    let swept = chat_server::domain::sweep_unattached_attachments(
        &fx.st.pool,
        &fx.st.cfg.files_dir,
        Dur::ZERO,
    )
    .await
    .unwrap();
    assert_eq!(
        swept, 0,
        "pending agent_artifacts must be protected from unattached sweep"
    );

    // Go agentd 领出 device_event，且在 finish 前即可通过内部附件接口读取原图。
    let j_done = fx.claim_next().await;
    let done_in = j_done["lease"]["input_id"].as_str().unwrap();
    let done_tok = j_done["lease"]["token"].as_str().unwrap();
    let dl_internal = http()
        .get(format!(
            "{}/internal/agent/inputs/{done_in}/attachments/{shot1_id}",
            fx.internal
        ))
        .header("authorization", authz(TEST_SERVICE_TOKEN))
        .header(chat_server::personal_agent::LEASE_TOKEN_HEADER, done_tok)
        .send()
        .await
        .unwrap();
    assert_eq!(dl_internal.status().as_u16(), 200);
    assert_eq!(dl_internal.bytes().await.unwrap().as_ref(), TINY_PNG);

    // finish_turn 写出摘要后，第 1 份产物截图自动紧随其后静默发成标准图片消息。
    let f_done = fx.finish_turn(&j_done, "本轮已完成，附结果截图").await;
    let summary_msg_id = f_done["reply_message_id"].as_str().unwrap().to_string();

    // Hook #2（PDF 报告）在摘要已送达后以不同 event_id 迟到补上（同 turn_id）：
    // 自动静默发成标准文件消息，不二次唤醒主模型；重试不重复发送。
    let hk2_body = json!({
        "project": "ChatAG",
        "title": "本轮修改完成",
        "content": "截图与报告已生成",
        "harness": "Antigravity",
        "kind": "done",
        "attachment_id": &doc2_id,
        "native": {
            "root_conversation_id": "conv-ag-t11b",
            "conversation_id": "conv-ag-t11b",
            "project_id": "ag-proj-t11b",
            "workspace_paths": [&repo_str],
            "turn_id": "late-t1",
            "event_id": "ev-late-2"
        }
    });
    let (c, hk2) = fx.post_hook(hk2_body.clone()).await;
    assert_eq!(c, 200, "{hk2}");
    assert_eq!(hk2["duplicate"], true);
    // 重试 Hook #2：幂等，不重复发消息。
    let (c, hk2_retry) = fx.post_hook(hk2_body).await;
    assert_eq!(c, 200, "{hk2_retry}");
    assert_eq!(hk2_retry["duplicate"], true);

    // 确认没有二次唤醒主模型（队列为空）。
    assert!(
        fx.try_claim_once().await.is_none(),
        "late artifact must not trigger a second model wakeup"
    );

    // 检查私聊消息：摘要 + 截图消息(image, silent) + 报告消息(file, silent)，各自仅 1 条。
    let (c, dm_hist) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::GET,
        &format!("/v1/conversations/{}/messages?limit=30", fx.alice_dm),
        None,
    )
    .await;
    assert_eq!(c, 200);
    let msgs = dm_hist["messages"].as_array().unwrap();
    let shot_msgs: Vec<&Value> = msgs
        .iter()
        .filter(|m| m["attachment"]["id"].as_str() == Some(shot1_id.as_str()))
        .collect();
    let doc_msgs: Vec<&Value> = msgs
        .iter()
        .filter(|m| m["attachment"]["id"].as_str() == Some(doc2_id.as_str()))
        .collect();
    assert_eq!(shot_msgs.len(), 1, "shot1 must be delivered exactly once");
    assert_eq!(
        doc_msgs.len(),
        1,
        "late doc2 must be delivered exactly once"
    );
    assert_eq!(shot_msgs[0]["kind"], "image");
    assert_eq!(shot_msgs[0]["notify_silent"], true);
    assert_eq!(shot_msgs[0]["reply_to_id"], summary_msg_id);
    assert_eq!(shot_msgs[0]["attachment"]["width"], 1);
    assert_eq!(shot_msgs[0]["attachment"]["height"], 1);
    assert_eq!(doc_msgs[0]["kind"], "file");
    assert_eq!(doc_msgs[0]["notify_silent"], true);
    assert_eq!(doc_msgs[0]["reply_to_id"], summary_msg_id);

    // 摘要消息和任意产物消息展开详情都能看到双产物，并可按产物消息反查原任务。
    let doc_msg_id = doc_msgs[0]["id"].as_str().unwrap();
    let (c, d_doc) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::GET,
        &format!("/v1/personal-agent/messages/{doc_msg_id}/detail"),
        None,
    )
    .await;
    assert_eq!(c, 200, "{d_doc}");
    assert_eq!(d_doc["link_source"], "artifact_message");
    assert_eq!(d_doc["task_id"], task_id.to_string());
    assert_eq!(d_doc["artifacts"].as_array().unwrap().len(), 2);

    let (c, by_art_msg) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::GET,
        &format!("/v1/personal-agent/tasks?message_id={doc_msg_id}"),
        None,
    )
    .await;
    assert_eq!(c, 200);
    assert_eq!(by_art_msg[0]["id"], task_id.to_string());

    // 主人可下载两份标准原件，跨用户 Bob 404，sweep_unattached_attachments 不会误删。
    let dl_alice_shot = http()
        .get(format!("{}/v1/files/{shot1_id}", fx.base))
        .header("authorization", authz(&fx.alice.access))
        .send()
        .await
        .unwrap();
    assert_eq!(dl_alice_shot.status().as_u16(), 200);
    assert_eq!(dl_alice_shot.bytes().await.unwrap().as_ref(), TINY_PNG);

    let dl_alice_doc = http()
        .get(format!("{}/v1/files/{doc2_id}", fx.base))
        .header("authorization", authz(&fx.alice.access))
        .send()
        .await
        .unwrap();
    assert_eq!(dl_alice_doc.status().as_u16(), 200);
    assert_eq!(
        dl_alice_doc.bytes().await.unwrap().as_ref(),
        pdf_bytes.as_slice()
    );

    let dl_bob = http()
        .get(format!("{}/v1/files/{doc2_id}", fx.base))
        .header("authorization", authz(&bob.access))
        .send()
        .await
        .unwrap();
    assert_eq!(dl_bob.status().as_u16(), 404);

    assert_eq!(
        chat_server::domain::sweep_unattached_attachments(
            &fx.st.pool,
            &fx.st.cfg.files_dir,
            Dur::ZERO,
        )
        .await
        .unwrap(),
        0
    );

    sidecar.stop();
    host.stop();
}

/// Batch 05 H-05:
/// 三类撤权/停用场景（1: 单 Harness 禁用；2: 个人 Agent 全量停用；3: 宿主授权撤回 & 宿主删除解绑）
/// 均能且仅能收口一次在途已接单操作（settled_after_revoke = true，空 content/artifacts），
/// 携带 attachment_id 重放返回 duplicate = true（绝不 409），且绝不向 agent_inputs 或旧 harness_messages 泄漏任何内容。
#[tokio::test]
async fn personal_agent_h05_three_scenario_revocation_settlement_and_duplicate_replay() {
    let fx = AntigravityE2EFixture::new("h05").await;
    let repo_str = fx.repo_dir.to_string_lossy().to_string();
    let alice_uid = Uuid::parse_str(&fx.alice.id).unwrap();

    let proj_json = json!({
        "id": "proj-h05",
        "name": "ChatH05",
        "directories": [&repo_str],
        "native_harness": "antigravity",
        "native_project_id": "ag-proj-h05",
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

    let mut host = fx.start_host();
    fx.wait_host_ready().await;
    let mut sidecar = fx.start_sidecar();
    fx.wait_sidecar_state(true, true).await;

    for conv in ["conv-h05-s1", "conv-h05-s2", "conv-h05-s3b"] {
        fx.fake_api.set_metadata(
            conv,
            json!({
                "conversationId": conv,
                "rootConversationId": conv,
                "projectId": "ag-proj-h05",
                "workspacePaths": [&repo_str]
            }),
        );
    }

    async fn upload_machine_file(base: &str, token: &str, name: &str, bytes: &[u8]) -> Uuid {
        let form = reqwest::multipart::Form::new().part(
            "file",
            reqwest::multipart::Part::bytes(bytes.to_vec())
                .file_name(name.to_string())
                .mime_str("image/png")
                .unwrap(),
        );
        let resp = http()
            .post(format!("{base}/v1/harness/client/files"))
            .header("authorization", authz(token))
            .multipart(form)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let v: Value = resp.json().await.unwrap();
        Uuid::parse_str(v["id"].as_str().unwrap()).unwrap()
    }

    let mut ws = open_ws(&fx.base, &fx.alice).await;

    // ------------------------------------------------------------------
    // 场景 1：单 Harness 禁用 (antigravity=off)
    // ------------------------------------------------------------------
    let (c, init1) = fx
        .post_hook(json!({
            "project": "ChatH05", "title": "H05-S1", "content": "init s1",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-h05-s1",
                "conversation_id": "conv-h05-s1",
                "project_id": "ag-proj-h05",
                "workspace_paths": [&repo_str],
                "turn_id": "t-h05-s1-init",
                "event_id": "ev-h05-s1-init"
            }
        }))
        .await;
    assert_eq!(c, 200, "{init1}");
    let task_s1 = Uuid::parse_str(init1["task_id"].as_str().unwrap()).unwrap();
    let j_s1_0 = fx.claim_next().await;
    let f_s1_0 = fx.finish_turn(&j_s1_0, "S1 初始化完成").await;
    let msg_s1_0 = f_s1_0["reply_message_id"].as_str().unwrap().to_string();

    let _ = send_dm_frame(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": format!("cm-s1-{}", uniq()), "content": "S1 在途指令", "reply_to_id": &msg_s1_0 }),
    )
    .await;
    let j_s1_app = fx.claim_next().await;
    let op_s1 = Uuid::new_v4();
    let (c, _) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(j_s1_app["lease"]["token"].as_str().unwrap()),
        Method::POST,
        &format!(
            "/internal/agent/inputs/{}/tasks/operate",
            j_s1_app["lease"]["input_id"].as_str().unwrap()
        ),
        Some(json!({ "kind": "append", "task_id": task_s1, "op_id": op_s1, "instruction": "S1 在途" })),
    )
    .await;
    assert_eq!(c, 200);
    fx.finish_turn(&j_s1_app, "S1 已派发").await;
    fx.wait_op_dispatched(task_s1, op_s1).await;

    sidecar.stop();
    host.stop();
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
    host = fx.start_host();
    fx.wait_host_ready().await;
    let _ = chat_server::personal_agent::query_host_capabilities(&fx.st, alice_uid, fx.host_id)
        .await
        .unwrap();
    while let Some(reconcile_job) = fx.try_claim_once().await {
        fx.finish_turn(&reconcile_job, "重启核对").await;
    }

    let att_s1 = upload_machine_file(&fx.base, &fx.machine_token, "s1.png", b"s1-img").await;
    let s1_hook_body = json!({
        "project": "ChatH05", "title": "S1 停用后收口", "content": "S1_LEAK_GUARD",
        "harness": "Antigravity", "kind": "done",
        "attachment_id": att_s1,
        "native": {
            "root_conversation_id": "conv-h05-s1",
            "conversation_id": "conv-h05-s1",
            "project_id": "ag-proj-h05",
            "workspace_paths": [&repo_str],
            "turn_id": "t-h05-s1-work",
            "event_id": "ev-h05-s1-settle"
        }
    });
    let (c, s1_res) = fx.post_hook(s1_hook_body.clone()).await;
    assert_eq!(c, 200, "{s1_res}");
    assert_eq!(s1_res["routed"], "personal_agent");
    assert_eq!(s1_res["notify_silent"], true);
    assert_eq!(s1_res["reason"], "settled_after_revoke");
    assert_eq!(s1_res["duplicate"], false);
    assert!(fx.try_claim_once().await.is_none());

    // 重放同 event_id 及同 turn_id 仍带 attachment_id：必须 200 duplicate=true，绝不 409、绝不泄入 harness_messages
    let (c, s1_rep1) = fx.post_hook(s1_hook_body).await;
    assert_eq!(c, 200, "{s1_rep1}");
    assert_eq!(s1_rep1["routed"], "personal_agent");
    assert_eq!(s1_rep1["duplicate"], true);

    let (c, s1_rep2) = fx
        .post_hook(json!({
            "project": "ChatH05", "title": "S1 停用后重放2", "content": "S1_LEAK_GUARD_2",
            "harness": "Antigravity", "kind": "done",
            "attachment_id": att_s1,
            "native": {
                "root_conversation_id": "conv-h05-s1",
                "conversation_id": "conv-h05-s1",
                "project_id": "ag-proj-h05",
                "workspace_paths": [&repo_str],
                "turn_id": "t-h05-s1-work",
                "event_id": "ev-h05-s1-settle-dup"
            }
        }))
        .await;
    assert_eq!(c, 200, "{s1_rep2}");
    assert_eq!(s1_rep2["routed"], "personal_agent");
    assert_eq!(s1_rep2["duplicate"], true);

    let t_s1_view = fx.wait_op_status(task_s1, op_s1, "completed").await;
    let s1_settle_evs: Vec<&Value> = t_s1_view["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["payload"]["settled_after_revoke"] == json!(true))
        .collect();
    assert_eq!(s1_settle_evs.len(), 1, "{t_s1_view}");
    assert_eq!(s1_settle_evs[0]["content"], "");
    assert!(s1_settle_evs[0]["artifacts"].as_array().unwrap().is_empty());

    // ------------------------------------------------------------------
    // 场景 2：全量停用 Personal Agent (pa.enabled = false)
    // ------------------------------------------------------------------
    host.stop();
    for _ in 0..100 {
        if !fx.st.acp_hosts.contains_key(&fx.host_id) {
            break;
        }
        tokio::time::sleep(Dur::from_millis(50)).await;
    }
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
    host = fx.start_host();
    fx.wait_host_ready().await;
    sidecar = fx.start_sidecar();
    fx.wait_sidecar_state(true, true).await;
    let _ = chat_server::personal_agent::query_host_capabilities(&fx.st, alice_uid, fx.host_id)
        .await
        .unwrap();

    let (c, init2) = fx
        .post_hook(json!({
            "project": "ChatH05", "title": "H05-S2", "content": "init s2",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-h05-s2",
                "conversation_id": "conv-h05-s2",
                "project_id": "ag-proj-h05",
                "workspace_paths": [&repo_str],
                "turn_id": "t-h05-s2-init",
                "event_id": "ev-h05-s2-init"
            }
        }))
        .await;
    assert_eq!(c, 200, "{init2}");
    let task_s2 = Uuid::parse_str(init2["task_id"].as_str().unwrap()).unwrap();
    let j_s2_0 = fx.claim_next().await;
    let f_s2_0 = fx.finish_turn(&j_s2_0, "S2 初始化完成").await;
    let msg_s2_0 = f_s2_0["reply_message_id"].as_str().unwrap().to_string();

    let _ = send_dm_frame(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": format!("cm-s2-{}", uniq()), "content": "S2 在途指令", "reply_to_id": &msg_s2_0 }),
    )
    .await;
    let j_s2_app = fx.claim_next().await;
    let op_s2 = Uuid::new_v4();
    let (c, _) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(j_s2_app["lease"]["token"].as_str().unwrap()),
        Method::POST,
        &format!(
            "/internal/agent/inputs/{}/tasks/operate",
            j_s2_app["lease"]["input_id"].as_str().unwrap()
        ),
        Some(json!({ "kind": "append", "task_id": task_s2, "op_id": op_s2, "instruction": "S2 在途" })),
    )
    .await;
    assert_eq!(c, 200);
    fx.finish_turn(&j_s2_app, "S2 已派发").await;
    fx.wait_op_dispatched(task_s2, op_s2).await;

    // 停用整个个人 Agent
    let (c, pa_off) = put_pa(&fx.base, &fx.alice.access, json!({ "enabled": false })).await;
    assert_eq!(c, 200, "{pa_off}");

    let att_s2 = upload_machine_file(&fx.base, &fx.machine_token, "s2.png", b"s2-img").await;
    let s2_hook_body = json!({
        "project": "ChatH05", "title": "S2 PA 停用收口", "content": "S2_LEAK_GUARD",
        "harness": "Antigravity", "kind": "done",
        "attachment_id": att_s2,
        "native": {
            "root_conversation_id": "conv-h05-s2",
            "conversation_id": "conv-h05-s2",
            "project_id": "ag-proj-h05",
            "workspace_paths": [&repo_str],
            "turn_id": "t-h05-s2-work",
            "event_id": "ev-h05-s2-settle"
        }
    });
    let (c, s2_res) = fx.post_hook(s2_hook_body.clone()).await;
    assert_eq!(c, 200, "{s2_res}");
    assert_eq!(s2_res["routed"], "personal_agent");
    assert_eq!(s2_res["notify_silent"], true);
    assert_eq!(s2_res["reason"], "settled_after_revoke");
    assert_eq!(s2_res["duplicate"], false);
    assert!(fx.try_claim_once().await.is_none());

    let (c, s2_rep1) = fx.post_hook(s2_hook_body).await;
    assert_eq!(c, 200, "{s2_rep1}");
    assert_eq!(s2_rep1["routed"], "personal_agent");
    assert_eq!(s2_rep1["duplicate"], true);

    let (c, s2_rep2) = fx
        .post_hook(json!({
            "project": "ChatH05", "title": "S2 重放2", "content": "S2_LEAK_GUARD_2",
            "harness": "Antigravity", "kind": "done",
            "attachment_id": att_s2,
            "native": {
                "root_conversation_id": "conv-h05-s2",
                "conversation_id": "conv-h05-s2",
                "project_id": "ag-proj-h05",
                "workspace_paths": [&repo_str],
                "turn_id": "t-h05-s2-work",
                "event_id": "ev-h05-s2-settle-dup"
            }
        }))
        .await;
    assert_eq!(c, 200, "{s2_rep2}");
    assert_eq!(s2_rep2["routed"], "personal_agent");
    assert_eq!(s2_rep2["duplicate"], true);

    let t_s2_view = fx.wait_op_status(task_s2, op_s2, "completed").await;
    let s2_settle_evs: Vec<&Value> = t_s2_view["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["payload"]["settled_after_revoke"] == json!(true))
        .collect();
    assert_eq!(s2_settle_evs.len(), 1, "{t_s2_view}");
    assert_eq!(s2_settle_evs[0]["content"], "");
    assert!(s2_settle_evs[0]["artifacts"].as_array().unwrap().is_empty());

    // 重开 PA 继续场景 3
    let (c, pa_on) = put_pa(&fx.base, &fx.alice.access, json!({ "enabled": true })).await;
    assert_eq!(c, 200, "{pa_on}");

    // ------------------------------------------------------------------
    // 场景 3a：宿主授权被收回 (DELETE /v1/acp/hosts/{host_id}/grants/{bob_id})
    // ------------------------------------------------------------------
    sidecar.stop();
    host.stop();
    for _ in 0..100 {
        if !fx.st.acp_hosts.contains_key(&fx.host_id) {
            break;
        }
        tokio::time::sleep(Dur::from_millis(50)).await;
    }

    let bob = register(&fx.base, &format!("h05_bob_{}", uniq())).await;
    let (_, bob_model) = create_provider_and_model(
        &fx.base,
        &fx.alice.access,
        "OpenAI",
        "openai_chat",
        "http://127.0.0.1:1/v1",
        "sk-h05-bob",
        "gpt-4o",
        "llm",
        64_000,
    )
    .await;
    grant_models(&fx.base, &fx.alice.access, &bob.id, &[&bob_model]).await;
    let (c, _) = put_pa(
        &fx.base,
        &bob.access,
        json!({ "enabled": true, "primary_model_id": &bob_model }),
    )
    .await;
    assert_eq!(c, 200);
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::PUT,
            &format!("/v1/acp/hosts/{}/grants/{}", fx.host_id, bob.id),
            Some(json!({ "role": "operator" })),
        )
        .await
        .0,
        200
    );

    let (c, bm_resp) = api_req(
        &fx.base,
        Some(&bob.access),
        Method::POST,
        "/v1/harness/machines",
        Some(json!({ "name": "BobH05Box" })),
    )
    .await;
    assert_eq!(c, 201, "{bm_resp}");
    let bob_machine_id = Uuid::parse_str(bm_resp["machine"]["id"].as_str().unwrap()).unwrap();
    let bob_machine_tok = bm_resp["token"].as_str().unwrap().to_string();

    let auth_json: Value = serde_json::from_str(
        &std::fs::read_to_string(fx.host_data_dir.join("host-auth.json")).unwrap(),
    )
    .unwrap();
    let host_token = auth_json["host_token"].as_str().unwrap();
    let install_id = std::fs::read_to_string(fx.host_data_dir.join("install-id"))
        .unwrap()
        .trim()
        .to_string();
    assert_eq!(
        api_req(
            &fx.base,
            Some(&bob.access),
            Method::PUT,
            &format!("/v1/personal-agent/hosts/{}/binding", fx.host_id),
            Some(json!({
                "machine_id": bob_machine_id,
                "host_token": host_token,
                "install_id": install_id,
            })),
        )
        .await
        .0,
        200
    );
    let bob_uid = Uuid::parse_str(&bob.id).unwrap();
    sqlx::query(
        "INSERT INTO agent_host_snapshots
             (host_id, user_id, local_tools_enabled, approval_mode, default_harness,
              harnesses_json, projects_json, capabilities_json, updated_at)
         VALUES ($1, $2, false, 'ask', 'antigravity',
                 '[{\"id\":\"antigravity\",\"enabled\":true}]'::jsonb,
                 $3::jsonb, $4::jsonb, now())",
    )
    .bind(fx.host_id)
    .bind(bob_uid)
    .bind(json!([{
        "id": "proj-h05-bob",
        "name": "ChatH05",
        "directories": [&repo_str],
        "native_harness": "antigravity",
        "native_project_id": "ag-proj-h05-bob",
        "preferred_harness": "antigravity",
        "source": "manual"
    }]))
    .bind(json!({ "allowed_roots": [&repo_str] }))
    .execute(&fx.st.pool)
    .await
    .unwrap();

    // 为 Bob 建立受控 task_s3a 与在途 op_s3a（模拟已接单执行中）
    let mut ws_bob = open_ws(&fx.base, &bob).await;
    let bob_dm = put_pa(&fx.base, &bob.access, json!({})).await.1["dm_id"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = send_dm_frame(
        &mut ws_bob,
        &bob_dm,
        json!({ "client_msg_id": format!("cm-bob-{}", uniq()), "content": "Bob 在途任务" }),
    )
    .await;
    let (c, bob_claim) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({ "worker_id": "it-pa-h05", "owner_id": bob.id })),
    )
    .await;
    assert_eq!(c, 200, "{bob_claim}");
    assert_eq!(bob_claim["claimed"], true);
    let bob_job = &bob_claim["job"];
    let task_s3a = Uuid::new_v4();
    let op_s3a = Uuid::new_v4();
    let (c, bob_op_res) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(bob_job["lease"]["token"].as_str().unwrap()),
        Method::POST,
        &format!(
            "/internal/agent/inputs/{}/tasks/operate",
            bob_job["lease"]["input_id"].as_str().unwrap()
        ),
        Some(json!({
            "kind": "create",
            "task_id": task_s3a,
            "op_id": op_s3a,
            "task_kind": "harness",
            "host_id": fx.host_id,
            "executor": "antigravity",
            "work_dir": &repo_str,
            "instruction": "Bob 在途",
        })),
    )
    .await;
    assert_eq!(c, 200, "{bob_op_res}");
    assert_eq!(
        internal_req(
            &fx.internal,
            Some(TEST_SERVICE_TOKEN),
            Some(bob_job["lease"]["token"].as_str().unwrap()),
            Method::POST,
            &format!(
                "/internal/agent/inputs/{}/finish",
                bob_job["lease"]["input_id"].as_str().unwrap()
            ),
            Some(json!({
                "base_history_version": bob_job["lease"]["history_version"],
                "history_append": [],
                "reply": { "content": "Bob 在途任务已建" }
            })),
        )
        .await
        .0,
        200
    );
    sqlx::query(
        "UPDATE agent_tasks SET native_session_id = 'conv-h05-s3a', status = 'running' WHERE id = $1",
    )
    .bind(task_s3a)
    .execute(&fx.st.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE agent_operations
            SET status = 'running', dispatch_state = 'accepted', receipt_status = 'dispatched', receipt_at = now()
          WHERE id = $1",
    )
    .bind(op_s3a)
    .execute(&fx.st.pool)
    .await
    .unwrap();

    // 收回 Bob 的宿主授权
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::DELETE,
            &format!("/v1/acp/hosts/{}/grants/{}", fx.host_id, bob.id),
            None,
        )
        .await
        .0,
        204
    );

    let att_s3a = upload_machine_file(&fx.base, &bob_machine_tok, "s3a.png", b"s3a-img").await;
    let s3a_hook_body = json!({
        "project": "ChatH05", "title": "S3a 撤权收口", "content": "S3A_LEAK_GUARD",
        "harness": "Antigravity", "kind": "done",
        "attachment_id": att_s3a,
        "native": {
            "root_conversation_id": "conv-h05-s3a",
            "conversation_id": "conv-h05-s3a",
            "project_id": "ag-proj-h05-bob",
            "workspace_paths": [&repo_str],
            "turn_id": "t-h05-s3a",
            "event_id": "ev-h05-s3a"
        }
    });
    let (c, s3a_res) = api_req(
        &fx.base,
        Some(&bob_machine_tok),
        Method::POST,
        "/v1/harness/client/notify",
        Some(s3a_hook_body.clone()),
    )
    .await;
    assert_eq!(c, 200, "{s3a_res}");
    assert_eq!(s3a_res["routed"], "personal_agent");
    assert_eq!(s3a_res["notify_silent"], true);
    assert_eq!(s3a_res["reason"], "settled_after_revoke");
    assert_eq!(s3a_res["duplicate"], false);
    let (c, bob_after_s3a) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({ "worker_id": "it-pa-h05", "owner_id": bob.id })),
    )
    .await;
    assert_eq!(c, 200);
    assert_eq!(bob_after_s3a["claimed"], false);

    // Bob 重放带 attachment_id
    let (c, s3a_rep) = api_req(
        &fx.base,
        Some(&bob_machine_tok),
        Method::POST,
        "/v1/harness/client/notify",
        Some(s3a_hook_body),
    )
    .await;
    assert_eq!(c, 200, "{s3a_rep}");
    assert_eq!(s3a_rep["routed"], "personal_agent");
    assert_eq!(s3a_rep["duplicate"], true);

    let (c, bob_task_view) = api_req(
        &fx.base,
        Some(&bob.access),
        Method::GET,
        &format!("/v1/personal-agent/tasks/{task_s3a}"),
        None,
    )
    .await;
    assert_eq!(c, 200, "{bob_task_view}");
    assert_eq!(bob_task_view["operations"][0]["status"], "completed");
    let bob_settle_evs: Vec<&Value> = bob_task_view["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["payload"]["settled_after_revoke"] == json!(true))
        .collect();
    assert_eq!(bob_settle_evs.len(), 1);
    assert_eq!(bob_settle_evs[0]["content"], "");

    // ------------------------------------------------------------------
    // 场景 3b：删除宿主 (DELETE /v1/acp/hosts/{host_id}) 使 harness_tokens.host_id = NULL
    // ------------------------------------------------------------------
    host = fx.start_host();
    fx.wait_host_ready().await;
    sidecar = fx.start_sidecar();
    fx.wait_sidecar_state(true, true).await;

    let (c, init3b) = fx
        .post_hook(json!({
            "project": "ChatH05", "title": "H05-S3b", "content": "init s3b",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-h05-s3b",
                "conversation_id": "conv-h05-s3b",
                "project_id": "ag-proj-h05",
                "workspace_paths": [&repo_str],
                "turn_id": "t-h05-s3b-init",
                "event_id": "ev-h05-s3b-init"
            }
        }))
        .await;
    assert_eq!(c, 200, "{init3b}");
    let task_s3b = Uuid::parse_str(init3b["task_id"].as_str().unwrap()).unwrap();
    let j_s3b_0 = fx.claim_next().await;
    let f_s3b_0 = fx.finish_turn(&j_s3b_0, "S3b 初始化完成").await;
    let msg_s3b_0 = f_s3b_0["reply_message_id"].as_str().unwrap().to_string();

    let _ = send_dm_frame(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": format!("cm-s3b-{}", uniq()), "content": "S3b 在途指令", "reply_to_id": &msg_s3b_0 }),
    )
    .await;
    let j_s3b_app = fx.claim_next().await;
    let op_s3b = Uuid::new_v4();
    let (c, _) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(j_s3b_app["lease"]["token"].as_str().unwrap()),
        Method::POST,
        &format!(
            "/internal/agent/inputs/{}/tasks/operate",
            j_s3b_app["lease"]["input_id"].as_str().unwrap()
        ),
        Some(json!({ "kind": "append", "task_id": task_s3b, "op_id": op_s3b, "instruction": "S3b 在途" })),
    )
    .await;
    assert_eq!(c, 200);
    fx.finish_turn(&j_s3b_app, "S3b 已派发").await;
    fx.wait_op_dispatched(task_s3b, op_s3b).await;

    sidecar.stop();
    host.stop();
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::DELETE,
            &format!("/v1/acp/hosts/{}", fx.host_id),
            None,
        )
        .await
        .0,
        204
    );
    let bound_hid: Option<Uuid> =
        sqlx::query_scalar("SELECT host_id FROM harness_tokens WHERE id = $1")
            .bind(fx.machine_id)
            .fetch_one(&fx.st.pool)
            .await
            .unwrap();
    assert_eq!(bound_hid, None);

    let att_s3b = upload_machine_file(&fx.base, &fx.machine_token, "s3b.png", b"s3b-img").await;
    let s3b_hook_body = json!({
        "project": "ChatH05", "title": "S3b 删宿主收口", "content": "S3B_LEAK_GUARD",
        "harness": "Antigravity", "kind": "done",
        "attachment_id": att_s3b,
        "native": {
            "root_conversation_id": "conv-h05-s3b",
            "conversation_id": "conv-h05-s3b",
            "project_id": "ag-proj-h05",
            "workspace_paths": [&repo_str],
            "turn_id": "t-h05-s3b-work",
            "event_id": "ev-h05-s3b-settle"
        }
    });
    let (c, s3b_res) = fx.post_hook(s3b_hook_body.clone()).await;
    assert_eq!(c, 200, "{s3b_res}");
    assert_eq!(s3b_res["routed"], "personal_agent");
    assert_eq!(s3b_res["notify_silent"], true);
    assert_eq!(s3b_res["reason"], "settled_after_revoke");
    assert_eq!(s3b_res["duplicate"], false);
    assert!(fx.try_claim_once().await.is_none());

    let (c, s3b_rep1) = fx.post_hook(s3b_hook_body).await;
    assert_eq!(c, 200, "{s3b_rep1}");
    assert_eq!(s3b_rep1["routed"], "personal_agent");
    assert_eq!(s3b_rep1["duplicate"], true);

    let (c, s3b_rep2) = fx
        .post_hook(json!({
            "project": "ChatH05", "title": "S3b 重放2", "content": "S3B_LEAK_GUARD_2",
            "harness": "Antigravity", "kind": "done",
            "attachment_id": att_s3b,
            "native": {
                "root_conversation_id": "conv-h05-s3b",
                "conversation_id": "conv-h05-s3b",
                "project_id": "ag-proj-h05",
                "workspace_paths": [&repo_str],
                "turn_id": "t-h05-s3b-work",
                "event_id": "ev-h05-s3b-settle-dup"
            }
        }))
        .await;
    assert_eq!(c, 200, "{s3b_rep2}");
    assert_eq!(s3b_rep2["routed"], "personal_agent");
    assert_eq!(s3b_rep2["duplicate"], true);

    let t_s3b_view = fx.wait_op_status(task_s3b, op_s3b, "completed").await;
    let s3b_settle_evs: Vec<&Value> = t_s3b_view["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["payload"]["settled_after_revoke"] == json!(true))
        .collect();
    assert_eq!(s3b_settle_evs.len(), 1, "{t_s3b_view}");
    assert_eq!(s3b_settle_evs[0]["content"], "");
    assert!(s3b_settle_evs[0]["artifacts"].as_array().unwrap().is_empty());

    // 全程零旧 harness_messages 污染
    let legacy_cnt: i64 = sqlx::query_scalar("SELECT count(*) FROM harness_messages")
        .fetch_one(&fx.st.pool)
        .await
        .unwrap();
    assert_eq!(
        legacy_cnt, 0,
        "revoked PA hook settlement and replays must never leak into harness_messages"
    );
}

/// Batch 05 M-05:
/// bind_host_harness（顶替旧机 / 切换宿主）、rotate_host_token、upsert_host_grant(<Operator)、
/// delete_host_grant、delete_host、admin_disable、pa_disable 均立即清理 agent_host_snapshots
/// 并收敛 pending deferred_reminder_state = 'resolved'（后续 /presence/away 零补推）。
#[tokio::test]
async fn personal_agent_m05_cleanup_snapshots_and_pending_reminders() {
    let fx = AntigravityE2EFixture::new("m05").await;
    let alice_uid = Uuid::parse_str(&fx.alice.id).unwrap();

    let ntfy = crate::push::fake_ntfy().await;
    let put_cfg =
        admin_put_settings(&fx.base, &fx.alice, json!({ "push_ntfy_base": &ntfy.base })).await;
    assert_eq!(put_cfg.status(), 200);
    fx.st
        .push_coalesce_ms
        .store(0, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::PUT,
            "/v1/users/me/push",
            Some(json!({ "enabled": true, "preview": true })),
        )
        .await
        .0,
        200
    );
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::POST,
            "/v1/users/me/push/devices",
            Some(json!({ "name": "AlicePhone" })),
        )
        .await
        .0,
        200
    );

    let auth_json: Value = serde_json::from_str(
        &std::fs::read_to_string(fx.host_data_dir.join("host-auth.json")).unwrap(),
    )
    .unwrap();
    let host_token = auth_json["host_token"].as_str().unwrap().to_string();
    let install_id = std::fs::read_to_string(fx.host_data_dir.join("install-id"))
        .unwrap()
        .trim()
        .to_string();

    async fn insert_snapshot(pool: &sqlx::PgPool, host_id: Uuid, user_id: Uuid) {
        sqlx::query(
            "INSERT INTO agent_host_snapshots
                 (host_id, user_id, local_tools_enabled, approval_mode, default_harness,
                  harnesses_json, projects_json, capabilities_json, updated_at)
             VALUES ($1, $2, true, 'auto_read', 'antigravity', '[]'::jsonb, '[]'::jsonb, '{}'::jsonb, now())
             ON CONFLICT (host_id, user_id) DO UPDATE SET updated_at = now()",
        )
        .bind(host_id)
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn insert_pending_reminder(
        pool: &sqlx::PgPool,
        owner_id: Uuid,
        dm_id: Uuid,
        host_id: Uuid,
        machine_id: Uuid,
        tag: &str,
    ) -> Uuid {
        let task_id = Uuid::new_v4();
        let ev_id = Uuid::new_v4();
        let msg_id = Uuid::new_v4();
        let seq: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM messages WHERE conversation_id = $1",
        )
        .bind(dm_id)
        .fetch_one(pool)
        .await
        .unwrap();
        let agent_uid: Uuid =
            sqlx::query_scalar("SELECT agent_user_id FROM personal_agents WHERE owner_id = $1")
                .bind(owner_id)
                .fetch_one(pool)
                .await
                .unwrap();
        sqlx::query(
            "INSERT INTO messages (id, conversation_id, seq, sender_id, kind, content)
             VALUES ($1, $2, $3, $4, 'text', '待审批提醒')",
        )
        .bind(msg_id)
        .bind(dm_id)
        .bind(seq)
        .bind(agent_uid)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO agent_tasks
                 (id, owner_id, dm_id, host_id, host_name, task_kind, executor, work_dir, title, status, last_event_id, reply_message_id)
             VALUES ($1, $2, $3, $4, 'M05Host', 'harness', 'antigravity', '/tmp', $5, 'waiting', $6, $7)",
        )
        .bind(task_id)
        .bind(owner_id)
        .bind(dm_id)
        .bind(host_id)
        .bind(tag)
        .bind(ev_id)
        .bind(msg_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO agent_events
                 (id, owner_id, task_id, host_id, external_event_id, kind,
                  summary, content, artifacts_json, payload_json, content_hash,
                  reply_message_id, native_presented, notify_machine_id, deferred_reminder_state, occurred_at)
             VALUES ($1, $2, $3, $4, $5, 'waiting',
                     '等待审批', '等待审批', '[]'::jsonb, '{\"approval_required\":true}'::jsonb, $6,
                     $7, true, $8, 'pending', now())",
        )
        .bind(ev_id)
        .bind(owner_id)
        .bind(task_id)
        .bind(host_id)
        .bind(format!("ev-m05-{tag}"))
        .bind("a".repeat(64))
        .bind(msg_id)
        .bind(machine_id)
        .execute(pool)
        .await
        .unwrap();
        ev_id
    }

    async fn reminder_state(pool: &sqlx::PgPool, ev_id: Uuid) -> String {
        sqlx::query_scalar("SELECT deferred_reminder_state FROM agent_events WHERE id = $1")
            .bind(ev_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn snapshot_exists(pool: &sqlx::PgPool, host_id: Uuid, user_id: Uuid) -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM agent_host_snapshots WHERE host_id = $1 AND user_id = $2)",
        )
        .bind(host_id)
        .bind(user_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    let alice_dm_id = Uuid::parse_str(&fx.alice_dm).unwrap();

    // 1. bind_host_harness: 顶替旧机器 fx.machine_id 并让 m2 从旧宿主 h2 切到 fx.host_id
    let (c, m2_resp) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        "/v1/harness/machines",
        Some(json!({ "name": "M05Machine2" })),
    )
    .await;
    assert_eq!(c, 201, "{m2_resp}");
    let m2_id = Uuid::parse_str(m2_resp["machine"]["id"].as_str().unwrap()).unwrap();
    let h2_install = Uuid::new_v4();
    let (c, h2_pair) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        "/v1/acp/hosts/pair-local",
        Some(json!({ "install_id": h2_install, "host_name": "M05Host2" })),
    )
    .await;
    assert_eq!(c, 200, "{h2_pair}");
    let h2_id = Uuid::parse_str(h2_pair["host_id"].as_str().unwrap()).unwrap();
    let h2_tok = h2_pair["host_token"].as_str().unwrap().to_string();
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::PUT,
            &format!("/v1/personal-agent/hosts/{h2_id}/binding"),
            Some(json!({ "machine_id": m2_id, "host_token": h2_tok, "install_id": h2_install })),
        )
        .await
        .0,
        200
    );

    let ev_m1_disp = insert_pending_reminder(
        &fx.st.pool,
        alice_uid,
        alice_dm_id,
        fx.host_id,
        fx.machine_id,
        "disp-m1",
    )
    .await;
    let ev_m2_prev =
        insert_pending_reminder(&fx.st.pool, alice_uid, alice_dm_id, h2_id, m2_id, "prev-m2")
            .await;

    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::PUT,
            "/v1/harness/presence",
            Some(json!({ "token_id": fx.machine_id })),
        )
        .await
        .0,
        200
    );

    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::PUT,
            &format!("/v1/personal-agent/hosts/{}/binding", fx.host_id),
            Some(json!({ "machine_id": m2_id, "host_token": &host_token, "install_id": &install_id })),
        )
        .await
        .0,
        200
    );
    assert_eq!(reminder_state(&fx.st.pool, ev_m1_disp).await, "resolved");
    assert_eq!(reminder_state(&fx.st.pool, ev_m2_prev).await, "resolved");

    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::POST,
            "/v1/harness/presence/away",
            Some(json!({ "token_id": fx.machine_id })),
        )
        .await
        .0,
        200
    );
    tokio::time::sleep(Dur::from_millis(200)).await;
    assert!(ntfy.wait_hits(1, 200).await.is_empty());

    // 2. rotate_host_token: 清空 snapshot、收敛 pending reminder、/presence/away 零推送
    insert_snapshot(&fx.st.pool, fx.host_id, alice_uid).await;
    let ev_rot = insert_pending_reminder(
        &fx.st.pool,
        alice_uid,
        alice_dm_id,
        fx.host_id,
        m2_id,
        "rotate",
    )
    .await;
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::PUT,
            "/v1/harness/presence",
            Some(json!({ "token_id": m2_id })),
        )
        .await
        .0,
        200
    );
    let (c, rot_resp) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        &format!("/v1/acp/hosts/{}/rotate-token", fx.host_id),
        None,
    )
    .await;
    assert_eq!(c, 200, "{rot_resp}");
    assert!(!snapshot_exists(&fx.st.pool, fx.host_id, alice_uid).await);
    assert_eq!(reminder_state(&fx.st.pool, ev_rot).await, "resolved");
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::POST,
            "/v1/harness/presence/away",
            Some(json!({ "token_id": m2_id })),
        )
        .await
        .0,
        200
    );
    tokio::time::sleep(Dur::from_millis(200)).await;
    assert!(ntfy.wait_hits(1, 200).await.is_empty());

    // 3. upsert_host_grant (<Operator) & delete_host_grant
    let bob = register(&fx.base, &format!("m05_bob_{}", uniq())).await;
    let bob_uid = Uuid::parse_str(&bob.id).unwrap();
    let (_, bob_model) = create_provider_and_model(
        &fx.base,
        &fx.alice.access,
        "OpenAI",
        "openai_chat",
        "http://127.0.0.1:1/v1",
        "sk-m05-bob",
        "gpt-4o",
        "llm",
        64_000,
    )
    .await;
    grant_models(&fx.base, &fx.alice.access, &bob.id, &[&bob_model]).await;
    let (c, bob_pa) = put_pa(
        &fx.base,
        &bob.access,
        json!({ "enabled": true, "primary_model_id": &bob_model }),
    )
    .await;
    assert_eq!(c, 200, "{bob_pa}");
    let bob_dm_id = Uuid::parse_str(bob_pa["dm_id"].as_str().unwrap()).unwrap();
    let (c, bob_m) = api_req(
        &fx.base,
        Some(&bob.access),
        Method::POST,
        "/v1/harness/machines",
        Some(json!({ "name": "BobM05" })),
    )
    .await;
    assert_eq!(c, 201, "{bob_m}");
    let bob_mid = Uuid::parse_str(bob_m["machine"]["id"].as_str().unwrap()).unwrap();

    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::PUT,
            &format!("/v1/acp/hosts/{}/grants/{}", fx.host_id, bob.id),
            Some(json!({ "role": "operator" })),
        )
        .await
        .0,
        200
    );
    insert_snapshot(&fx.st.pool, fx.host_id, bob_uid).await;
    let ev_bob_down = insert_pending_reminder(
        &fx.st.pool,
        bob_uid,
        bob_dm_id,
        fx.host_id,
        bob_mid,
        "bob-down",
    )
    .await;
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::PUT,
            &format!("/v1/acp/hosts/{}/grants/{}", fx.host_id, bob.id),
            Some(json!({ "role": "viewer" })),
        )
        .await
        .0,
        200
    );
    assert!(!snapshot_exists(&fx.st.pool, fx.host_id, bob_uid).await);
    assert_eq!(reminder_state(&fx.st.pool, ev_bob_down).await, "resolved");

    // 恢复 operator 再删除 grant
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::PUT,
            &format!("/v1/acp/hosts/{}/grants/{}", fx.host_id, bob.id),
            Some(json!({ "role": "operator" })),
        )
        .await
        .0,
        200
    );
    insert_snapshot(&fx.st.pool, fx.host_id, bob_uid).await;
    let ev_bob_del = insert_pending_reminder(
        &fx.st.pool,
        bob_uid,
        bob_dm_id,
        fx.host_id,
        bob_mid,
        "bob-del",
    )
    .await;
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::DELETE,
            &format!("/v1/acp/hosts/{}/grants/{}", fx.host_id, bob.id),
            None,
        )
        .await
        .0,
        204
    );
    assert!(!snapshot_exists(&fx.st.pool, fx.host_id, bob_uid).await);
    assert_eq!(reminder_state(&fx.st.pool, ev_bob_del).await, "resolved");

    // 4. delete_host: 清空 snapshot 与 pending reminder
    insert_snapshot(&fx.st.pool, fx.host_id, alice_uid).await;
    let ev_del_host = insert_pending_reminder(
        &fx.st.pool,
        alice_uid,
        alice_dm_id,
        fx.host_id,
        m2_id,
        "del-host",
    )
    .await;
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::DELETE,
            &format!("/v1/acp/hosts/{}", fx.host_id),
            None,
        )
        .await
        .0,
        204
    );
    assert!(!snapshot_exists(&fx.st.pool, fx.host_id, alice_uid).await);
    assert_eq!(reminder_state(&fx.st.pool, ev_del_host).await, "resolved");

    // 5. admin_disable: 清理被禁用户的绑定、snapshot 与 pending reminder
    insert_snapshot(&fx.st.pool, h2_id, alice_uid).await;
    let (c, _) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::PUT,
        &format!("/v1/acp/hosts/{h2_id}/grants/{}", bob.id),
        Some(json!({ "role": "operator" })),
    )
    .await;
    assert_eq!(c, 200);
    assert_eq!(
        api_req(
            &fx.base,
            Some(&bob.access),
            Method::PUT,
            &format!("/v1/personal-agent/hosts/{h2_id}/binding"),
            Some(json!({ "machine_id": bob_mid, "host_token": &h2_tok, "install_id": h2_install })),
        )
        .await
        .0,
        200
    );
    insert_snapshot(&fx.st.pool, h2_id, bob_uid).await;
    let ev_adm_dis = insert_pending_reminder(
        &fx.st.pool,
        bob_uid,
        bob_dm_id,
        h2_id,
        bob_mid,
        "adm-dis",
    )
    .await;
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::POST,
            &format!("/v1/admin/users/{}/disable", bob.id),
            None,
        )
        .await
        .0,
        204
    );
    let bob_bound_hid: Option<Uuid> =
        sqlx::query_scalar("SELECT host_id FROM harness_tokens WHERE id = $1")
            .bind(bob_mid)
            .fetch_one(&fx.st.pool)
            .await
            .unwrap();
    assert_eq!(bob_bound_hid, None);
    assert!(!snapshot_exists(&fx.st.pool, h2_id, bob_uid).await);
    assert_eq!(reminder_state(&fx.st.pool, ev_adm_dis).await, "resolved");

    // 6. PA disable: 收敛主人全部 pending reminder
    let ev_pa_dis = insert_pending_reminder(
        &fx.st.pool,
        alice_uid,
        alice_dm_id,
        h2_id,
        fx.machine_id,
        "pa-dis",
    )
    .await;
    let (c, _) = put_pa(&fx.base, &fx.alice.access, json!({ "enabled": false })).await;
    assert_eq!(c, 200);
    assert_eq!(reminder_state(&fx.st.pool, ev_pa_dis).await, "resolved");
}

/// Batch 05 M-10:
/// POST /v1/harness/client/notify 中 native.turn_id 超过 128 字符返回 400 Bad Request（而非 DB 约束 500），
/// 恰好 128 字符正常返回 200。
#[tokio::test]
async fn personal_agent_m10_turn_id_128_char_validation() {
    let fx = AntigravityE2EFixture::new("m10").await;
    let repo_str = fx.repo_dir.to_string_lossy().to_string();
    let proj_json = json!({
        "id": "proj-m10",
        "name": "ChatM10",
        "directories": [&repo_str],
        "native_harness": "antigravity",
        "native_project_id": "ag-proj-m10",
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
    ])
    .await;
    let _host = fx.start_host();
    fx.wait_host_ready().await;

    let turn_129 = "t".repeat(129);
    let (c_bad, err_bad) = fx
        .post_hook(json!({
            "project": "ChatM10", "title": "129 chars", "content": "too long",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-m10",
                "conversation_id": "conv-m10",
                "project_id": "ag-proj-m10",
                "workspace_paths": [&repo_str],
                "turn_id": turn_129,
                "event_id": "ev-m10-129"
            }
        }))
        .await;
    assert_eq!(c_bad, 400, "129-char turn_id must return 400: {err_bad}");

    let turn_128 = "t".repeat(128);
    let (c_ok, ok_body) = fx
        .post_hook(json!({
            "project": "ChatM10", "title": "128 chars", "content": "exact limit",
            "harness": "Antigravity", "kind": "done",
            "native": {
                "root_conversation_id": "conv-m10",
                "conversation_id": "conv-m10",
                "project_id": "ag-proj-m10",
                "workspace_paths": [&repo_str],
                "turn_id": turn_128,
                "event_id": "ev-m10-128"
            }
        }))
        .await;
    assert_eq!(c_ok, 200, "128-char turn_id must succeed: {ok_body}");
    let ev_id = Uuid::parse_str(ok_body["event_id"].as_str().unwrap()).unwrap();
    let stored_turn: Option<String> =
        sqlx::query_scalar("SELECT native_turn_id FROM agent_events WHERE id = $1")
            .bind(ev_id)
            .fetch_one(&fx.st.pool)
            .await
            .unwrap();
    assert_eq!(stored_turn.as_deref(), Some(turn_128.as_str()));
}

/// Batch 05 M-04:
/// 个人 Agent 私聊会话静音（mute_forever 或未到期 muted_until）必须抑制离开机器后的延迟审批 ntfy 推送；
/// 而未静音私聊在机器级 send_policy = "muted" 时，待处理审批离开补提醒仍正常推送一次。
#[tokio::test]
async fn personal_agent_m04_conversation_mute_suppresses_delayed_approval_push() {
    let fx = AntigravityE2EFixture::new("m04").await;
    let repo_str = fx.repo_dir.to_string_lossy().to_string();
    let alice_uid = Uuid::parse_str(&fx.alice.id).unwrap();

    let ntfy = crate::push::fake_ntfy().await;
    let put_cfg =
        admin_put_settings(&fx.base, &fx.alice, json!({ "push_ntfy_base": &ntfy.base })).await;
    assert_eq!(put_cfg.status(), 200);
    fx.st
        .push_coalesce_ms
        .store(0, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::PUT,
            "/v1/users/me/push",
            Some(json!({ "enabled": true, "preview": true })),
        )
        .await
        .0,
        200
    );
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::POST,
            "/v1/users/me/push/devices",
            Some(json!({ "name": "AlicePhone" })),
        )
        .await
        .0,
        200
    );

    let proj_json = json!({
        "id": "proj-m04",
        "name": "ChatM04",
        "directories": [&repo_str],
        "native_harness": "antigravity",
        "native_project_id": "ag-proj-m04",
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
    ])
    .await;
    let _host = fx.start_host();
    fx.wait_host_ready().await;
    let _ = chat_server::personal_agent::query_host_capabilities(&fx.st, alice_uid, fx.host_id)
        .await
        .unwrap();

    // 1. 永久静音私聊 -> 延迟审批补提醒不得推 ntfy
    let r = crate::conv_prefs::put_pref(
        &fx.base,
        &fx.alice,
        &fx.alice_dm,
        json!({ "mute": { "mode": "forever" } }),
    )
    .await;
    assert_eq!(r.status(), 200);

    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::PUT,
            "/v1/harness/presence",
            Some(json!({ "token_id": fx.machine_id })),
        )
        .await
        .0,
        200
    );
    let (c, h1) = fx
        .post_hook(json!({
            "project": "ChatM04", "title": "静音审批1", "content": "允许执行？",
            "harness": "Antigravity", "kind": "approval",
            "native": {
                "root_conversation_id": "conv-m04", "project_id": "ag-proj-m04",
                "workspace_paths": [&repo_str], "approval_id": "apr-m04-1",
                "presented_on_native": true, "event_id": "ev-m04-1"
            }
        }))
        .await;
    assert_eq!(c, 200, "{h1}");
    let j1 = fx.claim_next().await;
    fx.finish_turn(&j1, "永久静音下的审批").await;
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::POST,
            "/v1/harness/presence/away",
            Some(json!({ "token_id": fx.machine_id })),
        )
        .await
        .0,
        200
    );
    tokio::time::sleep(Dur::from_millis(250)).await;
    assert!(
        ntfy.wait_hits(1, 200).await.is_empty(),
        "mute_forever DM must suppress delayed approval ntfy push"
    );

    // 2. 定时静音私聊 -> 延迟审批补提醒同样不得推 ntfy
    let until = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    let r = crate::conv_prefs::put_pref(
        &fx.base,
        &fx.alice,
        &fx.alice_dm,
        json!({ "mute": { "mode": "until", "until": until } }),
    )
    .await;
    assert_eq!(r.status(), 200);

    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::PUT,
            "/v1/harness/presence",
            Some(json!({ "token_id": fx.machine_id })),
        )
        .await
        .0,
        200
    );
    let (c, h2) = fx
        .post_hook(json!({
            "project": "ChatM04", "title": "静音审批2", "content": "允许执行？",
            "harness": "Antigravity", "kind": "approval",
            "native": {
                "root_conversation_id": "conv-m04", "project_id": "ag-proj-m04",
                "workspace_paths": [&repo_str], "approval_id": "apr-m04-2",
                "presented_on_native": true, "event_id": "ev-m04-2"
            }
        }))
        .await;
    assert_eq!(c, 200, "{h2}");
    let j2 = fx.claim_next().await;
    fx.finish_turn(&j2, "定时静音下的审批").await;
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::POST,
            "/v1/harness/presence/away",
            Some(json!({ "token_id": fx.machine_id })),
        )
        .await
        .0,
        200
    );
    tokio::time::sleep(Dur::from_millis(250)).await;
    assert!(
        ntfy.wait_hits(1, 200).await.is_empty(),
        "muted_until DM must suppress delayed approval ntfy push"
    );

    // 3. 取消私聊静音 + 将机器设为 send_policy = "muted" -> 未静音私聊上的待处理审批离开补提醒仍推送一次
    let r = crate::conv_prefs::put_pref(
        &fx.base,
        &fx.alice,
        &fx.alice_dm,
        json!({ "mute": { "mode": "none" } }),
    )
    .await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::PATCH,
            &format!("/v1/harness/machines/{}", fx.machine_id),
            Some(json!({ "send_policy": "muted" })),
        )
        .await
        .0,
        200
    );
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::PUT,
            "/v1/harness/presence",
            Some(json!({ "token_id": fx.machine_id })),
        )
        .await
        .0,
        200
    );
    let (c, h3) = fx
        .post_hook(json!({
            "project": "ChatM04", "title": "机器静音但会话未静音", "content": "允许执行？",
            "harness": "Antigravity", "kind": "approval",
            "native": {
                "root_conversation_id": "conv-m04", "project_id": "ag-proj-m04",
                "workspace_paths": [&repo_str], "approval_id": "apr-m04-3",
                "presented_on_native": true, "event_id": "ev-m04-3"
            }
        }))
        .await;
    assert_eq!(c, 200, "{h3}");
    let j3 = fx.claim_next().await;
    fx.finish_turn(&j3, "机器静音下的待审批").await;
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::POST,
            "/v1/harness/presence/away",
            Some(json!({ "token_id": fx.machine_id })),
        )
        .await
        .0,
        200
    );
    assert_eq!(
        ntfy.wait_hits(1, 2000).await.len(),
        1,
        "unmuted DM with machine-muted policy must still push delayed approval once"
    );
}

