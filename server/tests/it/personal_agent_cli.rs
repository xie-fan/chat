//! T10b 隔离端到端验收测试（真实 PostgreSQL 17 + 真实 chat-host 进程 + 受控假 CLI + Windows npm `.cmd` 包装）：
//! 1. 四家 CLI（Codex / Pi / DeepSeek Harness `dsh` / Claude Code）新建 → 绑定精确原生会话 ID → 同 ID 续聊 →
//!    原件 PNG SHA-256 抵达与终态清理 → 原始 CRLF/首尾空白保留 → 零 stderr/thinking 泄露 → 会话级串行排队。
//! 2. 个人 Agent 全局默认入口 `default_harness`（API + /claim + /context + 五级选择顺序 + 明确指定不可用报错 +
//!    续聊锁原会话 + 0066 备份恢复及 pre-0066 兼容）。
//! 3. `list_dir` 新请求 4/300 上限校验对齐与旧遗留请求兼容 + 四家原生手动 Stop Hook 准确身份绑定与后续续聊。

use super::*;
use crate::personal_agent::{
    api_req, create_provider_and_model, ensure_chat_host_binary, grant_models, internal_req,
    open_ws, put_pa, spawn_pa_internal, ChildGuard, TempDirGuard, TEST_SERVICE_TOKEN,
};
use reqwest::Method;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use uuid::Uuid;

const E2E_FAKE_CLI_RS: &str = r##"
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

fn fnv_hex(data: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let exe_name = if args.first().map(String::as_str) == Some("--fake-as") && args.len() >= 2 {
        let forced = args[1].to_ascii_lowercase();
        args.drain(0..2);
        forced
    } else {
        std::env::args()
            .next()
            .and_then(|p| PathBuf::from(p).file_stem().map(|s| s.to_string_lossy().to_ascii_lowercase()))
            .unwrap_or_default()
    };

    if args.iter().any(|a| a == "--version") {
        println!("{exe_name} 1.2.3-e2e-fake");
        return;
    }

    let home = PathBuf::from(
        std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_else(|_| ".".into()),
    );
    let delay_ms: u64 = fs::read_to_string(home.join(format!("delay_{exe_name}.txt")))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    if delay_ms > 0 {
        thread::sleep(Duration::from_millis(delay_ms));
    }

    if home.join("record_managed_env.flag").exists() {
        let managed_dump = format!(
            "{{\"exec\":\"{}\",\"executor\":\"{}\",\"task_id\":\"{}\",\"op_id\":\"{}\"}}",
            json_escape(&std::env::var("CHAT_PA_MANAGED_EXEC").unwrap_or_default()),
            json_escape(&std::env::var("CHAT_PA_MANAGED_EXECUTOR").unwrap_or_default()),
            json_escape(&std::env::var("CHAT_PA_MANAGED_TASK_ID").unwrap_or_default()),
            json_escape(&std::env::var("CHAT_PA_MANAGED_OP_ID").unwrap_or_default()),
        );
        let _ = fs::write(home.join(format!("managed_env_{exe_name}.json")), managed_dump);
    }

    let mut stdin_bytes = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut stdin_bytes);
    let stdin_str = String::from_utf8_lossy(&stdin_bytes).into_owned();
    let stdin_hex: String = stdin_bytes.iter().map(|b| format!("{b:02x}")).collect();

    let mut att_summary = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--image" && i + 1 < args.len() {
            let data = fs::read(&args[i + 1]).expect("codex --image unreadable");
            att_summary.push(format!("img:{}:{}", data.len(), fnv_hex(&data)));
            i += 2;
            continue;
        }
        if let Some(p) = args[i].strip_prefix('@') {
            let data = fs::read(p).expect("pi @path unreadable");
            att_summary.push(format!("at:{}:{}", data.len(), fnv_hex(&data)));
        }
        i += 1;
    }
    for line in stdin_str.lines() {
        if let Some(idx) = line.rfind("): ") {
            let p = line[idx + 3..].trim();
            if let Ok(data) = fs::read(p) {
                att_summary.push(format!("blk:{}:{}", data.len(), fnv_hex(&data)));
            }
        }
    }

    eprintln!("E2E_STDERR_SECRET_NEVER_EXPOSE");

    let sess_file = home.join(format!("sessions_{exe_name}.txt"));
    let mut sessions: HashMap<String, String> = HashMap::new();
    if let Ok(raw) = fs::read_to_string(&sess_file) {
        for l in raw.lines() {
            if let Some((k, v)) = l.split_once('\t') {
                sessions.insert(k.to_string(), v.to_string());
            }
        }
    }
    let seq_file = home.join(format!("seq_{exe_name}.txt"));
    let seq: u32 = fs::read_to_string(&seq_file)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
        + 1;
    let _ = fs::write(&seq_file, seq.to_string());

    let (new_id, resume_id) = match exe_name.as_str() {
        "codex" => (
            format!("11111111-1111-4111-8111-{seq:012}"),
            args.windows(3)
                .find(|w| w[0] == "resume" && w[1] == "--json")
                .map(|w| w[2].clone()),
        ),
        "pi" => (
            format!("22222222-2222-4222-8222-{seq:012}"),
            args.windows(2).find(|w| w[0] == "--session").map(|w| w[1].clone()),
        ),
        "dsh" => (
            format!("session-33333333-3333-4333-8333-{seq:012}"),
            args.windows(2).find(|w| w[0] == "--session-id").map(|w| w[1].clone()),
        ),
        "claude" => (
            format!("44444444-4444-4444-8444-{seq:012}"),
            args.windows(2).find(|w| w[0] == "--resume").map(|w| w[1].clone()),
        ),
        _ => std::process::exit(2),
    };

    let sid = if let Some(ref r) = resume_id {
        if !sessions.contains_key(r) {
            eprintln!("no such session: {r}");
            std::process::exit(1);
        }
        r.clone()
    } else {
        new_id
    };

    let prev = sessions.get(&sid).cloned().unwrap_or_default();
    let reply = if prev.is_empty() {
        format!("e2e:{exe_name}:create|hex={stdin_hex}|atts={}", att_summary.join(";"))
    } else {
        format!("e2e:{exe_name}:resume|prev={prev}|hex={stdin_hex}|atts={}", att_summary.join(";"))
    };
    sessions.insert(sid.clone(), format!("turn{seq}"));
    let mut dump = String::new();
    for (k, v) in &sessions {
        dump.push_str(&format!("{k}\t{v}\n"));
    }
    let _ = fs::write(&sess_file, dump);

    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    match exe_name.as_str() {
        "codex" => {
            println!(r#"{{"type":"thread.started","thread_id":"{}"}}"#, json_escape(&sid));
            println!(r#"{{"type":"item.completed","item":{{"type":"reasoning","text":"HIDDEN_CODEX_THOUGHT"}}}}"#);
            println!(r#"{{"type":"item.completed","item":{{"type":"agent_message","text":"{}"}}}}"#, json_escape(&reply));
            println!(r#"{{"type":"turn.completed","turn_id":"codex-turn-{seq}"}}"#);
        }
        "pi" => {
            println!(r#"{{"type":"session","id":"{}","cwd":"{}"}}"#, json_escape(&sid), json_escape(&cwd));
            println!(r#"{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"thinking","thinking":"HIDDEN_PI_THOUGHT"}},{{"type":"text","text":"{}"}}]}}}}"#, json_escape(&reply));
            println!(r#"{{"type":"agent_end","willRetry":false}}"#);
            println!(r#"{{"type":"agent_settled","aborted":false}}"#);
        }
        "dsh" => {
            println!(r#"{{"type":"session","sessionId":"{}"}}"#, json_escape(&sid));
            println!(r#"{{"type":"thinking","text":"HIDDEN_DSH_THOUGHT"}}"#);
            println!(r#"{{"type":"final","sessionId":"{}","reason":{{"kind":"completed"}},"text":"{}"}}"#, json_escape(&sid), json_escape(&reply));
        }
        "claude" => {
            println!(r#"{{"type":"result","session_id":"{}","subtype":"success","is_error":false,"result":"{}"}}"#, json_escape(&sid), json_escape(&reply));
        }
        _ => {}
    }
}
"##;

fn ensure_e2e_fake_cli_binary() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("chat-pa-cli-e2e-fake-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("fake_cli_e2e.rs");
        let exe = if cfg!(windows) {
            dir.join("fake_cli_e2e.exe")
        } else {
            dir.join("fake_cli_e2e")
        };
        std::fs::write(&src, E2E_FAKE_CLI_RS).unwrap();
        let out = std::process::Command::new("rustc")
            .args(["--edition=2021", "-O", "-o"])
            .arg(&exe)
            .arg(&src)
            .output()
            .expect("compile e2e fake cli");
        assert!(
            out.status.success(),
            "rustc e2e fake cli failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        exe
    })
    .clone()
}

fn fnv_hex(data: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// Installs native fake binaries for `codex` and `claude`, and on Windows installs real npm `.cmd` shims
/// for `pi` (`@earendil-works/pi-coding-agent/dist/bundle/cli.js`) and `dsh` (`@deepseek-ai/dsh/lib/bin.js`)
/// delegating via `node` -> compiled helper (proving end-to-end Windows npm shim execution without `cmd.exe`).
fn install_e2e_fake_clis(cli_bin_dir: &Path, enabled: &[&str]) {
    let master = ensure_e2e_fake_cli_binary();
    for &name in enabled {
        #[cfg(windows)]
        if matches!(name, "pi" | "dsh") {
            let rel = if name == "pi" {
                "node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js"
            } else {
                "node_modules/@deepseek-ai/dsh/lib/bin.js"
            };
            let js_path = cli_bin_dir.join(rel);
            std::fs::create_dir_all(js_path.parent().unwrap()).unwrap();
            let master_json = serde_json::to_string(&master.to_string_lossy().as_ref()).unwrap();
            let js_code = format!(
                r#"const {{ spawnSync }} = require("node:child_process");
const r = spawnSync({master_json}, ["--fake-as", "{name}", ...process.argv.slice(2)], {{ stdio: "inherit" }});
process.exit(r.status ?? 1);
"#
            );
            std::fs::write(&js_path, js_code).unwrap();
            let win_rel = rel.replace('/', "\\");
            let cmd_content =
                format!("@ECHO off\r\nendLocal & \"%_prog%\"  \"%dp0%\\{win_rel}\" %*\r\n");
            std::fs::write(cli_bin_dir.join(format!("{name}.cmd")), cmd_content).unwrap();
            continue;
        }
        let dst = if cfg!(windows) {
            cli_bin_dir.join(format!("{name}.exe"))
        } else {
            cli_bin_dir.join(name)
        };
        std::fs::copy(&master, &dst).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755));
        }
    }
}

struct CliE2EFixture {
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
    cli_bin_dir: PathBuf,
    repo_dir: PathBuf,
    host_id: Uuid,
    machine_token: String,
}

impl CliE2EFixture {
    async fn new(tag: &str, install_bins: &[&str]) -> Self {
        let chat_host_bin = ensure_chat_host_binary();
        let work = TempDirGuard(
            std::env::temp_dir().join(format!("chat-pa-cli-{tag}-{}", Uuid::new_v4().simple())),
        );
        let host_data_dir = work.0.join("host-data");
        let home_dir = work.0.join("home");
        let cli_bin_dir = work.0.join("cli-bin");
        let repo_dir = work.0.join("repo");
        std::fs::create_dir_all(&host_data_dir).unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();
        std::fs::create_dir_all(&cli_bin_dir).unwrap();
        std::fs::create_dir_all(repo_dir.join(".git")).unwrap();
        install_e2e_fake_clis(&cli_bin_dir, install_bins);

        let (db, base, st) = spawn_named_state(&format!("chat_it_pa_cli_{tag}_{}", uniq())).await;
        let internal = spawn_pa_internal(st.clone(), TEST_SERVICE_TOKEN).await;
        chat_server::personal_agent::spawn_task_dispatcher(st.clone());

        let alice = register(&base, &format!("pacli_{}", uniq())).await;
        let (_, model_id) = create_provider_and_model(
            &base,
            &alice.access,
            "OpenAI",
            "openai_chat",
            "http://127.0.0.1:1/v1",
            "sk-test-pa-cli",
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
                &format!("CliHost-{tag}"),
                "--pa-home-dir",
                home_dir.to_str().unwrap(),
                "--pa-cli-path",
                cli_bin_dir.to_str().unwrap(),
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

        // Bind a controlled Harness machine token to this host_id for Stop Hook tests.
        let (c, m_resp) = api_req(
            &base,
            Some(&alice.access),
            Method::POST,
            "/v1/harness/machines",
            Some(json!({ "name": format!("CliMachine-{tag}") })),
        )
        .await;
        assert_eq!(c, 201, "{m_resp}");
        let machine_id = Uuid::parse_str(m_resp["machine"]["id"].as_str().unwrap()).unwrap();
        let machine_token = m_resp["token"].as_str().unwrap().to_string();

        let auth_json: Value = serde_json::from_str(
            &std::fs::read_to_string(host_data_dir.join("host-auth.json")).unwrap(),
        )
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
            cli_bin_dir,
            repo_dir,
            host_id,
            machine_token,
        }
    }

    async fn configure_host(&self, extra_args: &[&str]) {
        let out = tokio::process::Command::new(&self.chat_host_bin)
            .env("CHAT_HOST_DATA_DIR", &self.host_data_dir)
            .env("HOME", &self.home_dir)
            .env("USERPROFILE", &self.home_dir)
            .args([
                "--pa-home-dir",
                self.home_dir.to_str().unwrap(),
                "--pa-cli-path",
                self.cli_bin_dir.to_str().unwrap(),
            ])
            .args(extra_args)
            .arg("--no-run")
            .output()
            .await
            .expect("configure chat-host");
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
                self.cli_bin_dir.to_str().unwrap(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn chat-host");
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

    async fn wait_host_offline(&self) {
        for _ in 0..120 {
            if !self.st.acp_hosts.contains_key(&self.host_id) {
                return;
            }
            tokio::time::sleep(Dur::from_millis(50)).await;
        }
        panic!("chat-host did not go offline");
    }

    async fn refresh_caps(&self) -> Value {
        chat_server::personal_agent::query_host_capabilities(
            &self.st,
            Uuid::parse_str(&self.alice.id).unwrap(),
            self.host_id,
        )
        .await
        .unwrap()
    }

    async fn claim_next(&self) -> Value {
        for _ in 0..160 {
            let (c, resp) = internal_req(
                &self.internal,
                Some(TEST_SERVICE_TOKEN),
                None,
                Method::POST,
                "/internal/agent/claim",
                Some(json!({ "worker_id": "it-pa-cli", "owner_id": self.alice.id })),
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

    async fn finish_turn(&self, job: &Value, reply: &str) {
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
        for _ in 0..240 {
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
        panic!("op {op_id} on {task_id} did not reach {want}: {last}");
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
        assert_eq!(r.status().as_u16(), 200);
        let v: Value = r.json().await.unwrap();
        v["id"].as_str().unwrap().to_string()
    }
}

#[tokio::test]
async fn personal_agent_cli_four_harnesses_create_resume_attachments_and_serial_queue() {
    let fx = CliE2EFixture::new("all4", &["codex", "pi", "dsh", "claude"]).await;
    let repo_str = fx.repo_dir.to_string_lossy().to_string();
    fx.configure_host(&[
        "--pa-account",
        &fx.alice.id,
        "--pa-allow-root",
        &repo_str,
        "--pa-harness",
        "codex=on",
        "--pa-harness",
        "pi=on",
        "--pa-harness",
        "deepseek=on",
        "--pa-harness",
        "claude=on",
    ])
    .await;

    let mut host = fx.start_host();
    fx.wait_host_ready().await;

    // 1. Live capability probing confirms all 4 CLIs installed + available + version (including Windows npm shims).
    let caps = fx.refresh_caps().await;
    for (id, bin) in [
        ("codex", "codex"),
        ("pi", "pi"),
        ("deepseek", "dsh"),
        ("claude", "claude"),
    ] {
        let h = caps["harnesses"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["id"] == id)
            .unwrap();
        assert_eq!(h["installed"], true, "{id}: {h}");
        assert_eq!(h["available"], true, "{id}: {h}");
        assert_eq!(h["supports_create"], true, "{id}: {h}");
        assert!(
            h["version"]
                .as_str()
                .unwrap_or("")
                .contains(&format!("{bin} 1.2.3-e2e-fake")),
            "{id}: {h}"
        );
    }

    let att_png = fx.upload_dm_png("diagram.png").await;
    let png_hash = fnv_hex(&png_bytes());
    let png_len = png_bytes().len();
    let raw_instr = "  第一行\r\n第二行  ";
    let raw_hex = hex::encode(raw_instr.as_bytes());

    let mut ws = open_ws(&fx.base, &fx.alice).await;
    let _ = ws_send(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": uniq(), "content": "测试四家 CLI 创建与续聊" }),
    )
    .await;
    let job = fx.claim_next().await;
    let in_id = job["lease"]["input_id"].as_str().unwrap();
    let tok = job["lease"]["token"].as_str().unwrap();

    // 2. Create + resume + original PNG attachment + exact stdin preservation for all 4 CLIs.
    for (executor, bin) in [
        ("codex", "codex"),
        ("pi", "pi"),
        ("deepseek", "dsh"),
        ("claude", "claude"),
    ] {
        let tid = Uuid::new_v4();
        let op1 = Uuid::new_v4();
        let (c, reg1) = internal_req(
            &fx.internal,
            Some(TEST_SERVICE_TOKEN),
            Some(tok),
            Method::POST,
            &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
            Some(json!({
                "kind": "create",
                "task_id": tid,
                "op_id": op1,
                "task_kind": "harness",
                "host_id": fx.host_id,
                "executor": executor,
                "work_dir": &repo_str,
                "instruction": raw_instr,
                "verbatim": true,
                "attachment_ids": [&att_png]
            })),
        )
        .await;
        assert_eq!(c, 200, "{executor}: {reg1}");

        let done1 = fx.wait_op_status(tid, op1, "completed").await;
        let bound_sid = done1["native_session_id"]
            .as_str()
            .unwrap_or_else(|| {
                panic!("native_session_id must bind on create ({executor}): {done1}")
            })
            .to_string();
        if executor == "deepseek" {
            assert!(bound_sid.starts_with("session-"), "{bound_sid}");
        } else {
            assert!(
                Uuid::parse_str(&bound_sid).is_ok(),
                "{executor}: {bound_sid}"
            );
        }
        let ev1 = done1["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["operation_id"] == json!(op1) && e["kind"] == "completed")
            .expect("completed event for op1");
        let text1 = ev1["content"].as_str().unwrap();
        assert!(text1.contains(&format!("e2e:{bin}:create")), "{text1}");
        assert!(
            text1.contains(&format!("{png_len}:{png_hash}")),
            "original PNG attachment must arrive intact for {executor}: {text1}"
        );
        if matches!(executor, "codex" | "pi") {
            assert!(
                text1.contains(&format!("hex={raw_hex}")),
                "{executor}: {text1}"
            );
        }
        assert!(!text1.contains("E2E_STDERR_SECRET"));
        assert!(!text1.contains("HIDDEN_"));
        assert!(!fx
            .repo_dir
            .join(".chat-pa-tmp")
            .join(op1.to_string())
            .exists());

        // Turn 2: same-ID resume proves next turn sees turn 1 state & keeps exact native_session_id.
        let op2 = Uuid::new_v4();
        let (c, reg2) = internal_req(
            &fx.internal,
            Some(TEST_SERVICE_TOKEN),
            Some(tok),
            Method::POST,
            &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
            Some(json!({
                "kind": "append",
                "task_id": tid,
                "op_id": op2,
                "instruction": "继续第二步"
            })),
        )
        .await;
        assert_eq!(c, 200, "{executor}: {reg2}");
        let done2 = fx.wait_op_status(tid, op2, "completed").await;
        assert_eq!(
            done2["native_session_id"].as_str(),
            Some(bound_sid.as_str())
        );
        let ev2 = done2["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["operation_id"] == json!(op2) && e["kind"] == "completed")
            .expect("completed event for op2");
        assert!(
            ev2["content"]
                .as_str()
                .unwrap()
                .contains(&format!("e2e:{bin}:resume|prev=")),
            "{executor}: {}",
            ev2["content"]
        );
    }

    // 3. Busy-session serialization: submit create + immediate follow-up append while turn 1 runs (400ms delay).
    std::fs::write(fx.home_dir.join("delay_codex.txt"), "400").unwrap();
    let ser_tid = Uuid::new_v4();
    let ser_op1 = Uuid::new_v4();
    let ser_op2 = Uuid::new_v4();
    let (c, _) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create",
            "task_id": ser_tid,
            "op_id": ser_op1,
            "task_kind": "harness",
            "host_id": fx.host_id,
            "executor": "codex",
            "work_dir": &repo_str,
            "instruction": "慢首轮"
        })),
    )
    .await;
    assert_eq!(c, 200);
    let (c, _) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "append",
            "task_id": ser_tid,
            "op_id": ser_op2,
            "instruction": "排队续轮"
        })),
    )
    .await;
    assert_eq!(c, 200);

    let ser_done = fx.wait_op_status(ser_tid, ser_op2, "completed").await;
    assert_eq!(ser_done["operations"][0]["status"], "completed");
    assert_eq!(ser_done["operations"][1]["status"], "completed");
    let ser_ev2 = ser_done["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["operation_id"] == json!(ser_op2) && e["kind"] == "completed")
        .unwrap();
    assert!(
        ser_ev2["content"]
            .as_str()
            .unwrap()
            .contains("e2e:codex:resume|prev="),
        "{ser_ev2}"
    );

    fx.finish_turn(&job, "done").await;
    host.stop();
}

#[tokio::test]
async fn personal_agent_cli_global_default_harness_priority_and_backup_restore_v66() {
    // Only codex, pi, deepseek installed; claude is enabled on host but NOT installed -> unavailable!
    let fx = CliE2EFixture::new("select", &["codex", "pi", "dsh"]).await;
    let repo_str = fx.repo_dir.to_string_lossy().to_string();
    let plain_dir = fx._work.0.join("plain_repo");
    std::fs::create_dir_all(plain_dir.join(".git")).unwrap();
    let plain_str = plain_dir.to_string_lossy().to_string();
    let proj_pi = json!({
        "id": "proj-pi",
        "name": "PiProject",
        "aliases": ["pi-app"],
        "directories": [&repo_str],
        "preferred_harness": "pi",
        "source": "manual"
    })
    .to_string();

    fx.configure_host(&[
        "--pa-account",
        &fx.alice.id,
        "--pa-allow-root",
        &repo_str,
        "--pa-allow-root",
        &plain_str,
        "--pa-default-harness",
        "deepseek",
        "--pa-harness",
        "codex=on",
        "--pa-harness",
        "pi=on",
        "--pa-harness",
        "deepseek=on",
        "--pa-harness",
        "claude=on",
        "--pa-harness",
        "antigravity=on",
        "--pa-project",
        &proj_pi,
    ])
    .await;

    let mut host = fx.start_host();
    fx.wait_host_ready().await;
    let _ = fx.refresh_caps().await;

    // 1. Personal Agent global default_harness GET/PUT + invalid value rejected
    let (c, pa_get) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::GET,
        "/v1/personal-agent",
        None,
    )
    .await;
    assert_eq!(c, 200, "{pa_get}");
    assert_eq!(pa_get["default_harness"], "auto");

    let (c, bad_dh) = put_pa(
        &fx.base,
        &fx.alice.access,
        json!({ "default_harness": "not_a_real_harness" }),
    )
    .await;
    assert_eq!(c, 400, "{bad_dh}");

    let (c, ok_dh) = put_pa(
        &fx.base,
        &fx.alice.access,
        json!({ "default_harness": "codex" }),
    )
    .await;
    assert_eq!(c, 200, "{ok_dh}");
    assert_eq!(ok_dh["default_harness"], "codex");

    // 2. Claim & context both expose owner's global default_harness
    let mut ws = open_ws(&fx.base, &fx.alice).await;
    let _ = ws_send(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": uniq(), "content": "测试五级默认选择顺序" }),
    )
    .await;
    let job = fx.claim_next().await;
    assert_eq!(job["agent"]["default_harness"], "codex");
    let in_id = job["lease"]["input_id"].as_str().unwrap();
    let tok = job["lease"]["token"].as_str().unwrap();

    // Level 1a: Explicit unavailable CLI (`claude`) returns 409 harness_unavailable (no silent fallback)
    let (c, err_cl) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": Uuid::new_v4(), "op_id": Uuid::new_v4(),
            "task_kind": "harness", "host_id": fx.host_id, "executor": "claude",
            "work_dir": &repo_str, "instruction": "explicit unavailable"
        })),
    )
    .await;
    assert_eq!(c, 409, "{err_cl}");
    assert_eq!(err_cl["code"], "harness_unavailable");

    // Level 1b: Explicit available (`codex`) overrides project preferred (`pi`)
    let t_exp = Uuid::new_v4();
    let o_exp = Uuid::new_v4();
    let (c, r_exp) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": t_exp, "op_id": o_exp,
            "task_kind": "harness", "host_id": fx.host_id, "executor": "codex",
            "project_id": "proj-pi", "work_dir": &repo_str, "instruction": "level 1 explicit"
        })),
    )
    .await;
    assert_eq!(c, 200, "{r_exp}");
    assert_eq!(r_exp["task"]["executor"], "codex");

    // Level 2: Uniquely located project `preferred_harness` (`pi`) beats host default (`deepseek`) & global (`codex`)
    let t_proj = Uuid::new_v4();
    let o_proj = Uuid::new_v4();
    let (c, r_proj) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": t_proj, "op_id": o_proj,
            "task_kind": "harness", "host_id": fx.host_id, "executor": "auto",
            "project_id": "proj-pi", "work_dir": &repo_str, "instruction": "level 2 project"
        })),
    )
    .await;
    assert_eq!(c, 200, "{r_proj}");
    assert_eq!(r_proj["task"]["executor"], "pi");
    let proj_done = fx.wait_op_status(t_proj, o_proj, "completed").await;
    let proj_sid = proj_done["native_session_id"].as_str().unwrap().to_string();

    // Level 3: Host default (`deepseek`) beats global default (`codex`) when directory has no project preference
    let t_host = Uuid::new_v4();
    let o_host = Uuid::new_v4();
    let (c, r_host) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": t_host, "op_id": o_host,
            "task_kind": "harness", "host_id": fx.host_id,
            "work_dir": &plain_str, "instruction": "level 3 host default"
        })),
    )
    .await;
    assert_eq!(c, 200, "{r_host}");
    assert_eq!(r_host["task"]["executor"], "deepseek");

    // Level 4: Switch host default to `auto` -> owner global default (`codex`) wins
    host.stop();
    fx.wait_host_offline().await;
    fx.configure_host(&["--pa-account", &fx.alice.id, "--pa-default-harness", "auto"])
        .await;
    let mut host = fx.start_host();
    fx.wait_host_ready().await;
    let _ = fx.refresh_caps().await;

    let t_glob = Uuid::new_v4();
    let o_glob = Uuid::new_v4();
    let (c, r_glob) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": t_glob, "op_id": o_glob,
            "task_kind": "harness", "host_id": fx.host_id,
            "work_dir": &plain_str, "instruction": "level 4 global default"
        })),
    )
    .await;
    assert_eq!(c, 200, "{r_glob}");
    assert_eq!(r_glob["task"]["executor"], "codex");

    // Level 5: Switch global default to `antigravity` (continue-only) or `auto` -> auto selects available CLI, never antigravity
    let (c, _) = put_pa(
        &fx.base,
        &fx.alice.access,
        json!({ "default_harness": "antigravity" }),
    )
    .await;
    assert_eq!(c, 200);
    let t_auto = Uuid::new_v4();
    let o_auto = Uuid::new_v4();
    let (c, r_auto) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": t_auto, "op_id": o_auto,
            "task_kind": "harness", "host_id": fx.host_id,
            "work_dir": &plain_str, "instruction": "level 5 auto"
        })),
    )
    .await;
    assert_eq!(c, 200, "{r_auto}");
    let auto_ex = r_auto["task"]["executor"].as_str().unwrap();
    assert!(matches!(auto_ex, "codex" | "pi" | "deepseek"), "{auto_ex}");

    // Continuation strictly locks original session (`pi` + `proj_sid`) regardless of default changes
    let o_cont = Uuid::new_v4();
    let (c, r_cont) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "append", "task_id": t_proj, "op_id": o_cont,
            "instruction": "continue pi strictly"
        })),
    )
    .await;
    assert_eq!(c, 200, "{r_cont}");
    let cont_done = fx.wait_op_status(t_proj, o_cont, "completed").await;
    assert_eq!(cont_done["executor"], "pi");
    assert_eq!(cont_done["native_session_id"], proj_sid);

    fx.finish_turn(&job, "ok").await;
    host.stop();

    // 3. Backup/restore v66 preserves `personal_agents.default_harness` and restores pre-0066 CSV cleanly.
    let (_bk_guard, bk_base, bk_st, _bk_files) = spawn_backup_env("pa66").await;
    let _bk_internal = spawn_pa_internal(bk_st.clone(), TEST_SERVICE_TOKEN).await;
    let bk_user = register(&bk_base, &format!("pab66_{}", uniq())).await;
    let (_, bk_model) = create_provider_and_model(
        &bk_base,
        &bk_user.access,
        "OpenAI",
        "openai_chat",
        "http://127.0.0.1:1/v1",
        "sk-bk-66",
        "gpt-4o",
        "llm",
        64_000,
    )
    .await;
    grant_models(&bk_base, &bk_user.access, &bk_user.id, &[&bk_model]).await;
    let (c, _) = put_pa(
        &bk_base,
        &bk_user.access,
        json!({ "enabled": true, "primary_model_id": &bk_model, "default_harness": "deepseek" }),
    )
    .await;
    assert_eq!(c, 200);

    let bk_name = create_and_wait_backup(&bk_base, &bk_user.access).await;
    let bk_bytes = download_backup(&bk_base, &bk_user.access, &bk_name).await;
    let res = restore_upload(&bk_base, &bk_user.access, bk_bytes.clone(), Some("RESTORE")).await;
    assert_eq!(res.status().as_u16(), 200, "{}", res.text().await.unwrap());
    let bk_user2 = login_again(&bk_base, &bk_user.username).await;
    let (c, pa_restored) = api_req(
        &bk_base,
        Some(&bk_user2.access),
        Method::GET,
        "/v1/personal-agent",
        None,
    )
    .await;
    assert_eq!(c, 200, "{pa_restored}");
    assert_eq!(pa_restored["default_harness"], "deepseek");

    // Pre-0066 backup (without `default_harness` column in personal_agents.csv) restores to `'auto'`.
    let mut entries = read_backup(&bk_bytes);
    let csv_raw = String::from_utf8(entries["db/personal_agents.csv"].clone()).unwrap();
    let lines: Vec<&str> = csv_raw.lines().collect();
    let header_cols: Vec<&str> = lines[0].split(',').collect();
    let dh_idx = header_cols
        .iter()
        .position(|c| *c == "default_harness")
        .expect("default_harness col in personal_agents.csv");
    let mut rebuilt = String::new();
    for line in &lines {
        if line.is_empty() {
            continue;
        }
        let cols: Vec<&str> = line
            .split(',')
            .enumerate()
            .filter_map(|(idx, val)| (idx != dh_idx).then_some(val))
            .collect();
        rebuilt.push_str(&cols.join(","));
        rebuilt.push('\n');
    }
    entries.insert("db/personal_agents.csv".into(), rebuilt.into_bytes());
    let pre66_bytes = write_backup(&entries);
    let res = restore_upload(&bk_base, &bk_user2.access, pre66_bytes, Some("RESTORE")).await;
    assert_eq!(res.status().as_u16(), 200, "{}", res.text().await.unwrap());
    let bk_user3 = login_again(&bk_base, &bk_user.username).await;
    let (c, pa_pre66) = api_req(
        &bk_base,
        Some(&bk_user3.access),
        Method::GET,
        "/v1/personal-agent",
        None,
    )
    .await;
    assert_eq!(c, 200, "{pa_pre66}");
    assert_eq!(pa_pre66["default_harness"], "auto");
}

#[tokio::test]
async fn personal_agent_cli_list_dir_limits_and_manual_stop_hook_binding() {
    let fx = CliE2EFixture::new("hooks", &["codex", "pi", "dsh", "claude"]).await;
    let big_dir = fx.repo_dir.join("many_files");
    std::fs::create_dir_all(&big_dir).unwrap();
    for i in 0..310 {
        std::fs::write(big_dir.join(format!("f_{i:03}.txt")), "x").unwrap();
    }
    let repo_str = fx.repo_dir.to_string_lossy().to_string();
    let big_dir_str = big_dir.to_string_lossy().to_string();
    fx.configure_host(&[
        "--pa-account",
        &fx.alice.id,
        "--pa-local-tools",
        "on",
        "--pa-approval-mode",
        "auto_read",
        "--pa-allow-root",
        &repo_str,
        "--pa-harness",
        "codex=on",
        "--pa-harness",
        "pi=on",
        "--pa-harness",
        "deepseek=on",
        "--pa-harness",
        "claude=on",
    ])
    .await;

    let mut host = fx.start_host();
    fx.wait_host_ready().await;
    let _ = fx.refresh_caps().await;

    let mut ws = open_ws(&fx.base, &fx.alice).await;
    let _ = ws_send(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": uniq(), "content": "测试 list_dir 上限与 Stop Hook" }),
    )
    .await;
    let job = fx.claim_next().await;
    let in_id = job["lease"]["input_id"].as_str().unwrap();
    let tok = job["lease"]["token"].as_str().unwrap();

    // 1. New list_dir requests enforce 1..=4 and 1..=300; valid 4/300 returns capped 300 entries + truncated=true.
    let (c, bad_depth) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": Uuid::new_v4(), "op_id": Uuid::new_v4(),
            "task_kind": "local_tool", "host_id": fx.host_id, "executor": "list_dir",
            "tool_args": { "path": &big_dir_str, "max_depth": 5 }
        })),
    )
    .await;
    assert_eq!(c, 400, "{bad_depth}");

    let (c, bad_entries) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": Uuid::new_v4(), "op_id": Uuid::new_v4(),
            "task_kind": "local_tool", "host_id": fx.host_id, "executor": "list_dir",
            "tool_args": { "path": &big_dir_str, "max_entries": 301 }
        })),
    )
    .await;
    assert_eq!(c, 400, "{bad_entries}");

    let ok_tid = Uuid::new_v4();
    let ok_oid = Uuid::new_v4();
    let (c, ok_reg) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": ok_tid, "op_id": ok_oid,
            "task_kind": "local_tool", "host_id": fx.host_id, "executor": "list_dir",
            "tool_args": { "path": &big_dir_str, "max_depth": 4, "max_entries": 300 }
        })),
    )
    .await;
    assert_eq!(c, 200, "{ok_reg}");
    let ok_done = fx.wait_op_status(ok_tid, ok_oid, "completed").await;
    assert_eq!(ok_done["events"][0]["payload"]["count"], 300);
    assert_eq!(ok_done["events"][0]["payload"]["truncated"], true);

    // 2. Legacy already-registered DB operation with max_depth=10, max_entries=500 still dispatches & executes
    //    safely clamped to host's real cap (4/300) without relaxing host-runtime!
    let leg_tid = Uuid::new_v4();
    let leg_oid = Uuid::new_v4();
    let alice_uid = Uuid::parse_str(&fx.alice.id).unwrap();
    let dm_uid = Uuid::parse_str(&fx.alice_dm).unwrap();
    sqlx::query(
        "INSERT INTO agent_tasks
             (id, owner_id, dm_id, host_id, host_name, task_kind, executor, work_dir,
              title, status, cancel_requested, approval_policy)
         VALUES ($1, $2, $3, $4, 'CliHost-hooks', 'local_tool', 'list_dir', $5,
                 'legacy list_dir 10/500', 'queued', false, 'owner')",
    )
    .bind(leg_tid)
    .bind(alice_uid)
    .bind(dm_uid)
    .bind(fx.host_id)
    .bind(&big_dir_str)
    .execute(&fx.st.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO agent_operations
             (id, task_id, owner_id, seq, kind, tool_name, status, approval_required,
              queued_while_offline, instruction, params_json, attachment_ids, request_hash, dispatch_state)
         VALUES ($1, $2, $3, 1, 'create', 'list_dir', 'queued', false, false, 'legacy', $4, $5, $6, 'idle')",
    )
    .bind(leg_oid)
    .bind(leg_tid)
    .bind(alice_uid)
    .bind(json!({ "path": &big_dir_str, "max_depth": 10, "max_entries": 500 }))
    .bind(Vec::<Uuid>::new())
    .bind("a".repeat(64))
    .execute(&fx.st.pool)
    .await
    .unwrap();
    fx.st.pa_dispatch_wake.notify_one();
    let leg_done = fx.wait_op_status(leg_tid, leg_oid, "completed").await;
    assert_eq!(leg_done["events"][0]["payload"]["count"], 300);
    assert_eq!(leg_done["events"][0]["payload"]["truncated"], true);

    // 3. Manual Stop Hook with valid full native session ID binds a resumable task & supports follow-up append;
    //    invalid prefix ID or unauthorized dir leaves legacy notification intact without binding a broken task.
    let manual_dsh_sid = "session-77777777-7777-4777-8777-777777777777";
    // Seed fake dsh session store so host follow-up resume succeeds against the exact manual session ID.
    std::fs::write(
        fx.home_dir.join("sessions_dsh.txt"),
        format!("{manual_dsh_sid}\tmanual_native_turn\n"),
    )
    .unwrap();

    let (c, hook_ok) = api_req(
        &fx.base,
        Some(&fx.machine_token),
        Method::POST,
        "/v1/harness/client/notify",
        Some(json!({
            "project": "repo",
            "title": "手动 DSH 完成",
            "content": "原生界面已完成分析",
            "harness": "DeepSeek Harness",
            "kind": "done",
            "native": {
                "conversation_id": manual_dsh_sid,
                "cwd": &repo_str,
                "turn_id": "manual-t1"
            }
        })),
    )
    .await;
    assert_eq!(c, 200, "{hook_ok}");

    // Locate the bound task by native_session_id and append a follow-up via real chat-host!
    let bound_task_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM agent_tasks WHERE owner_id = $1 AND executor = 'deepseek' AND native_session_id = $2",
    )
    .bind(alice_uid)
    .bind(manual_dsh_sid)
    .fetch_one(&fx.st.pool)
    .await
    .expect("manual DSH stop hook must create a bound task");

    let app_op = Uuid::new_v4();
    let (c, app_reg) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "append",
            "task_id": bound_task_id,
            "op_id": app_op,
            "instruction": "接着继续优化"
        })),
    )
    .await;
    assert_eq!(c, 200, "{app_reg}");
    let app_done = fx.wait_op_status(bound_task_id, app_op, "completed").await;
    let app_ev = app_done["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["operation_id"] == json!(app_op) && e["kind"] == "completed")
        .unwrap();
    assert!(
        app_ev["content"]
            .as_str()
            .unwrap()
            .contains("e2e:dsh:resume|prev=manual_native_turn"),
        "{app_ev}"
    );

    // Prefix session ID & unauthorized dir: legacy one-way notify returns 200, but NO agent_task is created!
    let (c, _) = api_req(
        &fx.base,
        Some(&fx.machine_token),
        Method::POST,
        "/v1/harness/client/notify",
        Some(json!({
            "project": "repo",
            "title": "短前缀 ID",
            "content": "旧通知仍可达",
            "harness": "Codex",
            "kind": "done",
            "native": {
                "conversation_id": "11111111",
                "cwd": &repo_str
            }
        })),
    )
    .await;
    assert_eq!(c, 200);
    let prefix_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM agent_tasks WHERE owner_id = $1 AND native_session_id = '11111111'",
    )
    .bind(alice_uid)
    .fetch_one(&fx.st.pool)
    .await
    .unwrap();
    assert_eq!(
        prefix_count, 0,
        "prefix session ID must never bind an agent_task"
    );

    let unauth_sid = "88888888-8888-4888-8888-888888888888";
    let (c, _) = api_req(
        &fx.base,
        Some(&fx.machine_token),
        Method::POST,
        "/v1/harness/client/notify",
        Some(json!({
            "project": "other",
            "title": "未授权目录",
            "content": "旧通知仍可达",
            "harness": "Claude Code",
            "kind": "done",
            "native": {
                "conversation_id": unauth_sid,
                "cwd": "C:\\unauthorized\\secret\\dir"
            }
        })),
    )
    .await;
    assert_eq!(c, 200);
    let unauth_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM agent_tasks WHERE owner_id = $1 AND native_session_id = $2",
    )
    .bind(alice_uid)
    .bind(unauth_sid)
    .fetch_one(&fx.st.pool)
    .await
    .unwrap();
    assert_eq!(
        unauth_count, 0,
        "unauthorized dir hook must never bypass local directory permissions"
    );

    // Unauthorized Chinese Windows/Unix paths & escaped file:// URI must return HTTP 200 (never 500 panic)
    // and must never bypass directory authorization.
    for (idx, bad_cwd) in [
        "C:/项目/界面",
        "/home/设计/项目",
        "file:///home/%E8%AE%BE%E8%AE%A1/%E9%A1%B9%E7%9B%AE",
    ]
    .iter()
    .enumerate()
    {
        let cn_unauth_sid = format!("88888888-8888-4888-8888-{:012}", idx + 10);
        let (c, body) = api_req(
            &fx.base,
            Some(&fx.machine_token),
            Method::POST,
            "/v1/harness/client/notify",
            Some(json!({
                "project": "中文越界",
                "title": "未授权中文路径",
                "content": "旧通知仍可达",
                "harness": "Claude Code",
                "kind": "done",
                "native": {
                    "conversation_id": &cn_unauth_sid,
                    "cwd": bad_cwd
                }
            })),
        )
        .await;
        assert_eq!(c, 200, "bad_cwd={bad_cwd} body={body}");
        let cnt: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM agent_tasks WHERE owner_id = $1 AND native_session_id = $2",
        )
        .bind(alice_uid)
        .bind(&cn_unauth_sid)
        .fetch_one(&fx.st.pool)
        .await
        .unwrap();
        assert_eq!(
            cnt, 0,
            "unauthorized Chinese path {bad_cwd} must not bind task"
        );
    }

    // Authorized Chinese subdirectory (both raw path and percent-escaped file:// URI) binds cleanly.
    let cn_sub = fx.repo_dir.join("中文").join("界面");
    std::fs::create_dir_all(&cn_sub).unwrap();
    let cn_sub_str = cn_sub.to_string_lossy().to_string();
    let cn_raw_sid = "88888888-8888-4888-8888-000000000101";
    let (c, body) = api_req(
        &fx.base,
        Some(&fx.machine_token),
        Method::POST,
        "/v1/harness/client/notify",
        Some(json!({
            "project": "中文子目录",
            "title": "已授权中文路径",
            "content": "原生完成",
            "harness": "Codex",
            "kind": "done",
            "native": {
                "conversation_id": cn_raw_sid,
                "cwd": &cn_sub_str
            }
        })),
    )
    .await;
    assert_eq!(c, 200, "{body}");
    let cn_raw_cnt: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM agent_tasks WHERE owner_id = $1 AND native_session_id = $2",
    )
    .bind(alice_uid)
    .bind(cn_raw_sid)
    .fetch_one(&fx.st.pool)
    .await
    .unwrap();
    assert_eq!(cn_raw_cnt, 1, "authorized Chinese path must bind task");

    let mut uri_prefix = fx.repo_dir.to_string_lossy().replace('\\', "/");
    if !uri_prefix.starts_with('/') {
        uri_prefix.insert(0, '/');
    }
    let cn_file_uri = format!(
        "file://{}/%E4%B8%AD%E6%96%87/%E7%95%8C%E9%9D%A2",
        uri_prefix.trim_end_matches('/')
    );
    let cn_uri_sid = "88888888-8888-4888-8888-000000000102";
    let (c, body) = api_req(
        &fx.base,
        Some(&fx.machine_token),
        Method::POST,
        "/v1/harness/client/notify",
        Some(json!({
            "project": "中文URI",
            "title": "已授权中文URI",
            "content": "原生完成",
            "harness": "Codex",
            "kind": "done",
            "native": {
                "conversation_id": cn_uri_sid,
                "cwd": &cn_file_uri
            }
        })),
    )
    .await;
    assert_eq!(c, 200, "uri={cn_file_uri} body={body}");
    let cn_uri_cnt: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM agent_tasks WHERE owner_id = $1 AND native_session_id = $2",
    )
    .bind(alice_uid)
    .bind(cn_uri_sid)
    .fetch_one(&fx.st.pool)
    .await
    .unwrap();
    assert_eq!(
        cn_uri_cnt, 1,
        "authorized escaped Chinese file URI must bind task"
    );

    fx.finish_turn(&job, "done").await;
    host.stop();
}

#[tokio::test]
async fn personal_agent_t11a_cli_dual_report_race_and_managed_correlation() {
    let fx = CliE2EFixture::new("t11a_race", &["codex", "pi", "dsh", "claude"]).await;
    let alice_uid = Uuid::parse_str(&fx.alice.id).unwrap();
    let repo_str = fx.repo_dir.to_string_lossy().to_string();

    fx.configure_host(&[
        "--pa-account",
        &fx.alice.id,
        "--pa-harness",
        "codex=on",
        "--pa-harness",
        "pi=on",
        "--pa-harness",
        "deepseek=on",
        "--pa-harness",
        "claude=on",
        "--pa-allow-root",
        &repo_str,
    ])
    .await;
    std::fs::write(fx.home_dir.join("record_managed_env.flag"), "1").unwrap();
    // 让 codex 在退出前暂停 900ms，精准复现「CLI 退出前 Hook 先到达，随后进程正常退出回报同一 UUID」双路竞态。
    std::fs::write(fx.home_dir.join("delay_codex.txt"), "900").unwrap();

    let mut host = fx.start_host();
    fx.wait_host_ready().await;

    let mut ws = open_ws(&fx.base, &fx.alice).await;
    let _ = ws_send(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": format!("cm-race-{}", uniq()), "content": "启动 codex 任务" }),
    )
    .await;
    let job = fx.claim_next().await;
    let task_id = Uuid::new_v4();
    let op_id = Uuid::new_v4();
    let (c, created) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(job["lease"]["token"].as_str().unwrap()),
        Method::POST,
        &format!(
            "/internal/agent/inputs/{}/tasks/operate",
            job["lease"]["input_id"].as_str().unwrap()
        ),
        Some(json!({
            "kind": "create",
            "task_id": task_id,
            "op_id": op_id,
            "task_kind": "harness",
            "host_id": fx.host_id,
            "executor": "codex",
            "work_dir": &repo_str,
            "instruction": "race check"
        })),
    )
    .await;
    assert_eq!(c, 200, "{created}");
    fx.finish_turn(&job, "已派发 Codex").await;

    // 等待宿主真正启动 codex 子进程并拿到 dispatched 回执。
    fx.wait_op_status(task_id, op_id, "running").await;

    // 在 codex 退出前，模拟受校验的 approval Hook 带着新会话 UUID + managed_task_id + managed_op_id 先到：
    // 必须绑定到同一个 create 任务（绝不另建第 2 个手动任务），且随后的进程退出不得报 native_session_conflict！
    let expected_codex_sid = "11111111-1111-4111-8111-000000000001";
    let (c, apr_hook) = api_req(
        &fx.base,
        Some(&fx.machine_token),
        Method::POST,
        "/v1/harness/client/notify",
        Some(json!({
            "project": "repo",
            "title": "需要审批 · Shell",
            "content": "允许执行？",
            "harness": "Codex",
            "kind": "approval",
            "native": {
                "conversation_id": expected_codex_sid,
                "cwd": &repo_str,
                "approval_id": "apr-codex-1",
                "managed_task_id": task_id,
                "managed_op_id": op_id,
                "event_id": "hk-codex-apr-1"
            }
        })),
    )
    .await;
    assert_eq!(c, 200, "{apr_hook}");
    assert_eq!(apr_hook["routed"], "personal_agent");
    assert_eq!(apr_hook["task_id"], task_id.to_string());
    assert_eq!(apr_hook["operation_id"], op_id.to_string());
    assert_eq!(apr_hook["created_task"], false);

    // 等待 codex 进程正常退出，宿主回报同一 UUID -> 原任务必须 completed（不能因重复原生 ID 变 failed）。
    let done_task = fx.wait_op_status(task_id, op_id, "completed").await;
    assert_eq!(done_task["status"], "completed");
    assert_eq!(done_task["native_session_id"], expected_codex_sid);

    // 确认子进程确实收到了全部 4 个非敏感 CHAT_PA_MANAGED_* 关联环境变量。
    let env_raw = std::fs::read_to_string(fx.home_dir.join("managed_env_codex.json")).unwrap();
    let env_json: Value = serde_json::from_str(&env_raw).unwrap();
    assert_eq!(env_json["exec"], "1");
    assert_eq!(env_json["executor"], "codex");
    assert_eq!(env_json["task_id"], task_id.to_string());
    assert_eq!(env_json["op_id"], op_id.to_string());

    // 若迟到的旧脚本 done Hook 再携带同一 managed_op_id 到达，必须去重归并且绝不建第 2 个任务。
    let (c, late_done) = api_req(
        &fx.base,
        Some(&fx.machine_token),
        Method::POST,
        "/v1/harness/client/notify",
        Some(json!({
            "project": "repo",
            "title": "迟到完成",
            "content": "stale done",
            "harness": "Codex",
            "kind": "done",
            "native": {
                "conversation_id": expected_codex_sid,
                "cwd": &repo_str,
                "managed_task_id": task_id,
                "managed_op_id": op_id,
                "event_id": "hk-codex-late-done"
            }
        })),
    )
    .await;
    assert_eq!(c, 200, "{late_done}");
    assert_eq!(late_done["duplicate"], true);
    assert_eq!(late_done["task_id"], task_id.to_string());

    let task_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM agent_tasks WHERE owner_id = $1")
            .bind(alice_uid)
            .fetch_one(&fx.st.pool)
            .await
            .unwrap();
    assert_eq!(
        task_count, 1,
        "dual-report race must result in exactly 1 task"
    );

    // 确认其余 3 家（pi / deepseek / claude）同样给子进程注入 CHAT_PA_MANAGED_*。
    for (exec, bin_key) in [("pi", "pi"), ("deepseek", "dsh"), ("claude", "claude")] {
        let _ = ws_send(
            &mut ws,
            &fx.alice_dm,
            json!({ "client_msg_id": format!("cm-{exec}-{}", uniq()), "content": format!("run {exec}") }),
        )
        .await;
        // 消费前面可能残余的 device_event 直到拿到本条消息
        let msg_job = loop {
            let j = fx.claim_next().await;
            if j["input"]["source_kind"] == "message" {
                break j;
            }
            fx.finish_turn(&j, "ok").await;
        };
        let tid = Uuid::new_v4();
        let oid = Uuid::new_v4();
        let (c, r) = internal_req(
            &fx.internal,
            Some(TEST_SERVICE_TOKEN),
            Some(msg_job["lease"]["token"].as_str().unwrap()),
            Method::POST,
            &format!(
                "/internal/agent/inputs/{}/tasks/operate",
                msg_job["lease"]["input_id"].as_str().unwrap()
            ),
            Some(json!({
                "kind": "create",
                "task_id": tid,
                "op_id": oid,
                "task_kind": "harness",
                "host_id": fx.host_id,
                "executor": exec,
                "work_dir": &repo_str,
                "instruction": "env check"
            })),
        )
        .await;
        assert_eq!(c, 200, "{r}");
        fx.finish_turn(&msg_job, "dispatched").await;
        fx.wait_op_status(tid, oid, "completed").await;
        let dumped: Value = serde_json::from_str(
            &std::fs::read_to_string(fx.home_dir.join(format!("managed_env_{bin_key}.json")))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(dumped["exec"], "1", "{exec}: {dumped}");
        assert_eq!(dumped["executor"], exec, "{exec}: {dumped}");
        assert_eq!(dumped["task_id"], tid.to_string(), "{exec}: {dumped}");
        assert_eq!(dumped["op_id"], oid.to_string(), "{exec}: {dumped}");
    }

    host.stop();
}

/// CLI（Codex/Pi）实发指令与附件投递对齐留痕 + 主 Agent 事后按需索取本机产物（截图+安装包/报告）
/// 的真实端到端生产通路（internal fetch -> chat-host pa_upload_artifact -> host-ops/artifacts -> 私聊附件消息）、
/// 幂等重放、越界/敏感路径/device_event/关直接工具/ask 审批与存储配额拦截。
#[tokio::test]
async fn personal_agent_cli_delivered_instruction_and_on_demand_artifact_fetch() {
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    let fx = CliE2EFixture::new("t11b_art", &["codex", "pi"]).await;
    let bob = register(&fx.base, &format!("clia_bob_{}", uniq())).await;
    let other_root = fx._work.0.join("other-allowed");
    std::fs::create_dir_all(&other_root).unwrap();
    let dist_dir = fx.repo_dir.join("dist");
    std::fs::create_dir_all(&dist_dir).unwrap();
    let shot_path = dist_dir.join("preview.png");
    let pkg_path = dist_dir.join("app-release.zip");
    let env_path = fx.repo_dir.join(".env");
    let other_file = other_root.join("unrelated.txt");
    let pkg_bytes = b"PK\x03\x04fake-installer-archive-content-0123456789".to_vec();
    std::fs::write(&shot_path, TINY_PNG).unwrap();
    std::fs::write(&pkg_path, &pkg_bytes).unwrap();
    std::fs::write(&env_path, b"SECRET_KEY=topsecret").unwrap();
    std::fs::write(&other_file, b"unrelated").unwrap();

    let repo_str = fx.repo_dir.to_string_lossy().to_string();
    let other_str = other_root.to_string_lossy().to_string();
    fx.configure_host(&[
        "--pa-account",
        &fx.alice.id,
        "--pa-local-tools",
        "on",
        "--pa-approval-mode",
        "auto_read",
        "--pa-allow-root",
        &repo_str,
        "--pa-allow-root",
        &other_str,
        "--pa-harness",
        "codex=on",
        "--pa-harness",
        "pi=on",
    ])
    .await;

    let mut host = fx.start_host();
    fx.wait_host_ready().await;
    let _ = fx.refresh_caps().await;

    // 上传图片 + 文本两个附件，验证 Codex 同时记录 cli_flag_image + stdin_attachment_block 以及实发 verbatim 指令。
    let upload_dm = |name: &'static str, mime: &'static str, bytes: Vec<u8>| {
        let base = fx.base.clone();
        let dm = fx.alice_dm.clone();
        let tok = fx.alice.access.clone();
        async move {
            let form = reqwest::multipart::Form::new()
                .text("conversation_id", dm)
                .part(
                    "file",
                    reqwest::multipart::Part::bytes(bytes)
                        .file_name(name)
                        .mime_str(mime)
                        .unwrap(),
                );
            let r: Value = http()
                .post(format!("{base}/v1/files"))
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
    let img_att = upload_dm("mock.png", "image/png", TINY_PNG.to_vec()).await;
    let txt_att = upload_dm("spec.txt", "text/plain", b"build spec".to_vec()).await;

    let mut ws = open_ws(&fx.base, &fx.alice).await;
    let m1 = ws_send(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": uniq(), "content": "帮我构建并保留原样指令" }),
    )
    .await;
    let m1_id = m1["id"].as_str().unwrap().to_string();
    let j1 = fx.claim_next().await;
    let in1 = j1["lease"]["input_id"].as_str().unwrap();
    let tok1 = j1["lease"]["token"].as_str().unwrap();
    let task_id = Uuid::new_v4();
    let op_id = Uuid::new_v4();
    let raw_instr = "  执行构建任务\r\n保留两空格  ";
    let (c, reg) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok1),
        Method::POST,
        &format!("/internal/agent/inputs/{in1}/tasks/operate"),
        Some(json!({
            "kind": "create",
            "task_id": task_id,
            "op_id": op_id,
            "source_message_id": &m1_id,
            "task_kind": "harness",
            "host_id": fx.host_id,
            "executor": "codex",
            "work_dir": &repo_str,
            "instruction": raw_instr,
            "attachment_ids": [&img_att, &txt_att],
            "verbatim": true
        })),
    )
    .await;
    assert_eq!(c, 200, "{reg}");
    fx.finish_turn(&j1, "已提交 Codex 构建").await;
    let _ = fx.wait_op_status(task_id, op_id, "completed").await;

    // 确认 GET /messages/{m1}/detail 完整记录了 Codex 实际发出的 stdin（含非图片附件的 [Chat Attachments]）与两类投递方式。
    let (c, d1) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::GET,
        &format!("/v1/personal-agent/messages/{m1_id}/detail"),
        None,
    )
    .await;
    assert_eq!(c, 200, "{d1}");
    let deliv = d1["operation"]["delivered_instruction"].as_str().unwrap();
    assert!(deliv.starts_with(raw_instr));
    assert!(deliv.contains("[Chat Attachments]"));
    assert!(deliv.contains("spec.txt"));
    assert!(
        !deliv.contains("mock.png"),
        "codex image goes via --image, not stdin block"
    );
    let deliv_atts = d1["operation"]["delivered_attachments"].as_array().unwrap();
    assert_eq!(deliv_atts.len(), 2);
    assert_eq!(deliv_atts[0]["delivery"], "cli_flag_image");
    assert_eq!(deliv_atts[1]["delivery"], "stdin_attachment_block");

    // 1. 消费完成 device_event 轮次，并验证 device_event 轮次严禁调用 /artifacts/fetch。
    let j_ev = fx.claim_next().await;
    assert_eq!(j_ev["input"]["source_kind"], "device_event");
    let ev_in = j_ev["lease"]["input_id"].as_str().unwrap();
    let ev_tok = j_ev["lease"]["token"].as_str().unwrap();
    let (c, ev_denied) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(ev_tok),
        Method::POST,
        &format!("/internal/agent/inputs/{ev_in}/tasks/{task_id}/artifacts/fetch"),
        Some(json!({ "path": shot_path.to_string_lossy() })),
    )
    .await;
    assert_eq!(c, 403, "{ev_denied}");
    assert_eq!(ev_denied["code"], "device_event_artifact_fetch_denied");
    fx.finish_turn(&j_ev, "构建完成").await;

    // 2. 主人事后发新消息索取截图与安装包：走真实 chat-host `pa_upload_artifact` + `/host-ops/{task_id}/artifacts`。
    let _ = ws_send(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": uniq(), "content": "把刚才生成的预览截图和安装包发给我" }),
    )
    .await;
    let j_fetch = fx.claim_next().await;
    let fetch_in = j_fetch["lease"]["input_id"].as_str().unwrap();
    let fetch_tok = j_fetch["lease"]["token"].as_str().unwrap();
    let upload_key_shot = Uuid::new_v4();

    // 越界（虽在另一个 allowed_root 内但不在原任务目录）与敏感路径 .env 必须被拒绝。
    let (c, out_scope) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(fetch_tok),
        Method::POST,
        &format!("/internal/agent/inputs/{fetch_in}/tasks/{task_id}/artifacts/fetch"),
        Some(json!({ "path": other_file.to_string_lossy() })),
    )
    .await;
    assert_eq!(c, 403, "{out_scope}");
    assert_eq!(out_scope["code"], "path_outside_task_scope");

    let (c, env_denied) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(fetch_tok),
        Method::POST,
        &format!("/internal/agent/inputs/{fetch_in}/tasks/{task_id}/artifacts/fetch"),
        Some(json!({ "path": env_path.to_string_lossy() })),
    )
    .await;
    assert_eq!(c, 403, "{env_denied}");
    assert_eq!(env_denied["code"], "sensitive_path");

    // 真实提取原图截图与安装包压缩包。
    let (c, f_shot) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(fetch_tok),
        Method::POST,
        &format!("/internal/agent/inputs/{fetch_in}/tasks/{task_id}/artifacts/fetch"),
        Some(json!({
            "path": shot_path.to_string_lossy(),
            "operation_id": op_id,
            "client_upload_id": upload_key_shot
        })),
    )
    .await;
    assert_eq!(c, 200, "{f_shot}");
    assert_eq!(f_shot["replayed"], false);
    assert_eq!(f_shot["mime"], "image/png");
    assert_eq!(f_shot["width"], 1);
    assert_eq!(f_shot["height"], 1);
    let shot_att_id = f_shot["attachment_id"].as_str().unwrap().to_string();
    let shot_msg_id = f_shot["message_id"].as_str().unwrap().to_string();

    // 同 client_upload_id 重试严格幂等，不重复上传或发送消息。
    let (c, f_shot_dup) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(fetch_tok),
        Method::POST,
        &format!("/internal/agent/inputs/{fetch_in}/tasks/{task_id}/artifacts/fetch"),
        Some(json!({
            "path": shot_path.to_string_lossy(),
            "operation_id": op_id,
            "client_upload_id": upload_key_shot
        })),
    )
    .await;
    assert_eq!(c, 200, "{f_shot_dup}");
    assert_eq!(f_shot_dup["replayed"], true);
    assert_eq!(f_shot_dup["attachment_id"], shot_att_id);
    assert_eq!(f_shot_dup["message_id"], shot_msg_id);

    let (c, f_pkg) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(fetch_tok),
        Method::POST,
        &format!("/internal/agent/inputs/{fetch_in}/tasks/{task_id}/artifacts/fetch"),
        Some(json!({
            "path": pkg_path.to_string_lossy(),
            "operation_id": op_id,
            "client_upload_id": Uuid::new_v4()
        })),
    )
    .await;
    assert_eq!(c, 200, "{f_pkg}");
    assert_eq!(f_pkg["mime"], "application/zip");
    let pkg_att_id = f_pkg["attachment_id"].as_str().unwrap().to_string();
    let pkg_msg_id = f_pkg["message_id"].as_str().unwrap().to_string();

    // 验证主人可经由 /v1/files/{id} 读回精确原字节，Bob 404，详情与任务列表均关联双产物。
    let dl_shot = http()
        .get(format!("{}/v1/files/{shot_att_id}", fx.base))
        .header("authorization", authz(&fx.alice.access))
        .send()
        .await
        .unwrap();
    assert_eq!(dl_shot.status().as_u16(), 200);
    assert_eq!(dl_shot.bytes().await.unwrap().as_ref(), TINY_PNG);

    let dl_pkg = http()
        .get(format!("{}/v1/files/{pkg_att_id}", fx.base))
        .header("authorization", authz(&fx.alice.access))
        .send()
        .await
        .unwrap();
    assert_eq!(dl_pkg.status().as_u16(), 200);
    assert_eq!(dl_pkg.bytes().await.unwrap().as_ref(), pkg_bytes.as_slice());

    assert_eq!(
        http()
            .get(format!("{}/v1/files/{pkg_att_id}", fx.base))
            .header("authorization", authz(&bob.access))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        404
    );

    let (c, d_pkg) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::GET,
        &format!("/v1/personal-agent/messages/{pkg_msg_id}/detail"),
        None,
    )
    .await;
    assert_eq!(c, 200, "{d_pkg}");
    assert_eq!(d_pkg["link_source"], "artifact_message");
    assert_eq!(d_pkg["task_id"], task_id.to_string());
    assert_eq!(d_pkg["artifacts"].as_array().unwrap().len(), 2);

    let task_now = fx.get_task(task_id).await;
    assert_eq!(task_now["artifacts"].as_array().unwrap().len(), 2);

    // 3. 当设备关闭直接工具或处于 ask 审批模式时，必须明确拒绝提取并反馈缺失能力。
    host.stop();
    fx.wait_host_offline().await;
    fx.configure_host(&["--pa-account", &fx.alice.id, "--pa-local-tools", "off"])
        .await;
    let mut host_off = fx.start_host();
    fx.wait_host_ready().await;
    let _ = fx.refresh_caps().await;

    let (c, off_err) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(fetch_tok),
        Method::POST,
        &format!("/internal/agent/inputs/{fetch_in}/tasks/{task_id}/artifacts/fetch"),
        Some(json!({ "path": pkg_path.to_string_lossy(), "client_upload_id": Uuid::new_v4() })),
    )
    .await;
    assert_eq!(c, 403, "{off_err}");
    assert_eq!(off_err["code"], "local_tools_disabled");

    host_off.stop();
    fx.wait_host_offline().await;
    fx.configure_host(&[
        "--pa-account",
        &fx.alice.id,
        "--pa-local-tools",
        "on",
        "--pa-approval-mode",
        "ask",
    ])
    .await;
    let mut host_ask = fx.start_host();
    fx.wait_host_ready().await;
    let _ = fx.refresh_caps().await;

    let (c, ask_err) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(fetch_tok),
        Method::POST,
        &format!("/internal/agent/inputs/{fetch_in}/tasks/{task_id}/artifacts/fetch"),
        Some(json!({ "path": pkg_path.to_string_lossy(), "client_upload_id": Uuid::new_v4() })),
    )
    .await;
    assert_eq!(c, 403, "{ask_err}");
    assert_eq!(ask_err["code"], "approval_required");

    host_ask.stop();
}
