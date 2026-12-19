use super::{LocalMcp, Target, NOT_ENABLED};
use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::SeekFrom;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use uuid::Uuid;

const SESSION: &str = "mcp-session-id";
const INSTRUCTIONS: &str = "Automatic completion hooks send ordinary done notifications. When installed, do not duplicate them with chat_notify. Call chat_notify once for local file attachments (file_path), mid-task questions (kind: question), or completion in a harness without a completion hook (kind: done). Use kind: approval for approval prompts without a hook. Use force: true only when the user explicitly requests a notification regardless of policy. Notifications are one-way. Never wait for a reply in Chat. On skipped: true, finish normally and do not retry.";

pub(super) fn router(state: LocalMcp) -> Router {
    Router::new()
        .route("/mcp", post(mcp).delete(terminate))
        .route("/hook/notify", post(hook))
        .layer(middleware::from_fn_with_state(state.clone(), authorize))
        .with_state(state)
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":message}))).into_response()
}

fn loopback_origin(value: &str) -> bool {
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
}

async fn authorize(State(state): State<LocalMcp>, mut req: Request, next: Next) -> Response {
    let headers = req.headers();
    let target = {
        let rt = state.inner.lock().unwrap();
        let port = rt.config.port;
        let host = headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if headers.get_all(header::HOST).iter().count() != 1
            || (host != format!("127.0.0.1:{port}")
                && !host.eq_ignore_ascii_case(&format!("localhost:{port}")))
            || headers
                .get_all(header::ORIGIN)
                .iter()
                .any(|v| !v.to_str().is_ok_and(loopback_origin))
        {
            return error(StatusCode::FORBIDDEN, "仅允许本机请求");
        }
        if headers.get_all(header::AUTHORIZATION).iter().count() != 1
            || headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("Bearer "))
                != Some(rt.config.local_secret.as_str())
        {
            return error(StatusCode::UNAUTHORIZED, "本机 MCP 密钥无效");
        }
        rt.target()
    };
    let Some(target) = target else {
        return error(StatusCode::CONFLICT, NOT_ENABLED);
    };
    req.extensions_mut().insert(target);
    next.run(req).await
}

fn tool() -> Value {
    json!({
        "name":"chat_notify", "description": INSTRUCTIONS,
        "inputSchema": {
            "type":"object", "required":["project","title","content"], "additionalProperties":false,
            "properties":{
                "project":{"type":"string"}, "title":{"type":"string"}, "content":{"type":"string"},
                "kind":{"type":"string","enum":["done","question","approval"],"default":"done"},
                "harness":{"type":"string"}, "file_path":{"type":"string","description":"Local file path on this computer"},
                "force":{"type":"boolean","default":false}
            }
        }
    })
}

fn rpc_error(id: &Value, code: i32, message: &str) -> Response {
    Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})).into_response()
}

async fn terminate(
    State(state): State<LocalMcp>,
    Extension(target): Extension<Target>,
    headers: HeaderMap,
) -> Response {
    let Some(id) = headers.get(SESSION).and_then(|h| h.to_str().ok()) else {
        return error(StatusCode::BAD_REQUEST, "缺少 Mcp-Session-Id");
    };
    let mut rt = state.inner.lock().unwrap();
    if rt.generation != target.generation {
        return error(StatusCode::CONFLICT, NOT_ENABLED);
    }
    let Some(index) = rt.sessions.iter().position(|(key, _)| key == id) else {
        return error(StatusCode::NOT_FOUND, "MCP 会话已过期");
    };
    rt.sessions.remove(index);
    StatusCode::NO_CONTENT.into_response()
}

async fn mcp(
    State(state): State<LocalMcp>,
    Extension(target): Extension<Target>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> Response {
    let id = &req["id"];
    let Some(method) = req["method"].as_str().filter(|_| req["jsonrpc"] == "2.0") else {
        return rpc_error(id, -32600, "Invalid Request");
    };
    let params = &req["params"];
    let mut response_headers = HeaderMap::new();
    let session = headers.get(SESSION).and_then(|v| v.to_str().ok());
    let fallback = if method == "initialize" {
        None
    } else {
        let rt = state.inner.lock().unwrap();
        if rt.generation != target.generation {
            return error(StatusCode::CONFLICT, NOT_ENABLED);
        }
        match session {
            Some(s) => match rt.sessions.iter().find(|(key, _)| key == s) {
                Some((_, name)) => Some(name.clone()),
                None => return error(StatusCode::NOT_FOUND, "MCP 会话已过期，请重新初始化"),
            },
            None if rt.sessions.len() == 1 => rt.sessions.front().map(|(_, name)| name.clone()),
            None => None,
        }
    };
    let result = match method {
        "initialize" => {
            let name = params["clientInfo"]["name"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(60)
                .collect();
            let key = Uuid::new_v4().simple().to_string();
            let mut rt = state.inner.lock().unwrap();
            if rt.generation != target.generation {
                return error(StatusCode::CONFLICT, NOT_ENABLED);
            }
            if rt.sessions.len() >= 128 {
                rt.sessions.pop_front();
            }
            rt.sessions.push_back((key.clone(), name));
            response_headers.insert(SESSION, key.parse().unwrap());
            json!({
                "protocolVersion":"2025-03-26", "capabilities":{"tools":{"listChanged":false}},
                "serverInfo":{"name":"chat-desktop","version":env!("CARGO_PKG_VERSION")},
                "instructions":INSTRUCTIONS
            })
        }
        name if name.starts_with("notifications/") => return StatusCode::ACCEPTED.into_response(),
        "ping" => json!({}),
        "tools/list" => json!({"tools":[tool()]}),
        "tools/call" => {
            if params["name"] != "chat_notify" {
                return rpc_error(id, -32602, "Unknown tool");
            }
            let mut args = match serde_json::from_value::<Notification>(params["arguments"].clone())
            {
                Ok(args) => args,
                Err(e) => return rpc_error(id, -32602, &e.to_string()),
            };
            if args.harness.as_deref().unwrap_or("").trim().is_empty() {
                args.harness = fallback;
            }
            match notify(&state, &target, &args).await {
                Ok(value) => {
                    if args.kind == Kind::Done && value["skipped"] != true {
                        let mut rt = state.inner.lock().unwrap();
                        if rt.generation == target.generation {
                            let (harness, project) = args.dedup_key();
                            rt.record_mcp_done(harness, project);
                        }
                    }
                    json!({"isError":false,"structuredContent":value,
                        "content":[{"type":"text","text":value.to_string()}]})
                }
                Err(message) => json!({"isError":true,"content":[{"type":"text","text":message}]}),
            }
        }
        _ => return rpc_error(id, -32601, "Method not found"),
    };
    (
        response_headers,
        Json(json!({"jsonrpc":"2.0","id":id,"result":result})),
    )
        .into_response()
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Notification {
    project: String,
    title: String,
    content: String,
    harness: Option<String>,
    #[serde(default)]
    kind: Kind,
    #[serde(default)]
    force: bool,
    #[serde(skip_serializing)]
    file_path: Option<String>,
}

impl Notification {
    fn dedup_key(&self) -> (String, String) {
        // MCP 的 clientInfo.name 和 Hook 的显示名可能不同，原名仍随通知发送。
        let name = self.harness.as_deref().unwrap_or("").trim().to_lowercase();
        let family = match name.split(['-', '_', ' ']).next() {
            Some("codex") => "codex",
            Some("dsh") => "deepseek",
            Some("pi") => "pi",
            _ if name.starts_with("claude") => "claude",
            _ if name.starts_with("antigravity") => "antigravity",
            _ if name.starts_with("deepseek") => "deepseek",
            _ if name.contains("-pi-") => "pi",
            _ => &name,
        };
        (family.to_owned(), self.project.trim().to_lowercase())
    }
}

#[derive(Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Kind {
    #[default]
    Done,
    Question,
    Approval,
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.trim().is_empty())
}

fn hook_skip_reason(body: &Value) -> Option<&'static str> {
    let reason = &body["reason"];
    if body["stop_hook_active"] == true {
        Some("stop_hook_active")
    } else if body["continuationActive"] == true {
        Some("continuation_active")
    } else if body["terminationReason"] == "USER_CANCELED"
        || reason == "aborted"
        || reason["kind"] == "aborted"
        || body["canceled"] == true
        || body["cancelled"] == true
    {
        Some("user_canceled")
    } else if body["is_subagent"] == true
        || body["isSubagent"] == true
        || body["origin"] == "subagent"
        || body["agentKind"] == "sub"
        || nonempty(&body["parent_session"]).is_some()
        || nonempty(&body["parentSession"]).is_some()
    {
        Some("subagent")
    } else if matches!(reason["kind"].as_str(), Some("interrupted" | "forked")) {
        Some("non_terminal")
    } else {
        None
    }
}

// Hook 也可能来自 WSL，不能按桌面端当前系统的路径分隔符解析。
fn basename(path: &str) -> Option<&str> {
    let path = path.trim().trim_end_matches(['/', '\\']);
    if path.is_empty()
        || (path.len() == 2 && path.ends_with(':') && path.as_bytes()[0].is_ascii_alphabetic())
    {
        return None;
    }
    path.rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.trim().is_empty())
}

fn truncate(text: &str, limit: usize) -> String {
    let Some((end, _)) = text.char_indices().nth(limit) else {
        return text.to_owned();
    };
    let prefix = &text[..end];
    if prefix.trim().is_empty() {
        return text.trim_start().chars().take(limit).collect();
    }
    prefix.to_owned()
}

fn excerpt(text: &str) -> String {
    text.split_whitespace()
        .flat_map(|word| word.chars().chain(std::iter::once(' ')))
        .take(80)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

fn hook_metadata(body: &Value, uri: &Uri) -> Result<(Kind, Option<String>), &'static str> {
    let query: HashMap<_, _> =
        url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()).collect();
    let param = |name: &str| query.get(name).map(|value| value.as_ref());
    let explicit = match body.get("kind") {
        Some(value) => Some(value.as_str().ok_or("kind 必须是字符串")?),
        None => param("kind"),
    };
    let kind = match explicit {
        Some("done") => Kind::Done,
        Some("approval") => Kind::Approval,
        Some("question") => Kind::Question,
        Some(_) => return Err("kind 必须是 done、approval 或 question"),
        None => {
            let event = nonempty(&body["hook_event_name"])
                .or_else(|| nonempty(&body["hookEventName"]))
                .or_else(|| param("event"));
            match event {
                Some("Stop" | "agent_end" | "turn/end") => Kind::Done,
                _ => Kind::Approval,
            }
        }
    };
    let harness = nonempty(&body["harness"])
        .or_else(|| param("harness").filter(|name| !name.trim().is_empty()))
        .map(|s| truncate(s, 60));
    Ok((kind, harness))
}

fn extract_text_blocks(value: &Value) -> Option<String> {
    if let Some(text) = nonempty(value) {
        return Some(text.to_owned());
    }
    let parts = value.as_array()?;
    let mut joined = String::new();
    for part in parts {
        if matches!(part["type"].as_str(), Some("text" | "output_text")) {
            if let Some(text) = part["text"].as_str() {
                joined.push_str(text);
            }
        }
    }
    (!joined.trim().is_empty()).then_some(joined)
}

fn is_transcript_user_boundary(entry: &Value) -> bool {
    matches!(entry["type"].as_str(), Some("USER_INPUT" | "user"))
        || entry["source"] == "USER_EXPLICIT"
        || entry["role"] == "user"
        || (entry["type"] == "event_msg" && entry["payload"]["type"] == "user_message")
        || (entry["type"] == "response_item" && entry["payload"]["role"] == "user")
}

fn extract_transcript_assistant(entry: &Value) -> Option<String> {
    if entry["type"] == "PLANNER_RESPONSE" {
        return nonempty(&entry["content"]).map(str::to_owned);
    }
    if entry["type"] == "assistant" {
        return extract_text_blocks(&entry["message"]["content"])
            .or_else(|| extract_text_blocks(&entry["content"]));
    }
    if entry["type"] == "response_item" && entry["payload"]["role"] == "assistant" {
        return extract_text_blocks(&entry["payload"]["content"]);
    }
    if entry["type"] == "event_msg" && entry["payload"]["type"] == "agent_message" {
        return nonempty(&entry["payload"]["message"]).map(str::to_owned);
    }
    if entry["role"] == "assistant" {
        return extract_text_blocks(&entry["content"]);
    }
    None
}

// 仅在 Hook payload 缺少回复正文时读取本机 .jsonl 对话记录末尾，限制 128 KB 且遇到上一条用户输入即停止。
async fn read_transcript_reply(path: &str) -> Option<String> {
    let file_path = Path::new(path);
    if !file_path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
    {
        return None;
    }
    let meta = tokio::fs::metadata(file_path).await.ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut file = tokio::fs::File::open(file_path).await.ok()?;
    let start = meta.len().saturating_sub(131_072);
    if start > 0 {
        file.seek(SeekFrom::Start(start)).await.ok()?;
    }
    let mut bytes = Vec::new();
    file.take(131_072).read_to_end(&mut bytes).await.ok()?;
    let raw = String::from_utf8_lossy(&bytes);
    let tail = if start > 0 {
        raw.split_once('\n').map(|(_, rest)| rest).unwrap_or("")
    } else {
        raw.as_ref()
    };
    for line in tail.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(text) = extract_transcript_assistant(&entry) {
            return Some(text);
        }
        if is_transcript_user_boundary(&entry) {
            break;
        }
    }
    None
}

fn hook_notification(
    body: &Value,
    kind: Kind,
    harness: Option<String>,
    transcript_reply: Option<&str>,
) -> Result<Notification, String> {
    let project = nonempty(&body["project"])
        .or_else(|| nonempty(&body["cwd"]).and_then(basename))
        .or_else(|| nonempty(&body["workspacePaths"][0]).and_then(basename))
        .unwrap_or("Hook");
    let tool = nonempty(&body["tool_name"]).or_else(|| nonempty(&body["toolName"]));
    let input = nonempty(&body["lastUserInput"]);
    let error = nonempty(&body["error"])
        .or_else(|| nonempty(&body["reason"]["error"]["message"]))
        .or_else(|| nonempty(&body["error"]["message"]))
        .or_else(|| nonempty(&body["reason"]["error"]["code"]));
    let failed = body["terminationReason"] == "ERROR"
        || body["reason"]["kind"] == "error"
        || error.is_some()
        || body["error"] == true
        || body["error"].as_object().is_some_and(|e| !e.is_empty())
        || body["error"].as_array().is_some_and(|e| !e.is_empty());
    let title = match nonempty(&body["title"]) {
        Some(title) => title.to_owned(),
        None => match kind {
            Kind::Approval => tool
                .map(|name| format!("需要审批 · {name}"))
                .unwrap_or_else(|| "需要审批".into()),
            Kind::Done if failed => "执行出错".into(),
            Kind::Done => input
                .or_else(|| nonempty(&body["prompt"]))
                .map(excerpt)
                .unwrap_or_else(|| "执行完成".into()),
            Kind::Question => "等待确认".into(),
        },
    };
    let content = ["content", "last_assistant_message", "message", "reason"]
        .iter()
        .find_map(|key| nonempty(&body[*key]))
        .or(error)
        .or(transcript_reply)
        .map(|s| truncate(s, 16_000))
        .unwrap_or_else(|| match kind {
            Kind::Approval => match tool {
                Some(name) => truncate(&format!("需要审批 · {name}"), 16_000),
                None => format!("{} 正在等待审批", harness.as_deref().unwrap_or("Hook")),
            },
            Kind::Done if failed => match input {
                Some(text) => format!("任务执行出错：{}", excerpt(text)),
                None => format!("{} 执行出错", harness.as_deref().unwrap_or("任务")),
            },
            Kind::Done => match input {
                Some(text) => format!("任务已完成：{}", excerpt(text)),
                None => format!("{} 已完成本轮执行", harness.as_deref().unwrap_or("任务")),
            },
            Kind::Question => "需要确认".into(),
        });
    Ok(Notification {
        project: truncate(project, 80),
        title: truncate(&title, 120),
        content,
        harness,
        kind,
        force: body
            .get("force")
            .map(bool::deserialize)
            .transpose()
            .map_err(|e| e.to_string())?
            .unwrap_or(false),
        file_path: Option::<String>::deserialize(&body["file_path"]).map_err(|e| e.to_string())?,
    })
}

async fn hook(
    State(state): State<LocalMcp>,
    Extension(target): Extension<Target>,
    uri: Uri,
    Json(body): Json<Value>,
) -> Response {
    if !body.is_object() {
        return error(StatusCode::BAD_REQUEST, "需要 JSON 对象");
    }
    let (kind, harness) = match hook_metadata(&body, &uri) {
        Ok(metadata) => metadata,
        Err(message) => return error(StatusCode::BAD_REQUEST, message),
    };
    if let Some(reason) = hook_skip_reason(&body) {
        return Json(json!({"skipped":true,"reason":reason})).into_response();
    }
    let failed = body["terminationReason"] == "ERROR"
        || body["reason"]["kind"] == "error"
        || nonempty(&body["error"]).is_some()
        || nonempty(&body["reason"]["error"]["message"]).is_some()
        || nonempty(&body["error"]["message"]).is_some()
        || nonempty(&body["reason"]["error"]["code"]).is_some()
        || body["error"] == true
        || body["error"].as_object().is_some_and(|e| !e.is_empty())
        || body["error"].as_array().is_some_and(|e| !e.is_empty());
    let needs_transcript = kind == Kind::Done
        && !failed
        && ["content", "last_assistant_message", "message", "reason"]
            .iter()
            .all(|key| nonempty(&body[*key]).is_none());
    let transcript_reply = if needs_transcript {
        match nonempty(&body["transcriptPath"]).or_else(|| nonempty(&body["transcript_path"])) {
            Some(path) => read_transcript_reply(path).await,
            None => None,
        }
    } else {
        None
    };
    let args = match hook_notification(&body, kind, harness, transcript_reply.as_deref()) {
        Ok(args) => args,
        Err(e) => return error(StatusCode::BAD_REQUEST, &e),
    };
    if args.kind == Kind::Done && !args.force {
        let (harness, project) = args.dedup_key();
        let mut rt = state.inner.lock().unwrap();
        if rt.generation == target.generation && rt.matches_mcp_done(&harness, &project) {
            return Json(json!({"skipped":true,"reason":"recent_mcp_notify"})).into_response();
        }
    }
    match notify(&state, &target, &args).await {
        Ok(value) => Json(value).into_response(),
        Err(message) => error(StatusCode::BAD_GATEWAY, &message),
    }
}

async fn send(req: reqwest::RequestBuilder) -> Result<Value, String> {
    let response = req
        .send()
        .await
        .map_err(|e| format!("连接 Chat 失败，{e}"))?;
    let status = response.status();
    let body = response
        .json::<Value>()
        .await
        .map_err(|_| format!("Chat 响应异常 ({status})"))?;
    if !status.is_success() {
        return Err(body["error"].as_str().unwrap_or("通知发送失败").to_owned());
    }
    Ok(body)
}

async fn notify(state: &LocalMcp, target: &Target, args: &Notification) -> Result<Value, String> {
    let check = || {
        if state.inner.lock().unwrap().generation == target.generation {
            Ok(())
        } else {
            Err("账号或绑定已切换，请重新初始化".to_owned())
        }
    };
    let post = |path: &str| target.request(&state.client, reqwest::Method::POST, path);
    if args.project.trim().is_empty()
        || args.title.trim().is_empty()
        || args.project.trim().chars().count() > 80
        || args.title.trim().chars().count() > 120
        || args.content.trim().chars().count() > 16_000
        || args.harness.as_deref().unwrap_or("").trim().chars().count() > 60
        || (args.content.trim().is_empty() && args.file_path.is_none())
    {
        return Err("请检查项目、标题、正文和工具名的长度及必填项".into());
    }
    let mut body = json!(args);
    if let Some(path) = &args.file_path {
        check()?;
        let gate =
            send(post("preflight").json(&json!({"kind":args.kind,"force":args.force}))).await?;
        if gate["allowed"] == false {
            return Ok(
                json!({"skipped":true,"reason":gate["reason"],"machine":gate["machine"],
                "hint":"当前在场或机器已静音，无需重试。"}),
            );
        }
        if gate["allowed"] != true {
            return Err("无法确认通知策略".into());
        }
        check()?;
        let meta = tokio::fs::metadata(path)
            .await
            .map_err(|e| format!("无法访问附件，{e}"))?;
        if !meta.is_file() || meta.len() == 0 {
            return Err("附件必须是非空文件".into());
        }
        let part = reqwest::multipart::Part::file(path)
            .await
            .map_err(|e| format!("读取附件失败，{e}"))?;
        check()?;
        let file =
            send(post("files").multipart(reqwest::multipart::Form::new().part("file", part)))
                .await?;
        body["attachment_id"] = json!(file["id"].as_str().ok_or("上传未返回附件 ID")?);
    }
    check()?;
    send(post("notify").json(&body)).await
}
