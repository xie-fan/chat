use super::*;
use crate::personal_agent::{
    api_req, create_provider_and_model, ensure_chat_host_binary, grant_models, internal_req,
    open_ws, put_pa, spawn_pa_internal, ChildGuard, TempDirGuard, TEST_SERVICE_TOKEN,
};
use reqwest::Method;
use std::path::PathBuf;
use std::sync::OnceLock;
use uuid::Uuid;

fn ensure_version_stub_binary() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir =
            std::env::temp_dir().join(format!("chat-pa-async-version-stub-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("stub.rs");
        let exe = if cfg!(windows) {
            dir.join("version_stub.exe")
        } else {
            dir.join("version_stub")
        };
        std::fs::write(
            &src,
            r#"fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version") {
        println!("codex 0.180.0-isolated-stub");
        return;
    }
    eprintln!("isolated stub refuses real execution");
    std::process::exit(1);
}
"#,
        )
        .unwrap();
        let out = std::process::Command::new("rustc")
            .args(["--edition=2021", "-O", "-o"])
            .arg(&exe)
            .arg(&src)
            .output()
            .expect("compile isolated version_stub");
        assert!(
            out.status.success(),
            "rustc version_stub failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        exe
    })
    .clone()
}

struct AsyncHostFixture {
    _db: testdb::TempDb,
    _work: TempDirGuard,
    base: String,
    internal: String,
    st: chat_server::state::SharedState,
    alice: TestUser,
    bob: TestUser,
    alice_dm: String,
    bob_dm: String,
    chat_host_bin: PathBuf,
    host_data_dir: PathBuf,
    home_dir: PathBuf,
    cli_bin_dir: PathBuf,
    sandbox_dir: PathBuf,
    host_id: Uuid,
}

impl AsyncHostFixture {
    async fn new(tag: &str) -> Self {
        let chat_host_bin = ensure_chat_host_binary();
        let work = TempDirGuard(
            std::env::temp_dir().join(format!("chat-pa-async-{tag}-{}", Uuid::new_v4().simple())),
        );
        let host_data_dir = work.0.join("host-data");
        let home_dir = work.0.join("home");
        let cli_bin_dir = work.0.join("cli-bin");
        let sandbox_dir = work.0.join("sandbox");
        std::fs::create_dir_all(&host_data_dir).unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();
        std::fs::create_dir_all(&cli_bin_dir).unwrap();
        std::fs::create_dir_all(&sandbox_dir).unwrap();

        let (db, base, st) = spawn_named_state(&format!("chat_it_pa_async_{tag}_{}", uniq())).await;
        let internal = spawn_pa_internal(st.clone(), TEST_SERVICE_TOKEN).await;
        chat_server::personal_agent::spawn_task_dispatcher(st.clone());

        let alice = register(&base, &format!("paa_{}", uniq())).await;
        let bob = register(&base, &format!("pab_{}", uniq())).await;
        let (_, model_id) = create_provider_and_model(
            &base,
            &alice.access,
            "OpenAI",
            "openai_chat",
            "http://127.0.0.1:1/v1",
            "sk-test-pa-async",
            "gpt-4o",
            "llm",
            64_000,
        )
        .await;
        grant_models(&base, &alice.access, &alice.id, &[&model_id]).await;
        grant_models(&base, &alice.access, &bob.id, &[&model_id]).await;
        let (c, a_pa) = put_pa(
            &base,
            &alice.access,
            json!({ "enabled": true, "primary_model_id": &model_id }),
        )
        .await;
        assert_eq!(c, 200, "{a_pa}");
        let (c, b_pa) = put_pa(
            &base,
            &bob.access,
            json!({ "enabled": true, "primary_model_id": &model_id }),
        )
        .await;
        assert_eq!(c, 200, "{b_pa}");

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
                &format!("RealHost-{tag}"),
                "--pa-home-dir",
                home_dir.to_str().unwrap(),
                "--pa-cli-path",
                cli_bin_dir.to_str().unwrap(),
                "--no-run",
            ])
            .output()
            .await
            .expect("run chat-host --pair");
        assert!(
            pair_out.status.success(),
            "pair failed: stderr={}",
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

        Self {
            _db: db,
            _work: work,
            base,
            internal,
            st,
            alice,
            bob,
            alice_dm: a_pa["dm_id"].as_str().unwrap().to_string(),
            bob_dm: b_pa["dm_id"].as_str().unwrap().to_string(),
            chat_host_bin,
            host_data_dir,
            home_dir,
            cli_bin_dir,
            sandbox_dir,
            host_id,
        }
    }

    fn install_isolated_codex_stub(&self) {
        let src = ensure_version_stub_binary();
        let dst = if cfg!(windows) {
            self.cli_bin_dir.join("codex.exe")
        } else {
            self.cli_bin_dir.join("codex")
        };
        std::fs::copy(&src, &dst).expect("copy isolated codex stub");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755));
        }
    }

    async fn configure_host(&self, args: &[&str]) {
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
            .args(args)
            .arg("--no-run")
            .output()
            .await
            .expect("configure chat-host");
        assert!(
            out.status.success(),
            "configure chat-host failed: stderr={}",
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
        panic!("real chat-host did not become online & reconciled in time");
    }

    async fn wait_host_offline(&self) {
        for _ in 0..120 {
            if !self.st.acp_hosts.contains_key(&self.host_id) {
                return;
            }
            tokio::time::sleep(Dur::from_millis(50)).await;
        }
        panic!("real chat-host did not disconnect in time");
    }

    async fn claim_next(&self, owner: &TestUser) -> Value {
        for _ in 0..120 {
            let (c, resp) = internal_req(
                &self.internal,
                Some(TEST_SERVICE_TOKEN),
                None,
                Method::POST,
                "/internal/agent/claim",
                Some(json!({ "worker_id": "it-pa-async", "owner_id": owner.id })),
            )
            .await;
            assert_eq!(c, 200, "{resp}");
            if resp["claimed"] == true {
                return resp["job"].clone();
            }
            tokio::time::sleep(Dur::from_millis(50)).await;
        }
        panic!("no claimable input for {}", owner.username);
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

    async fn get_task(&self, user: &TestUser, task_id: Uuid) -> Value {
        let (c, body) = api_req(
            &self.base,
            Some(&user.access),
            Method::GET,
            &format!("/v1/personal-agent/tasks/{task_id}"),
            None,
        )
        .await;
        assert_eq!(c, 200, "{body}");
        body
    }

    async fn wait_task_status(&self, user: &TestUser, task_id: Uuid, want: &str) -> Value {
        for _ in 0..200 {
            let t = self.get_task(user, task_id).await;
            if t["status"].as_str() == Some(want) {
                return t;
            }
            tokio::time::sleep(Dur::from_millis(50)).await;
        }
        let last = self.get_task(user, task_id).await;
        panic!("task {task_id} did not reach status={want}, last={last}");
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
}

/// 1. 真实桌面宿主异步直调闭环：开关校验、幂等重放/异参冲突、异步读文件回传 + outbox ACK + device_event、
///    主人真实审批（绑定 task/op/approval_id，未批不执行、错号拒收、审批后执行一次、拒绝即取消）、
///    未接入 Harness 明确保留未启动原因且不误投缺少 native_session_id 的后续 append、以及关闭本机开关后阻断执行。
#[tokio::test]
async fn personal_agent_async_direct_tools_switch_idempotency_approval_and_harness_stub() {
    let fx = AsyncHostFixture::new("e2e").await;
    let sample_file = fx.sandbox_dir.join("notes.txt");
    let approved_file = fx.sandbox_dir.join("approved.txt");
    let rejected_file = fx.sandbox_dir.join("rejected.txt");
    std::fs::write(&sample_file, "real-async-content\nline-two\n").unwrap();

    let sandbox_str = fx.sandbox_dir.to_string_lossy().to_string();
    fx.configure_host(&[
        "--pa-account",
        &fx.alice.id,
        "--pa-local-tools",
        "on",
        "--pa-approval-mode",
        "auto_read",
        "--pa-allow-root",
        &sandbox_str,
        "--pa-harness",
        "codex=on",
    ])
    .await;

    let mut host_proc = fx.start_host();
    fx.wait_host_ready().await;

    // 刷新并落库实时能力快照
    let cap = chat_server::personal_agent::query_host_capabilities(
        &fx.st,
        Uuid::parse_str(&fx.alice.id).unwrap(),
        fx.host_id,
    )
    .await
    .unwrap();
    assert_eq!(cap["local_tools_enabled"], true);

    let mut ws = open_ws(&fx.base, &fx.alice).await;
    let _ = ws_send(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": uniq(), "content": "帮我读 notes.txt 并测试审批与 codex" }),
    )
    .await;
    let job = fx.claim_next(&fx.alice).await;
    let in_id = job["lease"]["input_id"].as_str().unwrap();
    let tok = job["lease"]["token"].as_str().unwrap();

    // A. 异步只读工具 read_file：登记立即返回 queued -> 后台派发器 15s 接单 -> 真实宿主异步执行 -> outbox 回传 + ACK -> device_event
    let read_task_id = Uuid::new_v4();
    let read_op_id = Uuid::new_v4();
    let (c, reg) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create",
            "task_id": read_task_id,
            "op_id": read_op_id,
            "task_kind": "local_tool",
            "host_id": fx.host_id,
            "executor": "read_file",
            "tool_args": { "path": sample_file.to_string_lossy() }
        })),
    )
    .await;
    assert_eq!(c, 200, "{reg}");
    assert_eq!(reg["operation"]["status"], "queued");

    let completed = fx
        .wait_task_status(&fx.alice, read_task_id, "completed")
        .await;
    assert!(completed["operations"][0]["receipt_id"].is_string());
    assert_eq!(completed["operations"][0]["dispatch_state"], "accepted");
    assert_eq!(completed["events"].as_array().unwrap().len(), 1);
    assert!(completed["events"][0]["content"]
        .as_str()
        .unwrap()
        .contains("real-async-content"));

    // 验证宿主 SQLite 幂等重放与异参冲突
    let alice_id = Uuid::parse_str(&fx.alice.id).unwrap();
    let gv: i64 = sqlx::query_scalar("SELECT grants_version FROM acp_hosts WHERE id = $1")
        .bind(fx.host_id)
        .fetch_one(&fx.st.pool)
        .await
        .unwrap();
    let replay = fx
        .raw_host_rpc(
            "pa_op_submit",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": fx.host_id,
                "requester_user_id": alice_id,
                "grants_version": gv,
                "task_id": read_task_id,
                "operation_id": read_op_id,
                "kind": "create",
                "task_kind": "local_tool",
                "executor": "read_file",
                "instruction": completed["operations"][0]["instruction"],
                "params": completed["operations"][0]["params"],
                "attachment_ids": [],
                "work_dir": completed["work_dir"]
            }),
        )
        .await
        .unwrap();
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["status"], "completed");

    let conflict = fx
        .raw_host_rpc(
            "pa_op_submit",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": fx.host_id,
                "requester_user_id": alice_id,
                "grants_version": gv,
                "task_id": read_task_id,
                "operation_id": read_op_id,
                "kind": "create",
                "task_kind": "local_tool",
                "executor": "read_file",
                "instruction": "tampered",
                "params": { "path": sample_file.to_string_lossy(), "start_line": 2 },
                "attachment_ids": []
            }),
        )
        .await
        .unwrap_err();
    assert!(conflict.starts_with("operation_conflict:"), "{conflict}");

    // B. 审批链路：write_file 在 auto_read 下进入 waiting + approval_id，未批绝不落盘
    let wf_task_id = Uuid::new_v4();
    let wf_op_id = Uuid::new_v4();
    let (c, wf_reg) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create",
            "task_id": wf_task_id,
            "op_id": wf_op_id,
            "task_kind": "local_tool",
            "host_id": fx.host_id,
            "executor": "write_file",
            "tool_args": { "path": approved_file.to_string_lossy(), "content": "approved-once" }
        })),
    )
    .await;
    assert_eq!(c, 200, "{wf_reg}");
    assert_eq!(wf_reg["operation"]["status"], "waiting");
    assert_eq!(wf_reg["operation"]["approval_required"], true);
    assert_eq!(wf_reg["operation"]["approval_status"], "pending");
    let approval_id = wf_reg["operation"]["approval_id"]
        .as_str()
        .unwrap()
        .to_string();

    fx.st.pa_dispatch_wake.notify_one();
    tokio::time::sleep(Dur::from_millis(250)).await;
    assert!(
        !approved_file.exists(),
        "write_file MUST NOT execute before owner approval"
    );

    // 错误 approval_id 与他人账号均被拒
    let (c, bad_appr) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        &format!("/v1/personal-agent/tasks/{wf_task_id}/actions"),
        Some(
            json!({ "action": "approve", "operation_id": wf_op_id, "approval_id": Uuid::new_v4() }),
        ),
    )
    .await;
    assert_eq!(c, 409, "{bad_appr}");
    assert_eq!(bad_appr["code"], "approval_mismatch");

    let (c, bob_appr) = api_req(
        &fx.base,
        Some(&fx.bob.access),
        Method::POST,
        &format!("/v1/personal-agent/tasks/{wf_task_id}/actions"),
        Some(json!({ "action": "approve", "operation_id": wf_op_id, "approval_id": &approval_id })),
    )
    .await;
    assert_eq!(c, 404, "{bob_appr}");

    // 主人明确同意后真实宿主执行落盘，重复 approve 幂等，事后 reject 返回 409
    let (c, ok_appr) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        &format!("/v1/personal-agent/tasks/{wf_task_id}/actions"),
        Some(json!({ "action": "approve", "operation_id": wf_op_id, "approval_id": &approval_id })),
    )
    .await;
    assert_eq!(c, 200, "{ok_appr}");
    assert_eq!(ok_appr["operation"]["approval_status"], "approved");

    let (c, replay_appr) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        &format!("/v1/personal-agent/tasks/{wf_task_id}/actions"),
        Some(json!({ "action": "approve", "operation_id": wf_op_id, "approval_id": &approval_id })),
    )
    .await;
    assert_eq!(c, 200, "{replay_appr}");
    assert_eq!(replay_appr["replayed"], true);

    let (c, late_rej) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        &format!("/v1/personal-agent/tasks/{wf_task_id}/actions"),
        Some(json!({ "action": "reject", "operation_id": wf_op_id, "approval_id": &approval_id })),
    )
    .await;
    assert_eq!(c, 409, "{late_rej}");

    let wf_done = fx
        .wait_task_status(&fx.alice, wf_task_id, "completed")
        .await;
    assert_eq!(
        std::fs::read_to_string(&approved_file).unwrap(),
        "approved-once"
    );
    assert_eq!(wf_done["events"].as_array().unwrap().len(), 1);

    // 重复投递同一完成事件必须幂等去重，不再产生新的 device_event
    let ev0 = &wf_done["events"][0];
    let dup = chat_server::personal_agent::ingest_host_task_event(
        &fx.st,
        fx.host_id,
        chat_server::personal_agent::HostTaskEventIn {
            task_id: wf_task_id,
            operation_id: Some(wf_op_id),
            external_event_id: ev0["external_event_id"].as_str().unwrap().to_string(),
            kind: ev0["kind"].as_str().unwrap().to_string(),
            native_session_id: None,
            native_turn_id: None,
            summary: ev0["summary"].as_str().unwrap().to_string(),
            content: ev0["content"].as_str().unwrap().to_string(),
            artifacts: ev0["artifacts"].clone(),
            payload: ev0["payload"].clone(),
            occurred_at: None,
        },
    )
    .await
    .unwrap();
    assert!(dup.duplicate);

    // 主人拒绝审批：操作取消且绝不写盘
    let rej_task_id = Uuid::new_v4();
    let rej_op_id = Uuid::new_v4();
    let (c, rej_reg) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create",
            "task_id": rej_task_id,
            "op_id": rej_op_id,
            "task_kind": "local_tool",
            "host_id": fx.host_id,
            "executor": "write_file",
            "tool_args": { "path": rejected_file.to_string_lossy(), "content": "must-not-write" }
        })),
    )
    .await;
    assert_eq!(c, 200, "{rej_reg}");
    let rej_aid = rej_reg["operation"]["approval_id"].as_str().unwrap();
    let (c, rej_resp) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        &format!("/v1/personal-agent/tasks/{rej_task_id}/actions"),
        Some(json!({ "action": "reject", "operation_id": rej_op_id, "approval_id": rej_aid, "reason": "不需要写" })),
    )
    .await;
    assert_eq!(c, 200, "{rej_resp}");
    assert_eq!(rej_resp["task"]["status"], "canceled");
    assert_eq!(rej_resp["operation"]["approval_status"], "rejected");
    assert!(!rejected_file.exists());

    // C. 隔离 PATH 下未安装 codex 时明确报 unavailable（409 harness_unavailable）；
    //    安装隔离 stub 但目标目录非 Git 仓库时，宿主清晰保留 not_started 原因且绝不并发错投缺少 native_session_id 的 append
    let codex_cap_missing = cap["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == "codex")
        .unwrap();
    assert_eq!(codex_cap_missing["installed"], false);
    assert_eq!(codex_cap_missing["available"], false);
    assert_eq!(codex_cap_missing["unavailable_code"], "cli_not_installed");

    let (c, unavail) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create",
            "task_id": Uuid::new_v4(),
            "op_id": Uuid::new_v4(),
            "task_kind": "harness",
            "host_id": fx.host_id,
            "executor": "codex",
            "work_dir": &sandbox_str,
            "instruction": "检查代码"
        })),
    )
    .await;
    assert_eq!(c, 409, "{unavail}");
    assert_eq!(unavail["code"], "harness_unavailable");

    fx.install_isolated_codex_stub();
    let cap_stub =
        chat_server::personal_agent::query_host_capabilities(&fx.st, alice_id, fx.host_id)
            .await
            .unwrap();
    let codex_cap_ok = cap_stub["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == "codex")
        .unwrap();
    assert_eq!(codex_cap_ok["installed"], true);
    assert_eq!(codex_cap_ok["available"], true);

    let h_task_id = Uuid::new_v4();
    let h_op1_id = Uuid::new_v4();
    let h_op2_id = Uuid::new_v4();
    let (c, h1) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create",
            "task_id": h_task_id,
            "op_id": h_op1_id,
            "task_kind": "harness",
            "host_id": fx.host_id,
            "executor": "codex",
            "work_dir": &sandbox_str,
            "instruction": "检查代码"
        })),
    )
    .await;
    assert_eq!(c, 200, "{h1}");
    let (c, h2) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "append",
            "task_id": h_task_id,
            "op_id": h_op2_id,
            "instruction": "紧跟追加指令"
        })),
    )
    .await;
    assert_eq!(c, 200, "{h2}");

    // 等待 op1 收到宿主明确的 codex_untrusted_directory 未启动失败事件（未触发任何真实进程）
    let mut h_view = Value::Null;
    for _ in 0..160 {
        let t = fx.get_task(&fx.alice, h_task_id).await;
        if t["operations"][0]["status"] == "failed" {
            h_view = t;
            break;
        }
        tokio::time::sleep(Dur::from_millis(50)).await;
    }
    assert_eq!(h_view["operations"][0]["status"], "failed", "{h_view}");
    assert_eq!(
        h_view["events"][0]["payload"]["reason_code"],
        "codex_untrusted_directory"
    );
    assert_eq!(h_view["events"][0]["payload"]["not_started"], true);
    // 无 native_session_id 时，op2 绝不可被错投到宿主
    tokio::time::sleep(Dur::from_millis(250)).await;
    let h_after = fx.get_task(&fx.alice, h_task_id).await;
    assert!(h_after["native_session_id"].is_null());
    assert!(h_after["operations"][1]["receipt_at"].is_null());
    assert_eq!(h_after["operations"][1]["dispatch_state"], "idle");

    // 结束首轮输入后，可以领到 device_event 主动汇报（read_file 内容直达主代理上下文）
    fx.finish_turn(&job, "已登记").await;
    let ev_job = fx.claim_next(&fx.alice).await;
    assert_eq!(ev_job["input"]["source_kind"], "device_event");
    assert!(ev_job["input"]["device_event"]["content"]
        .as_str()
        .unwrap_or("")
        .contains("real-async-content"));
    fx.finish_turn(&ev_job, "已汇报").await;

    // D. 关闭本机开关后重新上线：本机工具被阻断
    host_proc.stop();
    fx.wait_host_offline().await;
    fx.configure_host(&["--pa-account", &fx.alice.id, "--pa-local-tools", "off"])
        .await;
    let mut host_proc2 = fx.start_host();
    fx.wait_host_ready().await;
    let cap_off =
        chat_server::personal_agent::query_host_capabilities(&fx.st, alice_id, fx.host_id)
            .await
            .unwrap();
    assert_eq!(cap_off["local_tools_enabled"], false);
    host_proc2.stop();
}

/// 2. 离线排队（无 TTL）、离线取消绝不执行、上线后只读直续、写操作与部分完成 Harness 进入可验证一次性待核对事件、
///    以及运行中命令的真实取消（未停前不误报 canceled，进程树终止后才收敛为 canceled）。
#[tokio::test]
async fn personal_agent_async_offline_queue_cancel_race_and_reconnect_recovery() {
    let fx = AsyncHostFixture::new("offline").await;
    let read_target = fx.sandbox_dir.join("offline_read.txt");
    let canceled_file = fx.sandbox_dir.join("canceled_offline.txt");
    let resumed_file = fx.sandbox_dir.join("resumed_after_reconcile.txt");
    std::fs::write(&read_target, "offline-readable-ok").unwrap();

    let sandbox_str = fx.sandbox_dir.to_string_lossy().to_string();
    fx.install_isolated_codex_stub();
    fx.configure_host(&[
        "--pa-account",
        &fx.alice.id,
        "--pa-local-tools",
        "on",
        "--pa-approval-mode",
        "allow_all",
        "--pa-allow-root",
        &sandbox_str,
        "--pa-harness",
        "codex=on",
    ])
    .await;

    // 先短暂上线同步一次快照，随后离线制造真实离线队列场景
    let mut host_boot = fx.start_host();
    fx.wait_host_ready().await;
    let alice_id = Uuid::parse_str(&fx.alice.id).unwrap();
    let _ = chat_server::personal_agent::query_host_capabilities(&fx.st, alice_id, fx.host_id)
        .await
        .unwrap();
    host_boot.stop();
    fx.wait_host_offline().await;

    let mut ws = open_ws(&fx.base, &fx.alice).await;
    let _ = ws_send(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": uniq(), "content": "离线派发多个任务" }),
    )
    .await;
    let job = fx.claim_next(&fx.alice).await;
    let in_id = job["lease"]["input_id"].as_str().unwrap();
    let tok = job["lease"]["token"].as_str().unwrap();

    // 1) 离线只读查询（重连应直接续做）
    let ro_task = Uuid::new_v4();
    let ro_op = Uuid::new_v4();
    let (c, r) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": ro_task, "op_id": ro_op,
            "task_kind": "local_tool", "host_id": fx.host_id, "executor": "read_file",
            "tool_args": { "path": read_target.to_string_lossy() }
        })),
    )
    .await;
    assert_eq!(c, 200, "{r}");
    assert_eq!(r["operation"]["queued_while_offline"], true);

    // 2) 离线写文件并立即取消（上线后绝不执行）
    let can_task = Uuid::new_v4();
    let can_op = Uuid::new_v4();
    assert_eq!(
        internal_req(
            &fx.internal,
            Some(TEST_SERVICE_TOKEN),
            Some(tok),
            Method::POST,
            &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
            Some(json!({
                "kind": "create", "task_id": can_task, "op_id": can_op,
                "task_kind": "local_tool", "host_id": fx.host_id, "executor": "write_file",
                "tool_args": { "path": canceled_file.to_string_lossy(), "content": "never" }
            })),
        )
        .await
        .0,
        200
    );
    let (c, can_resp) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        &format!("/v1/personal-agent/tasks/{can_task}/actions"),
        Some(json!({ "action": "cancel", "reason": "离线取消" })),
    )
    .await;
    assert_eq!(c, 200, "{can_resp}");
    assert_eq!(can_resp["task"]["status"], "canceled");

    // 3) 离线写文件（allow_all 下排队，上线后进入 offline_reconnect 待核对）
    let wf_task = Uuid::new_v4();
    let wf_op = Uuid::new_v4();
    let (c, r) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": wf_task, "op_id": wf_op,
            "task_kind": "local_tool", "host_id": fx.host_id, "executor": "write_file",
            "tool_args": { "path": resumed_file.to_string_lossy(), "content": "after-reconcile" }
        })),
    )
    .await;
    assert_eq!(c, 200, "{r}");
    assert_eq!(r["operation"]["queued_while_offline"], true);

    // 4) 部分完成 Harness：seq=1 已完成且已绑定 native_session_id，离线追加 seq=2
    let part_task = Uuid::new_v4();
    let part_op1 = Uuid::new_v4();
    let part_op2 = Uuid::new_v4();
    assert_eq!(
        internal_req(
            &fx.internal,
            Some(TEST_SERVICE_TOKEN),
            Some(tok),
            Method::POST,
            &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
            Some(json!({
                "kind": "create", "task_id": part_task, "op_id": part_op1,
                "task_kind": "harness", "host_id": fx.host_id, "executor": "codex",
                "work_dir": &sandbox_str, "instruction": "步骤一"
            })),
        )
        .await
        .0,
        200
    );
    // 模拟步骤一在断线前已完成
    chat_server::personal_agent::ingest_host_task_event(
        &fx.st,
        fx.host_id,
        chat_server::personal_agent::HostTaskEventIn {
            task_id: part_task,
            operation_id: Some(part_op1),
            external_event_id: format!("pa:{part_op1}:final"),
            kind: "completed".into(),
            native_session_id: Some("sess-partial-1".into()),
            native_turn_id: Some("turn-1".into()),
            summary: "步骤一已完成".into(),
            content: "done 1".into(),
            artifacts: json!([]),
            payload: json!({}),
            occurred_at: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        internal_req(
            &fx.internal,
            Some(TEST_SERVICE_TOKEN),
            Some(tok),
            Method::POST,
            &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
            Some(json!({
                "kind": "append", "task_id": part_task, "op_id": part_op2,
                "instruction": "步骤二：检查剩余项"
            })),
        )
        .await
        .0,
        200
    );
    fx.finish_turn(&job, "已离线排队").await;
    // 消费步骤一完成产生的普通 device_event
    let ev_step1 = fx.claim_next(&fx.alice).await;
    assert_eq!(ev_step1["input"]["source_kind"], "device_event");
    fx.finish_turn(&ev_step1, "步骤一完成").await;

    // 重新启动真实宿主上线！
    let mut host_live = fx.start_host();
    fx.wait_host_ready().await;

    // 只读查询直接自动续做完成
    let ro_done = fx.wait_task_status(&fx.alice, ro_task, "completed").await;
    assert!(ro_done["events"][0]["content"]
        .as_str()
        .unwrap()
        .contains("offline-readable-ok"));
    assert!(
        !canceled_file.exists(),
        "canceled offline op must never run"
    );

    // 写操作与部分完成 Harness 均进入 waiting + awaiting_reconcile (offline_reconnect)，未核对前绝不执行
    let wf_wait = fx.wait_task_status(&fx.alice, wf_task, "waiting").await;
    assert_eq!(
        wf_wait["operations"][0]["dispatch_state"],
        "awaiting_reconcile"
    );
    assert_eq!(
        wf_wait["operations"][0]["reconcile_reason"],
        "offline_reconnect"
    );
    assert!(!resumed_file.exists());

    let part_wait = fx.wait_task_status(&fx.alice, part_task, "waiting").await;
    assert_eq!(part_wait["operations"][0]["status"], "completed"); // seq=1 绝不重复
    assert_eq!(
        part_wait["operations"][1]["dispatch_state"],
        "awaiting_reconcile"
    );
    assert_eq!(
        part_wait["operations"][1]["reconcile_reason"],
        "offline_reconnect"
    );

    // 逐条领取 device_event，分别验证：
    // - wf_task: 禁写工具、禁错 op 越权、禁 local_tool adjust、一次 continue 后真实执行落盘、第二次决策 409
    // - part_task: 一次 mark_completed 后整任务 completed 且 seq=1 未重复
    let mut handled_wf = false;
    let mut handled_part = false;
    for _ in 0..4 {
        if handled_wf && handled_part {
            break;
        }
        let ev_job = fx.claim_next(&fx.alice).await;
        let ev_in = ev_job["lease"]["input_id"].as_str().unwrap();
        let ev_tok = ev_job["lease"]["token"].as_str().unwrap();
        let rec = &ev_job["input"]["device_event"]["reconcile"];
        if rec.is_null() {
            fx.finish_turn(&ev_job, "ack").await;
            continue;
        }
        let rec_task = rec["task_id"].as_str().unwrap();
        let rec_op = rec["operation_id"].as_str().unwrap();

        // 常规写工具在 device_event 轮次仍严格禁止
        let (c, denied) = internal_req(
            &fx.internal,
            Some(TEST_SERVICE_TOKEN),
            Some(ev_tok),
            Method::POST,
            &format!("/internal/agent/inputs/{ev_in}/tasks/operate"),
            Some(json!({
                "kind": "create", "task_id": Uuid::new_v4(), "op_id": Uuid::new_v4(),
                "task_kind": "local_tool", "host_id": fx.host_id, "executor": "list_dir",
                "tool_args": { "path": &sandbox_str }
            })),
        )
        .await;
        assert_eq!(c, 403, "{denied}");

        if rec_task == wf_task.to_string() {
            assert_eq!(rec_op, wf_op.to_string());
            // 跨 operation 越权必须 403
            let (c, cross) = internal_req(
                &fx.internal,
                Some(TEST_SERVICE_TOKEN),
                Some(ev_tok),
                Method::POST,
                &format!("/internal/agent/inputs/{ev_in}/tasks/reconcile"),
                Some(json!({ "task_id": part_task, "operation_id": part_op2, "decision": "continue" })),
            )
            .await;
            assert_eq!(c, 403, "{cross}");
            // local_tool 不允许 adjust
            let (c, bad_adj) = internal_req(
                &fx.internal,
                Some(TEST_SERVICE_TOKEN),
                Some(ev_tok),
                Method::POST,
                &format!("/internal/agent/inputs/{ev_in}/tasks/reconcile"),
                Some(json!({ "task_id": wf_task, "operation_id": wf_op, "decision": "adjust", "adjusted_instruction": "x" })),
            )
            .await;
            assert_eq!(c, 400, "{bad_adj}");
            // 合法一次 continue
            let (c, ok_cont) = internal_req(
                &fx.internal,
                Some(TEST_SERVICE_TOKEN),
                Some(ev_tok),
                Method::POST,
                &format!("/internal/agent/inputs/{ev_in}/tasks/reconcile"),
                Some(json!({ "task_id": wf_task, "operation_id": wf_op, "decision": "continue" })),
            )
            .await;
            assert_eq!(c, 200, "{ok_cont}");
            assert_eq!(ok_cont["operation"]["reconcile_status"], "continued");
            // 同一待核对操作第二次决定必须 409
            let (c, dup_dec) = internal_req(
                &fx.internal,
                Some(TEST_SERVICE_TOKEN),
                Some(ev_tok),
                Method::POST,
                &format!("/internal/agent/inputs/{ev_in}/tasks/reconcile"),
                Some(json!({ "task_id": wf_task, "operation_id": wf_op, "decision": "mark_completed" })),
            )
            .await;
            assert_eq!(c, 409, "{dup_dec}");
            handled_wf = true;
        } else if rec_task == part_task.to_string() {
            assert_eq!(rec_op, part_op2.to_string());
            let (c, ok_done) = internal_req(
                &fx.internal,
                Some(TEST_SERVICE_TOKEN),
                Some(ev_tok),
                Method::POST,
                &format!("/internal/agent/inputs/{ev_in}/tasks/reconcile"),
                Some(json!({
                    "task_id": part_task,
                    "operation_id": part_op2,
                    "decision": "mark_completed",
                    "summary": "离线期间目标已过时，无需继续"
                })),
            )
            .await;
            assert_eq!(c, 200, "{ok_done}");
            assert_eq!(ok_done["task"]["status"], "completed");
            handled_part = true;
        }
        fx.finish_turn(&ev_job, "核对完成").await;
    }
    assert!(handled_wf && handled_part);

    let wf_done = fx.wait_task_status(&fx.alice, wf_task, "completed").await;
    assert_eq!(wf_done["status"], "completed");
    assert_eq!(
        std::fs::read_to_string(&resumed_file).unwrap(),
        "after-reconcile"
    );

    // 5) 运行中命令取消：未停止前绝不误报 canceled，宿主真实杀掉进程树后才收敛为 canceled
    let mut ws_cmd = open_ws(&fx.base, &fx.alice).await;
    let _ = ws_send(
        &mut ws_cmd,
        &fx.alice_dm,
        json!({ "client_msg_id": uniq(), "content": "跑一个长命令测试取消" }),
    )
    .await;
    // 排空前面可能残留的 device_event，直到领到新的 message 输入
    let cmd_job = loop {
        let j = fx.claim_next(&fx.alice).await;
        if j["input"]["source_kind"] == "message" {
            break j;
        }
        fx.finish_turn(&j, "ack").await;
    };
    let cmd_in = cmd_job["lease"]["input_id"].as_str().unwrap();
    let cmd_tok = cmd_job["lease"]["token"].as_str().unwrap();

    let slow_cmd = if cfg!(windows) {
        "Start-Sleep -Seconds 15"
    } else {
        "sleep 15"
    };
    let cmd_task = Uuid::new_v4();
    let cmd_op = Uuid::new_v4();
    let (c, r) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(cmd_tok),
        Method::POST,
        &format!("/internal/agent/inputs/{cmd_in}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": cmd_task, "op_id": cmd_op,
            "task_kind": "local_tool", "host_id": fx.host_id, "executor": "run_command",
            "tool_args": { "command": slow_cmd, "cwd": &sandbox_str, "timeout_secs": 30 }
        })),
    )
    .await;
    assert_eq!(c, 200, "{r}");

    let running = fx.wait_task_status(&fx.alice, cmd_task, "running").await;
    assert!(running["operations"][0]["receipt_at"].is_string());

    let started_cancel = std::time::Instant::now();
    let (c, cancel_res) = api_req(
        &fx.base,
        Some(&fx.alice.access),
        Method::POST,
        &format!("/v1/personal-agent/tasks/{cmd_task}/actions"),
        Some(json!({ "action": "cancel", "operation_id": cmd_op, "reason": "中止慢命令" })),
    )
    .await;
    assert_eq!(c, 200, "{cancel_res}");
    // 关键断言：提交取消请求当下，绝不能伪造已停止（status 保持 running，cancel_requested=true）
    assert_eq!(cancel_res["task"]["status"], "running", "{cancel_res}");
    assert_eq!(cancel_res["task"]["cancel_requested"], true);

    let canceled = fx.wait_task_status(&fx.alice, cmd_task, "canceled").await;
    assert_eq!(canceled["cancel_requested"], false);
    assert!(
        started_cancel.elapsed() < Dur::from_secs(8),
        "real process tree cancel should finish quickly, took {:?}",
        started_cancel.elapsed()
    );

    // 6) 执行中网络断线：保留已接单回执事实，命令在断线期间于宿主执行完成并落入 outbox，
    //    宿主自动重连后服务端先按原 operation_id 查 pa_op_status 并与重传 outbox 幂等去重，副作用仅执行一次。
    let dc_marker = fx.sandbox_dir.join("disconnect_once.log");
    let dc_cmd = if cfg!(windows) {
        format!(
            "Start-Sleep -Milliseconds 900; Add-Content -LiteralPath '{}' -Value 'DONE'",
            dc_marker.display()
        )
    } else {
        format!("sleep 0.9 && echo DONE >> '{}'", dc_marker.display())
    };
    let dc_task = Uuid::new_v4();
    let dc_op = Uuid::new_v4();
    let (c, r) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(cmd_tok),
        Method::POST,
        &format!("/internal/agent/inputs/{cmd_in}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": dc_task, "op_id": dc_op,
            "task_kind": "local_tool", "host_id": fx.host_id, "executor": "run_command",
            "tool_args": { "command": dc_cmd, "cwd": &sandbox_str, "timeout_secs": 20 }
        })),
    )
    .await;
    assert_eq!(c, 200, "{r}");

    let dc_running = fx.wait_task_status(&fx.alice, dc_task, "running").await;
    let orig_receipt = dc_running["operations"][0]["receipt_id"]
        .as_str()
        .unwrap()
        .to_string();
    let before_dc_conn = fx.st.acp_hosts.get(&fx.host_id).unwrap().conn_id;

    // 服务端主动断开当前宿主 WS（模拟网络中断，宿主进程继续运行并在离线期完成命令）
    {
        let conn = fx.st.acp_hosts.get(&fx.host_id).unwrap();
        let _ = conn.ctrl_tx.try_send(chat_server::state::ConnMsg::Shutdown(
            json!({ "type": "error", "error": "simulated_disconnect" }).to_string(),
        ));
    }
    fx.wait_host_offline().await;
    // 断线期间必须完整保留已接单回执事实
    let during_dc = fx.get_task(&fx.alice, dc_task).await;
    assert_eq!(during_dc["operations"][0]["receipt_id"], orig_receipt);
    assert_eq!(during_dc["operations"][0]["dispatch_state"], "accepted");

    // 等待宿主自动重连并完成重连核对 + outbox 重传收敛
    fx.wait_host_ready().await;
    assert_ne!(
        fx.st.acp_hosts.get(&fx.host_id).unwrap().conn_id,
        before_dc_conn
    );
    let dc_done = fx.wait_task_status(&fx.alice, dc_task, "completed").await;
    assert_eq!(dc_done["operations"][0]["receipt_id"], orig_receipt);
    assert_eq!(dc_done["events"].as_array().unwrap().len(), 1);
    let dc_lines: Vec<String> = std::fs::read_to_string(&dc_marker)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(dc_lines, vec!["DONE".to_string()]);

    fx.finish_turn(&cmd_job, "done").await;
    host_live.stop();
}

/// 3. 宿主执行副作用期间崩溃重启：重启后绝不重做副作用（计数文件只写一次），转为 uncertain + waiting 告知主人，
///    且禁止模型自动恢复；同时验证撤权后离线/待派发操作被阻断、旧连接回复拒收。
#[tokio::test]
async fn personal_agent_async_host_crash_uncertain_no_redo_revocation_and_stale_conn() {
    let fx = AsyncHostFixture::new("crash").await;
    let counter_file = fx.sandbox_dir.join("side_effect_counter.log");
    let sandbox_str = fx.sandbox_dir.to_string_lossy().to_string();
    let alice_id = Uuid::parse_str(&fx.alice.id).unwrap();

    fx.configure_host(&[
        "--pa-account",
        &fx.alice.id,
        "--pa-local-tools",
        "on",
        "--pa-approval-mode",
        "allow_all",
        "--pa-allow-root",
        &sandbox_str,
    ])
    .await;

    let mut host_proc = fx.start_host();
    fx.wait_host_ready().await;
    let _ = chat_server::personal_agent::query_host_capabilities(&fx.st, alice_id, fx.host_id)
        .await
        .unwrap();

    let mut ws = open_ws(&fx.base, &fx.alice).await;
    let _ = ws_send(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": uniq(), "content": "执行一次有副作用的命令" }),
    )
    .await;
    let job = fx.claim_next(&fx.alice).await;
    let in_id = job["lease"]["input_id"].as_str().unwrap();
    let tok = job["lease"]["token"].as_str().unwrap();

    let crash_task = Uuid::new_v4();
    let crash_op = Uuid::new_v4();
    let cmd = if cfg!(windows) {
        format!(
            "Add-Content -LiteralPath '{}' -Value 'RUN'; Start-Sleep -Seconds 4",
            counter_file.display()
        )
    } else {
        format!("echo RUN >> '{}' && sleep 4", counter_file.display())
    };
    let (c, reg) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": crash_task, "op_id": crash_op,
            "task_kind": "local_tool", "host_id": fx.host_id, "executor": "run_command",
            "tool_args": { "command": cmd, "cwd": &sandbox_str, "timeout_secs": 30 }
        })),
    )
    .await;
    assert_eq!(c, 200, "{reg}");

    // 等到副作用文件真正写入第一行（证明命令已经执行了外部副作用且仍在运行）
    let mut saw_effect = false;
    for _ in 0..160 {
        if let Ok(content) = std::fs::read_to_string(&counter_file) {
            if content.lines().count() >= 1 {
                saw_effect = true;
                break;
            }
        }
        tokio::time::sleep(Dur::from_millis(50)).await;
    }
    assert!(
        saw_effect,
        "side effect marker file was not written before crash"
    );

    // 强杀 chat-host 模拟进程崩溃，并保留旧 conn_id 验证旧连接回复拒收
    let old_conn_id = fx.st.acp_hosts.get(&fx.host_id).unwrap().conn_id;
    host_proc.stop();
    fx.wait_host_offline().await;

    // 同一 data_dir 重启真实 chat-host：启动恢复必须将中断的副作用操作转为 uncertain，绝不重做！
    let mut host_restarted = fx.start_host();
    fx.wait_host_ready().await;
    let new_conn_id = fx.st.acp_hosts.get(&fx.host_id).unwrap().conn_id;
    assert_ne!(old_conn_id, new_conn_id);

    let unc_task = fx.wait_task_status(&fx.alice, crash_task, "waiting").await;
    assert_eq!(
        unc_task["operations"][0]["dispatch_state"],
        "awaiting_reconcile"
    );
    assert_eq!(
        unc_task["operations"][0]["reconcile_reason"],
        "host_restarted_uncertain"
    );

    fx.finish_turn(&job, "等待状态确认").await;
    let ev_job = fx.claim_next(&fx.alice).await;
    assert_eq!(ev_job["input"]["source_kind"], "device_event");
    let rec = &ev_job["input"]["device_event"]["reconcile"];
    assert_eq!(rec["reason"], "host_restarted_uncertain");
    assert_eq!(rec["allowed_decisions"], json!([]));

    // 禁止主代理对 host_restarted_uncertain 自动继续（必须 403 告知主人）
    let ev_in = ev_job["lease"]["input_id"].as_str().unwrap();
    let ev_tok = ev_job["lease"]["token"].as_str().unwrap();
    let (c, blocked) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(ev_tok),
        Method::POST,
        &format!("/internal/agent/inputs/{ev_in}/tasks/reconcile"),
        Some(json!({ "task_id": crash_task, "operation_id": crash_op, "decision": "continue" })),
    )
    .await;
    assert_eq!(c, 403, "{blocked}");
    assert_eq!(blocked["code"], "reconcile_requires_owner");
    fx.finish_turn(&ev_job, "已如实告知主人状态不明").await;

    // 额外等待并核对副作用计数文件：严格只有 1 行，绝无重复执行！
    tokio::time::sleep(Dur::from_millis(600)).await;
    let lines: Vec<String> = std::fs::read_to_string(&counter_file)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines.len(),
        1,
        "side effect MUST NOT repeat across crash/restart, lines={lines:?}"
    );

    // 撤权阻断验证：授 Bob operator -> 离线登记 Bob 操作 -> 撤销 Bob 权限 -> 重连后 Bob 操作失败不落盘
    let bob_file = fx.sandbox_dir.join("bob_revoked.txt");
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::PUT,
            &format!("/v1/acp/hosts/{}/grants/{}", fx.host_id, fx.bob.id),
            Some(json!({ "role": "operator" })),
        )
        .await
        .0,
        200
    );
    host_restarted.stop();
    fx.wait_host_offline().await;
    fx.configure_host(&[
        "--pa-account",
        &fx.bob.id,
        "--pa-local-tools",
        "on",
        "--pa-approval-mode",
        "allow_all",
        "--pa-allow-root",
        &sandbox_str,
    ])
    .await;
    let mut host_bob_sync = fx.start_host();
    fx.wait_host_ready().await;
    let bob_id = Uuid::parse_str(&fx.bob.id).unwrap();
    let _ = chat_server::personal_agent::query_host_capabilities(&fx.st, bob_id, fx.host_id)
        .await
        .unwrap();
    host_bob_sync.stop();
    fx.wait_host_offline().await;

    let mut ws_b = open_ws(&fx.base, &fx.bob).await;
    let _ = ws_send(
        &mut ws_b,
        &fx.bob_dm,
        json!({ "client_msg_id": uniq(), "content": "离线让宿主机写文件" }),
    )
    .await;
    let job_b = fx.claim_next(&fx.bob).await;
    let in_b = job_b["lease"]["input_id"].as_str().unwrap();
    let tok_b = job_b["lease"]["token"].as_str().unwrap();
    let bob_task = Uuid::new_v4();
    let bob_op = Uuid::new_v4();
    let (c, r) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok_b),
        Method::POST,
        &format!("/internal/agent/inputs/{in_b}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": bob_task, "op_id": bob_op,
            "task_kind": "local_tool", "host_id": fx.host_id, "executor": "write_file",
            "tool_args": { "path": bob_file.to_string_lossy(), "content": "revoked-should-not-write" }
        })),
    )
    .await;
    assert_eq!(c, 200, "{r}");

    // 离线期间撤销 Bob 权限
    assert_eq!(
        api_req(
            &fx.base,
            Some(&fx.alice.access),
            Method::DELETE,
            &format!("/v1/acp/hosts/{}/grants/{}", fx.host_id, fx.bob.id),
            None,
        )
        .await
        .0,
        204
    );

    let mut host_after_revoke = fx.start_host();
    fx.wait_host_ready().await;

    let bob_failed = fx.wait_task_status(&fx.bob, bob_task, "failed").await;
    assert_eq!(bob_failed["operations"][0]["status"], "failed");
    assert!(!bob_file.exists(), "revoked operator op must never execute");

    fx.finish_turn(&job_b, "done").await;
    host_after_revoke.stop();
}

/// 4. 0065 增量迁移的备份/恢复往返（v65 全字段保留 + pre-0065 v64 旧备份兼容恢复）。
#[tokio::test]
async fn personal_agent_async_backup_restore_v65_and_pre65_compat() {
    let (_guard, base, st, _files_dir) = spawn_backup_env("pa65").await;
    let internal = spawn_pa_internal(st.clone(), TEST_SERVICE_TOKEN).await;
    let alice = register(&base, &format!("pab65_{}", uniq())).await;
    let (_, model_id) = create_provider_and_model(
        &base,
        &alice.access,
        "OpenAI",
        "openai_chat",
        "http://127.0.0.1:1/v1",
        "sk-bk-65",
        "gpt-4o",
        "llm",
        64_000,
    )
    .await;
    grant_models(&base, &alice.access, &alice.id, &[&model_id]).await;
    let (_, pa) = put_pa(
        &base,
        &alice.access,
        json!({ "enabled": true, "primary_model_id": &model_id }),
    )
    .await;
    let dm = pa["dm_id"].as_str().unwrap();

    let (_, pair) = api_req(
        &base,
        Some(&alice.access),
        Method::POST,
        "/v1/acp/hosts/pair-local",
        Some(json!({ "install_id": Uuid::new_v4(), "host_name": "BkHost65" })),
    )
    .await;
    let host_id = Uuid::parse_str(pair["host_id"].as_str().unwrap()).unwrap();
    sqlx::query(
        "INSERT INTO agent_host_snapshots
             (host_id, user_id, local_tools_enabled, approval_mode, default_harness,
              harnesses_json, projects_json, capabilities_json)
         VALUES ($1, $2, true, 'auto_read', 'codex', '[]'::jsonb, '[]'::jsonb, $3)",
    )
    .bind(host_id)
    .bind(Uuid::parse_str(&alice.id).unwrap())
    .bind(json!({ "allowed_roots": ["/srv/bk65"] }))
    .execute(&st.pool)
    .await
    .unwrap();

    let mut ws = open_ws(&base, &alice).await;
    let _ = ws_send(
        &mut ws,
        dm,
        json!({ "client_msg_id": uniq(), "content": "测试 0065 备份恢复" }),
    )
    .await;
    let (_, claim) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({ "worker_id": "bk65", "owner_id": &alice.id })),
    )
    .await;
    let in_id = claim["job"]["lease"]["input_id"].as_str().unwrap();
    let tok = claim["job"]["lease"]["token"].as_str().unwrap();

    let task_id = Uuid::new_v4();
    let op_id = Uuid::new_v4();
    let (c, reg) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": task_id, "op_id": op_id,
            "task_kind": "local_tool", "host_id": host_id, "executor": "write_file",
            "tool_args": { "path": "/srv/bk65/a.txt", "content": "v65-data" }
        })),
    )
    .await;
    assert_eq!(c, 200, "{reg}");
    let approval_id = reg["operation"]["approval_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(reg["operation"]["queued_while_offline"], true);
    assert_eq!(reg["operation"]["approval_status"], "pending");

    // 1. 完整 v65 备份/恢复往返：0065 新增列完整保留
    let bk_name = create_and_wait_backup(&base, &alice.access).await;
    let bk_bytes = download_backup(&base, &alice.access, &bk_name).await;
    let res = restore_upload(&base, &alice.access, bk_bytes.clone(), Some("RESTORE")).await;
    assert_eq!(res.status().as_u16(), 200, "{}", res.text().await.unwrap());

    let alice2 = login_again(&base, &alice.username).await;
    let (c, restored) = api_req(
        &base,
        Some(&alice2.access),
        Method::GET,
        &format!("/v1/personal-agent/tasks/{task_id}"),
        None,
    )
    .await;
    assert_eq!(c, 200, "{restored}");
    assert_eq!(restored["operations"][0]["approval_id"], approval_id);
    assert_eq!(restored["operations"][0]["approval_status"], "pending");
    assert_eq!(restored["operations"][0]["queued_while_offline"], true);
    assert_eq!(restored["operations"][0]["dispatch_state"], "idle");

    // 2. 模拟 pre-0065（v64）旧备份：从 db/agent_operations.csv 剔除 0065 新增 13 列，
    //    校验恢复到 v65 schema 时所有旧行自动落回安全默认值。
    fn strip_csv_columns(csv_text: &str, drop_cols: &std::collections::HashSet<&str>) -> String {
        fn parse_csv_rows(input: &str) -> Vec<Vec<String>> {
            let mut rows = Vec::new();
            let mut row = Vec::new();
            let mut field = String::new();
            let mut in_quotes = false;
            let mut chars = input.chars().peekable();
            while let Some(c) = chars.next() {
                if in_quotes {
                    if c == '"' {
                        if chars.peek() == Some(&'"') {
                            chars.next();
                            field.push('"');
                        } else {
                            in_quotes = false;
                        }
                    } else {
                        field.push(c);
                    }
                } else {
                    match c {
                        '"' => in_quotes = true,
                        ',' => {
                            row.push(std::mem::take(&mut field));
                        }
                        '\r' => {}
                        '\n' => {
                            row.push(std::mem::take(&mut field));
                            if !(row.len() == 1 && row[0].is_empty()) {
                                rows.push(std::mem::take(&mut row));
                            } else {
                                row.clear();
                            }
                        }
                        _ => field.push(c),
                    }
                }
            }
            if !field.is_empty() || !row.is_empty() {
                row.push(field);
                rows.push(row);
            }
            rows
        }
        fn format_csv_field(f: &str) -> String {
            if f.contains(',') || f.contains('"') || f.contains('\n') || f.contains('\r') {
                format!("\"{}\"", f.replace('"', "\"\""))
            } else {
                f.to_string()
            }
        }
        let rows = parse_csv_rows(csv_text);
        assert!(!rows.is_empty(), "agent_operations.csv should not be empty");
        let keep: Vec<usize> = rows[0]
            .iter()
            .enumerate()
            .filter_map(|(i, col)| (!drop_cols.contains(col.as_str())).then_some(i))
            .collect();
        let mut out = String::new();
        for r in &rows {
            let line: Vec<String> = keep
                .iter()
                .map(|&i| format_csv_field(r.get(i).map(String::as_str).unwrap_or("")))
                .collect();
            out.push_str(&line.join(","));
            out.push('\n');
        }
        out
    }

    let mut entries = read_backup(&bk_bytes);
    let mut manifest: Value = serde_json::from_slice(&entries["manifest.json"]).unwrap();
    manifest["migration_version"] = json!(64);
    entries.insert(
        "manifest.json".into(),
        serde_json::to_vec(&manifest).unwrap(),
    );

    let csv_raw = String::from_utf8(entries["db/agent_operations.csv"].clone()).unwrap();
    let v65_cols: std::collections::HashSet<&str> = [
        "dispatch_state",
        "dispatch_conn_id",
        "dispatch_instance_id",
        "dispatch_restore_epoch",
        "dispatch_started_at",
        "queued_while_offline",
        "approval_id",
        "approval_status",
        "approval_decided_by",
        "approval_decided_at",
        "reconcile_status",
        "reconcile_reason",
        "reconcile_event_id",
    ]
    .into_iter()
    .collect();
    entries.insert(
        "db/agent_operations.csv".into(),
        strip_csv_columns(&csv_raw, &v65_cols).into_bytes(),
    );
    let pre65_backup = write_backup(&entries);

    let res = restore_upload(&base, &alice2.access, pre65_backup, Some("RESTORE")).await;
    assert_eq!(res.status().as_u16(), 200, "{}", res.text().await.unwrap());

    let alice3 = login_again(&base, &alice.username).await;
    let (c, restored64) = api_req(
        &base,
        Some(&alice3.access),
        Method::GET,
        &format!("/v1/personal-agent/tasks/{task_id}"),
        None,
    )
    .await;
    assert_eq!(c, 200, "{restored64}");
    assert_eq!(restored64["operations"][0]["id"], op_id.to_string());
    assert_eq!(restored64["operations"][0]["dispatch_state"], "idle");
    assert_eq!(restored64["operations"][0]["queued_while_offline"], false);
    assert!(restored64["operations"][0]["approval_id"].is_null());
}

/// 真实 chat-host 边界回归：
/// 1) 90 KiB 含双引号与制表符的中文文件触发 MAX_READ_BYTES(64 KiB) 截断，正文与 payload 拆分无重复，
///    事件 payload 严格 <= 64 KiB，PG/SQLite/outbox/pa_op_status 全链路 completed 且不挂死；
/// 2) 永久被拒收（超限）事件触发服务端兜底收敛，不让运行中任务永久停留在 running。
#[tokio::test]
async fn personal_agent_async_large_quoted_read_file_and_permanent_rejection_fallback() {
    let fx = AsyncHostFixture::new("large").await;
    let big_file = fx.sandbox_dir.join("quoted_90k.txt");
    let mut big = String::from("隔离文本开始：");
    let chunk = "\"quoted\"\tcol1\tcol2\t\"escaped\\\"val\"\r\n";
    while big.len() < 92 * 1024 {
        big.push_str(chunk);
    }
    std::fs::write(&big_file, &big).unwrap();

    let sandbox_str = fx.sandbox_dir.to_string_lossy().to_string();
    fx.configure_host(&[
        "--pa-account",
        &fx.alice.id,
        "--pa-local-tools",
        "on",
        "--pa-approval-mode",
        "auto_read",
        "--pa-allow-root",
        &sandbox_str,
    ])
    .await;

    let mut host_proc = fx.start_host();
    fx.wait_host_ready().await;
    let alice_id = Uuid::parse_str(&fx.alice.id).unwrap();
    chat_server::personal_agent::query_host_capabilities(&fx.st, alice_id, fx.host_id)
        .await
        .unwrap();

    let mut ws = open_ws(&fx.base, &fx.alice).await;
    let _ = ws_send(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": uniq(), "content": "读取 90KB 引号制表符文件" }),
    )
    .await;
    let job = fx.claim_next(&fx.alice).await;
    let in_id = job["lease"]["input_id"].as_str().unwrap();
    let tok = job["lease"]["token"].as_str().unwrap();

    let task_id = Uuid::new_v4();
    let op_id = Uuid::new_v4();
    let (c, reg) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": task_id, "op_id": op_id,
            "task_kind": "local_tool", "host_id": fx.host_id, "executor": "read_file",
            "tool_args": { "path": big_file.to_string_lossy() }
        })),
    )
    .await;
    assert_eq!(c, 200, "{reg}");
    fx.finish_turn(&job, "已排队读取").await;

    let done = fx.wait_task_status(&fx.alice, task_id, "completed").await;
    assert_eq!(done["operations"][0]["status"], "completed");
    let events = done["events"].as_array().unwrap();
    assert_eq!(events.len(), 1, "{done}");
    assert_eq!(events[0]["kind"], "completed");
    assert_eq!(events[0]["payload"]["truncated"], true);
    assert!(
        serde_json::to_vec(&events[0]["payload"]).unwrap().len() <= 64 * 1024,
        "event payload must fit within MAX_EVENT_JSON_BYTES"
    );
    let content = events[0]["content"].as_str().unwrap();
    assert!(
        content.starts_with("隔离文本开始："),
        "content missing prefix"
    );
    assert!(
        content.contains("\"quoted\"\tcol1\tcol2"),
        "content corrupted"
    );
    assert!(
        content.len() >= 60 * 1024,
        "visible content too short: {}",
        content.len()
    );
    assert!(
        serde_json::to_vec(&done["operations"][0]["receipt"])
            .unwrap()
            .len()
            <= 8 * 1024,
        "receipt_json must stay compact"
    );

    let gv = sqlx::query_scalar::<_, i64>("SELECT grants_version FROM acp_hosts WHERE id = $1")
        .bind(fx.host_id)
        .fetch_one(&fx.st.pool)
        .await
        .unwrap();
    let probe = fx
        .raw_host_rpc(
            "pa_op_status",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": fx.host_id,
                "requester_user_id": fx.alice.id,
                "grants_version": gv,
                "task_id": task_id,
                "operation_id": op_id,
            }),
        )
        .await
        .unwrap();
    assert_eq!(probe["status"], "completed");
    assert_eq!(probe["latest_event_acked"], true);
    assert!(
        serde_json::to_vec(&probe["latest_event"]["payload"])
            .unwrap()
            .len()
            <= 64 * 1024
    );

    // 消费 Part 1 完成产生的 device_event 输入后再发起 Part 2
    let ev1_job = fx.claim_next(&fx.alice).await;
    assert_eq!(ev1_job["input"]["source_kind"], "device_event");
    fx.finish_turn(&ev1_job, "读取完成").await;

    // 2. 永久拒绝事件兜底：对运行中的操作发来超限 payload 的 pa_task_event 帧，任务不能永久卡在 running
    let _ = ws_send(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": uniq(), "content": "测试永久拒收兜底" }),
    )
    .await;
    let job2 = fx.claim_next(&fx.alice).await;
    let in_id2 = job2["lease"]["input_id"].as_str().unwrap();
    let tok2 = job2["lease"]["token"].as_str().unwrap();
    let t2 = Uuid::new_v4();
    let o2 = Uuid::new_v4();
    let (c, reg2) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok2),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id2}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": t2, "op_id": o2,
            "task_kind": "local_tool", "host_id": fx.host_id, "executor": "write_file",
            "tool_args": { "path": fx.sandbox_dir.join("never.txt").to_string_lossy(), "content": "x" }
        })),
    )
    .await;
    assert_eq!(c, 200, "{reg2}");
    fx.finish_turn(&job2, "等待审批").await;

    // 将 o2 置为运行中/已接单，模拟宿主发回超大被拒收事件帧
    sqlx::query(
        "UPDATE agent_operations
            SET status = 'running', dispatch_state = 'accepted', receipt_at = now()
          WHERE id = $1",
    )
    .bind(o2)
    .execute(&fx.st.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE agent_tasks SET status = 'running' WHERE id = $1")
        .bind(t2)
        .execute(&fx.st.pool)
        .await
        .unwrap();

    let conn_id = fx.st.acp_hosts.get(&fx.host_id).unwrap().conn_id;
    let oversized_frame = json!({
        "type": "pa_task_event",
        "host_id": fx.host_id,
        "event_id": format!("ev-oversized-{o2}"),
        "task_id": t2,
        "operation_id": o2,
        "kind": "completed",
        "summary": "oversized",
        "content": "ok",
        "artifacts": [],
        "payload": { "blob": "x".repeat(70 * 1024) },
    });
    chat_server::personal_agent::handle_host_task_event_frame(
        &fx.st,
        fx.host_id,
        conn_id,
        &oversized_frame,
    )
    .await;

    let failed = fx.get_task(&fx.alice, t2).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(failed["operations"][0]["status"], "failed");
    assert_eq!(failed["events"].as_array().unwrap().len(), 1);
    assert_eq!(failed["events"][0]["kind"], "failed");
    assert_eq!(failed["events"][0]["payload"]["server_enforced"], true);

    host_proc.stop();
}

/// 真实 chat-host 回归：run_command 返回非零退出码（exit_code=1）或超时（timed_out=true）时，
/// SQLite 与 PG 均必须记为 failed 并保留真实退出码/超时原因与可见输出，绝不错报 completed。
#[tokio::test]
async fn personal_agent_async_run_command_nonzero_exit_and_timeout_record_failed() {
    let fx = AsyncHostFixture::new("cmdfail").await;
    let sandbox_str = fx.sandbox_dir.to_string_lossy().to_string();
    fx.configure_host(&[
        "--pa-account",
        &fx.alice.id,
        "--pa-local-tools",
        "on",
        "--pa-approval-mode",
        "allow_all",
        "--pa-allow-root",
        &sandbox_str,
    ])
    .await;

    let mut host_proc = fx.start_host();
    fx.wait_host_ready().await;
    let alice_id = Uuid::parse_str(&fx.alice.id).unwrap();
    chat_server::personal_agent::query_host_capabilities(&fx.st, alice_id, fx.host_id)
        .await
        .unwrap();

    let mut ws = open_ws(&fx.base, &fx.alice).await;
    let _ = ws_send(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": uniq(), "content": "跑失败与超时命令" }),
    )
    .await;
    let job = fx.claim_next(&fx.alice).await;
    let in_id = job["lease"]["input_id"].as_str().unwrap();
    let tok = job["lease"]["token"].as_str().unwrap();

    let fail_cmd = if cfg!(windows) {
        "Write-Output 'visible-out'; Write-Error 'boom-err'; exit 1"
    } else {
        "echo visible-out; echo boom-err >&2; exit 1"
    };
    let timeout_cmd = if cfg!(windows) {
        "Start-Sleep -Seconds 10"
    } else {
        "sleep 10"
    };

    let t_fail = Uuid::new_v4();
    let o_fail = Uuid::new_v4();
    let (c, r1) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": t_fail, "op_id": o_fail,
            "task_kind": "local_tool", "host_id": fx.host_id, "executor": "run_command",
            "tool_args": { "command": fail_cmd, "cwd": &sandbox_str, "timeout_secs": 15 }
        })),
    )
    .await;
    assert_eq!(c, 200, "{r1}");

    let t_to = Uuid::new_v4();
    let o_to = Uuid::new_v4();
    let (c, r2) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": t_to, "op_id": o_to,
            "task_kind": "local_tool", "host_id": fx.host_id, "executor": "run_command",
            "tool_args": { "command": timeout_cmd, "cwd": &sandbox_str, "timeout_secs": 2 }
        })),
    )
    .await;
    assert_eq!(c, 200, "{r2}");
    fx.finish_turn(&job, "已排队两条命令").await;

    let fail_done = fx.wait_task_status(&fx.alice, t_fail, "failed").await;
    assert_eq!(fail_done["operations"][0]["status"], "failed");
    assert_eq!(fail_done["events"][0]["kind"], "failed");
    assert_eq!(fail_done["events"][0]["payload"]["exit_code"], 1);
    assert_eq!(fail_done["events"][0]["payload"]["timed_out"], false);
    let fail_content = fail_done["events"][0]["content"].as_str().unwrap();
    assert!(
        fail_content.contains("visible-out") && fail_content.contains("boom-err"),
        "expected visible stdout & stderr in failed event content: {fail_content}"
    );

    let to_done = fx.wait_task_status(&fx.alice, t_to, "failed").await;
    assert_eq!(to_done["operations"][0]["status"], "failed");
    assert_eq!(to_done["events"][0]["kind"], "failed");
    assert_eq!(to_done["events"][0]["payload"]["timed_out"], true);

    let gv = sqlx::query_scalar::<_, i64>("SELECT grants_version FROM acp_hosts WHERE id = $1")
        .bind(fx.host_id)
        .fetch_one(&fx.st.pool)
        .await
        .unwrap();
    let p_fail = fx
        .raw_host_rpc(
            "pa_op_status",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": fx.host_id,
                "requester_user_id": fx.alice.id,
                "grants_version": gv,
                "task_id": t_fail,
                "operation_id": o_fail,
            }),
        )
        .await
        .unwrap();
    assert_eq!(p_fail["status"], "failed");
    assert_eq!(p_fail["error_code"], "command_exit_nonzero");

    let p_to = fx
        .raw_host_rpc(
            "pa_op_status",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": fx.host_id,
                "requester_user_id": fx.alice.id,
                "grants_version": gv,
                "task_id": t_to,
                "operation_id": o_to,
            }),
        )
        .await
        .unwrap();
    assert_eq!(p_to["status"], "failed");
    assert_eq!(p_to["error_code"], "command_timed_out");

    host_proc.stop();
}

/// 真实 chat-host 离线恢复回归：
/// 1) 离线 write_file 若目标文件已与授权内容一致，重连后经宿主真实核验跳过写入并保留 mtime；
/// 2) 离线 write_file 若内容不一致则走正常 offline_reconnect 核对并继续；
/// 3) verbatim=true 的离线 Harness 操作禁止 adjust（400 adjust_verbatim_forbidden）且逐字保留原文；
/// 4) 若首轮待核对事件未调用 resolve_recovery_operation 就结束，重连可补发有界核对事件不永久停住。
#[tokio::test]
async fn personal_agent_async_offline_write_verify_verbatim_reconcile_and_orphan_recovery() {
    let fx = AsyncHostFixture::new("offrec").await;
    let same_file = fx.sandbox_dir.join("already_done.txt");
    let diff_file = fx.sandbox_dir.join("needs_update.txt");
    std::fs::write(&same_file, "exact-authorized-content\n").unwrap();
    std::fs::write(&diff_file, "old-content\n").unwrap();
    let before_mtime = std::fs::metadata(&same_file).unwrap().modified().unwrap();

    let sandbox_str = fx.sandbox_dir.to_string_lossy().to_string();
    fx.install_isolated_codex_stub();
    fx.configure_host(&[
        "--pa-account",
        &fx.alice.id,
        "--pa-local-tools",
        "on",
        "--pa-approval-mode",
        "allow_all",
        "--pa-allow-root",
        &sandbox_str,
        "--pa-harness",
        "codex=on",
    ])
    .await;

    // 先上线一次刷新快照，再下线以模拟离线排队
    let mut host_proc = fx.start_host();
    fx.wait_host_ready().await;
    let alice_id = Uuid::parse_str(&fx.alice.id).unwrap();
    chat_server::personal_agent::query_host_capabilities(&fx.st, alice_id, fx.host_id)
        .await
        .unwrap();
    host_proc.stop();
    fx.wait_host_offline().await;

    let mut ws = open_ws(&fx.base, &fx.alice).await;
    let _ = ws_send(
        &mut ws,
        &fx.alice_dm,
        json!({ "client_msg_id": uniq(), "content": "离线登记三项工作" }),
    )
    .await;
    let job = fx.claim_next(&fx.alice).await;
    let in_id = job["lease"]["input_id"].as_str().unwrap();
    let tok = job["lease"]["token"].as_str().unwrap();

    // Task A: write_file 内容已一致
    let t_same = Uuid::new_v4();
    let o_same = Uuid::new_v4();
    let (c, r) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": t_same, "op_id": o_same,
            "task_kind": "local_tool", "host_id": fx.host_id, "executor": "write_file",
            "tool_args": { "path": same_file.to_string_lossy(), "content": "exact-authorized-content\n" }
        })),
    )
    .await;
    assert_eq!(c, 200, "{r}");

    // Task B: write_file 内容不一致
    let t_diff = Uuid::new_v4();
    let o_diff = Uuid::new_v4();
    let (c, r) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": t_diff, "op_id": o_diff,
            "task_kind": "local_tool", "host_id": fx.host_id, "executor": "write_file",
            "tool_args": { "path": diff_file.to_string_lossy(), "content": "new-authorized-content\n" }
        })),
    )
    .await;
    assert_eq!(c, 200, "{r}");

    // Task C: verbatim=true Harness 任务
    let raw_verbatim = "   \t正文\r\n  END   \n";
    let t_verb = Uuid::new_v4();
    let o_verb = Uuid::new_v4();
    let (c, r) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create", "task_id": t_verb, "op_id": o_verb,
            "task_kind": "harness", "host_id": fx.host_id, "executor": "codex",
            "work_dir": &sandbox_str, "instruction": raw_verbatim, "verbatim": true
        })),
    )
    .await;
    assert_eq!(c, 200, "{r}");
    fx.finish_turn(&job, "已离线排队").await;

    // 留出时间间隔以校验 mtime 未被改写，再重新上线宿主
    tokio::time::sleep(Dur::from_millis(60)).await;
    let mut host_proc = fx.start_host();
    fx.wait_host_ready().await;

    // 1. Task A 直接经宿主核验跳过写入完成，且原文件 mtime 不变
    let same_done = fx.wait_task_status(&fx.alice, t_same, "completed").await;
    assert_eq!(same_done["events"][0]["payload"]["skipped_unchanged"], true);
    let after_mtime = std::fs::metadata(&same_file).unwrap().modified().unwrap();
    assert_eq!(
        before_mtime, after_mtime,
        "skip_if_unchanged must preserve file mtime"
    );

    // 2. Task B & Task C 进入 offline_reconnect 待核对；消费产生的三个 device_event：
    //    - Task A 的完成汇报
    //    - Task B 的 offline_reconnect：假装主模型忘了调用 resolve_recovery_operation 直接 finish（测试孤儿重连恢复）
    //    - Task C 的 offline_reconnect：校验 verbatim=true 禁用 adjust 且原文未丢，再调 continue
    let mut saw_verb_reconcile = false;
    let mut saw_diff_reconcile = false;
    for _ in 0..3 {
        let ev_job = fx.claim_next(&fx.alice).await;
        let ev = &ev_job["input"]["device_event"];
        let tid = ev["task_id"].as_str().unwrap();
        let ev_in_id = ev_job["lease"]["input_id"].as_str().unwrap();
        let ev_tok = ev_job["lease"]["token"].as_str().unwrap();
        if tid == t_verb.to_string() {
            saw_verb_reconcile = true;
            assert_eq!(ev["operation_instruction"], raw_verbatim);
            assert_eq!(ev["reconcile"]["verbatim"], true);
            let allowed = ev["reconcile"]["allowed_decisions"].as_array().unwrap();
            assert!(!allowed.iter().any(|v| v == "adjust"), "{ev}");

            // 显式尝试 adjust 必须被服务端 400 adjust_verbatim_forbidden 拒绝
            let (c, bad) = internal_req(
                &fx.internal,
                Some(TEST_SERVICE_TOKEN),
                Some(ev_tok),
                Method::POST,
                &format!("/internal/agent/inputs/{ev_in_id}/tasks/reconcile"),
                Some(json!({
                    "task_id": t_verb, "operation_id": o_verb,
                    "decision": "adjust", "adjusted_instruction": "rewritten"
                })),
            )
            .await;
            assert_eq!(c, 400, "{bad}");
            assert_eq!(bad["code"], "adjust_verbatim_forbidden");

            // 原文仍在数据库中完整保留，使用 continue 放行
            let (c, ok) = internal_req(
                &fx.internal,
                Some(TEST_SERVICE_TOKEN),
                Some(ev_tok),
                Method::POST,
                &format!("/internal/agent/inputs/{ev_in_id}/tasks/reconcile"),
                Some(json!({
                    "task_id": t_verb, "operation_id": o_verb, "decision": "continue"
                })),
            )
            .await;
            assert_eq!(c, 200, "{ok}");
            assert_eq!(ok["operation"]["instruction"], raw_verbatim);
            fx.finish_turn(&ev_job, "已按原样指令继续").await;
        } else if tid == t_diff.to_string() {
            saw_diff_reconcile = true;
            // 模拟主模型忘了调用 resolve_recovery_operation 只输出文字
            fx.finish_turn(&ev_job, "已上线，核对任务中").await;
        } else {
            fx.finish_turn(&ev_job, "已完成").await;
        }
    }
    assert!(saw_verb_reconcile && saw_diff_reconcile);
    // Task C 的 continue 在本地未接入 codex 适配器时按既定行为快速进入 failed（保留原文）
    let verb_final = fx.wait_task_status(&fx.alice, t_verb, "failed").await;
    assert_eq!(verb_final["operations"][0]["instruction"], raw_verbatim);
    let verb_fail_ev = fx.claim_next(&fx.alice).await;
    fx.finish_turn(&verb_fail_ev, "适配器未接入").await;

    // 3. Task B 仍为 waiting / awaiting_reconcile 且原输入已 done -> 宿主重连补发新一轮待核对事件，不再永久停住
    let stuck = fx.get_task(&fx.alice, t_diff).await;
    assert_eq!(stuck["status"], "waiting");
    assert_eq!(
        stuck["operations"][0]["dispatch_state"],
        "awaiting_reconcile"
    );

    host_proc.stop();
    fx.wait_host_offline().await;
    let mut host_proc = fx.start_host();
    fx.wait_host_ready().await;

    let retry_ev_job = fx.claim_next(&fx.alice).await;
    let retry_ev = &retry_ev_job["input"]["device_event"];
    assert_eq!(retry_ev["task_id"], t_diff.to_string());
    assert_eq!(retry_ev["reconcile"]["reason"], "offline_reconnect");
    assert_eq!(retry_ev["reconcile"]["status"], "pending");

    let retry_in = retry_ev_job["lease"]["input_id"].as_str().unwrap();
    let retry_tok = retry_ev_job["lease"]["token"].as_str().unwrap();
    let (c, rec_ok) = internal_req(
        &fx.internal,
        Some(TEST_SERVICE_TOKEN),
        Some(retry_tok),
        Method::POST,
        &format!("/internal/agent/inputs/{retry_in}/tasks/reconcile"),
        Some(json!({
            "task_id": t_diff, "operation_id": o_diff, "decision": "continue"
        })),
    )
    .await;
    assert_eq!(c, 200, "{rec_ok}");
    fx.finish_turn(&retry_ev_job, "继续写入").await;

    let diff_done = fx.wait_task_status(&fx.alice, t_diff, "completed").await;
    assert_eq!(diff_done["operations"][0]["status"], "completed");
    assert_eq!(
        std::fs::read_to_string(&diff_file).unwrap(),
        "new-authorized-content\n"
    );

    host_proc.stop();
}

/// 5. 宿主操作附件下载时机门控（M-08）：
///    - 待审批（`waiting` + `approval_status='pending'` + `dispatch_state='idle'`）返回 409 `operation_approval_pending`；
///    - 未派发（`queued` + `dispatch_state='idle'` / `waiting` + `awaiting_reconcile` / post-dispatch `waiting`）返回 409 `operation_not_dispatched`；
///    - 非工作操作（`kind='cancel'`）返回 403 `operation_kind_unsupported`；
///    - 主人审批并通过派发（`dispatching` / `accepted` / `uncertain` 且 `status` 为 `queued`/`running`）返回 200 OK 与完整字节/哈希头；
///    - 拒绝/取消/完成后（终态）返回 409 `operation_already_terminal`。
#[tokio::test]
async fn personal_agent_host_op_attachment_approval_and_dispatch_gating() {
    use chat_server::personal_agent::{ingest_host_task_event, HostTaskEventIn};
    use sha2::{Digest, Sha256};

    let (_db, base, st) =
        spawn_named_state(&format!("chat_it_pa_async_att_gate_{}", uniq())).await;
    let internal = spawn_pa_internal(st.clone(), TEST_SERVICE_TOKEN).await;

    let alice = register(&base, &format!("paag_{}", uniq())).await;
    let (_, model_id) = create_provider_and_model(
        &base,
        &alice.access,
        "OpenAI",
        "openai_chat",
        "http://127.0.0.1:1/v1",
        "sk-test-att-gate",
        "gpt-4o",
        "llm",
        64_000,
    )
    .await;
    grant_models(&base, &alice.access, &alice.id, &[&model_id]).await;
    let (c, pa) = put_pa(
        &base,
        &alice.access,
        json!({ "enabled": true, "primary_model_id": &model_id }),
    )
    .await;
    assert_eq!(c, 200, "{pa}");
    let alice_dm = pa["dm_id"].as_str().unwrap().to_string();
    let alice_id = Uuid::parse_str(&alice.id).unwrap();

    let (c, pair) = api_req(
        &base,
        Some(&alice.access),
        Method::POST,
        "/v1/acp/hosts/pair-local",
        Some(json!({ "install_id": Uuid::new_v4(), "host_name": "AttGateHost" })),
    )
    .await;
    assert_eq!(c, 200, "{pair}");
    let host_id = Uuid::parse_str(pair["host_id"].as_str().unwrap()).unwrap();
    let host_token = pair["host_token"].as_str().unwrap().to_string();

    sqlx::query(
        "INSERT INTO agent_host_snapshots
             (host_id, user_id, local_tools_enabled, approval_mode, default_harness,
              harnesses_json, projects_json, capabilities_json)
         VALUES ($1, $2, true, 'auto_read', 'codex', $3, '[]'::jsonb, $4)",
    )
    .bind(host_id)
    .bind(alice_id)
    .bind(json!([{ "id": "codex", "enabled": true, "installed": true, "available": true }]))
    .bind(json!({ "allowed_roots": ["/srv/work"] }))
    .execute(&st.pool)
    .await
    .unwrap();

    let att_id_str = crate::personal_agent::upload_img(&base, &alice_dm, &alice.access, "gate.png").await;
    let att_id = Uuid::parse_str(&att_id_str).unwrap();

    let mut ws = open_ws(&base, &alice).await;
    let _ = ws_send(
        &mut ws,
        &alice_dm,
        json!({ "client_msg_id": uniq(), "content": "请查看附件", "attachment_id": &att_id_str }),
    )
    .await;
    drop(ws);

    let (c, claim) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        None,
        Method::POST,
        "/internal/agent/claim",
        Some(json!({ "worker_id": "it-att-gate", "owner_id": &alice.id })),
    )
    .await;
    assert_eq!(c, 200, "{claim}");
    assert_eq!(claim["claimed"], true);
    let in_id = claim["job"]["lease"]["input_id"].as_str().unwrap();
    let tok = claim["job"]["lease"]["token"].as_str().unwrap();

    let dl = |tid: Uuid, oid: Uuid| {
        let url = format!("{base}/v1/personal-agent/host-ops/{tid}/{oid}/attachments/{att_id}");
        let htok = host_token.clone();
        async move {
            http()
                .get(url)
                .header("authorization", authz(&htok))
                .send()
                .await
                .unwrap()
        }
    };

    // 1) 未派发（queued + dispatch_state='idle'）必须返回 409 operation_not_dispatched
    let task_id = Uuid::new_v4();
    let op_id = Uuid::new_v4();
    let (c, reg) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create",
            "task_id": task_id,
            "op_id": op_id,
            "task_kind": "harness",
            "host_id": host_id,
            "executor": "codex",
            "work_dir": "/srv/work",
            "instruction": "inspect attachment",
            "attachment_ids": [&att_id_str],
        })),
    )
    .await;
    assert_eq!(c, 200, "{reg}");
    assert_eq!(reg["operation"]["status"], "queued");
    assert_eq!(reg["operation"]["dispatch_state"], "idle");

    let r = dl(task_id, op_id).await;
    assert_eq!(r.status().as_u16(), 409);
    let b: Value = r.json().await.unwrap();
    assert_eq!(b["code"], "operation_not_dispatched", "{b}");

    // 2) awaiting_reconcile（waiting + dispatch_state='awaiting_reconcile'）同样返回 409 operation_not_dispatched
    sqlx::query(
        "UPDATE agent_operations
            SET status = 'waiting', dispatch_state = 'awaiting_reconcile', updated_at = now()
          WHERE id = $1",
    )
    .bind(op_id)
    .execute(&st.pool)
    .await
    .unwrap();
    let r = dl(task_id, op_id).await;
    assert_eq!(r.status().as_u16(), 409);
    let b: Value = r.json().await.unwrap();
    assert_eq!(b["code"], "operation_not_dispatched", "{b}");

    // 3) 待主人审批（waiting + approval_required=true + approval_status='pending' + idle）返回 409 operation_approval_pending
    let approval_id = Uuid::new_v4();
    sqlx::query(
        "UPDATE agent_operations
            SET status = 'waiting',
                dispatch_state = 'idle',
                approval_required = true,
                approval_id = $2,
                approval_status = 'pending',
                updated_at = now()
          WHERE id = $1",
    )
    .bind(op_id)
    .bind(approval_id)
    .execute(&st.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE agent_tasks SET status = 'waiting' WHERE id = $1")
        .bind(task_id)
        .execute(&st.pool)
        .await
        .unwrap();

    let r = dl(task_id, op_id).await;
    assert_eq!(r.status().as_u16(), 409);
    let b: Value = r.json().await.unwrap();
    assert_eq!(b["code"], "operation_approval_pending", "{b}");

    // 4) 主人批准后（queued + approval_status='approved'），但在真正派发前（dispatch_state='idle'）仍返回 409 operation_not_dispatched
    let (c, appr) = api_req(
        &base,
        Some(&alice.access),
        Method::POST,
        &format!("/v1/personal-agent/tasks/{task_id}/actions"),
        Some(json!({ "action": "approve", "operation_id": op_id, "approval_id": approval_id })),
    )
    .await;
    assert_eq!(c, 200, "{appr}");
    assert_eq!(appr["operation"]["status"], "queued");
    assert_eq!(appr["operation"]["approval_status"], "approved");

    let r = dl(task_id, op_id).await;
    assert_eq!(r.status().as_u16(), 409);
    let b: Value = r.json().await.unwrap();
    assert_eq!(b["code"], "operation_not_dispatched", "{b}");

    // 即使处于已审批且 dispatch_state='accepted'，只要 status='waiting' 仍拒绝下载
    sqlx::query(
        "UPDATE agent_operations
            SET status = 'waiting', dispatch_state = 'accepted', updated_at = now()
          WHERE id = $1",
    )
    .bind(op_id)
    .execute(&st.pool)
    .await
    .unwrap();
    let r = dl(task_id, op_id).await;
    assert_eq!(r.status().as_u16(), 409);
    let b: Value = r.json().await.unwrap();
    assert_eq!(b["code"], "operation_not_dispatched", "{b}");

    // 5) 派发中/已受理/存疑（dispatching / uncertain + queued, accepted + running）均可下载 200 OK 且校验字节与头
    let expected_bytes = png_bytes();
    let expected_sha = hex::encode(Sha256::digest(&expected_bytes));
    for (st_val, ds_val) in [
        ("queued", "dispatching"),
        ("queued", "uncertain"),
        ("running", "accepted"),
    ] {
        sqlx::query(
            "UPDATE agent_operations
                SET status = $2, dispatch_state = $3, updated_at = now()
              WHERE id = $1",
        )
        .bind(op_id)
        .bind(st_val)
        .bind(ds_val)
        .execute(&st.pool)
        .await
        .unwrap();

        let r = dl(task_id, op_id).await;
        assert_eq!(r.status().as_u16(), 200, "failed for ({st_val}, {ds_val})");
        assert_eq!(
            r.headers()
                .get("x-attachment-sha256")
                .and_then(|v| v.to_str().ok()),
            Some(expected_sha.as_str())
        );
        assert_eq!(
            r.headers()
                .get("x-attachment-size")
                .and_then(|v| v.to_str().ok()),
            Some(expected_bytes.len().to_string().as_str())
        );
        assert_eq!(
            r.headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(r.bytes().await.unwrap().as_ref(), expected_bytes.as_slice());
    }

    // 6) 非工作操作（kind='cancel' 且未终态）返回 403 operation_kind_unsupported
    let cancel_op_id = Uuid::new_v4();
    let cancel_req_hash = "0".repeat(64);
    sqlx::query(
        "INSERT INTO agent_operations
             (id, task_id, owner_id, seq, kind, tool_name, status, dispatch_state,
              instruction, params_json, attachment_ids, request_hash)
         VALUES ($1, $2, $3, 2, 'cancel', 'cancel', 'queued', 'accepted', 'stop', '{}'::jsonb, $4, $5)",
    )
    .bind(cancel_op_id)
    .bind(task_id)
    .bind(alice_id)
    .bind(vec![att_id])
    .bind(&cancel_req_hash)
    .execute(&st.pool)
    .await
    .unwrap();
    let r = dl(task_id, cancel_op_id).await;
    assert_eq!(r.status().as_u16(), 403);
    let b: Value = r.json().await.unwrap();
    assert_eq!(b["code"], "operation_kind_unsupported", "{b}");

    // 7) 任务完成后（terminal）返回 409 operation_already_terminal
    ingest_host_task_event(
        &st,
        host_id,
        HostTaskEventIn {
            task_id,
            operation_id: Some(op_id),
            external_event_id: format!("pa:{op_id}:done"),
            kind: "completed".into(),
            native_session_id: Some("sess-att-gate".into()),
            native_turn_id: Some("turn-1".into()),
            summary: "done".into(),
            content: "ok".into(),
            artifacts: json!([]),
            payload: json!({}),
            occurred_at: None,
        },
    )
    .await
    .unwrap();
    let r = dl(task_id, op_id).await;
    assert_eq!(r.status().as_u16(), 409);
    let b: Value = r.json().await.unwrap();
    assert_eq!(b["code"], "operation_already_terminal", "{b}");

    // 8) 主人拒绝审批后（canceled + rejected）返回 409 operation_already_terminal
    let rej_task_id = Uuid::new_v4();
    let rej_op_id = Uuid::new_v4();
    let (c, rej_reg) = internal_req(
        &internal,
        Some(TEST_SERVICE_TOKEN),
        Some(tok),
        Method::POST,
        &format!("/internal/agent/inputs/{in_id}/tasks/operate"),
        Some(json!({
            "kind": "create",
            "task_id": rej_task_id,
            "op_id": rej_op_id,
            "task_kind": "harness",
            "host_id": host_id,
            "executor": "codex",
            "work_dir": "/srv/work",
            "instruction": "inspect attachment 2",
            "attachment_ids": [&att_id_str],
        })),
    )
    .await;
    assert_eq!(c, 200, "{rej_reg}");
    let rej_approval_id = Uuid::new_v4();
    sqlx::query(
        "UPDATE agent_operations
            SET status = 'waiting',
                dispatch_state = 'idle',
                approval_required = true,
                approval_id = $2,
                approval_status = 'pending',
                updated_at = now()
          WHERE id = $1",
    )
    .bind(rej_op_id)
    .bind(rej_approval_id)
    .execute(&st.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE agent_tasks SET status = 'waiting' WHERE id = $1")
        .bind(rej_task_id)
        .execute(&st.pool)
        .await
        .unwrap();

    let r = dl(rej_task_id, rej_op_id).await;
    assert_eq!(r.status().as_u16(), 409);
    let b: Value = r.json().await.unwrap();
    assert_eq!(b["code"], "operation_approval_pending", "{b}");

    let (c, rej_resp) = api_req(
        &base,
        Some(&alice.access),
        Method::POST,
        &format!("/v1/personal-agent/tasks/{rej_task_id}/actions"),
        Some(json!({
            "action": "reject",
            "operation_id": rej_op_id,
            "approval_id": rej_approval_id,
            "reason": "no"
        })),
    )
    .await;
    assert_eq!(c, 200, "{rej_resp}");
    assert_eq!(rej_resp["operation"]["status"], "canceled");

    let r = dl(rej_task_id, rej_op_id).await;
    assert_eq!(r.status().as_u16(), 409);
    let b: Value = r.json().await.unwrap();
    assert_eq!(b["code"], "operation_already_terminal", "{b}");
}
