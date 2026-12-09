use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

pub const SUPERVISOR_TOOL_NAMES: &[&str] = &[
    "list_capabilities",
    "list_identities",
    "find_projects",
    "dispatch_subagent",
    "followup_subagent",
    "get_subagent",
    "read_subagent_output",
    "read_subagent_diff",
    "cancel_subagent",
    "post_message",
    "request_approval",
    "schedule_wakeup",
    "delegate_supervisor",
];
pub const WORKER_TOOL_NAMES: &[&str] = &["report_progress"];

/// Shared consecutive blocked-tool guard used by both ACP CLI (`acp_client`)
/// and embedded direct API (`direct_api_driver`) supervisor drivers so threshold
/// clamping, consecutive-streak counting, and reset-on-allowed rules stay identical.
#[derive(Debug, Clone)]
pub(crate) struct BlockedToolTracker {
    max_blocked_tool_calls: u32,
    consecutive_blocked: u32,
    blocked_tools: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockedToolRecord {
    pub count: u32,
    pub max: u32,
    pub reached_limit: bool,
}

impl BlockedToolTracker {
    pub fn new(max_blocked_tool_calls: u32) -> Self {
        Self {
            max_blocked_tool_calls: max_blocked_tool_calls.max(1),
            consecutive_blocked: 0,
            blocked_tools: Vec::new(),
        }
    }

    pub fn set_limit(&mut self, max_blocked_tool_calls: u32) {
        self.max_blocked_tool_calls = max_blocked_tool_calls.max(1);
    }

    pub fn reset_turn(&mut self) {
        self.consecutive_blocked = 0;
        self.blocked_tools.clear();
    }

    pub fn record_allowed(&mut self) {
        self.consecutive_blocked = 0;
    }

    pub fn record_blocked(&mut self, tool_label: impl Into<String>) -> BlockedToolRecord {
        self.consecutive_blocked = self.consecutive_blocked.saturating_add(1);
        self.blocked_tools.push(tool_label.into());
        let max = self.max_blocked_tool_calls.max(1);
        BlockedToolRecord {
            count: self.consecutive_blocked,
            max,
            reached_limit: self.consecutive_blocked >= max,
        }
    }

    pub fn take_blocked_tools(&mut self) -> Vec<String> {
        std::mem::take(&mut self.blocked_tools)
    }

    pub fn into_blocked_tools(self) -> Vec<String> {
        self.blocked_tools
    }
}

pub fn maybe_run_mcp_bridge() -> bool {
    let args: Vec<String> = std::env::args().collect();
    if !args.iter().any(|arg| arg == "--mcp-bridge") {
        return false;
    }
    let proxy = arg_value(&args, "--proxy").unwrap_or_default();
    let mode = arg_value(&args, "--mode").unwrap_or_else(|| "supervisor".into());
    let nonce = std::env::var("CHAT_BRIDGE_NONCE").unwrap_or_default();
    run_bridge(&proxy, &mode, &nonce);
    true
}

pub fn run_bridge(proxy: &str, mode: &str, nonce: &str) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("MCP bridge runtime failed: {error}");
            return;
        }
    };
    let stdin = io::stdin();
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if request
            .get("method")
            .and_then(Value::as_str)
            .is_some_and(|method| method.starts_with("notifications/"))
        {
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
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": {"name": "chat-host", "version": env!("CARGO_PKG_VERSION")}
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tool_definitions(mode)})),
        "tools/call" => {
            call_tool(
                request.get("params").unwrap_or(&Value::Null),
                proxy,
                mode,
                nonce,
            )
            .await
        }
        _ => Err(format!("未知 MCP 方法：{method}")),
    };
    Some(match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(error) => {
            json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":error}],"isError":true}})
        }
    })
}

pub fn supervisor_tool_definitions() -> Vec<Value> {
    tool_definitions("supervisor")
}

pub fn tool_definitions(mode: &str) -> Vec<Value> {
    let supervisor = SUPERVISOR_TOOL_NAMES
        .iter()
        .map(|name| tool_schema(name))
        .collect::<Vec<_>>();
    if mode == "worker" {
        WORKER_TOOL_NAMES
            .iter()
            .map(|name| tool_schema(name))
            .collect()
    } else {
        supervisor
    }
}

fn tool_schema(name: &str) -> Value {
    let (description, properties, required) = match name {
        "list_capabilities" => (
            "列出本地 agent、模型档位、子代理身份、项目和扫描根目录。",
            json!({}),
            json!([]),
        ),
        "list_identities" => (
            "实时查询本机可用的子代理身份、各身份按主备优先级绑定的模型档位及偏好描述（派发前请先调用）。",
            json!({"identity_id":{"type":"string"},"identity_name":{"type":"string"}}),
            json!([]),
        ),
        "find_projects" => (
            "查找项目。",
            json!({"query":{"type":"string"},"allow_scan_roots":{"type":"boolean"}}),
            json!(["query"]),
        ),
        "dispatch_subagent" => (
            "派发子代理。传入 identity_name/identity_id 选用身份；可选传 profile_name/profile_id 优先选用该身份已绑定的某个模型档位（按用户点名或偏好描述匹配），不传时按列表从上到下自动主备回退；no_fallback=true 时仅尝试指定档位不回退。传入身份时禁止再传裸 agent_id/model/thinking_level 覆写。可传 attachments（暂存附件路径）或 files（项目内文件）转发给子代理。",
            json!({"prompt":{"type":"string"},"title":{"type":"string"},"identity_id":{"type":"string"},"identity_name":{"type":"string"},"profile_id":{"type":"string"},"profile_name":{"type":"string"},"no_fallback":{"type":"boolean"},"agent_id":{"type":"string"},"model":{"type":"string"},"thinking_level":{"type":"string"},"project_id":{"type":"string"},"cwd":{"type":"string"},"mode":{"type":"string","enum":["read","write"]},"use_worktree":{"type":"boolean"},"base_branch":{"type":"string"},"permission_policy":{"type":"string","enum":["ask","auto_read","allow_all"]},"confirm_write_new_dir":{"type":"boolean"},"files":{"type":"array","items":{"type":"string"}},"attachments":{"type":"array","items":{"type":"string"}},"forward_attachments":{"type":"boolean"}}),
            json!(["prompt"]),
        ),
        "followup_subagent" => (
            "追加 subagent 指令。已有会话沿用原接管档位续聊（不自动跨 Harness 回退）；若前次任务无会话且全部失败，可传 profile_id/profile_name 指定首选档位重试，默认失败后按剩余档位回退，no_fallback=true 时仅尝试指定档位。",
            json!({"run_id":{"type":"string"},"task_id":{"type":"string"},"prompt":{"type":"string"},"profile_id":{"type":"string"},"profile_name":{"type":"string"},"no_fallback":{"type":"boolean"},"model":{"type":"string"},"thinking_level":{"type":"string"},"files":{"type":"array","items":{"type":"string"}},"attachments":{"type":"array","items":{"type":"string"}},"forward_attachments":{"type":"boolean"}}),
            json!(["prompt"]),
        ),
        "get_subagent" => (
            "读取 subagent 状态。",
            json!({"run_id":{"type":"string"},"task_id":{"type":"string"}}),
            json!([]),
        ),
        "read_subagent_output" => (
            "读取 subagent 输出。",
            json!({"run_id":{"type":"string"},"task_id":{"type":"string"},"after_seq":{"type":"integer"},"limit":{"type":"integer"}}),
            json!([]),
        ),
        "read_subagent_diff" => (
            "读取 subagent diff。",
            json!({"run_id":{"type":"string"},"task_id":{"type":"string"}}),
            json!([]),
        ),
        "cancel_subagent" => (
            "取消 subagent。",
            json!({"run_id":{"type":"string"},"task_id":{"type":"string"},"reason":{"type":"string"}}),
            json!([]),
        ),
        "post_message" => (
            "发送消息（可选附带项目工作区或子代理输出目录内的 file_path 上传为聊天附件）。",
            json!({"content":{"type":"string"},"text":{"type":"string"},"file_path":{"type":"string"},"conversation_id":{"type":"string"},"reply_to_id":{"type":"string"},"subagent_run_ids":{"type":"array","items":{"type":"string"}},"dedupe_key":{"type":"string"}}),
            json!([]),
        ),
        "request_approval" => (
            "请求审批。",
            json!({"title":{"type":"string"},"command_preview":{"type":"string"},"tool_kind":{"type":"string"},"identity_name":{"type":"string"},"project_name":{"type":"string"},"subagent_run_id":{"type":"string"},"timeout_secs":{"type":"integer"}}),
            json!(["title", "command_preview"]),
        ),
        "schedule_wakeup" => (
            "安排唤醒。",
            json!({"name":{"type":"string"},"schedule_kind":{"type":"string","enum":["once","interval","cron"]},"interval_secs":{"type":"integer"},"cron_expr":{"type":"string"},"run_at":{"type":"string"},"at":{"type":"string"},"prompt":{"type":"string"},"max_runs":{"type":"integer"},"conversation_id":{"type":"string"}}),
            json!(["prompt"]),
        ),
        "delegate_supervisor" => (
            "委派另一个主管。",
            json!({"target_supervisor":{"type":"string"},"target_host_id":{"type":"string"},"parent_delegation_id":{"type":"string"},"title":{"type":"string"},"goal":{"type":"string"},"prompt":{"type":"string"},"repo_url":{"type":"string"},"branch_or_commit":{"type":"string"},"constraints":{"type":"array","items":{"type":"string"}},"acceptance":{"type":"string"},"idempotency_key":{"type":"string"}}),
            json!([]),
        ),
        "report_progress" => (
            "报告 worker 进度。",
            json!({"kind":{"type":"string","enum":["milestone","question","blocker"]},"summary":{"type":"string"},"run_id":{"type":"string"}}),
            json!(["kind", "summary"]),
        ),
        _ => ("chat supervisor tool", json!({}), json!([])),
    };
    json!({"name":name,"description":description,"inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
}

async fn call_tool(params: &Value, proxy: &str, mode: &str, nonce: &str) -> Result<Value, String> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "tools/call 缺少 name".to_string())?;
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let canonical = canonical_name(name);
    if mode == "worker" {
        if canonical != "report_progress" {
            return Err("worker 仅允许 report_progress".into());
        }
        let kind = args["kind"]
            .as_str()
            .ok_or_else(|| "kind 必须是字符串".to_string())?;
        if !matches!(kind, "milestone" | "question" | "blocker") {
            return Err("kind 不受支持".into());
        }
        args["summary"]
            .as_str()
            .ok_or_else(|| "summary 必须是字符串".to_string())?;
    } else if !SUPERVISOR_TOOL_NAMES.contains(&canonical) {
        return Err("主管工具不在白名单中".into());
    }
    let (method, path, body) = route(canonical, &args)?;
    let value = crate::http_client()
        .request(method, format!("{}{}", proxy.trim_end_matches('/'), path))
        .header("X-Bridge-Nonce", nonce)
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("工具请求失败：{e}"))?;
    let status = value.status();
    let body = value.json::<Value>().await.unwrap_or_else(|_| json!({}));
    if !status.is_success() {
        return Err(format!("工具返回 {}：{}", status, body));
    }
    Ok(
        json!({"content":[{"type":"text","text":serde_json::to_string(&body).unwrap_or_default()}],"structuredContent":body}),
    )
}

pub fn canonical_name(name: &str) -> &str {
    match name {
        "get_capabilities" => "list_capabilities",
        "get_identities" => "list_identities",
        "dispatch_worker" => "dispatch_subagent",
        "followup_worker" => "followup_subagent",
        "get_task" => "get_subagent",
        "read_worker_turns" | "get_task_turns" => "read_subagent_output",
        "read_worker_diff" | "get_task_diff" => "read_subagent_diff",
        "cancel_task" => "cancel_subagent",
        _ => name,
    }
}

pub fn supervisor_tool_path(name: &str) -> Result<String, String> {
    let path = match canonical_name(name) {
        "list_capabilities" => "list-capabilities",
        "list_identities" => "list-identities",
        "find_projects" => "find-projects",
        "dispatch_subagent" => "dispatch-subagent",
        "followup_subagent" => "followup-subagent",
        "get_subagent" => "get-subagent",
        "read_subagent_output" => "read-subagent-output",
        "read_subagent_diff" => "read-subagent-diff",
        "cancel_subagent" => "cancel-subagent",
        "post_message" => "post-message",
        "request_approval" => "request-approval",
        "schedule_wakeup" => "schedule-wakeup",
        "delegate_supervisor" => "delegate-supervisor",
        "report_progress" => "report-progress",
        _ => return Err("未知工具".into()),
    };
    Ok(format!("/v1/supervisor-tools/{path}"))
}

fn route(name: &str, args: &Value) -> Result<(reqwest::Method, String, Value), String> {
    Ok((
        reqwest::Method::POST,
        supervisor_tool_path(name)?,
        args.clone(),
    ))
}

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn schemas_are_mode_specific() {
        assert_eq!(tool_definitions("worker").len(), 1);
        assert!(tool_definitions("supervisor")
            .iter()
            .any(|tool| tool["name"] == "dispatch_subagent"));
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
    fn removed_tools_and_aliases() {
        assert!(!SUPERVISOR_TOOL_NAMES.iter().any(|n| [
            "update_plan",
            "propose_memory",
            "complete_task"
        ]
        .contains(n)));
        assert_eq!(canonical_name("dispatch_worker"), "dispatch_subagent");
        assert_eq!(canonical_name("get_identities"), "list_identities");
        assert!(SUPERVISOR_TOOL_NAMES.contains(&"list_identities"));
        assert!(tool_definitions("supervisor")
            .iter()
            .any(|t| t["name"] == "list_identities"));
        assert_eq!(
            route("list_identities", &json!({})).unwrap().1,
            "/v1/supervisor-tools/list-identities"
        );
        assert_eq!(
            route("get_task", &json!({})).unwrap().1,
            "/v1/supervisor-tools/get-subagent"
        );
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
