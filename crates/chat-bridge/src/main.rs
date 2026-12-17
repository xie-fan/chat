use chat_bridge::{run_stdio_mcp, BridgeClient, BridgeConfig};
use serde_json::{json, Value};
use std::path::PathBuf;

const USAGE: &str = "\
chat-bridge — 外部 AI Harness 轻量对话接入工具（CLI + stdio MCP）

用法:
  chat-bridge init --url <SERVER_URL> --token <ch_harn_...> [--harness <NAME>]
  chat-bridge open --project <项目名> --name <会话名> [--harness <名称>] [--key <复用键>] [--message <首条消息>] [--id-only] [--json]
  chat-bridge send --session <ID> <内容> [--file <本地路径>] [--status running|waiting|done] [--name <新标题>] [--wait [秒,0=无限]] [--json]
  chat-bridge wait --session <ID> [--timeout <秒,0=无限>] [--poll] [--no-mark-waiting] [--json]
  chat-bridge mcp

通用参数 / 环境变量:
  --url / CHAT_URL                 Chat 服务端地址（也兼容 --server / CHAT_SERVER）
  --token / CHAT_HARNESS_TOKEN     在「我 → Harness 接入」生成的机器令牌（ch_harn_...）
  --harness / CHAT_HARNESS         默认 Harness 名称（如 Claude Code / Codex / OpenCode）
  CHAT_BRIDGE_CONFIG               可选：自定义配置文件路径
";

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        println!("{USAGE}");
        return;
    }

    let sub = args[0].as_str();
    let rest = &args[1..];

    let mut url: Option<String> = None;
    let mut token: Option<String> = None;
    let mut harness: Option<String> = None;
    let mut project: Option<String> = None;
    let mut name: Option<String> = None;
    let mut key: Option<String> = None;
    let mut message: Option<String> = None;
    let mut session: Option<String> = None;
    let mut file: Option<PathBuf> = None;
    let mut status: Option<String> = None;
    let mut wait_secs: Option<u64> = None;
    let mut timeout_secs: u64 = 300;
    let mut poll = false;
    let mut mark_waiting = true;
    let mut id_only = false;
    let mut json_out = false;
    let mut positional: Vec<String> = Vec::new();

    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--url" | "--server" if i + 1 < rest.len() => {
                i += 1;
                url = Some(rest[i].clone());
            }
            "--token" if i + 1 < rest.len() => {
                i += 1;
                token = Some(rest[i].clone());
            }
            "--harness" if i + 1 < rest.len() => {
                i += 1;
                harness = Some(rest[i].clone());
            }
            "--project" | "-p" if i + 1 < rest.len() => {
                i += 1;
                project = Some(rest[i].clone());
            }
            "--name" | "-n" if i + 1 < rest.len() => {
                i += 1;
                name = Some(rest[i].clone());
            }
            "--key" if i + 1 < rest.len() => {
                i += 1;
                key = Some(rest[i].clone());
            }
            "--message" | "-m" if i + 1 < rest.len() => {
                i += 1;
                message = Some(rest[i].clone());
            }
            "--session" | "-s" if i + 1 < rest.len() => {
                i += 1;
                session = Some(rest[i].clone());
            }
            "--file" | "-f" if i + 1 < rest.len() => {
                i += 1;
                file = Some(PathBuf::from(&rest[i]));
            }
            "--status" if i + 1 < rest.len() => {
                i += 1;
                status = Some(rest[i].clone());
            }
            "--wait" => {
                if i + 1 < rest.len() {
                    if let Ok(parsed) = rest[i + 1].parse::<u64>() {
                        i += 1;
                        wait_secs = Some(parsed);
                    } else {
                        wait_secs = Some(0);
                    }
                } else {
                    wait_secs = Some(0);
                }
            }
            "--timeout" | "-t" if i + 1 < rest.len() => {
                i += 1;
                timeout_secs = rest[i].parse().unwrap_or(300);
            }
            "--poll" => poll = true,
            "--no-mark-waiting" => mark_waiting = false,
            "--id-only" => id_only = true,
            "--json" => json_out = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                return;
            }
            other if !other.starts_with('-') => positional.push(other.to_string()),
            other => {
                eprintln!("未知参数：{other}\n\n{USAGE}");
                std::process::exit(1);
            }
        }
        i += 1;
    }

    if sub == "init" {
        let Some(u) = url.filter(|s| !s.trim().is_empty()) else {
            eprintln!("init 需要 --url <SERVER_URL>");
            std::process::exit(1);
        };
        let Some(t) = token.filter(|s| !s.trim().is_empty()) else {
            eprintln!("init 需要 --token <ch_harn_...>");
            std::process::exit(1);
        };
        let cfg = BridgeConfig {
            url: u.trim_end_matches('/').to_string(),
            token: t.trim().to_string(),
            harness: harness.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        };
        let path = BridgeConfig::default_path();
        if let Err(e) = cfg.save_to(&path) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        println!("已保存配置至 {}", path.display());
        return;
    }

    let cfg = match BridgeConfig::resolve(
        url.as_deref(),
        token.as_deref(),
        harness.as_deref(),
        None,
    ) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    let client = match BridgeClient::new(cfg) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };

    match sub {
        "mcp" => {
            run_stdio_mcp(client).await;
        }
        "open" => {
            let Some(proj) = project.filter(|s| !s.trim().is_empty()) else {
                eprintln!("open 需要必填参数 --project <项目名>");
                std::process::exit(1);
            };
            let Some(sname) = name.filter(|s| !s.trim().is_empty()) else {
                eprintln!("open 需要必填参数 --name <会话名>");
                std::process::exit(1);
            };
            let init_msg = message.or_else(|| {
                let joined = positional.join(" ");
                (!joined.trim().is_empty()).then_some(joined)
            });
            match client
                .create_session(
                    &proj,
                    &sname,
                    harness.as_deref(),
                    key.as_deref(),
                    init_msg.as_deref(),
                )
                .await
            {
                Ok(v) => {
                    if json_out && !id_only {
                        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                    } else if let Some(sid) = v["session_id"].as_str() {
                        println!("{sid}");
                    }
                }
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
        "send" => {
            let (sid, content) = if let Some(s) = session.filter(|s| !s.trim().is_empty()) {
                (s, message.unwrap_or_else(|| positional.join(" ")))
            } else if !positional.is_empty() {
                let s = positional.remove(0);
                (s, message.unwrap_or_else(|| positional.join(" ")))
            } else {
                eprintln!("send 需要必填参数 --session <SESSION_ID>");
                std::process::exit(1);
            };
            let res = match client
                .send_message(
                    &sid,
                    &content,
                    file.as_deref(),
                    status.as_deref(),
                    name.as_deref(),
                )
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            };
            if let Some(ws) = wait_secs {
                match client.wait_replies(&sid, ws, false, mark_waiting).await {
                    Ok(w) => {
                        let got = w["status"].as_str() == Some("messages");
                        if json_out {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&json!({ "send": res, "wait": w }))
                                    .unwrap_or_default()
                            );
                        } else {
                            print_reply_messages(&w);
                        }
                        if !got {
                            std::process::exit(2);
                        }
                    }
                    Err(e) => {
                        eprintln!("{e}");
                        std::process::exit(1);
                    }
                }
            } else if json_out {
                println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
            } else if let Some(mid) = res.pointer("/message/id").and_then(Value::as_str) {
                println!("{mid}");
            }
        }
        "wait" => {
            let sid = if let Some(s) = session.filter(|s| !s.trim().is_empty()) {
                s
            } else if !positional.is_empty() {
                positional.remove(0)
            } else {
                eprintln!("wait 需要必填参数 --session <SESSION_ID>");
                std::process::exit(1);
            };
            match client
                .wait_replies(&sid, timeout_secs, poll, mark_waiting)
                .await
            {
                Ok(w) => {
                    let got = w["status"].as_str() == Some("messages");
                    if json_out {
                        println!("{}", serde_json::to_string_pretty(&w).unwrap_or_default());
                    } else {
                        print_reply_messages(&w);
                    }
                    if !got {
                        std::process::exit(2);
                    }
                }
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
        other => {
            eprintln!("未知子命令：{other}\n\n{USAGE}");
            std::process::exit(1);
        }
    }
}

fn print_reply_messages(wait_val: &Value) {
    if let Some(arr) = wait_val["messages"].as_array() {
        for m in arr {
            let text = m["content"].as_str().unwrap_or("").trim();
            if !text.is_empty() {
                println!("{text}");
            } else if let Some(fname) = m.pointer("/attachment/file_name").and_then(Value::as_str) {
                println!("[附件] {fname}");
            }
        }
    }
}
