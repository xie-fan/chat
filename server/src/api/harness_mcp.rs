//! Stateless Streamable HTTP MCP endpoint (`POST /v1/harness/mcp`) authenticated by Harness Token.
//!
//! Exposes strictly 3 minimal tools:
//! 1. `chat_create_session` (required: `project`, `name`; optional: `harness`, `session_key`, `initial_message`)
//! 2. `chat_send`           (required: `session_id`, `content`; optional: `status`, `name`, `wait_timeout_secs`)
//! 3. `chat_wait`           (required: `session_id`; optional: `timeout_secs`, `mark_waiting`)

use super::harness::{
    create_or_reuse_session, require_harness_token, send_harness_message, wait_user_replies,
    CreateSessionReq, ExtSendMessageReq, HarnessTokenAuth,
};
use super::*;
use axum::response::IntoResponse;

const REMOTE_MCP_MAX_WAIT_SECS: u64 = 45;

pub(super) fn tool_definitions() -> Value {
    json!([
        {
            "name": "chat_create_session",
            "description": "在 Chat 任务页创建一个独立的 Harness 对话并返回 session_id。支持同一台电脑多任务并发互不干扰；传入 session_key 可在重启/续跑时幂等复用原会话。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": {
                        "type": "string",
                        "description": "必填：所属项目名称（如 chat、payment-service）"
                    },
                    "name": {
                        "type": "string",
                        "description": "必填：对话/任务名称（如 重构支付状态机）"
                    },
                    "harness": {
                        "type": "string",
                        "description": "可选：Harness 名称（如 Claude Code、Codex、OpenCode、Antigravity）"
                    },
                    "session_key": {
                        "type": "string",
                        "description": "可选：幂等复用键，同项目同 key 重复调用会复用原会话不刷屏"
                    },
                    "initial_message": {
                        "type": "string",
                        "description": "可选：建会话后立即发出的第一条进度或开场说明"
                    }
                },
                "required": ["project", "name"],
                "additionalProperties": false
            }
        },
        {
            "name": "chat_send",
            "description": "向指定 Harness 会话发送进度汇报或提问。可选更新任务状态（running/waiting/done）或对话名称，也可选传 wait_timeout_secs 一步完成「提问并等待回复」。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "必填：chat_create_session 返回的会话 UUID"
                    },
                    "content": {
                        "type": "string",
                        "description": "必填：要发送给用户的文字内容（支持 Markdown）"
                    },
                    "status": {
                        "type": "string",
                        "enum": ["running", "waiting", "done"],
                        "description": "可选：顺手更新该任务状态；任务完成时传 done 以便用户一键或自动清理"
                    },
                    "name": {
                        "type": "string",
                        "description": "可选：顺手更新对话标题"
                    },
                    "wait_timeout_secs": {
                        "type": "integer",
                        "description": "可选：发完后顺便等待用户回复的秒数（远程 HTTP 上限 45 秒；0 或省略则不等待）"
                    }
                },
                "required": ["session_id", "content"],
                "additionalProperties": false
            }
        },
        {
            "name": "chat_wait",
            "description": "等待或非阻塞查收指定 Harness 会话中用户的新回复（服务端按会话维护独立游标，多任务零串台、不会漏收发完立刻到达的回复）。超时返回 status=timeout 不报错。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "必填：会话 UUID"
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "description": "最多等待秒数（0=立即非阻塞查收，远程 HTTP 单次上限 45 秒，默认 45）"
                    },
                    "mark_waiting": {
                        "type": "boolean",
                        "description": "等待期间是否自动在界面标记为「等待回复」，默认 true"
                    }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        }
    ])
}

pub(super) async fn handle_mcp(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> AppResult<axum::response::Response> {
    let auth = require_harness_token(&st, &headers).await?;
    let header_harness = headers
        .get("x-harness-name")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let id = req.get("id").cloned();

    // JSON-RPC notifications have no id and return 202 Accepted.
    if method.starts_with("notifications/") || id.is_none() {
        return Ok(StatusCode::ACCEPTED.into_response());
    }
    let id = id.unwrap_or(Value::Null);

    let body = match method {
        "initialize" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": {
                    "name": "chat-harness",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }
        }),
        "ping" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        }),
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": tool_definitions() }
        }),
        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
            match dispatch_tool(&st, &auth, header_harness.as_deref(), params).await {
                Ok(structured) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{
                            "type": "text",
                            "text": serde_json::to_string_pretty(&structured).unwrap_or_default()
                        }],
                        "structuredContent": structured,
                        "isError": false
                    }
                }),
                Err(err_msg) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{
                            "type": "text",
                            "text": err_msg
                        }],
                        "isError": true
                    }
                }),
            }
        }
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("未知 MCP 方法：{method}")
            }
        }),
    };

    Ok(Json(body).into_response())
}

async fn dispatch_tool(
    st: &SharedState,
    auth: &HarnessTokenAuth,
    header_harness: Option<&str>,
    params: Value,
) -> Result<Value, String> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "缺少工具名 name".to_string())?;
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    match name {
        "chat_create_session" => {
            let mut req: CreateSessionReq =
                serde_json::from_value(args).map_err(|e| format!("参数错误：{e}"))?;
            if req
                .harness
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                req.harness = header_harness.map(str::to_owned);
            }
            let res = create_or_reuse_session(st, auth, req)
                .await
                .map_err(app_err_msg)?;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "chat_send" => {
            let session_id = parse_session_id(&args)?;
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let status = args
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let name_upd = args.get("name").and_then(Value::as_str).map(str::to_owned);
            let wait_timeout_secs = args
                .get("wait_timeout_secs")
                .and_then(Value::as_u64)
                .map(|s| s.min(REMOTE_MCP_MAX_WAIT_SECS));
            let res = send_harness_message(
                st,
                auth,
                session_id,
                ExtSendMessageReq {
                    content,
                    attachment_id: None,
                    status,
                    name: name_upd,
                    wait_timeout_secs,
                },
            )
            .await
            .map_err(app_err_msg)?;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "chat_wait" => {
            let session_id = parse_session_id(&args)?;
            let timeout_secs = args
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(REMOTE_MCP_MAX_WAIT_SECS)
                .min(REMOTE_MCP_MAX_WAIT_SECS);
            let mark_waiting = args
                .get("mark_waiting")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let res = wait_user_replies(st, auth, session_id, timeout_secs, mark_waiting)
                .await
                .map_err(app_err_msg)?;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        other => Err(format!("未知工具：{other}")),
    }
}

fn parse_session_id(args: &Value) -> Result<Uuid, String> {
    let raw = args
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "缺少 session_id".to_string())?;
    Uuid::parse_str(raw).map_err(|_| "session_id 必须是有效的 UUID".to_string())
}

fn app_err_msg(err: AppError) -> String {
    match err {
        AppError::BadRequest(m)
        | AppError::Unauthorized(m)
        | AppError::Forbidden(m)
        | AppError::NotFound(m)
        | AppError::Conflict(m)
        | AppError::PayloadTooLarge(m)
        | AppError::BadGateway(m)
        | AppError::Coded { message: m, .. } => m,
        AppError::Internal(m) => {
            tracing::error!(error = %m, "harness mcp internal error");
            "服务端内部错误".to_string()
        }
    }
}
