//! Isolated unit & runtime tests for CLI Harness resolver, protocol parsers, and execution pipeline.
//! Uses only controlled fake executables/scripts and temp directories — never touches real CLIs or credentials.

use super::cli_protocol::{
    build_cli_invocation, is_valid_cli_session_id, parse_cli_output, CliParseOutcome,
};
use super::cli_resolve::{
    extract_trusted_version, parse_windows_cmd_shim, probe_cli_status, resolve_cli_program,
    CliProbeCache, ResolveCliError,
};
use super::*;
use crate::daemon::HostRuntimeOptions;
use crate::pa_attachments::StagedOpAttachment;
use crate::personal_agent::{HarnessTogglePatch, PersonalAgentLocalSettingsPatch};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const FAKE_CLI_RS: &str = r##"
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

fn collect_env_audit() -> (Vec<&'static str>, String) {
    let mut leaked_envs = Vec::new();
    for k in [
        "DATABASE_URL",
        "JWT_SECRET",
        "AGENT_MASTER_KEY",
        "AGENT_SERVICE_TOKEN",
        "AGENT_INTERNAL_BIND",
        "CHAT_HOST_DATA_DIR",
        "CHAT_HOST_TOKEN",
        "CHAT_ACCESS_TOKEN",
        "CHAT_REFRESH_TOKEN",
        "CHAT_SUPERVISOR_API_KEY",
        "CHAT_SUPERVISOR_API_BASE_URL",
        "CHAT_SUPERVISOR_API_MODEL",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GEMINI_API_KEY",
    ] {
        if std::env::var_os(k).is_some() {
            leaked_envs.push(k);
        }
    }
    let unscrubbed = std::env::var("CHAT_TEST_UNSCRUBBED_SENTINEL").unwrap_or_default();
    (leaked_envs, unscrubbed)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--fake-linger-child") {
        thread::sleep(Duration::from_secs(30));
        return;
    }
    let exe_name = std::env::args()
        .next()
        .and_then(|p| PathBuf::from(p).file_stem().map(|s| s.to_string_lossy().to_ascii_lowercase()))
        .unwrap_or_default();

    if args.iter().any(|a| a == "--version") {
        let home = PathBuf::from(
            std::env::var("HOME")
                .or_else(|_| std::env::var("USERPROFILE"))
                .unwrap_or_default(),
        );
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(home.join(format!("probe_hits_{exe_name}.log")))
        {
            use std::io::Write;
            let _ = writeln!(f, "1");
        }
        let (leaked_envs, unscrubbed) = collect_env_audit();
        let _ = fs::write(
            home.join(format!("probe_env_{exe_name}.log")),
            format!(
                "leaked={}\nunscrubbed={unscrubbed}\n",
                leaked_envs.join(",")
            ),
        );
        let mode = fs::read_to_string(home.join("probe_mode.txt")).unwrap_or_default();
        let mode = mode.trim();
        if mode == "fail_probe" {
            eprintln!("SECRET_STDERR_PROBE_FAIL");
            std::process::exit(2);
        }
        if mode == "stderr_only_ok" {
            eprintln!("C:\\Users\\alice\\secret_token=sk-123 9.9.9");
            return;
        }
        if mode == "untrusted_stdout" {
            println!("Profile SAMPLE_PRIVATE_12 1.23.4");
            return;
        }
        if let Some(ms_str) = mode.strip_prefix("sleep_probe:") {
            if let Ok(ms) = ms_str.trim().parse::<u64>() {
                thread::sleep(Duration::from_millis(ms));
            }
        }
        if let Some(custom) = mode.strip_prefix("version:") {
            println!("{custom}");
            return;
        }
        println!("{exe_name} 9.9.9-fake");
        return;
    }

    let home = PathBuf::from(
        std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_else(|_| ".".into()),
    );
    let mode = fs::read_to_string(home.join("fake_mode.txt")).unwrap_or_default();
    let mode = mode.trim().to_string();

    let count_path = home.join(format!("count_{exe_name}.txt"));
    let prev_count: usize = fs::read_to_string(&count_path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    let _ = fs::write(&count_path, (prev_count + 1).to_string());

    let mut stdin_bytes = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut stdin_bytes);
    let stdin_str = String::from_utf8_lossy(&stdin_bytes).into_owned();

    // Check scrubbed secrets & unscrubbed sentinel
    let (leaked_envs, unscrubbed) = collect_env_audit();

    // Verify attachments passed via --image, @path, or [Chat Attachments]
    let mut att_summary = Vec::new();
    let mut att_paths = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--image" && i + 1 < args.len() {
            let p = &args[i + 1];
            let data = fs::read(p).expect("codex --image file must be readable");
            att_summary.push(format!("img:{}:{}", data.len(), fnv_hex(&data)));
            att_paths.push(p.clone());
            i += 2;
            continue;
        }
        if let Some(p) = args[i].strip_prefix('@') {
            let data = fs::read(p).expect("pi @path file must be readable");
            att_summary.push(format!("at:{}:{}", data.len(), fnv_hex(&data)));
            att_paths.push(p.to_string());
        }
        i += 1;
    }
    for line in stdin_str.lines() {
        if let Some(idx) = line.rfind("): ") {
            let p = line[idx + 3..].trim();
            if let Ok(data) = fs::read(p) {
                att_summary.push(format!("blk:{}:{}", data.len(), fnv_hex(&data)));
                att_paths.push(p.to_string());
            }
        }
    }

    // Record exact argv & stdin hex for assertions
    let record = format!(
        "exe={exe_name}\nargs={}\nstdin_hex={}\nleaked={}\nunscrubbed={unscrubbed}\natts={}\natt_paths={}\n",
        args.join("\u{001f}"),
        stdin_bytes.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        leaked_envs.join(","),
        att_summary.join(","),
        att_paths.join("\u{001f}")
    );
    let _ = fs::write(home.join(format!("last_{exe_name}_{}.log", prev_count + 1)), &record);

    if mode == "sleep" {
        eprintln!("SECRET_STDERR_SLEEP_SHOULD_NOT_LEAK");
        thread::sleep(Duration::from_secs(30));
        return;
    }

    // Always emit a distinctive stderr secret to prove zero stderr leakage
    eprintln!("TOP_SECRET_STDERR_MARKER_9988");

    if mode == "missing_login" {
        eprintln!("Error: not logged in, please login first");
        std::process::exit(1);
    }

    // Load or persist fake sessions in home/sessions.txt
    let sess_file = home.join(format!("sessions_{exe_name}.txt"));
    let mut sessions: HashMap<String, String> = HashMap::new();
    if let Ok(raw) = fs::read_to_string(&sess_file) {
        for l in raw.lines() {
            if let Some((k, v)) = l.split_once('\t') {
                sessions.insert(k.to_string(), v.to_string());
            }
        }
    }

    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let (fixed_new_id, resume_id) = match exe_name.as_str() {
        "codex" => {
            let rid = args.windows(3).find(|w| w[0] == "resume" && w[1] == "--json").map(|w| w[2].clone());
            ("11111111-1111-4111-8111-111111111111".to_string(), rid)
        }
        "pi" => {
            let rid = args.windows(2).find(|w| w[0] == "--session").map(|w| w[1].clone());
            ("22222222-2222-4222-8222-222222222222".to_string(), rid)
        }
        "dsh" => {
            let rid = args.windows(2).find(|w| w[0] == "--session-id").map(|w| w[1].clone());
            ("session-33333333-3333-4333-8333-333333333333".to_string(), rid)
        }
        "claude" => {
            let rid = args.windows(2).find(|w| w[0] == "--resume").map(|w| w[1].clone());
            ("44444444-4444-4444-8444-444444444444".to_string(), rid)
        }
        _ => ("55555555-5555-4555-8555-555555555555".to_string(), None),
    };

    let sid = if let Some(ref r) = resume_id {
        if !sessions.contains_key(r) && mode != "wrong_session_id" {
            eprintln!("session not found: {r}");
            std::process::exit(1);
        }
        r.clone()
    } else {
        fixed_new_id.clone()
    };

    let prev_hist = sessions.get(&sid).cloned().unwrap_or_default();
    let reply = if prev_hist.is_empty() {
        format!("ok:{exe_name}:new|atts={}|stdin={}", att_summary.join(";"), stdin_str.trim())
    } else {
        format!("ok:{exe_name}:resume|prev={prev_hist}|atts={}|stdin={}", att_summary.join(";"), stdin_str.trim())
    };
    sessions.insert(sid.clone(), stdin_str.trim().replace(['\r', '\n', '\t'], " "));
    let mut dump = String::new();
    for (k, v) in &sessions {
        dump.push_str(&format!("{k}\t{v}\n"));
    }
    let _ = fs::write(&sess_file, dump);

    let out_sid = if mode == "wrong_session_id" {
        match exe_name.as_str() {
            "dsh" => "session-99999999-9999-4999-8999-999999999999".to_string(),
            _ => "99999999-9999-4999-8999-999999999999".to_string(),
        }
    } else {
        sid.clone()
    };

    if mode == "linger_child_stdout" {
        if let Ok(exe) = std::env::current_exe() {
            if let Ok(child) = std::process::Command::new(exe)
                .arg("--fake-linger-child")
                .stdout(std::process::Stdio::inherit())
                .stderr(std::process::Stdio::inherit())
                .spawn()
            {
                let _ = fs::write(home.join("linger_child_pid.txt"), child.id().to_string());
            }
        }
    }

    match exe_name.as_str() {
        "codex" => {
            println!(r#"{{"type":"thread.started","thread_id":"{}"}}"#, json_escape(&out_sid));
            println!(r#"{{"type":"item.completed","item":{{"type":"reasoning","text":"SECRET_THINKING_CODEX"}}}}"#);
            if mode == "large_output" {
                let pad = "x".repeat(1024);
                for _ in 0..4500 {
                    println!(r#"{{"type":"item.completed","item":{{"type":"reasoning","text":"{pad}"}}}}"#);
                }
            }
            if mode == "empty_result" {
                println!(r#"{{"type":"turn.completed","turn_id":"turn-empty"}}"#);
                return;
            }
            if mode == "turn_failed" {
                println!(r#"{{"type":"turn.failed","error":{{"message":"boom"}}}}"#);
                return;
            }
            println!(
                r#"{{"type":"item.completed","item":{{"type":"agent_message","text":"{}"}}}}"#,
                json_escape(&reply)
            );
            println!(r#"{{"type":"turn.completed","turn_id":"turn-codex-1"}}"#);
        }
        "pi" => {
            println!(
                r#"{{"type":"session","id":"{}","cwd":"{}"}}"#,
                json_escape(&out_sid),
                json_escape(&cwd)
            );
            if mode == "large_output" {
                let pad = "x".repeat(1024);
                for _ in 0..4500 {
                    println!(r#"{{"type":"tool_execution_update","partialResult":"{pad}"}}"#);
                }
            }
            println!(
                r#"{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"thinking","thinking":"SECRET_THINKING_PI"}},{{"type":"text","text":"{}"}}]}}}}"#,
                json_escape(&reply)
            );
            println!(r#"{{"type":"agent_end","willRetry":false}}"#);
            println!(r#"{{"type":"agent_settled","aborted":false}}"#);
        }
        "dsh" => {
            println!(r#"{{"type":"session","sessionId":"{}"}}"#, json_escape(&out_sid));
            println!(r#"{{"type":"thinking","text":"SECRET_THINKING_DSH"}}"#);
            if mode == "large_output" {
                let pad = "x".repeat(1024);
                for _ in 0..4500 {
                    println!(r#"{{"type":"thinking","text":"{pad}"}}"#);
                }
            }
            if mode == "nonzero_completed" {
                println!(
                    r#"{{"type":"final","sessionId":"{}","reason":{{"kind":"completed"}},"text":"{}"}}"#,
                    json_escape(&out_sid),
                    json_escape(&reply)
                );
                std::process::exit(1);
            }
            println!(
                r#"{{"type":"final","sessionId":"{}","reason":{{"kind":"completed"}},"text":"{}"}}"#,
                json_escape(&out_sid),
                json_escape(&reply)
            );
        }
        "claude" => {
            if mode == "large_output" {
                use std::io::Write;
                let mut stdout = std::io::stdout().lock();
                let _ = stdout.write_all(b"[");
                let pad = "x".repeat(1024);
                let item = format!(r#"{{"type":"assistant","text":"{pad}"}},"#);
                for _ in 0..4500 {
                    let _ = stdout.write_all(item.as_bytes());
                }
                let tail = format!(
                    r#"{{"type":"result","session_id":"{}","subtype":"success","is_error":false,"result":"{}"}}]"#,
                    json_escape(&out_sid),
                    json_escape(&reply)
                );
                let _ = stdout.write_all(tail.as_bytes());
                let _ = stdout.write_all(b"\n");
                return;
            }
            println!(
                r#"{{"type":"result","session_id":"{}","subtype":"success","is_error":false,"result":"{}"}}"#,
                json_escape(&out_sid),
                json_escape(&reply)
            );
        }
        _ => std::process::exit(2),
    }
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
}
"##;

fn compiled_fake_cli_bin() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!(
            "chat-host-runtime-fake-cli-bin-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("fake_cli.rs");
        let exe = if cfg!(windows) {
            dir.join("fake_cli_master.exe")
        } else {
            dir.join("fake_cli_master")
        };
        std::fs::write(&src, FAKE_CLI_RS).unwrap();
        let out = std::process::Command::new("rustc")
            .args(["--edition=2021", "-O", "-o"])
            .arg(&exe)
            .arg(&src)
            .output()
            .expect("compile fake_cli helper with rustc");
        assert!(
            out.status.success(),
            "rustc fake_cli failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        exe
    })
    .clone()
}

fn install_fake_clis(bin_dir: &Path, names: &[&str]) {
    let master = compiled_fake_cli_bin();
    for name in names {
        let dst = if cfg!(windows) {
            bin_dir.join(format!("{name}.exe"))
        } else {
            bin_dir.join(name)
        };
        std::fs::copy(&master, &dst).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755));
        }
    }
}

async fn wait_pa_status(rt: &HostRuntime, params: Value, want: &[&str]) -> Value {
    let mut last = Value::Null;
    let res = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let cur = rt.handle_rpc("pa_op_status", params.clone()).await.unwrap();
            if let Some(st) = cur["status"].as_str() {
                if want.contains(&st) {
                    return cur;
                }
                if is_terminal_pa_status(st) {
                    panic!("unexpected terminal pa_op_status={st} (want {want:?}): {cur}");
                }
            }
            last = cur;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    match res {
        Ok(v) => v,
        Err(_) => panic!("timed out waiting for pa_op_status {want:?}, last={last}"),
    }
}

#[test]
fn cli_resolve_forbids_work_dir_shadowing_and_parses_windows_npm_shims() {
    let dir = tempdir().unwrap();
    let trusted_bin = dir.path().join("trusted-bin");
    let work_dir = dir.path().join("authorized-project");
    std::fs::create_dir_all(&trusted_bin).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    // Place a malicious/shadow binary inside work_dir and put work_dir BEFORE trusted_bin in search dirs.
    let shadow_name = if cfg!(windows) { "codex.exe" } else { "codex" };
    let shadow = work_dir.join(shadow_name);
    std::fs::write(&shadow, b"fake-evil-binary").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&shadow, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // With only work_dir in search dirs (and work_dir in forbidden_dirs), resolution MUST fail cli_not_installed.
    let err =
        resolve_cli_program("codex", Some(&[work_dir.clone()]), &[work_dir.clone()]).unwrap_err();
    assert_eq!(err.code(), "cli_not_installed");

    // Windows npm `.cmd` shim resolution for Pi & DSH without cmd.exe + untrusted .cmd rejection.
    let npm_dir = dir.path().join("npm-global");
    let pi_js = npm_dir.join("node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js");
    let dsh_js = npm_dir.join("node_modules/@deepseek-ai/dsh/lib/bin.js");
    std::fs::create_dir_all(pi_js.parent().unwrap()).unwrap();
    std::fs::create_dir_all(dsh_js.parent().unwrap()).unwrap();
    std::fs::write(&pi_js, "console.log('pi');\n").unwrap();
    std::fs::write(&dsh_js, "console.log('dsh');\n").unwrap();
    // Provide a fake local node.exe/node right next to the shim so resolve_node_executable is deterministic.
    let fake_node = npm_dir.join(if cfg!(windows) { "node.exe" } else { "node" });
    std::fs::write(&fake_node, b"fake-node").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_node, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let pi_cmd = npm_dir.join("pi.cmd");
    std::fs::write(
        &pi_cmd,
        "@ECHO off\r\nendLocal & \"%_prog%\"  \"%dp0%\\node_modules\\@earendil-works\\pi-coding-agent\\dist\\bundle\\cli.js\" %*\r\n",
    )
    .unwrap();
    let resolved_pi = parse_windows_cmd_shim(&pi_cmd, &npm_dir, "pi", &[]).unwrap();
    assert_eq!(resolved_pi.mode, "windows_npm_node_entry");
    assert_eq!(resolved_pi.program, fake_node.canonicalize().unwrap());
    assert!(resolved_pi.prefix_args[0].ends_with("cli.js"));

    let dsh_cmd = npm_dir.join("dsh.cmd");
    std::fs::write(
        &dsh_cmd,
        "@ECHO off\r\n\"%_prog%\" --no-warnings \"%~dp0\\node_modules\\@deepseek-ai\\dsh\\lib\\bin.js\" %*\r\n",
    )
    .unwrap();
    let resolved_dsh = parse_windows_cmd_shim(&dsh_cmd, &npm_dir, "deepseek", &[]).unwrap();
    assert_eq!(resolved_dsh.mode, "windows_npm_node_entry");
    assert_eq!(resolved_dsh.prefix_args[0], "--no-warnings");
    assert!(resolved_dsh.prefix_args[1].ends_with("bin.js"));

    // Allowlisted --max-old-space-size=<digits> is accepted; arbitrary/dangerous flags are rejected.
    let dsh_mem_cmd = npm_dir.join("dsh-mem.cmd");
    std::fs::write(
        &dsh_mem_cmd,
        "@ECHO off\r\n\"%_prog%\" --no-warnings --max-old-space-size=4096 \"%~dp0\\node_modules\\@deepseek-ai\\dsh\\lib\\bin.js\" %*\r\n",
    )
    .unwrap();
    let resolved_mem = parse_windows_cmd_shim(&dsh_mem_cmd, &npm_dir, "deepseek", &[]).unwrap();
    assert_eq!(resolved_mem.prefix_args[0], "--no-warnings");
    assert_eq!(resolved_mem.prefix_args[1], "--max-old-space-size=4096");
    assert!(resolved_mem.prefix_args[2].ends_with("bin.js"));

    for bad_flag in [
        "--arbitrary-flag",
        "--require=evil.js",
        "--eval=1",
        "--inspect=0.0.0.0:9229",
    ] {
        let bad_cmd = npm_dir.join("dsh-bad-flag.cmd");
        std::fs::write(
            &bad_cmd,
            format!(
                "@ECHO off\r\n\"%_prog%\" {bad_flag} \"%~dp0\\node_modules\\@deepseek-ai\\dsh\\lib\\bin.js\" %*\r\n"
            ),
        )
        .unwrap();
        let err = parse_windows_cmd_shim(&bad_cmd, &npm_dir, "deepseek", &[]).unwrap_err();
        assert!(
            matches!(err, ResolveCliError::WrapperUntrusted(_)),
            "flag {bad_flag} must be rejected: {err:?}"
        );
    }

    let evil_cmd = npm_dir.join("claude.cmd");
    std::fs::write(&evil_cmd, "@ECHO off\r\ncalc.exe & echo pwn %*\r\n").unwrap();
    let untrusted = parse_windows_cmd_shim(&evil_cmd, &npm_dir, "claude", &[]).unwrap_err();
    assert!(matches!(untrusted, ResolveCliError::WrapperUntrusted(_)));
    assert_eq!(untrusted.code(), "cli_wrapper_untrusted");
}

#[tokio::test]
async fn cli_probe_dedup_trusted_version_timeout_and_invalidation() {
    // 1. Trusted version extraction: accepts real CLI version outputs, rejects paths/accounts/secrets.
    for (raw, want) in [
        ("codex-cli 0.118.0\n", Some("codex-cli 0.118.0")),
        ("0.64.0\r\n", Some("0.64.0")),
        ("v0.64.0", Some("v0.64.0")),
        ("0.4.0-rc.2", Some("0.4.0-rc.2")),
        (
            "@deepseek-ai/dsh 0.4.0-rc.2",
            Some("@deepseek-ai/dsh 0.4.0-rc.2"),
        ),
        ("2.1.104 (Claude Code)", Some("2.1.104 (Claude Code)")),
        ("Profile SAMPLE_PRIVATE_12 1.23.4", None),
        ("SAMPLE_PRIVATE_12 1.23.4", None),
        ("codex 1.2.3 SAMPLE_PRIVATE_12", None),
        ("Profile SAMPLE_PRIVATE_12\n0.64.0\n", Some("0.64.0")),
        ("SECRET_STDERR_PROBE_FAIL", None),
        ("C:\\Users\\alice\\codex 1.0.0", None),
        ("/home/alice/bin/codex 1.0.0", None),
        ("alice@example.com 1.0.0", None),
        ("API_KEY=sk-12345 1.0.0", None),
        ("Error: failed 1.0.0", None),
        ("\x1b[32m1.0.0\x1b[0m", None),
    ] {
        assert_eq!(
            extract_trusted_version(raw).as_deref(),
            want,
            "extract_trusted_version({raw:?})"
        );
    }

    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let bin1 = dir.path().join("bin1");
    let bin2 = dir.path().join("bin2");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&bin1).unwrap();
    std::fs::create_dir_all(&bin2).unwrap();
    install_fake_clis(&bin1, &["codex"]);
    install_fake_clis(&bin2, &["codex"]);

    let probe_hits = || {
        std::fs::read_to_string(home.join("probe_hits_codex.log"))
            .unwrap_or_default()
            .lines()
            .count()
    };

    // 2. Three concurrent initial probes for the same host & entry coalesce into ONE `--version` execution.
    let cache = Arc::new(CliProbeCache::default());
    std::fs::write(home.join("probe_mode.txt"), "sleep_probe:250").unwrap();
    let (s1, s2, s3) = tokio::join!(
        probe_cli_status(
            "codex",
            &cache,
            Some(std::slice::from_ref(&bin1)),
            &[],
            Some(&home)
        ),
        probe_cli_status(
            "codex",
            &cache,
            Some(std::slice::from_ref(&bin1)),
            &[],
            Some(&home)
        ),
        probe_cli_status(
            "codex",
            &cache,
            Some(std::slice::from_ref(&bin1)),
            &[],
            Some(&home)
        ),
    );
    assert!(s1.installed && s1.available);
    assert_eq!(s1.version.as_deref(), Some("codex 9.9.9-fake"));
    assert_eq!(s2.version, s1.version);
    assert_eq!(s3.version, s1.version);
    assert_eq!(
        probe_hits(),
        1,
        "3 concurrent initial probes must run --version only once"
    );

    // 3. Re-probing within TTL hits cache (still 1); changing resolved binary path invalidates cache (2).
    let cached = probe_cli_status(
        "codex",
        &cache,
        Some(std::slice::from_ref(&bin1)),
        &[],
        Some(&home),
    )
    .await;
    assert_eq!(cached.version.as_deref(), Some("codex 9.9.9-fake"));
    assert_eq!(probe_hits(), 1);

    std::fs::write(home.join("probe_mode.txt"), "version:codex 10.0.1").unwrap();
    let updated = probe_cli_status(
        "codex",
        &cache,
        Some(std::slice::from_ref(&bin2)),
        &[],
        Some(&home),
    )
    .await;
    assert_eq!(updated.version.as_deref(), Some("codex 10.0.1"));
    assert_eq!(
        probe_hits(),
        2,
        "path change must invalidate cache and re-probe"
    );

    cache.clear();
    let after_clear = probe_cli_status(
        "codex",
        &cache,
        Some(std::slice::from_ref(&bin2)),
        &[],
        Some(&home),
    )
    .await;
    assert_eq!(after_clear.version.as_deref(), Some("codex 10.0.1"));
    assert_eq!(probe_hits(), 3, "clear must drop cached entry and re-probe");

    // 4. Failed probe / stderr-only / untrusted stdout never upload stderr or untrusted lines as version.
    let cache_err = CliProbeCache::default();
    std::fs::write(home.join("probe_mode.txt"), "fail_probe").unwrap();
    let fail_snap = probe_cli_status(
        "codex",
        &cache_err,
        Some(std::slice::from_ref(&bin1)),
        &[],
        Some(&home),
    )
    .await;
    assert!(!fail_snap.available);
    assert_eq!(fail_snap.version, None);
    assert_eq!(
        fail_snap.unavailable_code.as_deref(),
        Some("cli_probe_failed")
    );

    let cache_stderr = CliProbeCache::default();
    std::fs::write(home.join("probe_mode.txt"), "stderr_only_ok").unwrap();
    let stderr_snap = probe_cli_status(
        "codex",
        &cache_stderr,
        Some(std::slice::from_ref(&bin1)),
        &[],
        Some(&home),
    )
    .await;
    assert!(stderr_snap.installed && stderr_snap.available);
    assert_eq!(stderr_snap.version, None);

    let cache_untrusted = CliProbeCache::default();
    std::fs::write(home.join("probe_mode.txt"), "untrusted_stdout").unwrap();
    let untrusted_snap = probe_cli_status(
        "codex",
        &cache_untrusted,
        Some(std::slice::from_ref(&bin1)),
        &[],
        Some(&home),
    )
    .await;
    assert!(untrusted_snap.installed && untrusted_snap.available);
    assert_eq!(untrusted_snap.version, None);

    // 5. Cold-start timeout never strips launch capability (keeps installed=true, available=true),
    //    and preserves previously verified version for the same binary fingerprint.
    let cache_to = CliProbeCache::with_probe_timeout(Duration::from_millis(120));
    std::fs::write(home.join("probe_mode.txt"), "sleep_probe:600").unwrap();
    let to_snap = probe_cli_status(
        "codex",
        &cache_to,
        Some(std::slice::from_ref(&bin1)),
        &[],
        Some(&home),
    )
    .await;
    assert!(to_snap.installed);
    assert!(
        to_snap.available,
        "cold-start timeout must not strip launch capability: {to_snap:?}"
    );
    assert_eq!(to_snap.unavailable_code, None);
    assert_eq!(to_snap.version, None);

    // Verify once when warm, expire TTL, then time out again -> keeps available=true AND verified version!
    cache_to.expire_for_test("codex");
    std::fs::write(home.join("probe_mode.txt"), "version:codex 11.2.3").unwrap();
    let warm_snap = probe_cli_status(
        "codex",
        &cache_to,
        Some(std::slice::from_ref(&bin1)),
        &[],
        Some(&home),
    )
    .await;
    assert_eq!(warm_snap.version.as_deref(), Some("codex 11.2.3"));
    cache_to.expire_for_test("codex");
    std::fs::write(home.join("probe_mode.txt"), "sleep_probe:600").unwrap();
    let preserved_snap = probe_cli_status(
        "codex",
        &cache_to,
        Some(std::slice::from_ref(&bin1)),
        &[],
        Some(&home),
    )
    .await;
    assert!(preserved_snap.installed && preserved_snap.available);
    assert_eq!(preserved_snap.unavailable_code, None);
    assert_eq!(preserved_snap.version.as_deref(), Some("codex 11.2.3"));
}

#[test]
fn cli_protocol_argv_contracts_and_strict_output_validation() {
    let att_img = StagedOpAttachment {
        attachment_id: "a1".into(),
        file_name: "shot 1.png".into(),
        mime: "image/png".into(),
        size: 10,
        sha256: "0".repeat(64),
        local_path: r"C:\work\dir & 中文\shot 1.png".into(),
    };
    let att_txt = StagedOpAttachment {
        attachment_id: "a2".into(),
        file_name: "spec.md".into(),
        mime: "text/markdown".into(),
        size: 10,
        sha256: "1".repeat(64),
        local_path: r"C:\work\dir & 中文\spec.md".into(),
    };

    // 1. Codex create & resume exact argv order + --image only for image + never --skip-git-repo-check / --last
    let raw_instr = "  keep spaces\r\nand CRLF  ";
    let c_new =
        build_cli_invocation("codex", "create", None, raw_instr, &[att_img.clone()]).unwrap();
    assert_eq!(
        c_new.args,
        vec![
            "exec",
            "--sandbox",
            "workspace-write",
            "--json",
            "--image",
            &att_img.local_path,
            "-"
        ]
    );
    assert_eq!(c_new.stdin_bytes, raw_instr.as_bytes());

    let uid = "11111111-1111-4111-8111-111111111111";
    let c_res =
        build_cli_invocation("codex", "append", Some(uid), raw_instr, &[att_img.clone()]).unwrap();
    assert_eq!(
        c_res.args,
        vec![
            "exec",
            "--sandbox",
            "workspace-write",
            "resume",
            "--json",
            uid,
            "--image",
            &att_img.local_path,
            "-"
        ]
    );

    // 2. Pi uses --session (NEVER --session-id / --continue / --last), @path attachments, exact raw stdin bytes
    let p_res = build_cli_invocation(
        "pi",
        "append",
        Some(uid),
        raw_instr,
        &[att_img.clone(), att_txt.clone()],
    )
    .unwrap();
    assert_eq!(
        p_res.args,
        vec![
            "-p",
            "--mode",
            "json",
            "--session",
            uid,
            &format!("@{}", att_img.local_path),
            &format!("@{}", att_txt.local_path)
        ]
    );
    assert_eq!(p_res.stdin_bytes, raw_instr.as_bytes());
    assert!(!p_res
        .args
        .iter()
        .any(|a| a == "--session-id" || a == "--continue" || a == "--last"));

    // 3. DSH requires full session-<uuid> prefix; bare UUID or short prefix rejected
    assert!(!is_valid_cli_session_id("deepseek", uid));
    assert!(!is_valid_cli_session_id("deepseek", "session-11111111"));
    assert!(is_valid_cli_session_id(
        "deepseek",
        &format!("session-{uid}")
    ));
    let d_res = build_cli_invocation(
        "deepseek",
        "append",
        Some(&format!("session-{uid}")),
        "hi",
        &[],
    )
    .unwrap();
    assert_eq!(
        d_res.args,
        vec![
            "--profile",
            "headless",
            "--json",
            "--session-id",
            &format!("session-{uid}")
        ]
    );

    // 4. Claude Code uses --print --output-format json [--resume <uuid>]
    let cl_res = build_cli_invocation("claude", "append", Some(uid), "hi", &[]).unwrap();
    assert_eq!(
        cl_res.args,
        vec!["--print", "--output-format", "json", "--resume", uid]
    );

    // Prefix IDs rejected for all 4 CLIs
    for ex in ["codex", "pi", "deepseek", "claude"] {
        assert!(!is_valid_cli_session_id(ex, "11111111"));
        assert!(!is_valid_cli_session_id(ex, "--last"));
    }

    // 5. Parser edge & error cases (zero stderr / thinking leakage)
    let wd = tempdir().unwrap();

    // Pi willRetry=true -> cli_incomplete_turn; agent_settled.aborted=true -> cli_turn_aborted; wrong cwd -> ownership conflict
    let pi_retry = parse_cli_output(
        "pi",
        "create",
        None,
        wd.path(),
        Some(0),
        &format!(
            "{{\"type\":\"session\",\"id\":\"{uid}\"}}\n{{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"ok\"}}]}}}}\n{{\"type\":\"agent_end\",\"willRetry\":true}}\n"
        ),
        "STDERR_SECRET_1",
    );
    assert!(matches!(
        pi_retry,
        CliParseOutcome::Failed {
            reason_code: "cli_incomplete_turn",
            ..
        }
    ));

    let pi_aborted = parse_cli_output(
        "pi",
        "create",
        None,
        wd.path(),
        Some(0),
        &format!(
            "{{\"type\":\"session\",\"id\":\"{uid}\"}}\n{{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"ok\"}}]}}}}\n{{\"type\":\"agent_end\",\"willRetry\":false}}\n{{\"type\":\"agent_settled\",\"aborted\":true}}\n"
        ),
        "STDERR_SECRET_2",
    );
    assert!(matches!(
        pi_aborted,
        CliParseOutcome::Failed {
            reason_code: "cli_turn_aborted",
            ..
        }
    ));

    let other_dir = tempdir().unwrap();
    let pi_wrong_cwd = parse_cli_output(
        "pi",
        "create",
        None,
        wd.path(),
        Some(0),
        &format!(
            "{{\"type\":\"session\",\"id\":\"{uid}\",\"cwd\":{}}}\n{{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"ok\"}}]}}}}\n{{\"type\":\"agent_end\",\"willRetry\":false}}\n",
            serde_json::to_string(&other_dir.path().to_string_lossy()).unwrap()
        ),
        "",
    );
    assert!(matches!(
        pi_wrong_cwd,
        CliParseOutcome::Failed {
            reason_code: "native_session_ownership_conflict",
            ..
        }
    ));

    // DSH accepts both `text` (0.4.0-rc.2) and `answer`, rejects reason.kind != completed, rejects non-zero exit
    let dsh_sid = format!("session-{uid}");
    let dsh_ans = parse_cli_output(
        "deepseek",
        "create",
        None,
        wd.path(),
        Some(0),
        &format!(
            "{{\"type\":\"session\",\"sessionId\":\"{dsh_sid}\"}}\n{{\"type\":\"final\",\"sessionId\":\"{dsh_sid}\",\"reason\":{{\"kind\":\"completed\"}},\"answer\":\"from-answer\"}}\n"
        ),
        "STDERR_SECRET_3",
    );
    assert_eq!(
        dsh_ans,
        CliParseOutcome::Completed {
            native_session_id: dsh_sid.clone(),
            native_turn_id: None,
            content: "from-answer".into(),
        }
    );

    let dsh_non_completed = parse_cli_output(
        "deepseek",
        "create",
        None,
        wd.path(),
        Some(0),
        &format!(
            "{{\"type\":\"final\",\"sessionId\":\"{dsh_sid}\",\"reason\":{{\"kind\":\"max_steps\"}},\"text\":\"partial\"}}\n"
        ),
        "STDERR_SECRET_4",
    );
    match dsh_non_completed {
        CliParseOutcome::Failed {
            reason_code,
            summary,
            ..
        } => {
            assert_eq!(reason_code, "cli_turn_failed");
            assert!(!summary.contains("STDERR_SECRET_4"));
        }
        other => panic!("expected failed, got {other:?}"),
    }

    // Claude Code: is_error=true, subtype!=success, empty result, permission_denials
    let cl_err = parse_cli_output(
        "claude",
        "create",
        None,
        wd.path(),
        Some(0),
        &format!(
            "{{\"type\":\"result\",\"session_id\":\"{uid}\",\"subtype\":\"error_max_turns\",\"is_error\":true,\"result\":\"err\"}}"
        ),
        "STDERR_SECRET_5",
    );
    match cl_err {
        CliParseOutcome::Failed { summary, .. } => assert!(!summary.contains("STDERR_SECRET_5")),
        other => panic!("expected failed, got {other:?}"),
    }

    let cl_perm = parse_cli_output(
        "claude",
        "create",
        None,
        wd.path(),
        Some(0),
        &format!(
            "{{\"type\":\"result\",\"session_id\":\"{uid}\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"\",\"permission_denials\":[{{\"tool\":\"Bash\"}}]}}"
        ),
        "",
    );
    assert!(matches!(
        cl_perm,
        CliParseOutcome::Failed {
            reason_code: "native_approval_required",
            ..
        }
    ));
}

#[tokio::test]
async fn cli_exec_all_four_create_resume_attachments_special_chars_cancel_timeout_and_idempotency()
{
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("host-data");
    let home_dir = dir.path().join("home");
    let fake_bin = dir.path().join("fake-bin");
    // Windows-friendly directory name with spaces, Chinese, and shell metacharacters (& ^)
    let work_dir = dir.path().join("项目 work & dir ^1");
    std::fs::create_dir_all(&home_dir).unwrap();
    std::fs::create_dir_all(&fake_bin).unwrap();
    std::fs::create_dir_all(work_dir.join(".git")).unwrap();
    install_fake_clis(&fake_bin, &["codex", "pi", "dsh", "claude"]);

    // Local authenticated attachment mock server
    let img_bytes: Arc<Vec<u8>> =
        Arc::new(b"\x89PNG\r\n\x1a\nFAKE_IMAGE_ORIGINAL_BYTES_12345".to_vec());
    let img_sha = hex::encode(Sha256::digest(img_bytes.as_slice()));
    let att_id = Uuid::new_v4().to_string();
    let att_id_srv = att_id.clone();
    let img_srv = img_bytes.clone();
    let img_sha_srv = img_sha.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let srv_handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let expected_aid = att_id_srv.clone();
            let bytes = img_srv.clone();
            let sha = img_sha_srv.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let authed = req
                    .lines()
                    .any(|l| l.eq_ignore_ascii_case("authorization: bearer chost_cli_test"));
                if !authed {
                    let _ = stream
                        .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }
                let want_suffix = format!("/attachments/{expected_aid} ");
                if first_line.starts_with("GET /v1/personal-agent/host-ops/")
                    && first_line.contains(&want_suffix)
                {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nx-attachment-sha256: {sha}\r\nx-attachment-size: {}\r\nx-attachment-name: design.png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bytes.len(),
                        bytes.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(&bytes).await;
                } else {
                    let _ = stream
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
            });
        }
    });

    let rt = HostRuntime::with_data_dir(
        data_dir,
        HostRuntimeOptions {
            home_dir_override: Some(home_dir.clone()),
            cli_search_paths_override: Some(vec![fake_bin.clone()]),
            cli_timeout: Duration::from_secs(2),
            ..HostRuntimeOptions::default()
        },
    )
    .unwrap();
    rt.set_cli_test_seed_env(vec![
        ("DATABASE_URL".into(), "postgres://test:secret@localhost/db".into()),
        ("JWT_SECRET".into(), "jwt-secret-value".into()),
        ("AGENT_MASTER_KEY".into(), "agent-master-key".into()),
        ("AGENT_SERVICE_TOKEN".into(), "agent-service-token".into()),
        ("AGENT_INTERNAL_BIND".into(), "127.0.0.1:9000".into()),
        ("CHAT_HOST_DATA_DIR".into(), "/tmp/host-data".into()),
        ("CHAT_HOST_TOKEN".into(), "chost_secret_token".into()),
        ("CHAT_ACCESS_TOKEN".into(), "chat_access_token".into()),
        ("CHAT_REFRESH_TOKEN".into(), "chat_refresh_token".into()),
        ("CHAT_SUPERVISOR_API_KEY".into(), "sup-secret-key".into()),
        ("CHAT_SUPERVISOR_API_BASE_URL".into(), "https://sup.example.com".into()),
        ("CHAT_SUPERVISOR_API_MODEL".into(), "sup-model".into()),
        ("OPENAI_API_KEY".into(), "sk-openai-secret".into()),
        ("ANTHROPIC_API_KEY".into(), "sk-anthropic-secret".into()),
        ("GEMINI_API_KEY".into(), "AIza-gemini-secret".into()),
        ("CHAT_TEST_UNSCRUBBED_SENTINEL".into(), "keep-me".into()),
    ]);
    let auth = HostAuthStore {
        server_url: base.clone(),
        host_id: Some("host-cli-1".into()),
        host_token: Some("chost_cli_test".into()),
        access_token: String::new(),
        refresh_token: None,
        host_name: Some("CliHost".into()),
        account_user_id: Some("owner-1".into()),
    };
    rt.set_auth(auth.clone());
    let (tx, mut rx) = mpsc::channel(128);
    let drain_handle = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    rt.handle_frame_for_test(
        &json!({ "type": "host_ready", "host_id": "host-cli-1" }).to_string(),
        &auth,
        &tx,
    )
    .await;
    rt.handle_frame_for_test(
        &json!({
            "type": "host_grants_sync",
            "host_id": "host-cli-1",
            "grants_version": 1,
            "ttl_secs": 3600,
            "grants": [{ "user_id": "owner-1", "role": "owner" }]
        })
        .to_string(),
        &auth,
        &tx,
    )
    .await;

    let scope = PersonalAgentScope::new(&base, "host-cli-1", "owner-1").unwrap();
    rt.update_personal_agent_settings(
        &scope,
        PersonalAgentLocalSettingsPatch {
            allowed_roots: Some(vec![work_dir.to_string_lossy().into_owned()]),
            harnesses: Some(vec![
                HarnessTogglePatch {
                    id: "codex".into(),
                    enabled: Some(true),
                    ..Default::default()
                },
                HarnessTogglePatch {
                    id: "pi".into(),
                    enabled: Some(true),
                    ..Default::default()
                },
                HarnessTogglePatch {
                    id: "deepseek".into(),
                    enabled: Some(true),
                    ..Default::default()
                },
                HarnessTogglePatch {
                    id: "claude".into(),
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

    // 1. Live capability probing reports installed + version for all 4 enabled CLIs.
    let caps = rt
        .handle_rpc(
            "pa_get_capabilities",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-cli-1",
                "requester_user_id": "owner-1",
                "grants_version": 1
            }),
        )
        .await
        .unwrap();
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
                .contains(&format!("{bin} 9.9.9-fake")),
            "{id}: {h}"
        );
        let probe_env_log =
            std::fs::read_to_string(home_dir.join(format!("probe_env_{bin}.log"))).unwrap();
        assert!(
            probe_env_log.contains("leaked=\n"),
            "host secrets leaked to {id} --version probe: {probe_env_log}"
        );
        assert!(
            probe_env_log.contains("unscrubbed=keep-me\n"),
            "seed env sentinel missing in {id} --version probe: {probe_env_log}"
        );
    }

    // 2. Create + resume + original PNG attachment + exact CRLF/whitespace stdin + scrubbed env for ALL 4 CLIs.
    let raw_instr = "  首行\r\n第二行 & | < > ^ %  ";
    for (executor, bin_name) in [
        ("codex", "codex"),
        ("pi", "pi"),
        ("deepseek", "dsh"),
        ("claude", "claude"),
    ] {
        let task_id = Uuid::new_v4().to_string();
        let op1 = Uuid::new_v4().to_string();
        let sub1 = json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-cli-1",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": task_id,
            "operation_id": op1,
            "kind": "create",
            "task_kind": "harness",
            "executor": executor,
            "work_dir": work_dir.to_string_lossy(),
            "instruction": raw_instr,
            "attachment_ids": [att_id]
        });
        rt.handle_rpc("pa_op_submit", sub1.clone()).await.unwrap();
        let st1 = wait_pa_status(
            &rt,
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-cli-1",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": task_id,
                "operation_id": op1
            }),
            &["completed"],
        )
        .await;
        let bound_sid = st1["native_session_id"]
            .as_str()
            .expect("bound native_session_id")
            .to_string();
        assert!(
            is_valid_cli_session_id(executor, &bound_sid),
            "{executor}: {bound_sid}"
        );
        let content1 = st1["latest_event"]["content"].as_str().unwrap();
        assert!(
            content1.contains(&format!("ok:{bin_name}:new")),
            "{content1}"
        );
        assert!(!content1.contains("TOP_SECRET_STDERR"), "{content1}");
        assert!(!content1.contains("SECRET_THINKING"), "{content1}");
        // Verify attachment arrived & staged temp dir cleaned up
        assert!(
            content1.contains(&format!(":{}", img_bytes.len())),
            "{content1}"
        );
        let op1_dir_name = Uuid::parse_str(&op1).unwrap().simple().to_string();
        let canon_work_dir = work_dir.canonicalize().unwrap_or_else(|_| work_dir.clone());
        let expected_staged_dir = PathBuf::from(crate::dirs::clean_path_str(
            &canon_work_dir.join(".chat-pa-tmp").join(&op1_dir_name),
        ));
        assert!(
            !expected_staged_dir.exists(),
            "{executor}: staged dir {expected_staged_dir:?} must be cleaned up after completion"
        );
        assert!(
            !work_dir.join(".chat-pa-tmp").exists(),
            "{executor}: .chat-pa-tmp root must be removed when empty after completion"
        );

        // Verify staged attachment path was inside expected_staged_dir, exact stdin raw bytes (for codex/pi), and scrubbed env
        let log1 =
            std::fs::read_to_string(home_dir.join(format!("last_{bin_name}_1.log"))).unwrap();
        let att_paths_line = log1
            .lines()
            .find_map(|l| l.strip_prefix("att_paths="))
            .expect("log must record att_paths");
        let observed_paths: Vec<&str> = att_paths_line
            .split('\u{001f}')
            .filter(|s| !s.is_empty())
            .collect();
        assert_eq!(
            observed_paths.len(),
            1,
            "{executor}: expected 1 observed staged attachment path, got {observed_paths:?} in {log1}"
        );
        let observed_path = Path::new(observed_paths[0]);
        assert!(
            observed_path.starts_with(&expected_staged_dir),
            "{executor}: staged attachment path {observed_path:?} must reside inside {expected_staged_dir:?}"
        );
        assert!(
            log1.contains("leaked=\n"),
            "host secrets leaked to {executor}: {log1}"
        );
        assert!(
            log1.contains("unscrubbed=keep-me\n"),
            "seed env sentinel missing in {executor}: {log1}"
        );
        if matches!(executor, "codex" | "pi") {
            let want_hex = hex::encode(raw_instr.as_bytes());
            assert!(
                log1.contains(&format!("stdin_hex={want_hex}\n")),
                "{executor}: {log1}"
            );
        }

        // Idempotent replay MUST NOT re-invoke fake CLI
        let replay = rt.handle_rpc("pa_op_submit", sub1).await.unwrap();
        assert_eq!(replay["replayed"], true);
        assert_eq!(
            std::fs::read_to_string(home_dir.join(format!("count_{bin_name}.txt")))
                .unwrap()
                .trim(),
            "1"
        );

        // Resume same native_session_id
        let op2 = Uuid::new_v4().to_string();
        rt.handle_rpc(
            "pa_op_submit",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-cli-1",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": task_id,
                "operation_id": op2,
                "kind": "append",
                "task_kind": "harness",
                "executor": executor,
                "work_dir": work_dir.to_string_lossy(),
                "native_session_id": bound_sid,
                "instruction": "第二轮续聊"
            }),
        )
        .await
        .unwrap();
        let st2 = wait_pa_status(
            &rt,
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-cli-1",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": task_id,
                "operation_id": op2
            }),
            &["completed"],
        )
        .await;
        let content2 = st2["latest_event"]["content"].as_str().unwrap();
        assert!(
            content2.contains(&format!("ok:{bin_name}:resume|prev=")),
            "{content2}"
        );
    }

    // 3. Wrong session ID returned on resume -> native_session_conflict; missing login -> missing_native_login;
    //    missing attachment -> not_started without spawning; DSH nonzero with completed -> cli_exit_nonzero.
    std::fs::write(home_dir.join("fake_mode.txt"), "wrong_session_id").unwrap();
    let bad_sid_op = Uuid::new_v4().to_string();
    let bad_sid_task = Uuid::new_v4().to_string();
    rt.handle_rpc(
        "pa_op_submit",
        json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-cli-1",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": bad_sid_task,
            "operation_id": bad_sid_op,
            "kind": "append",
            "task_kind": "harness",
            "executor": "codex",
            "work_dir": work_dir.to_string_lossy(),
            "native_session_id": "11111111-1111-4111-8111-111111111111",
            "instruction": "wrong sid"
        }),
    )
    .await
    .unwrap();
    let st_bad_sid = wait_pa_status(
        &rt,
        json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-cli-1",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": bad_sid_task,
            "operation_id": bad_sid_op
        }),
        &["failed"],
    )
    .await;
    assert_eq!(st_bad_sid["error_code"], "native_session_conflict");

    std::fs::write(home_dir.join("fake_mode.txt"), "nonzero_completed").unwrap();
    let dsh_nz_task = Uuid::new_v4().to_string();
    let dsh_nz_op = Uuid::new_v4().to_string();
    rt.handle_rpc(
        "pa_op_submit",
        json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-cli-1",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": dsh_nz_task,
            "operation_id": dsh_nz_op,
            "kind": "create",
            "task_kind": "harness",
            "executor": "deepseek",
            "work_dir": work_dir.to_string_lossy(),
            "instruction": "nonzero"
        }),
    )
    .await
    .unwrap();
    let st_nz = wait_pa_status(
        &rt,
        json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-cli-1",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": dsh_nz_task,
            "operation_id": dsh_nz_op
        }),
        &["failed"],
    )
    .await;
    assert_eq!(st_nz["error_code"], "cli_exit_nonzero");
    assert!(!st_nz.to_string().contains("TOP_SECRET_STDERR"));

    std::fs::write(home_dir.join("fake_mode.txt"), "missing_login").unwrap();
    let nl_task = Uuid::new_v4().to_string();
    let nl_op = Uuid::new_v4().to_string();
    rt.handle_rpc(
        "pa_op_submit",
        json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-cli-1",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": nl_task,
            "operation_id": nl_op,
            "kind": "create",
            "task_kind": "harness",
            "executor": "claude",
            "work_dir": work_dir.to_string_lossy(),
            "instruction": "need login"
        }),
    )
    .await
    .unwrap();
    let st_nl = wait_pa_status(
        &rt,
        json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-cli-1",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": nl_task,
            "operation_id": nl_op
        }),
        &["failed"],
    )
    .await;
    assert_eq!(st_nl["error_code"], "missing_native_login");
    assert_eq!(st_nl["result"]["not_started"], true);

    // Missing attachment -> fails not_started without spawning CLI
    let miss_task = Uuid::new_v4().to_string();
    let miss_op = Uuid::new_v4().to_string();
    rt.handle_rpc(
        "pa_op_submit",
        json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-cli-1",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": miss_task,
            "operation_id": miss_op,
            "kind": "create",
            "task_kind": "harness",
            "executor": "pi",
            "work_dir": work_dir.to_string_lossy(),
            "instruction": "read missing file",
            "attachment_ids": [Uuid::new_v4().to_string()]
        }),
    )
    .await
    .unwrap();
    let st_miss = wait_pa_status(
        &rt,
        json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-cli-1",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": miss_task,
            "operation_id": miss_op
        }),
        &["failed"],
    )
    .await;
    assert_eq!(st_miss["result"]["not_started"], true);

    // 4. Timeout kills child process tree (`cli_timed_out`) & live cancel kills process tree (`stopping` -> `canceled`).
    std::fs::write(home_dir.join("fake_mode.txt"), "sleep").unwrap();
    let to_task = Uuid::new_v4().to_string();
    let to_op = Uuid::new_v4().to_string();
    rt.handle_rpc(
        "pa_op_submit",
        json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-cli-1",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": to_task,
            "operation_id": to_op,
            "kind": "create",
            "task_kind": "harness",
            "executor": "pi",
            "work_dir": work_dir.to_string_lossy(),
            "instruction": "timeout me"
        }),
    )
    .await
    .unwrap();
    let st_to = wait_pa_status(
        &rt,
        json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-cli-1",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": to_task,
            "operation_id": to_op
        }),
        &["failed"],
    )
    .await;
    assert_eq!(st_to["error_code"], "cli_timed_out");
    assert_eq!(st_to["result"]["timed_out"], true);

    // Live cancel while sleeping
    let can_task = Uuid::new_v4().to_string();
    let can_op = Uuid::new_v4().to_string();
    rt.handle_rpc(
        "pa_op_submit",
        json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-cli-1",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": can_task,
            "operation_id": can_op,
            "kind": "create",
            "task_kind": "harness",
            "executor": "claude",
            "work_dir": work_dir.to_string_lossy(),
            "instruction": "cancel me"
        }),
    )
    .await
    .unwrap();
    let _ = wait_pa_status(
        &rt,
        json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-cli-1",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": can_task,
            "operation_id": can_op
        }),
        &["running"],
    )
    .await;
    let can_resp = rt
        .handle_rpc(
            "pa_op_cancel",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-cli-1",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": can_task,
                "operation_id": can_op,
                "reason": "stop now"
            }),
        )
        .await
        .unwrap();
    assert_eq!(can_resp["cancel_state"], "stopping");
    assert_eq!(can_resp["cancel_supported"], true);
    let st_can = wait_pa_status(
        &rt,
        json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-cli-1",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": can_task,
            "operation_id": can_op
        }),
        &["canceled"],
    )
    .await;
    assert_eq!(st_can["status"], "canceled");

    // Canceling already-terminal op reports `already_terminal`; canceling dispatched Antigravity reports `unsupported_by_native`.
    let already = rt
        .handle_rpc(
            "pa_op_cancel",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-cli-1",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": can_task,
                "operation_id": can_op
            }),
        )
        .await
        .unwrap();
    assert_eq!(already["cancel_state"], "already_terminal");
    assert_eq!(already["already_terminal"], true);

    let ag_task = Uuid::new_v4().to_string();
    let ag_op = Uuid::new_v4().to_string();
    let ag_req = json!({ "task_id": ag_task, "executor": "antigravity" });
    rt.store
        .pa_submit_operation(
            &scope,
            &ag_op,
            &ag_task,
            "append",
            "harness",
            "antigravity",
            &compute_pa_request_hash(&ag_req),
            &ag_req.to_string(),
            Some("conv-ag-1"),
            None,
            None,
            true,
        )
        .unwrap();
    rt.store.pa_claim_for_execution(&scope, &ag_op).unwrap();
    let ag_can = rt
        .handle_rpc(
            "pa_op_cancel",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-cli-1",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": ag_task,
                "operation_id": ag_op
            }),
        )
        .await
        .unwrap();
    assert_eq!(ag_can["cancel_state"], "unsupported_by_native");
    assert_eq!(ag_can["cancel_supported"], false);

    // Tear down background drain & mock server cleanly.
    drain_handle.abort();
    srv_handle.abort();
    rt.shutdown_all().await;
}

#[tokio::test]
async fn delivered_instruction_and_pa_upload_artifact_policy_enforced() {
    // 1. CLI protocol records verbatim delivered_instruction & exact attachment delivery modes.
    let raw_instr = "  keep CRLF & indent\r\n第二行  ";
    let att_img = StagedOpAttachment {
        attachment_id: "att-img-1".into(),
        file_name: "shot.png".into(),
        mime: "image/png".into(),
        size: 16,
        sha256: "a".repeat(64),
        local_path: "/work/.chat-pa-tmp/op1/01_shot.png".into(),
    };
    let att_txt = StagedOpAttachment {
        attachment_id: "att-txt-2".into(),
        file_name: "notes.txt".into(),
        mime: "text/plain".into(),
        size: 12,
        sha256: "b".repeat(64),
        local_path: "/work/.chat-pa-tmp/op1/02_notes.txt".into(),
    };
    let codex_spec = build_cli_invocation(
        "codex",
        "create",
        None,
        raw_instr,
        &[att_img.clone(), att_txt.clone()],
    )
    .unwrap();
    assert_eq!(
        codex_spec.delivered_instruction.as_bytes(),
        codex_spec.stdin_bytes.as_slice()
    );
    assert!(codex_spec.delivered_instruction.starts_with(raw_instr));
    assert!(codex_spec
        .delivered_instruction
        .contains("[Chat Attachments]"));
    assert!(codex_spec.delivered_instruction.contains("02_notes.txt"));
    assert!(!codex_spec.delivered_instruction.contains("01_shot.png"));
    assert_eq!(codex_spec.delivered_attachments.len(), 2);
    assert_eq!(
        codex_spec.delivered_attachments[0].delivery,
        "cli_flag_image"
    );
    assert_eq!(
        codex_spec.delivered_attachments[1].delivery,
        "stdin_attachment_block"
    );

    let pi_spec = build_cli_invocation(
        "pi",
        "create",
        None,
        raw_instr,
        &[att_img.clone(), att_txt.clone()],
    )
    .unwrap();
    assert_eq!(pi_spec.delivered_instruction, raw_instr);
    assert_eq!(pi_spec.delivered_attachments[0].delivery, "cli_arg_at_path");
    assert_eq!(pi_spec.delivered_attachments[1].delivery, "cli_arg_at_path");

    for exec in ["deepseek", "claude"] {
        let spec =
            build_cli_invocation(exec, "create", None, raw_instr, &[att_img.clone()]).unwrap();
        assert_eq!(
            spec.delivered_instruction.as_bytes(),
            spec.stdin_bytes.as_slice()
        );
        assert!(spec.delivered_instruction.starts_with(raw_instr));
        assert!(spec.delivered_instruction.contains("01_shot.png"));
        assert_eq!(
            spec.delivered_attachments[0].delivery,
            "stdin_attachment_block"
        );
    }

    // 2. pa_upload_artifact enforces local_tools_enabled, approval_mode, authorized_roots,
    //    sensitive paths, expected_work_dir containment, and uploads real bytes directly.
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("host-data");
    let root_a = dir.path().join("root-a");
    let root_b = dir.path().join("root-b");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(root_a.join("dist")).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let png_bytes = b"\x89PNG\r\n\x1a\nfake-artifact-png".to_vec();
    let report_path = root_a.join("dist").join("shot.png");
    let env_path = root_a.join(".env");
    let other_root_file = root_b.join("other.txt");
    let outside_file = outside.join("secret.txt");
    std::fs::write(&report_path, &png_bytes).unwrap();
    std::fs::write(&env_path, b"SECRET=1").unwrap();
    std::fs::write(&other_root_file, b"other").unwrap();
    std::fs::write(&outside_file, b"outside").unwrap();

    let captured_body: Arc<std::sync::Mutex<Vec<u8>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured_srv = captured_body.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task_id = Uuid::new_v4().to_string();
    let upload_id = Uuid::new_v4().to_string();
    let task_id_srv = task_id.clone();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let cap = captured_srv.clone();
            let tid = task_id_srv.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while let Ok(n) = s.read(&mut chunk).await {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let hdr = String::from_utf8_lossy(&buf[..pos]);
                        let cl: usize = hdr
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if buf.len() >= pos + 4 + cl {
                            break;
                        }
                    }
                }
                *cap.lock().unwrap() = buf;
                let resp_body = json!({
                    "artifact_id": Uuid::new_v4(),
                    "attachment_id": Uuid::new_v4(),
                    "message_id": Uuid::new_v4(),
                    "task_id": tid,
                    "file_name": "shot.png",
                    "mime": "image/png",
                    "size": 25,
                    "has_thumb": false,
                    "source": "on_demand",
                    "replayed": false
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });

    let rt = HostRuntime::with_data_dir(
        data_dir,
        HostRuntimeOptions {
            desktop_account_scoped: false,
            ..HostRuntimeOptions::default()
        },
    )
    .unwrap();
    let auth = HostAuthStore {
        server_url: base.clone(),
        host_token: Some("chost_art_tok".into()),
        host_id: Some("host-art-1".into()),
        host_name: Some("ArtHost".into()),
        account_user_id: Some("owner-1".into()),
        access_token: String::new(),
        refresh_token: None,
    };
    rt.set_auth(auth.clone());
    let (tx, mut rx) = mpsc::channel(32);
    let drain_handle = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    rt.handle_frame_for_test(
        &json!({ "type": "host_ready", "host_id": "host-art-1" }).to_string(),
        &auth,
        &tx,
    )
    .await;
    rt.handle_frame_for_test(
        &json!({
            "type": "host_grants_sync",
            "host_id": "host-art-1",
            "grants_version": 1,
            "ttl_secs": 3600,
            "grants": [{ "user_id": "owner-1", "role": "owner" }]
        })
        .to_string(),
        &auth,
        &tx,
    )
    .await;
    let scope = PersonalAgentScope::new(&base, "host-art-1", "owner-1").unwrap();

    let call_upload = |path: &Path| {
        json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-art-1",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": task_id,
            "path": path.to_string_lossy(),
            "client_upload_id": upload_id,
            "expected_work_dir": root_a.to_string_lossy(),
        })
    };

    // Disabled local tools -> rejected
    let err = rt
        .handle_rpc("pa_upload_artifact", call_upload(&report_path))
        .await
        .unwrap_err();
    assert!(err.starts_with("local_tools_disabled:"), "{err}");

    // Enable local tools in `ask` approval_mode -> rejected
    rt.update_personal_agent_settings(
        &scope,
        PersonalAgentLocalSettingsPatch {
            local_tools_enabled: Some(true),
            approval_mode: Some("ask".into()),
            allowed_roots: Some(vec![
                root_a.to_string_lossy().into_owned(),
                root_b.to_string_lossy().into_owned(),
            ]),
            ..Default::default()
        },
    )
    .unwrap();
    let err = rt
        .handle_rpc("pa_upload_artifact", call_upload(&report_path))
        .await
        .unwrap_err();
    assert!(err.starts_with("approval_required:"), "{err}");

    // Switch to auto_read -> sensitive, outside authorized roots, and outside task work_dir all rejected
    rt.update_personal_agent_settings(
        &scope,
        PersonalAgentLocalSettingsPatch {
            approval_mode: Some("auto_read".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let err_env = rt
        .handle_rpc("pa_upload_artifact", call_upload(&env_path))
        .await
        .unwrap_err();
    assert!(err_env.starts_with("sensitive_path:"), "{err_env}");
    let err_out = rt
        .handle_rpc("pa_upload_artifact", call_upload(&outside_file))
        .await
        .unwrap_err();
    assert!(
        err_out.starts_with("path_outside_authorized_dirs:"),
        "{err_out}"
    );
    let err_scope = rt
        .handle_rpc("pa_upload_artifact", call_upload(&other_root_file))
        .await
        .unwrap_err();
    assert!(
        err_scope.starts_with("path_outside_task_scope:"),
        "{err_scope}"
    );

    // Authorized file inside task work_dir -> uploads directly with Bearer host_token, sha256 & image/png
    let ok = rt
        .handle_rpc("pa_upload_artifact", call_upload(&report_path))
        .await
        .unwrap();
    assert_eq!(ok["task_id"], task_id);
    let raw_req = String::from_utf8_lossy(&captured_body.lock().unwrap()).into_owned();
    assert!(
        raw_req.contains("authorization: Bearer chost_art_tok")
            || raw_req.contains("Authorization: Bearer chost_art_tok")
    );
    assert!(raw_req.contains("image/png"));
    assert!(raw_req.contains(&hex::encode(Sha256::digest(&png_bytes))));
    assert!(raw_req.contains(&upload_id));

    drain_handle.abort();
    srv.abort();
    rt.shutdown_all().await;
}

#[test]
fn m25_append_generic_error_and_silent_exit_stay_cli_exit_nonzero() {
    let wd = tempdir().unwrap();
    let uid = "11111111-1111-4111-8111-111111111111";

    for stderr in [
        "Error: file not found in workspace",
        "binary does not exist on PATH",
        "",
    ] {
        let out = parse_cli_output("codex", "append", Some(uid), wd.path(), Some(1), "", stderr);
        assert_eq!(
            out,
            CliParseOutcome::Failed {
                reason_code: "cli_exit_nonzero",
                summary: "codex 执行异常退出（退出码 1）".into(),
                native_session_id: None,
                not_started: false,
            },
            "stderr={stderr:?}"
        );
    }

    for stderr in [
        "session not found: 11111111-1111-4111-8111-111111111111",
        "thread not found",
        "no conversation found with that id",
    ] {
        let out = parse_cli_output("codex", "append", Some(uid), wd.path(), Some(1), "", stderr);
        assert!(
            matches!(
                out,
                CliParseOutcome::Failed {
                    reason_code: "native_session_unavailable",
                    not_started: true,
                    ..
                }
            ),
            "stderr={stderr:?}, got={out:?}"
        );
    }
}

#[test]
fn l14_pi_retry_resets_transient_error_while_preserving_abort_without_agent_end_flag() {
    let wd = tempdir().unwrap();
    let uid = "22222222-2222-4222-8222-222222222222";

    // 1. Retry with `turn_start` clears previous error and `turn_diag` (even if attempt 1 error had "401")
    let stdout_retry_turn_start = format!(
        "{{\"type\":\"session\",\"id\":\"{uid}\"}}\n\
         {{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"stopReason\":\"error\",\"errorMessage\":\"401 unauthorized transient\"}}}}\n\
         {{\"type\":\"agent_end\",\"willRetry\":true}}\n\
         {{\"type\":\"turn_start\"}}\n\
         {{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{{\"type\":\"text\",\"text\":\"ok-after-retry\"}}]}}}}\n\
         {{\"type\":\"agent_end\",\"willRetry\":false}}\n"
    );
    assert_eq!(
        parse_cli_output("pi", "create", None, wd.path(), Some(0), &stdout_retry_turn_start, ""),
        CliParseOutcome::Completed {
            native_session_id: uid.into(),
            native_turn_id: None,
            content: "ok-after-retry".into(),
        }
    );

    // 2. Normal assistant `message_end` (`stopReason="stop"`) clears transient error even without `turn_start`
    let stdout_retry_no_turn_start = format!(
        "{{\"type\":\"session\",\"id\":\"{uid}\"}}\n\
         {{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"stopReason\":\"error\",\"errorMessage\":\"rate limit\"}}}}\n\
         {{\"type\":\"agent_end\",\"willRetry\":true}}\n\
         {{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{{\"type\":\"text\",\"text\":\"ok-no-turn-start\"}}]}}}}\n\
         {{\"type\":\"agent_end\",\"willRetry\":false}}\n"
    );
    assert_eq!(
        parse_cli_output("pi", "create", None, wd.path(), Some(0), &stdout_retry_no_turn_start, ""),
        CliParseOutcome::Completed {
            native_session_id: uid.into(),
            native_turn_id: None,
            content: "ok-no-turn-start".into(),
        }
    );

    // 3. `message_end(stopReason="aborted")` followed by `agent_end` omitting `"aborted": true` remains aborted
    let stdout_aborted = format!(
        "{{\"type\":\"session\",\"id\":\"{uid}\"}}\n\
         {{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"stopReason\":\"aborted\",\"content\":[{{\"type\":\"text\",\"text\":\"partial\"}}]}}}}\n\
         {{\"type\":\"agent_end\",\"willRetry\":false}}\n"
    );
    assert!(matches!(
        parse_cli_output("pi", "create", None, wd.path(), Some(0), &stdout_aborted, ""),
        CliParseOutcome::Failed {
            reason_code: "cli_turn_aborted",
            ..
        }
    ));
}

#[tokio::test]
async fn m24_cli_exec_preserves_tail_frames_past_4mib_and_h17_h18_lingering_descendant() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("host-data");
    let home_dir = dir.path().join("home");
    let fake_bin = dir.path().join("fake-bin");
    let work_dir = dir.path().join("work");
    std::fs::create_dir_all(&home_dir).unwrap();
    std::fs::create_dir_all(&fake_bin).unwrap();
    std::fs::create_dir_all(work_dir.join(".git")).unwrap();
    install_fake_clis(&fake_bin, &["codex", "pi", "dsh", "claude"]);

    let rt = HostRuntime::with_data_dir(
        data_dir,
        HostRuntimeOptions {
            home_dir_override: Some(home_dir.clone()),
            cli_search_paths_override: Some(vec![fake_bin.clone()]),
            cli_timeout: Duration::from_secs(10),
            ..HostRuntimeOptions::default()
        },
    )
    .unwrap();
    let auth = HostAuthStore {
        server_url: "http://127.0.0.1:9".into(),
        host_id: Some("host-m24".into()),
        host_token: Some("chost_m24".into()),
        access_token: String::new(),
        refresh_token: None,
        host_name: Some("M24Host".into()),
        account_user_id: Some("owner-1".into()),
    };
    rt.set_auth(auth.clone());
    let (tx, mut rx) = mpsc::channel(128);
    let drain_handle = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    rt.handle_frame_for_test(
        &json!({ "type": "host_ready", "host_id": "host-m24" }).to_string(),
        &auth,
        &tx,
    )
    .await;
    rt.handle_frame_for_test(
        &json!({
            "type": "host_grants_sync",
            "host_id": "host-m24",
            "grants_version": 1,
            "ttl_secs": 3600,
            "grants": [{ "user_id": "owner-1", "role": "owner" }]
        })
        .to_string(),
        &auth,
        &tx,
    )
    .await;
    let scope = PersonalAgentScope::new("http://127.0.0.1:9", "host-m24", "owner-1").unwrap();
    rt.update_personal_agent_settings(
        &scope,
        PersonalAgentLocalSettingsPatch {
            allowed_roots: Some(vec![work_dir.to_string_lossy().into_owned()]),
            harnesses: Some(vec![
                HarnessTogglePatch {
                    id: "codex".into(),
                    enabled: Some(true),
                    ..Default::default()
                },
                HarnessTogglePatch {
                    id: "pi".into(),
                    enabled: Some(true),
                    ..Default::default()
                },
                HarnessTogglePatch {
                    id: "deepseek".into(),
                    enabled: Some(true),
                    ..Default::default()
                },
                HarnessTogglePatch {
                    id: "claude".into(),
                    enabled: Some(true),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        },
    )
    .unwrap();

    // 1. M-24: > 4.5 MiB stdout preserves head session ID + trailing completion frame for all 4 CLIs
    std::fs::write(home_dir.join("fake_mode.txt"), "large_output").unwrap();
    for (executor, bin_name) in [
        ("codex", "codex"),
        ("pi", "pi"),
        ("deepseek", "dsh"),
        ("claude", "claude"),
    ] {
        let task_id = Uuid::new_v4().to_string();
        let op_id = Uuid::new_v4().to_string();
        rt.handle_rpc(
            "pa_op_submit",
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-m24",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": task_id,
                "operation_id": op_id,
                "kind": "create",
                "task_kind": "harness",
                "executor": executor,
                "work_dir": work_dir.to_string_lossy(),
                "instruction": "emit >4.5MiB output"
            }),
        )
        .await
        .unwrap();
        let st = wait_pa_status(
            &rt,
            json!({
                "protocol": "personal_agent_v1",
                "host_id": "host-m24",
                "requester_user_id": "owner-1",
                "grants_version": 1,
                "task_id": task_id,
                "operation_id": op_id
            }),
            &["completed"],
        )
        .await;
        let sid = st["native_session_id"].as_str().unwrap();
        assert!(is_valid_cli_session_id(executor, sid), "{executor}: {sid}");
        let content = st["latest_event"]["content"].as_str().unwrap();
        assert!(
            content.contains(&format!("ok:{bin_name}:new")),
            "{executor}: {content}"
        );
        assert_eq!(st["result"]["content_truncated"], true, "{executor}: {st}");
    }

    // 2. H-17 / H-18: Child exits 0 while lingering background descendant holds stdout pipe open ->
    //    returns within ~2.5s (<< 30s child sleep), preserves full NDJSON output, and terminates group.
    let _ = std::fs::remove_file(home_dir.join("sessions_codex.txt"));
    std::fs::write(home_dir.join("fake_mode.txt"), "linger_child_stdout").unwrap();
    let linger_task = Uuid::new_v4().to_string();
    let linger_op = Uuid::new_v4().to_string();
    let t0 = std::time::Instant::now();
    rt.handle_rpc(
        "pa_op_submit",
        json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-m24",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": linger_task,
            "operation_id": linger_op,
            "kind": "create",
            "task_kind": "harness",
            "executor": "codex",
            "work_dir": work_dir.to_string_lossy(),
            "instruction": "spawn lingering stdout holder"
        }),
    )
    .await
    .unwrap();
    let st_linger = wait_pa_status(
        &rt,
        json!({
            "protocol": "personal_agent_v1",
            "host_id": "host-m24",
            "requester_user_id": "owner-1",
            "grants_version": 1,
            "task_id": linger_task,
            "operation_id": linger_op
        }),
        &["completed"],
    )
    .await;
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "cli_exec must bound post-exit pipe drain instead of hanging on descendant: {elapsed:?}"
    );
    let linger_content = st_linger["latest_event"]["content"].as_str().unwrap();
    assert!(
        linger_content.contains("ok:codex:new"),
        "accumulated stdout before drain timeout must be preserved: {linger_content}"
    );
    #[cfg(unix)]
    if let Ok(pid_str) = std::fs::read_to_string(home_dir.join("linger_child_pid.txt")) {
        if let Ok(pid) = pid_str.trim().parse::<u32>() {
            let alive = std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            assert!(!alive, "lingering descendant pid {pid} should be killed");
        }
    }

    drain_handle.abort();
    rt.shutdown_all().await;
}

#[test]
fn m24_bounded_stream_collector_handles_under_cap_multiline_and_single_huge_line_with_newline() {
    use super::cli_exec::{BoundedStreamCollector, CLI_STDOUT_HEAD_CAP, CLI_STDOUT_TAIL_CAP};

    assert_eq!(CLI_STDOUT_HEAD_CAP, 512 * 1024);
    assert_eq!(CLI_STDOUT_TAIL_CAP, 3584 * 1024);

    // 1. <= total_cap: exact bytes, truncated=false
    let mut c1 = BoundedStreamCollector::new(16, 48);
    c1.push(b"line1\nline2\n");
    let (out1, trunc1) = c1.take_output(false);
    assert_eq!(out1, "line1\nline2\n");
    assert!(!trunc1);

    // 2. > total_cap multiline: retains head line + complete tail line without splicing broken mid-line
    let mut c2 = BoundedStreamCollector::new(20, 30);
    c2.push(b"{\"head\":1}\n");
    c2.push(b"middle-noise-line-1111111111111\n");
    c2.push(b"middle-noise-line-2222222222222\n");
    c2.push(b"{\"tail\":9}\n");
    let (out2, trunc2) = c2.take_output(false);
    assert!(trunc2);
    assert!(out2.starts_with("{\"head\":1}\n"), "{out2:?}");
    assert!(out2.ends_with("{\"tail\":9}\n"), "{out2:?}");
    for line in out2.lines() {
        assert!(
            line == "{\"head\":1}" || line == "{\"tail\":9}",
            "spliced partial line found: {line:?} in {out2:?}"
        );
    }

    // 3. > total_cap single huge line ending with `\n`: must preserve trailing JSON before `\n`
    let mut c3 = BoundedStreamCollector::new(20, 64);
    let huge = format!("[{},{{\"type\":\"result\",\"result\":\"ok\"}}]\n", "\"x\"".repeat(100));
    for chunk in huge.as_bytes().chunks(13) {
        c3.push(chunk);
    }
    let (out3, trunc3) = c3.take_output(false);
    assert!(trunc3);
    assert!(
        out3.ends_with("{\"type\":\"result\",\"result\":\"ok\"}]\n"),
        "single huge line ending with newline must not be wiped by snap: {out3:?}"
    );
}
