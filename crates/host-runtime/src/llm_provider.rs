//! Provider-agnostic LLM streaming abstraction (`LlmProvider`) and
//! OpenAI-compatible Chat Completions SSE streaming adapter (`OpenAiCompatibleProvider`).

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmRole {
    System,
    User,
    Assistant,
    Tool,
}

impl LlmRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            LlmRole::System => "system",
            LlmRole::User => "user",
            LlmRole::Assistant => "assistant",
            LlmRole::Tool => "tool",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "system" => LlmRole::System,
            "assistant" => LlmRole::Assistant,
            "tool" => LlmRole::Tool,
            _ => LlmRole::User,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmToolCall {
    pub id: String,
    pub name: String,
    /// Raw JSON string of tool arguments as emitted by the model.
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmMessage {
    pub role: LlmRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<LlmToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl LlmMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: LlmRole::System,
            content: Some(content.into()),
            reasoning_content: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: LlmRole::User,
            content: Some(content.into()),
            reasoning_content: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }
    }

    pub fn assistant(content: Option<String>, tool_calls: Vec<LlmToolCall>) -> Self {
        Self {
            role: LlmRole::Assistant,
            content,
            reasoning_content: None,
            tool_calls,
            tool_call_id: None,
            name: None,
        }
    }

    pub fn with_reasoning(mut self, reasoning: Option<String>) -> Self {
        self.reasoning_content = reasoning.filter(|s| !s.is_empty());
        self
    }

    pub fn tool(
        tool_call_id: impl Into<String>,
        name: Option<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: LlmRole::Tool,
            content: Some(content.into()),
            reasoning_content: None,
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            name,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmRequest {
    pub model: String,
    pub messages: Vec<LlmMessage>,
    pub tools: Vec<LlmToolDefinition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

/// Normalizes a supervisor `thinking_level` (Chinese/ACP aliases or standard OpenAI effort)
/// into a standard OpenAI Chat Completions `reasoning_effort` value.
/// Returns `None` when unset/empty so `reasoning_effort` is omitted from the request body.
pub fn normalize_openai_reasoning_effort(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mapped = match trimmed.to_ascii_lowercase().as_str() {
        "关" | "off" | "none" => "none",
        "minimal" => "minimal",
        "低" | "low" => "low",
        "中" | "medium" => "medium",
        "高" | "high" => "high",
        "xhigh" | "max" | "ultra" => "xhigh",
        _ => return Some(trimmed.to_string()),
    };
    Some(mapped.to_string())
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmUsage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmFinishReason {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
    Other(String),
}

impl LlmFinishReason {
    pub fn parse(raw: &str) -> Self {
        match raw.trim() {
            "stop" | "end_turn" => Self::Stop,
            "tool_calls" | "function_call" => Self::ToolCalls,
            "length" | "max_tokens" => Self::Length,
            "content_filter" => Self::ContentFilter,
            other => Self::Other(other.to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmStreamEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: Option<String>,
    },
    Usage(LlmUsage),
    Done {
        finish_reason: Option<LlmFinishReason>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LlmResponse {
    pub text: String,
    pub reasoning: String,
    pub tool_calls: Vec<LlmToolCall>,
    pub finish_reason: Option<LlmFinishReason>,
    pub usage: Option<LlmUsage>,
}

/// Provider-agnostic async streaming LLM interface.
pub trait LlmProvider: Send + Sync {
    fn stream_chat(
        &self,
        req: LlmRequest,
        event_sink: mpsc::Sender<LlmStreamEvent>,
        cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'static, Result<LlmResponse, String>>;
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectApiModelsResult {
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
}

/// Configuration for an OpenAI-compatible Chat Completions endpoint.
#[derive(Debug, Clone)]
pub struct OpenAiProviderConfig {
    pub base_url: String,
    pub api_key: String,
    pub timeout_secs: u64,
}

impl OpenAiProviderConfig {
    pub fn completions_endpoint(&self) -> String {
        let base = self.base_url.trim().trim_end_matches('/');
        if base.ends_with("/chat/completions") {
            base.to_string()
        } else {
            format!("{base}/chat/completions")
        }
    }

    pub fn models_endpoint(&self) -> String {
        let base = self.base_url.trim().trim_end_matches('/');
        if let Some(prefix) = base.strip_suffix("/chat/completions") {
            format!("{prefix}/models")
        } else if base.ends_with("/models") {
            base.to_string()
        } else {
            format!("{base}/models")
        }
    }
}

/// OpenAI-compatible Chat Completions SSE streaming provider.
#[derive(Debug, Clone)]
pub struct OpenAiCompatibleProvider {
    config: OpenAiProviderConfig,
    client: reqwest::Client,
}

impl OpenAiCompatibleProvider {
    pub fn new(config: OpenAiProviderConfig) -> Result<Self, String> {
        let base = config.base_url.trim();
        if base.is_empty() {
            return Err("未配置模型 API Base URL（可在主管设置或环境变量 OPENAI_BASE_URL 中配置）".into());
        }
        let lower = base.to_ascii_lowercase();
        if lower.starts_with("http:///") || lower.starts_with("https:///") {
            return Err(format!("模型 API Base URL 缺少有效主机名：{base}"));
        }
        let parsed = reqwest::Url::parse(base)
            .map_err(|e| format!("无效的模型 API Base URL `{base}`：{e}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(format!("模型 API Base URL 必须使用 http 或 https 协议：{base}"));
        }
        if parsed.host_str().is_none_or(|h| h.is_empty()) {
            return Err(format!("模型 API Base URL 缺少有效主机名：{base}"));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err("模型 API Base URL 不允许包含内嵌用户名或密码".into());
        }
        let timeout = Duration::from_secs(config.timeout_secs.clamp(10, 600));
        let client = crate::http_client_with_timeout(timeout);
        Ok(Self { config, client })
    }

    pub fn build_request_body(req: &LlmRequest) -> Value {
        let messages: Vec<Value> = req.messages.iter().map(message_to_openai_json).collect();
        let mut body = json!({
            "model": req.model,
            "messages": messages,
            "stream": true,
        });
        if !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        }
                    })
                })
                .collect();
            body["tools"] = Value::Array(tools);
            body["tool_choice"] = json!("auto");
        }
        if let Some(temp) = req.temperature {
            body["temperature"] = json!(temp);
        }
        if let Some(max_tokens) = req.max_tokens {
            body["max_tokens"] = json!(max_tokens);
        }
        if let Some(effort) = req
            .reasoning_effort
            .as_deref()
            .and_then(normalize_openai_reasoning_effort)
        {
            body["reasoning_effort"] = json!(effort);
        }
        body
    }

    /// Fetches available model IDs from the OpenAI-compatible `GET /models` endpoint.
    pub async fn list_models(&self) -> Result<Vec<String>, String> {
        const MAX_MODELS_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
        const MAX_ERROR_RESPONSE_BYTES: usize = 64 * 1024;

        let endpoint = self.config.models_endpoint();
        let mut http_req = self
            .client
            .get(&endpoint)
            .header("Accept", "application/json")
            .timeout(Duration::from_secs(15));
        if !self.config.api_key.trim().is_empty() {
            http_req = http_req.header(
                "Authorization",
                format!("Bearer {}", self.config.api_key.trim()),
            );
        }

        let mut resp = http_req
            .send()
            .await
            .map_err(|e| format!("获取模型列表失败：{e}"))?;
        let status = resp.status();
        if !status.is_success() {
            let mut err_buf = Vec::new();
            while let Some(chunk) = resp.chunk().await.unwrap_or(None) {
                let take = chunk
                    .len()
                    .min(MAX_ERROR_RESPONSE_BYTES.saturating_sub(err_buf.len()));
                err_buf.extend_from_slice(&chunk[..take]);
                if err_buf.len() >= MAX_ERROR_RESPONSE_BYTES {
                    break;
                }
            }
            let err_body = String::from_utf8_lossy(&err_buf);
            let detail = extract_error_message(&err_body)
                .unwrap_or_else(|| err_body.trim().chars().take(400).collect::<String>());
            return if detail.is_empty() {
                Err(format!("获取模型列表失败（HTTP {}）", status.as_u16()))
            } else {
                Err(format!(
                    "获取模型列表失败（HTTP {}）：{}",
                    status.as_u16(),
                    detail
                ))
            };
        }

        let mut buf = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("读取模型列表响应失败：{e}"))?
        {
            if buf.len().saturating_add(chunk.len()) > MAX_MODELS_RESPONSE_BYTES {
                return Err("模型列表响应体积过大，已中止解析".into());
            }
            buf.extend_from_slice(&chunk);
        }
        let raw = String::from_utf8_lossy(&buf);
        parse_models_list_json(&raw)
    }
}

/// Parses OpenAI-compatible `GET /models` responses (`{ data: [{ id }] }`, `{ models: [...] }`, or top-level array).
pub fn parse_models_list_json(raw: &str) -> Result<Vec<String>, String> {
    const MAX_MODELS_COUNT: usize = 2000;

    let val: Value = serde_json::from_str(raw)
        .map_err(|_| "模型列表接口返回了非 JSON 响应（请检查 API Base URL 是否正确）".to_string())?;
    let items = val
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| val.get("models").and_then(Value::as_array))
        .or_else(|| val.as_array());
    let Some(items) = items else {
        if let Some(msg) = extract_error_message(raw) {
            return Err(format!("模型 API 错误：{msg}"));
        }
        return Err("模型列表响应格式无法识别（缺少 data 数组）".into());
    };

    let mut seen = HashSet::new();
    let mut models = Vec::new();
    for item in items {
        let id = match item {
            Value::String(s) => Some(s.as_str()),
            Value::Object(obj) => obj
                .get("id")
                .and_then(Value::as_str)
                .or_else(|| obj.get("model").and_then(Value::as_str))
                .or_else(|| obj.get("name").and_then(Value::as_str)),
            _ => None,
        };
        if let Some(trimmed) = id.map(str::trim).filter(|s| !s.is_empty()) {
            if seen.insert(trimmed.to_string()) {
                models.push(trimmed.to_string());
                if models.len() >= MAX_MODELS_COUNT {
                    break;
                }
            }
        }
    }
    models.sort_by(|a, b| {
        a.to_ascii_lowercase()
            .cmp(&b.to_ascii_lowercase())
            .then_with(|| a.cmp(b))
    });
    Ok(models)
}

/// Resolves direct API settings (SQLite + host env fallback) and fetches models via `GET /models`.
pub async fn list_direct_api_models(
    cfg: &crate::store::SupervisorLocalConfig,
) -> Result<DirectApiModelsResult, String> {
    let resolved = cfg.resolve_builtin_api();
    let provider = OpenAiCompatibleProvider::new(OpenAiProviderConfig {
        base_url: resolved.base_url,
        api_key: resolved.api_key,
        timeout_secs: resolved.timeout_secs.clamp(10, 15),
    })?;
    let models = provider.list_models().await?;
    Ok(DirectApiModelsResult {
        models,
        default_model: crate::store::env_builtin_api_model(),
    })
}

fn message_to_openai_json(msg: &LlmMessage) -> Value {
    match msg.role {
        LlmRole::System => json!({
            "role": "system",
            "content": msg.content.as_deref().unwrap_or(""),
        }),
        LlmRole::User => json!({
            "role": "user",
            "content": msg.content.as_deref().unwrap_or(""),
        }),
        LlmRole::Assistant => {
            let mut obj = serde_json::Map::new();
            obj.insert("role".into(), json!("assistant"));
            match &msg.content {
                Some(c) if !c.is_empty() => {
                    obj.insert("content".into(), json!(c));
                }
                _ if msg.tool_calls.is_empty() => {
                    obj.insert("content".into(), json!(""));
                }
                _ => {
                    obj.insert("content".into(), Value::Null);
                }
            }
            if let Some(rc) = msg.reasoning_content.as_deref().filter(|s| !s.is_empty()) {
                obj.insert("reasoning_content".into(), json!(rc));
            }
            if !msg.tool_calls.is_empty() {
                let tcs: Vec<Value> = msg
                    .tool_calls
                    .iter()
                    .map(|tc| {
                        json!({
                            "id": tc.id,
                            "type": "function",
                            "function": {
                                "name": tc.name,
                                "arguments": tc.arguments,
                            }
                        })
                    })
                    .collect();
                obj.insert("tool_calls".into(), Value::Array(tcs));
            }
            Value::Object(obj)
        }
        LlmRole::Tool => {
            let mut obj = serde_json::Map::new();
            obj.insert("role".into(), json!("tool"));
            obj.insert(
                "tool_call_id".into(),
                json!(msg.tool_call_id.as_deref().unwrap_or("")),
            );
            if let Some(name) = msg.name.as_deref().filter(|s| !s.is_empty()) {
                obj.insert("name".into(), json!(name));
            }
            obj.insert("content".into(), json!(msg.content.as_deref().unwrap_or("")));
            Value::Object(obj)
        }
    }
}

impl LlmProvider for OpenAiCompatibleProvider {
    fn stream_chat(
        &self,
        req: LlmRequest,
        event_sink: mpsc::Sender<LlmStreamEvent>,
        mut cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'static, Result<LlmResponse, String>> {
        let client = self.client.clone();
        let endpoint = self.config.completions_endpoint();
        let api_key = self.config.api_key.clone();
        let body = Self::build_request_body(&req);

        Box::pin(async move {
            if *cancel.borrow() {
                return Err("已取消模型请求".into());
            }

            let mut http_req = client
                .post(&endpoint)
                .header("Content-Type", "application/json")
                .header("Accept", "text/event-stream")
                .json(&body);
            if !api_key.trim().is_empty() {
                http_req = http_req.header("Authorization", format!("Bearer {}", api_key.trim()));
            }

            let mut resp = tokio::select! {
                res = http_req.send() => {
                    res.map_err(|e| format!("模型 API 请求失败：{e}"))?
                }
                _ = cancel.changed() => {
                    if *cancel.borrow() {
                        return Err("已取消模型请求".into());
                    }
                    return Err("已取消模型请求".into());
                }
            };

            let status = resp.status();
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();

            if !status.is_success() {
                let err_body = resp.text().await.unwrap_or_default();
                let detail = extract_error_message(&err_body).unwrap_or_else(|| {
                    err_body.trim().chars().take(400).collect::<String>()
                });
                return Err(format!("模型 API 返回 HTTP {}：{}", status.as_u16(), detail));
            }

            // Defensive fallback: if server returned a non-SSE JSON body despite `stream: true`.
            if content_type.contains("application/json") && !content_type.contains("text/event-stream")
            {
                let raw = resp
                    .text()
                    .await
                    .map_err(|e| format!("读取模型响应失败：{e}"))?;
                let parsed = parse_non_streaming_json(&raw)?;
                if !parsed.reasoning.is_empty() {
                    let _ = event_sink
                        .send(LlmStreamEvent::ReasoningDelta(parsed.reasoning.clone()))
                        .await;
                }
                if !parsed.text.is_empty() {
                    let _ = event_sink
                        .send(LlmStreamEvent::TextDelta(parsed.text.clone()))
                        .await;
                }
                for (idx, tc) in parsed.tool_calls.iter().enumerate() {
                    let _ = event_sink
                        .send(LlmStreamEvent::ToolCallDelta {
                            index: idx,
                            id: Some(tc.id.clone()),
                            name: Some(tc.name.clone()),
                            arguments_delta: Some(tc.arguments.clone()),
                        })
                        .await;
                }
                if let Some(usage) = parsed.usage.clone() {
                    let _ = event_sink.send(LlmStreamEvent::Usage(usage)).await;
                }
                let _ = event_sink
                    .send(LlmStreamEvent::Done {
                        finish_reason: parsed.finish_reason.clone(),
                    })
                    .await;
                return Ok(parsed);
            }

            let mut parser = SseStreamParser::new();
            loop {
                if *cancel.borrow() {
                    return Err("已取消模型请求".into());
                }
                let next_chunk = tokio::select! {
                    c = resp.chunk() => c.map_err(|e| format!("读取模型流式响应失败：{e}"))?,
                    _ = cancel.changed() => {
                        if *cancel.borrow() {
                            return Err("已取消模型请求".into());
                        }
                        continue;
                    }
                };
                match next_chunk {
                    Some(bytes) => {
                        let events = parser.feed_bytes(&bytes)?;
                        for ev in events {
                            if matches!(ev, LlmStreamEvent::Done { .. }) {
                                let response = parser.finish();
                                if response.finish_reason.is_none() {
                                    return Err(
                                        "模型流式响应异常结束（未收到 finish_reason 终态）".into()
                                    );
                                }
                                let _ = event_sink.send(ev).await;
                                return Ok(response);
                            }
                            let _ = event_sink.send(ev).await;
                        }
                    }
                    None => {
                        let tail_events = parser.flush()?;
                        let mut done_event = None;
                        for ev in tail_events {
                            if matches!(ev, LlmStreamEvent::Done { .. }) {
                                done_event = Some(ev);
                            } else {
                                let _ = event_sink.send(ev).await;
                            }
                        }
                        let response = parser.finish();
                        if response.finish_reason.is_none() {
                            return Err(
                                "模型流式响应提前断开（未收到 finish_reason 终态）".into()
                            );
                        }
                        let _ = event_sink
                            .send(done_event.unwrap_or(LlmStreamEvent::Done {
                                finish_reason: response.finish_reason.clone(),
                            }))
                            .await;
                        return Ok(response);
                    }
                }
            }
        })
    }
}

#[derive(Debug, Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

/// Incremental SSE parser + tool-call assembler for OpenAI-compatible streaming responses.
#[derive(Debug, Default)]
pub struct SseStreamParser {
    byte_buf: Vec<u8>,
    data_lines: Vec<String>,
    text: String,
    reasoning: String,
    tool_calls: BTreeMap<usize, PartialToolCall>,
    finish_reason: Option<LlmFinishReason>,
    usage: Option<LlmUsage>,
    done: bool,
}

impl SseStreamParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed_bytes(&mut self, chunk: &[u8]) -> Result<Vec<LlmStreamEvent>, String> {
        self.byte_buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(pos) = self.byte_buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = self.byte_buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            self.process_line(line.trim_end_matches(&['\r', '\n'][..]), &mut out)?;
            if self.done {
                break;
            }
        }
        Ok(out)
    }

    pub fn flush(&mut self) -> Result<Vec<LlmStreamEvent>, String> {
        let mut out = Vec::new();
        if !self.byte_buf.is_empty() && !self.done {
            let rem = std::mem::take(&mut self.byte_buf);
            let line = String::from_utf8_lossy(&rem);
            self.process_line(line.trim_end_matches(&['\r', '\n'][..]), &mut out)?;
        }
        if !self.data_lines.is_empty() && !self.done {
            self.dispatch_event(&mut out)?;
        }
        Ok(out)
    }

    pub fn finish(self) -> LlmResponse {
        let tool_calls = self
            .tool_calls
            .into_iter()
            .filter(|(_, tc)| !tc.name.is_empty() || !tc.id.is_empty())
            .enumerate()
            .map(|(idx, (_, tc))| LlmToolCall {
                id: if tc.id.is_empty() {
                    format!("call_{idx}")
                } else {
                    tc.id
                },
                name: tc.name,
                arguments: tc.arguments,
            })
            .collect();
        LlmResponse {
            text: self.text,
            reasoning: self.reasoning,
            tool_calls,
            finish_reason: self.finish_reason,
            usage: self.usage,
        }
    }

    fn process_line(&mut self, raw_line: &str, out: &mut Vec<LlmStreamEvent>) -> Result<(), String> {
        // Per SSE spec, a blank line dispatches the buffered event.
        if raw_line.trim().is_empty() {
            return self.dispatch_event(out);
        }
        if raw_line.starts_with(':') {
            return Ok(());
        }
        if let Some(data) = raw_line.strip_prefix("data:") {
            // Per SSE spec, strip at most one leading U+0020 space after `data:`.
            let value = data.strip_prefix(' ').unwrap_or(data);
            self.data_lines.push(value.to_string());
            return Ok(());
        }
        // Handle non-data SSE fields (`event:`, `id:`, `retry:`) or raw JSON error lines.
        let trimmed = raw_line.trim();
        if self.data_lines.is_empty() && trimmed.starts_with('{') {
            if let Some(msg) = extract_error_message(trimmed) {
                return Err(format!("模型 API 流式错误：{msg}"));
            }
        }
        Ok(())
    }

    fn dispatch_event(&mut self, out: &mut Vec<LlmStreamEvent>) -> Result<(), String> {
        if self.data_lines.is_empty() || self.done {
            return Ok(());
        }
        let joined = self.data_lines.join("\n");
        self.data_lines.clear();
        let payload = joined.trim();
        if payload.is_empty() {
            return Ok(());
        }
        if payload == "[DONE]" {
            self.done = true;
            out.push(LlmStreamEvent::Done {
                finish_reason: self.finish_reason.clone(),
            });
            return Ok(());
        }

        let val: Value = serde_json::from_str(payload)
            .map_err(|e| format!("解析模型 SSE 数据失败：{e}"))?;

        if let Some(err_obj) = val.get("error").filter(|v| !v.is_null()) {
            let msg = err_obj
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| err_obj.to_string());
            return Err(format!("模型 API 流式错误：{msg}"));
        }

        if let Some(usage) = parse_usage(val.get("usage")) {
            self.usage = Some(usage.clone());
            out.push(LlmStreamEvent::Usage(usage));
        }

        if let Some(choices) = val.get("choices").and_then(Value::as_array) {
            if let Some(choice) = choices.first() {
                if let Some(delta) = choice.get("delta") {
                    if let Some(reasoning) = delta
                        .get("reasoning_content")
                        .or_else(|| delta.get("reasoning"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        self.reasoning.push_str(reasoning);
                        out.push(LlmStreamEvent::ReasoningDelta(reasoning.to_string()));
                    }
                    if let Some(content) = delta
                        .get("content")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        self.text.push_str(content);
                        out.push(LlmStreamEvent::TextDelta(content.to_string()));
                    }
                    if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                        for tc in tcs {
                            let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                            let entry = self.tool_calls.entry(idx).or_default();
                            let id = tc
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned);
                            if let Some(ref i) = id {
                                entry.id = i.clone();
                            }
                            let func = tc.get("function");
                            let name = func
                                .and_then(|f| f.get("name"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned);
                            if let Some(ref n) = name {
                                entry.name.push_str(n);
                            }
                            let args_delta = func
                                .and_then(|f| f.get("arguments"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned);
                            if let Some(ref a) = args_delta {
                                entry.arguments.push_str(a);
                            }
                            if id.is_some() || name.is_some() || args_delta.is_some() {
                                out.push(LlmStreamEvent::ToolCallDelta {
                                    index: idx,
                                    id,
                                    name,
                                    arguments_delta: args_delta,
                                });
                            }
                        }
                    }
                }
                if let Some(fr) = choice
                    .get("finish_reason")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.finish_reason = Some(LlmFinishReason::parse(fr));
                }
            }
        }
        Ok(())
    }
}

fn parse_usage(val: Option<&Value>) -> Option<LlmUsage> {
    let u = val.filter(|v| v.is_object())?;
    let prompt_tokens = u.get("prompt_tokens").and_then(Value::as_u64);
    let completion_tokens = u.get("completion_tokens").and_then(Value::as_u64);
    let total_tokens = u.get("total_tokens").and_then(Value::as_u64);
    let cached_tokens = u
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| u.get("prompt_cache_hit_tokens").and_then(Value::as_u64));
    if prompt_tokens.is_none()
        && completion_tokens.is_none()
        && total_tokens.is_none()
        && cached_tokens.is_none()
    {
        return None;
    }
    Some(LlmUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
        cached_tokens,
    })
}

fn extract_error_message(raw: &str) -> Option<String> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let err = val.get("error")?;
    if let Some(msg) = err.get("message").and_then(Value::as_str) {
        return Some(msg.to_string());
    }
    if let Some(s) = err.as_str() {
        return Some(s.to_string());
    }
    None
}

fn parse_non_streaming_json(raw: &str) -> Result<LlmResponse, String> {
    let val: Value =
        serde_json::from_str(raw).map_err(|e| format!("解析模型 JSON 响应失败：{e}"))?;
    if let Some(msg) = extract_error_message(raw) {
        return Err(format!("模型 API 错误：{msg}"));
    }
    let choice = val
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .ok_or_else(|| "模型响应缺少 choices".to_string())?;
    let msg = choice.get("message").unwrap_or(&Value::Null);
    let text = msg
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let reasoning = msg
        .get("reasoning_content")
        .or_else(|| msg.get("reasoning"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut tool_calls = Vec::new();
    if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
        for (idx, tc) in tcs.iter().enumerate() {
            let id = tc
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("call_{idx}"));
            let func = tc.get("function").unwrap_or(&Value::Null);
            let name = func
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let arguments = func
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}")
                .to_string();
            if !name.is_empty() {
                tool_calls.push(LlmToolCall {
                    id,
                    name,
                    arguments,
                });
            }
        }
    }
    let finish_reason = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .map(LlmFinishReason::parse);
    let usage = parse_usage(val.get("usage"));
    Ok(LlmResponse {
        text,
        reasoning,
        tool_calls,
        finish_reason,
        usage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parses_text_and_reasoning_deltas_across_split_chunks() {
        let mut parser = SseStreamParser::new();
        let stream = concat!(
            ": keep-alive\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"先分析\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"，世界！\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15,\"prompt_tokens_details\":{\"cached_tokens\":8}}}\n\n",
            "data: [DONE]\n\n"
        );
        let bytes = stream.as_bytes();
        // Feed in small arbitrary slices (including mid-UTF-8 byte boundaries!)
        let mut all_events = Vec::new();
        for chunk in bytes.chunks(7) {
            all_events.extend(parser.feed_bytes(chunk).unwrap());
        }
        all_events.extend(parser.flush().unwrap());

        let resp = parser.finish();
        assert_eq!(resp.reasoning, "先分析");
        assert_eq!(resp.text, "你好，世界！");
        assert_eq!(resp.finish_reason, Some(LlmFinishReason::Stop));
        assert_eq!(
            resp.usage,
            Some(LlmUsage {
                prompt_tokens: Some(10),
                completion_tokens: Some(5),
                total_tokens: Some(15),
                cached_tokens: Some(8),
            })
        );
        assert!(all_events
            .iter()
            .any(|e| matches!(e, LlmStreamEvent::TextDelta(t) if t == "你好")));
        assert!(all_events
            .iter()
            .any(|e| matches!(e, LlmStreamEvent::Done { finish_reason: Some(LlmFinishReason::Stop) })));
    }

    #[test]
    fn sse_assembles_multi_chunk_parallel_tool_calls() {
        let mut parser = SseStreamParser::new();
        let lines = [
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"find_projects","arguments":"{\"query\":"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"chat\"}"}},{"index":1,"id":"call_b","type":"function","function":{"name":"list_identities","arguments":"{"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":1,"function":{"arguments":"}"}}]},"finish_reason":"tool_calls"}]}"#,
            "data: [DONE]",
        ];
        let mut delta_count = 0usize;
        for l in lines {
            let evs = parser.feed_bytes(format!("{l}\n\n").as_bytes()).unwrap();
            delta_count += evs
                .iter()
                .filter(|e| matches!(e, LlmStreamEvent::ToolCallDelta { .. }))
                .count();
        }
        assert_eq!(delta_count, 4);
        let resp = parser.finish();
        assert_eq!(resp.finish_reason, Some(LlmFinishReason::ToolCalls));
        assert_eq!(resp.tool_calls.len(), 2);
        assert_eq!(resp.tool_calls[0].id, "call_a");
        assert_eq!(resp.tool_calls[0].name, "find_projects");
        assert_eq!(resp.tool_calls[0].arguments, r#"{"query":"chat"}"#);
        assert_eq!(resp.tool_calls[1].id, "call_b");
        assert_eq!(resp.tool_calls[1].name, "list_identities");
        assert_eq!(resp.tool_calls[1].arguments, "{}");
    }

    #[test]
    fn sse_parses_multiline_data_events_and_eof_flush() {
        let mut parser = SseStreamParser::new();
        let stream = concat!(
            "event: message\n",
            "data: {\n",
            "data:   \"choices\": [\n",
            "data:     {\"delta\": {\"reasoning_content\": \"多行思考\", \"content\": \"第一段\"}}\n",
            "data:   ]\n",
            "data: }\n",
            "\n",
            // Event at EOF without trailing blank line (dispatched by flush())
            "data: {\n",
            "data:   \"choices\": [{\"delta\": {\"content\": \"第二段\"}, \"finish_reason\": \"stop\"}]\n",
            "data: }"
        );
        let mut events = parser.feed_bytes(stream.as_bytes()).unwrap();
        events.extend(parser.flush().unwrap());

        let resp = parser.finish();
        assert_eq!(resp.reasoning, "多行思考");
        assert_eq!(resp.text, "第一段第二段");
        assert_eq!(resp.finish_reason, Some(LlmFinishReason::Stop));
        assert!(events
            .iter()
            .any(|e| matches!(e, LlmStreamEvent::TextDelta(t) if t == "第一段")));
        assert!(events
            .iter()
            .any(|e| matches!(e, LlmStreamEvent::TextDelta(t) if t == "第二段")));
    }

    #[test]
    fn sse_returns_error_on_stream_error_payload_and_invalid_json() {
        let mut p1 = SseStreamParser::new();
        let err = p1
            .feed_bytes(b"data: {\"error\":{\"message\":\"rate limit exceeded\"}}\n\n")
            .unwrap_err();
        assert!(err.contains("rate limit exceeded"), "got: {err}");

        let mut p2 = SseStreamParser::new();
        let err2 = p2.feed_bytes(b"data: {not-json\n\n").unwrap_err();
        assert!(err2.contains("解析模型 SSE 数据失败"), "got: {err2}");

        // Raw JSON error line without `data:` prefix still surfaces immediately
        let mut p3 = SseStreamParser::new();
        let err3 = p3
            .feed_bytes(b"{\"error\":{\"message\":\"upstream gateway error\"}}\n")
            .unwrap_err();
        assert!(err3.contains("upstream gateway error"), "got: {err3}");
    }

    #[test]
    fn build_request_body_includes_reasoning_content_on_assistant_when_present() {
        let req = LlmRequest {
            model: "deepseek-reasoner".into(),
            messages: vec![
                LlmMessage::user("check"),
                LlmMessage::assistant(
                    None,
                    vec![LlmToolCall {
                        id: "call_1".into(),
                        name: "list_capabilities".into(),
                        arguments: "{}".into(),
                    }],
                )
                .with_reasoning(Some("先查看能力".into())),
                LlmMessage::assistant(Some("ok".into()), vec![]),
            ],
            tools: vec![],
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
        };
        let body = OpenAiCompatibleProvider::build_request_body(&req);
        assert_eq!(body["messages"][1]["reasoning_content"], json!("先查看能力"));
        assert!(body["messages"][2].get("reasoning_content").is_none());
    }

    #[test]
    fn non_streaming_json_fallback_parses_tool_calls() {
        let raw = r#"{
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "checking",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "list_capabilities", "arguments": "{}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 20, "completion_tokens": 10, "total_tokens": 30}
        }"#;
        let resp = parse_non_streaming_json(raw).unwrap();
        assert_eq!(resp.text, "checking");
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].name, "list_capabilities");
        assert_eq!(resp.finish_reason, Some(LlmFinishReason::ToolCalls));
    }

    #[test]
    fn completions_endpoint_normalizes_trailing_slash() {
        let cfg = OpenAiProviderConfig {
            base_url: "https://api.openai.com/v1/".into(),
            api_key: "sk-test".into(),
            timeout_secs: 60,
        };
        assert_eq!(
            cfg.completions_endpoint(),
            "https://api.openai.com/v1/chat/completions"
        );
        let cfg2 = OpenAiProviderConfig {
            base_url: "https://proxy.example.com/v1/chat/completions".into(),
            api_key: "sk-test".into(),
            timeout_secs: 60,
        };
        assert_eq!(
            cfg2.completions_endpoint(),
            "https://proxy.example.com/v1/chat/completions"
        );
    }

    async fn spawn_mock_sse_server(sse_body: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse_body}"
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        format!("http://{addr}/v1")
    }

    fn make_simple_request() -> LlmRequest {
        LlmRequest {
            model: "test-model".into(),
            messages: vec![LlmMessage::user("hi")],
            tools: vec![],
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
        }
    }

    #[tokio::test]
    async fn stream_chat_rejects_premature_disconnect_without_finish_reason() {
        let base_url = spawn_mock_sse_server(
            "data: {\"choices\":[{\"delta\":{\"content\":\"半截输出\"}}]}\n\n",
        )
        .await;
        let provider = OpenAiCompatibleProvider::new(OpenAiProviderConfig {
            base_url,
            api_key: String::new(),
            timeout_secs: 15,
        })
        .unwrap();
        let (tx, mut rx) = mpsc::channel(16);
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let err = provider
            .stream_chat(make_simple_request(), tx, cancel_rx)
            .await
            .unwrap_err();
        assert!(err.contains("提前断开"), "got: {err}");

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert!(
            !events.iter().any(|e| matches!(e, LlmStreamEvent::Done { .. })),
            "premature disconnect must not emit Done event: {events:?}"
        );
    }

    #[tokio::test]
    async fn stream_chat_reports_length_truncation_finish_reason() {
        let base_url = spawn_mock_sse_server(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"被截断的内容\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
            "data: [DONE]\n\n"
        ))
        .await;
        let provider = OpenAiCompatibleProvider::new(OpenAiProviderConfig {
            base_url,
            api_key: String::new(),
            timeout_secs: 15,
        })
        .unwrap();
        let (tx, _rx) = mpsc::channel(16);
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let resp = provider
            .stream_chat(make_simple_request(), tx, cancel_rx)
            .await
            .unwrap();
        assert_eq!(resp.text, "被截断的内容");
        assert_eq!(resp.finish_reason, Some(LlmFinishReason::Length));
    }

    #[tokio::test]
    async fn stream_chat_accepts_explicit_normal_completion_with_done_or_eof() {
        // Case A: explicit finish_reason=stop + [DONE]
        let base_url_a = spawn_mock_sse_server(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"正常结束A\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        ))
        .await;
        let provider_a = OpenAiCompatibleProvider::new(OpenAiProviderConfig {
            base_url: base_url_a,
            api_key: String::new(),
            timeout_secs: 15,
        })
        .unwrap();
        let (tx_a, mut rx_a) = mpsc::channel(16);
        let (_cancel_tx_a, cancel_rx_a) = watch::channel(false);
        let resp_a = provider_a
            .stream_chat(make_simple_request(), tx_a, cancel_rx_a)
            .await
            .unwrap();
        assert_eq!(resp_a.text, "正常结束A");
        assert_eq!(resp_a.finish_reason, Some(LlmFinishReason::Stop));
        let mut saw_done_a = false;
        while let Ok(ev) = rx_a.try_recv() {
            if matches!(ev, LlmStreamEvent::Done { finish_reason: Some(LlmFinishReason::Stop) }) {
                saw_done_a = true;
            }
        }
        assert!(saw_done_a);

        // Case B: explicit finish_reason=stop followed by clean EOF without [DONE]
        let base_url_b = spawn_mock_sse_server(
            "data: {\"choices\":[{\"delta\":{\"content\":\"正常结束B\"},\"finish_reason\":\"stop\"}]}\n\n",
        )
        .await;
        let provider_b = OpenAiCompatibleProvider::new(OpenAiProviderConfig {
            base_url: base_url_b,
            api_key: String::new(),
            timeout_secs: 15,
        })
        .unwrap();
        let (tx_b, mut rx_b) = mpsc::channel(16);
        let (_cancel_tx_b, cancel_rx_b) = watch::channel(false);
        let resp_b = provider_b
            .stream_chat(make_simple_request(), tx_b, cancel_rx_b)
            .await
            .unwrap();
        assert_eq!(resp_b.text, "正常结束B");
        assert_eq!(resp_b.finish_reason, Some(LlmFinishReason::Stop));
        let mut saw_done_b = false;
        while let Ok(ev) = rx_b.try_recv() {
            if matches!(ev, LlmStreamEvent::Done { finish_reason: Some(LlmFinishReason::Stop) }) {
                saw_done_b = true;
            }
        }
        assert!(saw_done_b);
    }

    #[test]
    fn models_endpoint_normalizes_various_base_urls() {
        let mk = |url: &str| {
            OpenAiProviderConfig {
                base_url: url.into(),
                api_key: String::new(),
                timeout_secs: 15,
            }
            .models_endpoint()
        };
        assert_eq!(mk("https://api.openai.com/v1"), "https://api.openai.com/v1/models");
        assert_eq!(mk("https://api.openai.com/v1/"), "https://api.openai.com/v1/models");
        assert_eq!(
            mk("https://proxy.example.com/v1/chat/completions"),
            "https://proxy.example.com/v1/models"
        );
        assert_eq!(
            mk("https://proxy.example.com/v1/chat/completions/"),
            "https://proxy.example.com/v1/models"
        );
        assert_eq!(
            mk("https://proxy.example.com/v1/models/"),
            "https://proxy.example.com/v1/models"
        );
        assert_eq!(mk("https://api.deepseek.com"), "https://api.deepseek.com/models");
    }

    #[test]
    fn parse_models_list_json_handles_variants_dedup_and_sort() {
        let standard = r#"{
            "object": "list",
            "data": [
                { "id": "gpt-4o" },
                { "id": "deepseek-chat" },
                { "id": "gpt-4o" },
                { "id": "  Claude-Sonnet-4  " },
                { "id": "" }
            ]
        }"#;
        assert_eq!(
            parse_models_list_json(standard).unwrap(),
            vec!["Claude-Sonnet-4", "deepseek-chat", "gpt-4o"]
        );

        let models_key = r#"{ "models": [{ "name": "llama3.2" }, { "model": "qwen2.5" }] }"#;
        assert_eq!(
            parse_models_list_json(models_key).unwrap(),
            vec!["llama3.2", "qwen2.5"]
        );

        let raw_arr = r#"["z-model", "a-model"]"#;
        assert_eq!(
            parse_models_list_json(raw_arr).unwrap(),
            vec!["a-model", "z-model"]
        );

        let err_obj = r#"{ "error": { "message": "invalid api key" } }"#;
        let err = parse_models_list_json(err_obj).unwrap_err();
        assert!(err.contains("invalid api key"), "got: {err}");

        let bad_html = "<html>not json</html>";
        let html_err = parse_models_list_json(bad_html).unwrap_err();
        assert!(html_err.contains("非 JSON"), "got: {html_err}");
    }

    async fn spawn_mock_models_server(
        status_line: &'static str,
        body: &'static str,
    ) -> (String, tokio::sync::oneshot::Receiver<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (req_tx, req_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let _ = req_tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://{addr}/v1"), req_rx)
    }

    #[tokio::test]
    async fn list_models_fetches_over_http_with_bearer_and_handles_errors() {
        let (base_url, req_rx) = spawn_mock_models_server(
            "200 OK",
            r#"{"object":"list","data":[{"id":"gpt-4o"},{"id":"deepseek-chat"},{"id":"gpt-4o"}]}"#,
        )
        .await;
        let provider = OpenAiCompatibleProvider::new(OpenAiProviderConfig {
            base_url,
            api_key: "sk-test-models".into(),
            timeout_secs: 15,
        })
        .unwrap();
        let models = provider.list_models().await.unwrap();
        assert_eq!(models, vec!["deepseek-chat", "gpt-4o"]);
        let raw_req = req_rx.await.unwrap();
        assert!(raw_req.starts_with("GET /v1/models "), "req: {raw_req}");
        assert!(
            raw_req
                .to_ascii_lowercase()
                .contains("authorization: bearer sk-test-models"),
            "req missing bearer header: {raw_req}"
        );

        let (err_url, err_req_rx) = spawn_mock_models_server(
            "401 Unauthorized",
            r#"{"error":{"message":"Incorrect API key provided"}}"#,
        )
        .await;
        let err_provider = OpenAiCompatibleProvider::new(OpenAiProviderConfig {
            base_url: err_url,
            api_key: "sk-secret-do-not-leak".into(),
            timeout_secs: 15,
        })
        .unwrap();
        let err = err_provider.list_models().await.unwrap_err();
        assert!(err.contains("HTTP 401"), "got: {err}");
        assert!(err.contains("Incorrect API key provided"), "got: {err}");
        assert!(!err.contains("sk-secret-do-not-leak"), "err leaked key: {err}");
        let _ = err_req_rx.await;
    }

    #[test]
    fn normalize_and_build_request_body_reasoning_effort() {
        assert_eq!(normalize_openai_reasoning_effort(""), None);
        assert_eq!(normalize_openai_reasoning_effort("   "), None);
        assert_eq!(normalize_openai_reasoning_effort("关"), Some("none".into()));
        assert_eq!(normalize_openai_reasoning_effort("off"), Some("none".into()));
        assert_eq!(normalize_openai_reasoning_effort("NONE"), Some("none".into()));
        assert_eq!(normalize_openai_reasoning_effort("minimal"), Some("minimal".into()));
        assert_eq!(normalize_openai_reasoning_effort("低"), Some("low".into()));
        assert_eq!(normalize_openai_reasoning_effort("中"), Some("medium".into()));
        assert_eq!(normalize_openai_reasoning_effort("高"), Some("high".into()));
        assert_eq!(normalize_openai_reasoning_effort("xhigh"), Some("xhigh".into()));
        assert_eq!(normalize_openai_reasoning_effort("max"), Some("xhigh".into()));
        assert_eq!(normalize_openai_reasoning_effort("ultra"), Some("xhigh".into()));
        assert_eq!(
            normalize_openai_reasoning_effort(" custom-tier "),
            Some("custom-tier".into())
        );

        let mut req = make_simple_request();
        let body_default = OpenAiCompatibleProvider::build_request_body(&req);
        assert!(body_default.get("reasoning_effort").is_none());

        req.reasoning_effort = Some("   ".into());
        let body_blank = OpenAiCompatibleProvider::build_request_body(&req);
        assert!(body_blank.get("reasoning_effort").is_none());

        req.reasoning_effort = Some("高".into());
        let body_high = OpenAiCompatibleProvider::build_request_body(&req);
        assert_eq!(body_high["reasoning_effort"], json!("high"));

        req.reasoning_effort = Some("off".into());
        let body_none = OpenAiCompatibleProvider::build_request_body(&req);
        assert_eq!(body_none["reasoning_effort"], json!("none"));
    }

    async fn spawn_capturing_completions_server(
        status_line: &'static str,
        content_type: &'static str,
        resp_body: &'static str,
    ) -> (String, tokio::sync::oneshot::Receiver<Value>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (body_tx, body_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let head = String::from_utf8_lossy(&raw[..pos]);
                            for line in head.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(hend) = header_end {
                        if raw.len().saturating_sub(hend) >= content_len {
                            break;
                        }
                    }
                }
                if let Some(hend) = header_end {
                    let slice = &raw[hend..raw.len().min(hend + content_len)];
                    if let Ok(parsed) = serde_json::from_slice::<Value>(slice) {
                        let _ = body_tx.send(parsed);
                    }
                }
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://{addr}/v1"), body_rx)
    }

    #[tokio::test]
    async fn stream_chat_sends_reasoning_effort_over_http_and_passes_through_400() {
        let sse_ok = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let (base_url, body_rx) =
            spawn_capturing_completions_server("200 OK", "text/event-stream", sse_ok).await;
        let provider = OpenAiCompatibleProvider::new(OpenAiProviderConfig {
            base_url,
            api_key: "sk-test".into(),
            timeout_secs: 15,
        })
        .unwrap();
        let mut req = make_simple_request();
        req.reasoning_effort = Some("high".into());
        let (tx, _rx) = mpsc::channel(16);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let resp = provider.stream_chat(req, tx, cancel_rx).await.unwrap();
        assert_eq!(resp.text, "ok");
        let sent_body = body_rx.await.unwrap();
        assert_eq!(sent_body["reasoning_effort"], json!("high"));

        // When upstream rejects `reasoning_effort` with HTTP 400, surface error directly without retry.
        let err_json = r#"{"error":{"message":"Unsupported parameter: 'reasoning_effort'"}}"#;
        let (err_url, err_body_rx) =
            spawn_capturing_completions_server("400 Bad Request", "application/json", err_json)
                .await;
        let err_provider = OpenAiCompatibleProvider::new(OpenAiProviderConfig {
            base_url: err_url,
            api_key: "sk-test".into(),
            timeout_secs: 15,
        })
        .unwrap();
        let mut req_err = make_simple_request();
        req_err.reasoning_effort = Some("high".into());
        let (tx2, _rx2) = mpsc::channel(16);
        let (_cancel_tx2, cancel_rx2) = watch::channel(false);
        let err = err_provider
            .stream_chat(req_err, tx2, cancel_rx2)
            .await
            .unwrap_err();
        assert!(err.contains("HTTP 400"), "got: {err}");
        assert!(err.contains("reasoning_effort"), "got: {err}");
        assert_eq!(err_body_rx.await.unwrap()["reasoning_effort"], json!("high"));
    }

    #[tokio::test]
    async fn list_direct_api_models_omits_auth_when_key_empty_and_rejects_embedded_credentials() {
        let (base_url, req_rx) = spawn_mock_models_server(
            "200 OK",
            r#"{"object":"list","data":[{"id":"qwen2.5:7b"}]}"#,
        )
        .await;
        let cfg = crate::store::SupervisorLocalConfig {
            api_base_url: base_url,
            api_key: String::new(),
            ..Default::default()
        };
        let res = list_direct_api_models(&cfg).await.unwrap();
        assert_eq!(res.models, vec!["qwen2.5:7b"]);
        let raw_req = req_rx.await.unwrap();
        assert!(
            !raw_req.to_ascii_lowercase().contains("authorization:"),
            "unauthenticated local endpoint must not receive Authorization header: {raw_req}"
        );

        let err_creds = OpenAiCompatibleProvider::new(OpenAiProviderConfig {
            base_url: "https://user:secret@example.com/v1".into(),
            api_key: String::new(),
            timeout_secs: 15,
        })
        .unwrap_err();
        assert!(err_creds.contains("用户名或密码"), "got: {err_creds}");
    }
}
