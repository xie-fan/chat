use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

pub const SUPERVISOR_TOOL_NAMES: &[&str] = &[
    "list_capabilities", "dispatch_worker", "followup_worker", "get_task",
    "read_worker_turns", "read_worker_diff", "cancel_task", "update_plan",
    "post_message", "schedule_wakeup", "propose_memory", "delegate_supervisor",
    "complete_task",
];
pub const WORKER_TOOL_NAMES: &[&str] = &["report_progress"];

pub fn maybe_run_mcp_bridge() -> bool {
    let args: Vec<String> = std::env::args().collect();
    if !args.iter().any(|arg| arg == "--mcp-bridge") { return false; }
    let proxy = arg_value(&args, "--proxy").unwrap_or_default();
    let mode = arg_value(&args, "--mode").unwrap_or_else(|| "supervisor".into());
    let nonce = std::env::var("CHAT_BRIDGE_NONCE").unwrap_or_default();
    run_bridge(&proxy, &mode, &nonce);
    true
}

pub fn run_bridge(proxy: &str, mode: &str, nonce: &str) {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => { eprintln!("MCP bridge runtime failed: {error}"); return; }
    };
    let stdin = io::stdin();
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break; };
        let Ok(request) = serde_json::from_str::<Value>(&line) else { continue; };
        if request.get("method").and_then(Value::as_str).is_some_and(|method| method.starts_with("notifications/")) {
            continue;
        }
        let response = runtime.block_on(handle_request(&request, proxy, mode, nonce));
        if let Some(response) = response {
            if serde_json::to_writer(&mut stdout, &response).is_ok() {
                let _ = stdout.write_all(b"\n");
                let _ = stdout.flush();
            }
        }
    }
}

async fn handle_request(request: &Value, proxy: &str, mode: &str, nonce: &str) -> Option<Value> {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request.get("method").and_then(Value::as_str).unwrap_or_default();
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": {"name": "chat-host", "version": env!("CARGO_PKG_VERSION")}
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tool_definitions(mode)})),
        "tools/call" => call_tool(request.get("params").unwrap_or(&Value::Null), proxy, mode, nonce).await,
        _ => Err(format!("未知 MCP 方法：{method}")),
    };
    Some(match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(error) => json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":error}],"isError":true}}),
    })
}

fn tool_definitions(mode: &str) -> Vec<Value> {
    let supervisor = SUPERVISOR_TOOL_NAMES.iter().map(|name| tool_schema(name)).collect::<Vec<_>>();
    if mode == "worker" { WORKER_TOOL_NAMES.iter().map(|name| tool_schema(name)).collect() } else { supervisor }
}

fn tool_schema(name: &str) -> Value {
    let (description, properties, required) = match name {
        "list_capabilities" => ("列出当前主管能力。", json!({}), json!([])),
        "dispatch_worker" => ("派发一个 ACP worker 任务。", json!({"prompt":{"type":"string"},"title":{"type":"string"},"workspace_id":{"type":"string"},"cwd":{"type":"string"},"agent_id":{"type":"string"},"mode":{"type":"string","enum":["read","write"]},"use_worktree":{"type":"boolean"},"base_branch":{"type":"string"},"model":{"type":"string"},"task_id":{"type":"string"}}), json!(["prompt"])),
        "followup_worker" => ("向已存在的 worker 追加指令（运行中自动排队）。", json!({"task_id":{"type":"string"},"prompt":{"type":"string"},"model":{"type":"string"}}), json!(["task_id","prompt"])),
        "get_task" => ("读取任务状态。", json!({"task_id":{"type":"string"}}), json!(["task_id"])),
        "read_worker_turns" => ("读取 worker 对话回合。", json!({"task_id":{"type":"string"},"after_seq":{"type":"integer"},"limit":{"type":"integer"}}), json!(["task_id"])),
        "read_worker_diff" => ("读取 worker diff。", json!({"task_id":{"type":"string"}}), json!(["task_id"])),
        "cancel_task" => ("取消 worker 任务及其子委派。", json!({"task_id":{"type":"string"},"reason":{"type":"string"}}), json!(["task_id"])),
        "update_plan" => ("更新任务计划。", json!({"task_id":{"type":"string"},"plan":{"type":"array","items":{"type":"object","properties":{"label":{"type":"string"},"state":{"type":"string","enum":["pending","active","done"]}},"required":["label","state"]}}}), json!(["task_id","plan"])),
        "post_message" => ("向聊天会话发消息（唯一发言出口，每次唤醒最多 5 条）。", json!({"content":{"type":"string"},"text":{"type":"string"},"conversation_id":{"type":"string"},"reply_to_id":{"type":"string"},"dedupe_key":{"type":"string"}}), json!([])),
        "schedule_wakeup" => ("安排主管唤醒。", json!({"name":{"type":"string"},"schedule_kind":{"type":"string","enum":["once","interval","cron"]},"interval_secs":{"type":"integer"},"cron_expr":{"type":"string"},"run_at":{"type":"string"},"at":{"type":"string"},"prompt":{"type":"string"},"max_runs":{"type":"integer"},"conversation_id":{"type":"string"}}), json!(["prompt"])),
        "propose_memory" => ("提交一条需 owner 审批的 HOST.md 记忆建议。", json!({"proposed_append":{"type":"string"},"text":{"type":"string"},"reason":{"type":"string"},"task_id":{"type":"string"}}), json!([])),
        "delegate_supervisor" => ("异步委派另一个机器主管（仅传自包含 brief）。", json!({"target_supervisor":{"type":"string"},"parent_task_id":{"type":"string"},"title":{"type":"string"},"goal":{"type":"string"},"prompt":{"type":"string"},"repo_url":{"type":"string"},"branch_or_commit":{"type":"string"},"constraints":{"type":"array","items":{"type":"string"}},"acceptance":{"type":"string"},"idempotency_key":{"type":"string"}}), json!(["target_supervisor"])),
        "complete_task" => ("将主管任务标记为 completed 或 failed 并写入交接说明。", json!({"task_id":{"type":"string"},"state":{"type":"string","enum":["completed","failed"]},"narrative":{"type":"string"}}), json!(["task_id"])),
        "report_progress" => ("报告 worker 进度，kind 必须是 milestone、question 或 blocker。", json!({"kind":{"type":"string","enum":["milestone","question","blocker"]},"summary":{"type":"string"}}), json!(["kind","summary"])),
        _ => ("chat supervisor tool", json!({}), json!([])),
    };
    json!({"name":name,"description":description,"inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
}

async fn call_tool(params: &Value, proxy: &str, mode: &str, nonce: &str) -> Result<Value, String> {
    let name = params.get("name").and_then(Value::as_str).ok_or_else(|| "tools/call 缺少 name".to_string())?;
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    if mode == "worker" {
        if name != "report_progress" { return Err("worker 仅允许 report_progress".into()); }
        let kind = args["kind"].as_str().ok_or_else(|| "kind 必须是字符串".to_string())?;
        if !matches!(kind, "milestone" | "question" | "blocker") { return Err("kind 不受支持".into()); }
        args["summary"].as_str().ok_or_else(|| "summary 必须是字符串".to_string())?;
    } else if !SUPERVISOR_TOOL_NAMES.contains(&name) { return Err("主管工具不在白名单中".into()); }
    let (method, path, body) = route(name, &args)?;
    let value = crate::http_client().request(method, format!("{}{}", proxy.trim_end_matches('/'), path))
        .header("X-Bridge-Nonce", nonce)
        .header("Content-Type", "application/json")
        .json(&body)
        .send().await.map_err(|e| format!("工具请求失败：{e}"))?;
    let status = value.status();
    let body = value.json::<Value>().await.unwrap_or_else(|_| json!({}));
    if !status.is_success() { return Err(format!("工具返回 {}：{}", status, body)); }
    Ok(json!({"content":[{"type":"text","text":serde_json::to_string(&body).unwrap_or_default()}],"structuredContent":body}))
}

fn route(name: &str, args: &Value) -> Result<(reqwest::Method, String, Value), String> {
    let task = || args["task_id"].as_str().ok_or_else(|| "task_id 必须是字符串".to_string());
    Ok(match name {
        "list_capabilities" => (reqwest::Method::GET, "/v1/supervisor-tools/capabilities".into(), json!({})),
        "dispatch_worker" => (reqwest::Method::POST, "/v1/supervisor-tools/dispatch-worker".into(), args.clone()),
        "followup_worker" => (reqwest::Method::POST, "/v1/supervisor-tools/followup-worker".into(), args.clone()),
        "get_task" => (reqwest::Method::GET, format!("/v1/supervisor-tools/tasks/{}", task()? ), json!({})),
        "read_worker_turns" => (reqwest::Method::GET, format!("/v1/supervisor-tools/tasks/{}/turns", task()? ), json!({})),
        "read_worker_diff" => (reqwest::Method::GET, format!("/v1/supervisor-tools/tasks/{}/diff", task()? ), json!({})),
        "cancel_task" => (reqwest::Method::POST, format!("/v1/supervisor-tools/tasks/{}/cancel", task()? ), json!({})),
        "update_plan" => (reqwest::Method::POST, format!("/v1/supervisor-tools/tasks/{}/plan", task()? ), args.clone()),
        "post_message" => (reqwest::Method::POST, "/v1/supervisor-tools/post-message".into(), args.clone()),
        "schedule_wakeup" => (reqwest::Method::POST, "/v1/supervisor-tools/schedule-wakeup".into(), args.clone()),
        "propose_memory" => (reqwest::Method::POST, "/v1/supervisor-tools/propose-memory".into(), args.clone()),
        "delegate_supervisor" => (reqwest::Method::POST, "/v1/supervisor-tools/delegate".into(), args.clone()),
        "complete_task" => (reqwest::Method::POST, "/v1/supervisor-tools/complete".into(), args.clone()),
        "report_progress" => (reqwest::Method::POST, "/v1/supervisor-tools/report-progress".into(), args.clone()),
        _ => return Err("未知工具".into()),
    })
}

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.windows(2).find(|pair| pair[0] == name).map(|pair| pair[1].clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn schemas_are_mode_specific() {
        assert_eq!(tool_definitions("worker").len(), 1);
        assert!(tool_definitions("supervisor").iter().any(|tool| tool["name"] == "dispatch_worker"));
    }

    fn assert_arrays_have_items(schema: &Value, path: &str) {
        if let Some(obj) = schema.as_object() {
            if obj.get("type").and_then(Value::as_str) == Some("array") {
                assert!(
                    obj.get("items").is_some_and(Value::is_object),
                    "array schema missing object `items` at {path}: {schema}"
                );
            }
            for (key, value) in obj {
                assert_arrays_have_items(value, &format!("{path}.{key}"));
            }
        } else if let Some(arr) = schema.as_array() {
            for (idx, value) in arr.iter().enumerate() {
                assert_arrays_have_items(value, &format!("{path}[{idx}]"));
            }
        }
    }

    #[test]
    fn every_array_schema_declares_items() {
        for mode in ["supervisor", "worker"] {
            for tool in tool_definitions(mode) {
                let name = tool["name"].as_str().unwrap_or("<unnamed>");
                assert_arrays_have_items(&tool["inputSchema"], &format!("{mode}.{name}"));
            }
        }
    }
}
