//! Embedded Machine Supervisor driver (`driver_kind = "builtin_api"` / `DirectApiDriver`).
//!
//! Connects directly in-memory to:
//! - `LlmProvider` (default: `OpenAiCompatibleProvider`)
//! - `LocalToolExecutor` (using the exact supervisor tool schemas from `mcp_bridge`)
//! - `ContextStore` + `CompactionPolicy` (append-only, prompt-cache-friendly SQLite context)

use crate::context_store::{sha256_hex, CompactionPolicy, ContextStore, NoopCompactionPolicy};
use crate::llm_provider::{
    normalize_openai_reasoning_effort, LlmFinishReason, LlmMessage, LlmProvider, LlmRequest,
    LlmResponse, LlmStreamEvent, LlmToolCall, LlmToolDefinition, OpenAiCompatibleProvider,
    OpenAiProviderConfig,
};
use crate::mcp_bridge::{
    canonical_name, supervisor_tool_definitions, supervisor_tool_path, BlockedToolTracker,
    SUPERVISOR_TOOL_NAMES,
};
use crate::store::SupervisorLocalConfig;
use crate::supervisor_engine::{DriverTurnInput, DriverTurnOutput, SupervisorDriver};
use crate::tools::LocalToolExecutor;
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::{mpsc, watch};

/// Builds the static, prompt-cache-friendly system prompt for `DirectApiDriver`.
/// Only static rules and `profile_md` belong here — volatile per-turn context goes into user messages.
pub fn build_static_system_prompt(cfg: &SupervisorLocalConfig) -> String {
    let mut s = String::new();
    s.push_str(
        "你是本机「机器主管 (Machine Supervisor)」，运行在用户的宿主机上。你可以直接回答简单的闲聊与问答，并通过内置主管工具协调本地子代理完成复杂的代码与运维任务。\n",
    );
    s.push_str("【严格规则】\n");
    s.push_str(
        "1. 你只能调用提供的主管工具（`list_capabilities`、`list_identities`、`find_projects`、`dispatch_subagent`、`followup_subagent`、`get_subagent`、`read_subagent_output`、`read_subagent_diff`、`cancel_subagent`、`post_message`、`request_approval`、`schedule_wakeup`、`delegate_supervisor`）。\n",
    );
    s.push_str(
        "2. 简单问答可直接回复用户，无需派发子代理。涉及读写代码、运行命令或调研仓库等非平凡任务时，先调用 `list_identities` 查询可用子代理身份与模型档位，必要时调用 `find_projects` 确认项目路径，再用 `dispatch_subagent` 派发。\n",
    );
    s.push_str(
        "3. 选路规则：用户点名了某档位时优先传 `profile_name`/`profile_id`；若某档位的 `preference` 偏好描述匹配当前任务类型，按偏好传入对应 `profile_name`；无偏好或不确定时不传，由宿主自动主备回退；用户明确禁止切备时传 `no_fallback: true`。传入身份时不要传裸 `agent_id`/`model`/`thinking_level`。子代理异步运行：派发后立即简短告知用户正在执行，切勿忙等轮询。\n",
    );
    s.push_str(
        "4. 用 `post_message` 回复用户（若引用子代理请传入 `subagent_run_ids`）；也可以直接输出最终回复文本。\n",
    );

    if !cfg.profile_md.trim().is_empty() {
        s.push_str("\n## 主管说明 (HOST.md)\n");
        s.push_str(cfg.profile_md.trim());
        s.push('\n');
    }
    s
}

/// Converts `mcp_bridge::supervisor_tool_definitions()` into provider-agnostic `LlmToolDefinition`s
/// alongside a deterministic SHA-256 hash for prompt-cache prefix stability.
pub fn build_supervisor_tool_defs() -> (Vec<LlmToolDefinition>, String) {
    let raw_defs = supervisor_tool_definitions();
    let defs: Vec<LlmToolDefinition> = raw_defs
        .into_iter()
        .filter_map(|v| {
            let name = v.get("name")?.as_str()?.to_string();
            let description = v
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let parameters = v
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            Some(LlmToolDefinition {
                name,
                description,
                parameters,
            })
        })
        .collect();
    let serialized = serde_json::to_string(&defs).unwrap_or_default();
    let hash = sha256_hex(&serialized);
    (defs, hash)
}

/// Validates that the model response ended in an explicit successful terminal state before
/// persisting it as a final reply or executing tool calls.
fn validate_llm_finish_reason(resp: &LlmResponse) -> Result<(), String> {
    match &resp.finish_reason {
        Some(LlmFinishReason::Stop) => Ok(()),
        Some(LlmFinishReason::ToolCalls) if !resp.tool_calls.is_empty() => Ok(()),
        Some(LlmFinishReason::ToolCalls) => {
            Err("模型返回 finish_reason=tool_calls 但未包含有效工具调用".into())
        }
        Some(LlmFinishReason::Length) => {
            Err("模型输出因达到长度上限被截断 (finish_reason=length)，未生成完整回复".into())
        }
        Some(LlmFinishReason::ContentFilter) => {
            Err("模型输出被内容安全策略拦截 (finish_reason=content_filter)，未生成完整回复".into())
        }
        Some(LlmFinishReason::Other(reason)) => Err(format!(
            "模型返回非正常结束状态 (finish_reason={reason})，未生成完整回复"
        )),
        None => Err("模型响应未返回明确的结束状态 (finish_reason 缺失)，可能已提前断开".into()),
    }
}

/// Completes an interrupted tool-call batch by appending synthetic terminal tool results for all
/// remaining unexecuted calls and atomically committing the entire batch (`assistant` + all `tool`
/// results) to `ContextStore`.
fn finalize_aborted_tool_batch(
    context_store: &ContextStore,
    conversation_id: &str,
    epoch: i64,
    turn_index: i64,
    mut batch_msgs: Vec<LlmMessage>,
    remaining_tool_calls: &[LlmToolCall],
    remaining_result_json: &str,
) -> Result<(), String> {
    for rem_tc in remaining_tool_calls {
        let rem_canonical = canonical_name(&rem_tc.name);
        batch_msgs.push(LlmMessage::tool(
            &rem_tc.id,
            Some(rem_canonical.to_string()),
            remaining_result_json.to_string(),
        ));
    }
    context_store
        .append_messages(conversation_id, epoch, turn_index, batch_msgs)
        .map(|_| ())
}

fn is_reasoning_effort_downgraded(requested: &str, actual: &str) -> bool {
    let req_key = requested.trim().to_ascii_lowercase();
    let canonical_req = match req_key.as_str() {
        "关" | "off" | "none" => "none",
        "低" | "low" => "low",
        "中" | "medium" => "medium",
        "高" | "high" => "high",
        other => other,
    };
    !canonical_req.is_empty() && !actual.is_empty() && !canonical_req.eq_ignore_ascii_case(actual)
}

/// Embedded ReAct driver for `driver_kind = "builtin_api"`.
pub struct DirectApiDriver {
    tools: Arc<LocalToolExecutor>,
    context_store: Arc<ContextStore>,
    compaction_policy: Arc<dyn CompactionPolicy>,
    provider_override: Option<Arc<dyn LlmProvider>>,
}

impl DirectApiDriver {
    pub fn new(tools: Arc<LocalToolExecutor>, context_store: Arc<ContextStore>) -> Self {
        Self {
            tools,
            context_store,
            compaction_policy: Arc::new(NoopCompactionPolicy),
            provider_override: None,
        }
    }

    pub fn with_compaction_policy(mut self, policy: Arc<dyn CompactionPolicy>) -> Self {
        self.compaction_policy = policy;
        self
    }

    pub fn with_provider(mut self, provider: Arc<dyn LlmProvider>) -> Self {
        self.provider_override = Some(provider);
        self
    }

    pub fn context_store(&self) -> &Arc<ContextStore> {
        &self.context_store
    }
}

impl SupervisorDriver for DirectApiDriver {
    fn execute_turn(
        &self,
        input: DriverTurnInput,
        event_sink: mpsc::Sender<Value>,
        cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'static, Result<DriverTurnOutput, String>> {
        let tools = self.tools.clone();
        let context_store = self.context_store.clone();
        let compaction_policy = self.compaction_policy.clone();
        let provider_override = self.provider_override.clone();

        Box::pin(async move {
            if !input.attachments.is_empty() {
                let names: Vec<String> = input
                    .attachments
                    .iter()
                    .map(|a| {
                        let fname = a.file_name.trim();
                        let mime = a.mime.trim();
                        match (fname.is_empty(), mime.is_empty()) {
                            (false, false) => format!("{fname} ({mime})"),
                            (false, true) => fname.to_string(),
                            (true, false) => mime.to_string(),
                            (true, true) => "未命名附件".to_string(),
                        }
                    })
                    .collect();
                return Err(format!(
                    "当前直连 API 主管驱动（builtin_api）暂不支持多模态附件输入，已拒绝静默忽略附件：{}。请切换至支持多模态的 ACP CLI 主管驱动，或以纯文本描述后重试。",
                    names.join("、")
                ));
            }

            let resolved = input.config.resolve_builtin_api();
            let model = if !resolved.model.is_empty() {
                resolved.model.clone()
            } else if provider_override.is_some() {
                "mock-model".to_string()
            } else {
                return Err(
                    "未配置直连 API 模型名（请在「主管设置」中填写模型，或设置环境变量 OPENAI_MODEL）"
                        .into(),
                );
            };

            let provider: Arc<dyn LlmProvider> = match provider_override {
                Some(p) => p,
                None => Arc::new(OpenAiCompatibleProvider::new(OpenAiProviderConfig {
                    base_url: resolved.base_url.clone(),
                    api_key: resolved.api_key.clone(),
                    timeout_secs: resolved.timeout_secs,
                })?),
            };

            let (tool_defs, tools_hash) = build_supervisor_tool_defs();
            let static_system = build_static_system_prompt(&input.config);
            let epoch = context_store.ensure_epoch(
                &input.conversation_id,
                &static_system,
                &tools_hash,
            )?;
            let turn_index = context_store.next_turn_index(&input.conversation_id, epoch.epoch)?;
            let resumed = !epoch.is_new && turn_index > 1;

            let thinking_requested = input.config.thinking_level.trim().to_string();
            let reasoning_effort = normalize_openai_reasoning_effort(&thinking_requested);
            let thinking_actual = reasoning_effort.clone().unwrap_or_default();

            if !thinking_requested.is_empty() || !thinking_actual.is_empty() {
                let downgraded =
                    is_reasoning_effort_downgraded(&thinking_requested, &thinking_actual);
                let _ = event_sink
                    .send(json!({
                        "type": "session_update",
                        "session_id": input.brain_run_id,
                        "kind": "thinking_applied",
                        "requested": thinking_requested,
                        "actual": thinking_actual,
                        "downgraded": downgraded,
                    }))
                    .await;
            }

            let _ = event_sink
                .send(json!({
                    "type": "session_update",
                    "session_id": input.brain_run_id,
                    "kind": if resumed { "warm_resume" } else { "direct_api_start" },
                    "model": model,
                }))
                .await;

            // Append incoming user turn (only volatile per-turn context goes here, keeping prefix immutable).
            let user_content = if epoch.is_new {
                match input
                    .initial_context
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(init_ctx) => format!("{init_ctx}\n\n{}", input.warm_prompt),
                    None => input.warm_prompt.clone(),
                }
            } else {
                input.warm_prompt.clone()
            };
            context_store.append_message(
                &input.conversation_id,
                epoch.epoch,
                turn_index,
                LlmMessage::user(user_content),
            )?;

            let max_steps = resolved.max_steps.clamp(1, 64);
            let turn_timeout = input.turn_timeout;
            let brain_run_id = input.brain_run_id.clone();
            let conversation_id = input.conversation_id.clone();
            let tool_ctx = input.tool_ctx.clone();

            let loop_fut = async move {
                let mut blocked_guard =
                    BlockedToolTracker::new(input.config.max_blocked_tool_calls);
                for step in 0..max_steps {
                    if *cancel.borrow() {
                        return Ok(DriverTurnOutput {
                            final_text: String::new(),
                            resumed,
                            model: model.clone(),
                            thinking_requested: thinking_requested.clone(),
                            thinking_actual: thinking_actual.clone(),
                            blocked_tools: blocked_guard.into_blocked_tools(),
                            cancelled: true,
                        });
                    }

                    let messages = context_store.load_messages(&conversation_id, epoch.epoch)?;
                    let llm_req = LlmRequest {
                        model: model.clone(),
                        messages,
                        tools: tool_defs.clone(),
                        temperature: None,
                        max_tokens: None,
                        reasoning_effort: reasoning_effort.clone(),
                    };

                    let (llm_tx, mut llm_rx) = mpsc::channel::<LlmStreamEvent>(128);
                    let sink_for_stream = event_sink.clone();
                    let run_id_for_stream = brain_run_id.clone();
                    let forward_task = tokio::spawn(async move {
                        let mut announced_tool_indices: HashSet<usize> = HashSet::new();
                        while let Some(ev) = llm_rx.recv().await {
                            match ev {
                                LlmStreamEvent::TextDelta(text) => {
                                    let _ = sink_for_stream
                                        .send(json!({
                                            "type": "session_update",
                                            "session_id": run_id_for_stream,
                                            "kind": "text_delta",
                                            "text": text,
                                        }))
                                        .await;
                                }
                                LlmStreamEvent::ReasoningDelta(text) => {
                                    let _ = sink_for_stream
                                        .send(json!({
                                            "type": "session_update",
                                            "session_id": run_id_for_stream,
                                            "kind": "thought_delta",
                                            "text": text,
                                        }))
                                        .await;
                                }
                                LlmStreamEvent::ToolCallDelta {
                                    index,
                                    name: Some(name),
                                    ..
                                } => {
                                    if announced_tool_indices.insert(index) {
                                        let _ = sink_for_stream
                                            .send(json!({
                                                "type": "session_update",
                                                "session_id": run_id_for_stream,
                                                "kind": "tool_call",
                                                "tool_name": name,
                                            }))
                                            .await;
                                    }
                                }
                                _ => {}
                            }
                        }
                    });

                    let stream_res = provider.stream_chat(llm_req, llm_tx, cancel.clone()).await;
                    let _ = forward_task.await;

                    if *cancel.borrow() {
                        return Ok(DriverTurnOutput {
                            final_text: String::new(),
                            resumed,
                            model: model.clone(),
                            thinking_requested: thinking_requested.clone(),
                            thinking_actual: thinking_actual.clone(),
                            blocked_tools: blocked_guard.into_blocked_tools(),
                            cancelled: true,
                        });
                    }

                    let llm_resp = stream_res?;
                    validate_llm_finish_reason(&llm_resp)?;
                    let assistant_content = if llm_resp.text.is_empty() {
                        None
                    } else {
                        Some(llm_resp.text.clone())
                    };
                    let assistant_reasoning = if llm_resp.reasoning.is_empty() {
                        None
                    } else {
                        Some(llm_resp.reasoning.clone())
                    };
                    let assistant_msg =
                        LlmMessage::assistant(assistant_content, llm_resp.tool_calls.clone())
                            .with_reasoning(assistant_reasoning);

                    if llm_resp.tool_calls.is_empty() {
                        context_store.append_message(
                            &conversation_id,
                            epoch.epoch,
                            turn_index,
                            assistant_msg,
                        )?;
                        if let Ok(snap) = context_store.snapshot(&conversation_id, epoch.epoch) {
                            let _action = compaction_policy.evaluate(&snap);
                        }
                        return Ok(DriverTurnOutput {
                            final_text: llm_resp.text,
                            resumed,
                            model: model.clone(),
                            thinking_requested: thinking_requested.clone(),
                            thinking_actual: thinking_actual.clone(),
                            blocked_tools: blocked_guard.into_blocked_tools(),
                            cancelled: false,
                        });
                    }

                    // Defer persisting `assistant(tool_calls)` + `tool` results until the batch is
                    // complete (or finalized on cancel / policy_violation) so interruption can
                    // never leave orphaned `tool_calls` or drop already-executed tool results.
                    let mut batch_msgs = Vec::with_capacity(1 + llm_resp.tool_calls.len());
                    batch_msgs.push(assistant_msg);

                    // Execute each requested tool call in-memory via `LocalToolExecutor`.
                    for (tc_idx, tc) in llm_resp.tool_calls.iter().enumerate() {
                        if *cancel.borrow() {
                            if tc_idx > 0 {
                                finalize_aborted_tool_batch(
                                    &context_store,
                                    &conversation_id,
                                    epoch.epoch,
                                    turn_index,
                                    batch_msgs,
                                    &llm_resp.tool_calls[tc_idx..],
                                    &json!({
                                        "cancelled": true,
                                        "error": "本轮已取消，未执行此工具调用"
                                    })
                                    .to_string(),
                                )?;
                            }
                            return Ok(DriverTurnOutput {
                                final_text: String::new(),
                                resumed,
                                model: model.clone(),
                                thinking_requested: thinking_requested.clone(),
                                thinking_actual: thinking_actual.clone(),
                                blocked_tools: blocked_guard.into_blocked_tools(),
                                cancelled: true,
                            });
                        }

                        let canonical = canonical_name(&tc.name);
                        let raw_output = if !SUPERVISOR_TOOL_NAMES.contains(&canonical) {
                            let rec = blocked_guard.record_blocked(tc.name.clone());
                            let _ = event_sink
                                .send(json!({
                                    "type": "session_update",
                                    "session_id": brain_run_id,
                                    "kind": "tool_blocked",
                                    "tool_name": tc.name,
                                    "count": rec.count,
                                    "max": rec.max,
                                    "native": false,
                                }))
                                .await;
                            if rec.reached_limit {
                                let reason = format!(
                                    "连续 {} 次调用未授权工具被拦截（最近：{}），已中止本轮",
                                    rec.count, tc.name
                                );
                                let _ = event_sink
                                    .send(json!({
                                        "type": "session_update",
                                        "session_id": brain_run_id,
                                        "kind": "policy_violation",
                                        "policy_violation": true,
                                        "error": reason,
                                    }))
                                    .await;
                                batch_msgs.push(LlmMessage::tool(
                                    &tc.id,
                                    Some(canonical.to_string()),
                                    json!({
                                        "blocked": true,
                                        "policy_violation": true,
                                        "error": format!(
                                            "工具 `{}` 不在主管允许白名单中；{}",
                                            tc.name, reason
                                        )
                                    })
                                    .to_string(),
                                ));
                                finalize_aborted_tool_batch(
                                    &context_store,
                                    &conversation_id,
                                    epoch.epoch,
                                    turn_index,
                                    batch_msgs,
                                    &llm_resp.tool_calls[tc_idx + 1..],
                                    &json!({
                                        "aborted": true,
                                        "policy_violation": true,
                                        "error": format!(
                                            "本轮因触发工具拦截阈值已中止，未执行此工具调用（{}）",
                                            reason
                                        )
                                    })
                                    .to_string(),
                                )?;
                                return Err(format!("policy_violation: {reason}"));
                            }
                            json!({
                                "error": format!("工具 `{}` 不在主管允许白名单中", tc.name)
                            })
                            .to_string()
                        } else {
                            blocked_guard.record_allowed();
                            let parsed_args: Result<Value, String> = if tc.arguments.trim().is_empty() {
                                Ok(json!({}))
                            } else {
                                serde_json::from_str::<Value>(&tc.arguments)
                                    .map_err(|e| format!("工具参数 JSON 解析失败：{e}"))
                            };
                            match parsed_args {
                                Err(parse_err) => json!({ "error": parse_err }).to_string(),
                                Ok(args_val) => match supervisor_tool_path(canonical) {
                                    Err(route_err) => json!({ "error": route_err }).to_string(),
                                    Ok(path) => {
                                        let (status, resp_val) = tools
                                            .handle_http(&tool_ctx, "POST", &path, args_val)
                                            .await;
                                        if status >= 400 {
                                            json!({
                                                "status": status,
                                                "error": resp_val,
                                            })
                                            .to_string()
                                        } else {
                                            serde_json::to_string(&resp_val)
                                                .unwrap_or_else(|_| "{}".to_string())
                                        }
                                    }
                                },
                            }
                        };

                        batch_msgs.push(LlmMessage::tool(
                            &tc.id,
                            Some(canonical.to_string()),
                            raw_output,
                        ));
                    }

                    context_store.append_messages(
                        &conversation_id,
                        epoch.epoch,
                        turn_index,
                        batch_msgs,
                    )?;

                    // Continue to next ReAct step (guarded by `max_steps`).
                    let _ = step;
                }

                Err(format!(
                    "直连 API 驱动达到最大工具调用步数上限 ({max_steps})，已中止以避免死循环"
                ))
            };

            match tokio::time::timeout(turn_timeout, loop_fut).await {
                Ok(res) => res,
                Err(_) => Err(format!(
                    "直连 API 驱动执行超时（{} 秒）",
                    turn_timeout.as_secs()
                )),
            }
        })
    }

    fn invalidate_session(&self, conversation_id: &str) -> BoxFuture<'static, ()> {
        let context_store = self.context_store.clone();
        let conv = conversation_id.to_string();
        Box::pin(async move {
            let _ = context_store.invalidate_conversation(&conv);
        })
    }

    fn shutdown(&self) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm_provider::{LlmFinishReason, LlmResponse, LlmToolCall};
    use crate::store::HostStore;
    use crate::supervisor_engine::{SupervisorEngine, WakeupRequest};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use tempfile::tempdir;

    struct MockLlmProvider {
        responses: Arc<Mutex<VecDeque<Result<LlmResponse, String>>>>,
        captured_requests: Arc<Mutex<Vec<LlmRequest>>>,
    }

    impl MockLlmProvider {
        fn new(responses: Vec<Result<LlmResponse, String>>) -> Self {
            Self {
                responses: Arc::new(Mutex::new(VecDeque::from(responses))),
                captured_requests: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn requests(&self) -> Vec<LlmRequest> {
            self.captured_requests.lock().unwrap().clone()
        }
    }

    impl LlmProvider for MockLlmProvider {
        fn stream_chat(
            &self,
            req: LlmRequest,
            event_sink: mpsc::Sender<LlmStreamEvent>,
            cancel: watch::Receiver<bool>,
        ) -> BoxFuture<'static, Result<LlmResponse, String>> {
            let responses = self.responses.clone();
            let captured = self.captured_requests.clone();
            Box::pin(async move {
                captured.lock().unwrap().push(req);
                if *cancel.borrow() {
                    return Err("cancelled".into());
                }
                let next = responses
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| Err("no mock response left".into()));
                match next {
                    Ok(resp) => {
                        if !resp.text.is_empty() {
                            let _ = event_sink
                                .send(LlmStreamEvent::TextDelta(resp.text.clone()))
                                .await;
                        }
                        for (idx, tc) in resp.tool_calls.iter().enumerate() {
                            let _ = event_sink
                                .send(LlmStreamEvent::ToolCallDelta {
                                    index: idx,
                                    id: Some(tc.id.clone()),
                                    name: Some(tc.name.clone()),
                                    arguments_delta: Some(tc.arguments.clone()),
                                })
                                .await;
                        }
                        let _ = event_sink
                            .send(LlmStreamEvent::Done {
                                finish_reason: resp.finish_reason.clone(),
                            })
                            .await;
                        Ok(resp)
                    }
                    Err(e) => Err(e),
                }
            })
        }
    }

    fn make_wakeup(conv_id: &str, content: &str) -> WakeupRequest {
        WakeupRequest {
            conversation_id: conv_id.into(),
            conv_type: "dm".into(),
            trigger_kind: "chat_message".into(),
            source_client_msg_id: format!("cm-{}", uuid::Uuid::new_v4()),
            source_server_msg_id: Some("srv-1".into()),
            requester_user_id: "u1".into(),
            requester_name: "Alice".into(),
            requester_host_role: Some("owner".into()),
            content: content.into(),
            reply_to_id: None,
            reply_to_preview: None,
            attachments: vec![],
            extra_subagent_refs: vec![],
            ai_context: None,
        }
    }

    #[tokio::test]
    async fn direct_api_driver_tool_loop_and_auto_fallback_via_engine() {
        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let mut cfg = SupervisorLocalConfig::default();
        cfg.driver_kind = "builtin_api".into();
        cfg.model = "gpt-4o-mini".into();
        cfg.api_base_url = "https://api.example.com/v1".into();
        cfg.api_key = "sk-local-secret".into();
        store.set_config(&cfg).unwrap();

        let engine = SupervisorEngine::new(store.clone());

        // Turn 1: model calls `list_capabilities` then returns plain text WITHOUT calling `post_message`
        // -> SupervisorEngine's post_message auto-fallback must enqueue the reply!
        let mock = Arc::new(MockLlmProvider::new(vec![
            Ok(LlmResponse {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: vec![LlmToolCall {
                    id: "call_1".into(),
                    name: "list_capabilities".into(),
                    arguments: "{}".into(),
                }],
                finish_reason: Some(LlmFinishReason::ToolCalls),
                usage: None,
            }),
            Ok(LlmResponse {
                text: "当前主机能力已检查完毕，可以直接为你服务。".into(),
                reasoning: String::new(),
                tool_calls: vec![],
                finish_reason: Some(LlmFinishReason::Stop),
                usage: None,
            }),
        ]));

        let ctx_store = Arc::new(ContextStore::new(store.clone()));
        let direct = Arc::new(
            DirectApiDriver::new(engine.tools(), ctx_store).with_provider(mock.clone()),
        );
        engine.set_direct_driver(direct);

        let run = engine
            .run_wakeup(make_wakeup("conv-api-1", "你好，检查一下主机能力"))
            .await
            .unwrap();
        assert_eq!(run.status, "completed");
        assert_eq!(
            run.final_text.as_deref(),
            Some("当前主机能力已检查完毕，可以直接为你服务。")
        );
        assert_eq!(mock.requests().len(), 2);

        // Verify post_message auto-fallback enqueued the reply
        let replies = store.list_pending_replies(Some("conv-api-1"), None).unwrap();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].content, "当前主机能力已检查完毕，可以直接为你服务。");

        // Verify second request preserved the exact system prompt + user message prefix from request 1
        let reqs = mock.requests();
        assert_eq!(&reqs[1].messages[..2], &reqs[0].messages[..2]);
        assert_eq!(reqs[1].messages.len(), 4); // system, user, assistant(tool_call), tool(result)
    }

    #[tokio::test]
    async fn direct_api_driver_explicit_post_message_skips_auto_fallback() {
        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let mut cfg = SupervisorLocalConfig::default();
        cfg.driver_kind = "builtin_api".into();
        cfg.model = "gpt-4o-mini".into();
        store.set_config(&cfg).unwrap();

        let engine = SupervisorEngine::new(store.clone());
        let mock = Arc::new(MockLlmProvider::new(vec![
            Ok(LlmResponse {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: vec![LlmToolCall {
                    id: "call_post".into(),
                    name: "post_message".into(),
                    arguments: r#"{"content":"显式发送的回复"}"#.into(),
                }],
                finish_reason: Some(LlmFinishReason::ToolCalls),
                usage: None,
            }),
            Ok(LlmResponse {
                text: "done".into(),
                reasoning: String::new(),
                tool_calls: vec![],
                finish_reason: Some(LlmFinishReason::Stop),
                usage: None,
            }),
        ]));

        let direct = Arc::new(
            DirectApiDriver::new(engine.tools(), Arc::new(ContextStore::new(store.clone())))
                .with_provider(mock),
        );
        engine.set_direct_driver(direct);

        let run = engine
            .run_wakeup(make_wakeup("conv-api-2", "请回复我"))
            .await
            .unwrap();
        assert_eq!(run.status, "completed");

        let replies = store.list_pending_replies(Some("conv-api-2"), None).unwrap();
        assert_eq!(
            replies.len(),
            1,
            "explicit post_message should not trigger duplicate auto-fallback"
        );
        assert_eq!(replies[0].content, "显式发送的回复");
    }

    #[tokio::test]
    async fn direct_api_driver_enforces_max_steps_guard() {
        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let mut cfg = SupervisorLocalConfig::default();
        cfg.driver_kind = "builtin_api".into();
        cfg.model = "gpt-4o-mini".into();
        cfg.api_max_steps = Some(2);
        store.set_config(&cfg).unwrap();

        let engine = SupervisorEngine::new(store.clone());
        let tool_loop_resp = || {
            Ok(LlmResponse {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: vec![LlmToolCall {
                    id: format!("call_{}", uuid::Uuid::new_v4()),
                    name: "list_capabilities".into(),
                    arguments: "{}".into(),
                }],
                finish_reason: Some(LlmFinishReason::ToolCalls),
                usage: None,
            })
        };
        let mock = Arc::new(MockLlmProvider::new(vec![
            tool_loop_resp(),
            tool_loop_resp(),
            tool_loop_resp(),
        ]));
        let direct = Arc::new(
            DirectApiDriver::new(engine.tools(), Arc::new(ContextStore::new(store.clone())))
                .with_provider(mock.clone()),
        );
        engine.set_direct_driver(direct);

        let err = engine
            .run_wakeup(make_wakeup("conv-api-loop", "死循环测试"))
            .await
            .unwrap_err();
        assert!(err.contains("最大工具调用步数上限 (2)"), "got: {err}");
        assert_eq!(mock.requests().len(), 2);
    }

    #[tokio::test]
    async fn direct_api_driver_emits_streaming_activity_and_respects_cancellation() {
        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let mut cfg = SupervisorLocalConfig::default();
        cfg.driver_kind = "builtin_api".into();
        cfg.model = "gpt-4o".into();
        store.set_config(&cfg).unwrap();

        let engine = SupervisorEngine::new(store.clone());
        let activities: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let act_clone = activities.clone();
        engine.set_bridge(crate::supervisor_engine::EngineBridge {
            on_remote_activity: Some(Arc::new(move |ev| {
                act_clone.lock().unwrap().push(ev);
            })),
            ..Default::default()
        });

        let mock = Arc::new(MockLlmProvider::new(vec![
            Ok(LlmResponse {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: vec![LlmToolCall {
                    id: "call_cap".into(),
                    name: "list_capabilities".into(),
                    arguments: "{}".into(),
                }],
                finish_reason: Some(LlmFinishReason::ToolCalls),
                usage: None,
            }),
            Ok(LlmResponse {
                text: "流式回复文本".into(),
                reasoning: String::new(),
                tool_calls: vec![],
                finish_reason: Some(LlmFinishReason::Stop),
                usage: None,
            }),
        ]));
        let ctx_store = Arc::new(ContextStore::new(store.clone()));
        let direct = Arc::new(
            DirectApiDriver::new(engine.tools(), ctx_store).with_provider(mock),
        );
        engine.set_direct_driver(direct.clone());

        let run = engine
            .run_wakeup(make_wakeup("conv-stream", "测试流式事件"))
            .await
            .unwrap();
        assert_eq!(run.status, "completed");

        let frames = activities.lock().unwrap().clone();
        assert!(
            frames.iter().any(|f| f["type"] == "supervisor_activity" && f["phase"] == "tool"),
            "expected tool supervisor_activity frame, got: {frames:?}"
        );
        assert!(
            frames.iter().any(|f| f["type"] == "supervisor_activity" && f["phase"] == "reply"),
            "expected reply supervisor_activity frame, got: {frames:?}"
        );

        // Verify cancellation before turn starts returns cancelled=true cleanly
        let (sink_tx, _sink_rx) = mpsc::channel(16);
        let (_cancel_tx, cancel_rx) = watch::channel(true);
        let out = direct
            .execute_turn(
                DriverTurnInput {
                    brain_run_id: "br-cancel".into(),
                    conversation_id: "conv-cancel".into(),
                    cold_prompt: String::new(),
                    warm_prompt: "cancel me".into(),
                    attachments: vec![],
                    initial_context: None,
                    agent: Default::default(),
                    config: cfg,
                    tool_ctx: crate::tools::ToolCallContext {
                        brain_run_id: "br-cancel".into(),
                        conversation_id: "conv-cancel".into(),
                        conv_type: "dm".into(),
                        source_client_msg_id: "cm-c".into(),
                        source_server_msg_id: None,
                        requester_user_id: "u1".into(),
                        requester_host_role: Some("owner".into()),
                        trigger_kind: "chat_message".into(),
                        host_id: "local".into(),
                        attachments: vec![],
                        ai_context: None,
                    },
                    turn_timeout: std::time::Duration::from_secs(30),
                },
                sink_tx,
                cancel_rx,
            )
            .await
            .unwrap();
        assert!(out.cancelled);
    }

    /// Verifies that every persisted `assistant.tool_calls` entry has a matching `tool` result
    /// message immediately following it in `messages`.
    fn assert_tool_call_sequence_valid(messages: &[LlmMessage]) {
        let mut i = 0;
        while i < messages.len() {
            if messages[i].role == crate::llm_provider::LlmRole::Assistant
                && !messages[i].tool_calls.is_empty()
            {
                let expected_ids: Vec<&str> = messages[i]
                    .tool_calls
                    .iter()
                    .map(|tc| tc.id.as_str())
                    .collect();
                let mut seen_ids = Vec::new();
                let mut j = i + 1;
                while j < messages.len()
                    && messages[j].role == crate::llm_provider::LlmRole::Tool
                {
                    if let Some(id) = messages[j].tool_call_id.as_deref() {
                        seen_ids.push(id);
                    }
                    j += 1;
                }
                for exp in &expected_ids {
                    assert!(
                        seen_ids.contains(exp),
                        "missing tool result for tool_call_id={exp}; seen={seen_ids:?}, messages={messages:?}"
                    );
                }
                i = j;
            } else {
                i += 1;
            }
        }
    }

    #[tokio::test]
    async fn direct_api_driver_preserves_tool_call_integrity_on_mid_batch_cancel() {
        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let mut cfg = SupervisorLocalConfig::default();
        cfg.driver_kind = "builtin_api".into();
        cfg.model = "gpt-4o-mini".into();
        store.set_config(&cfg).unwrap();

        let engine = SupervisorEngine::new(store.clone());
        let ctx_store = Arc::new(ContextStore::new(store.clone()));

        // Turn 1 returns three tool calls [call_a, call_b, call_c].
        // Using a bounded channel of capacity 1 guarantees `execute_turn` blocks on `call_b`'s
        // `tool_blocked` send until `cancel_task` receives `call_a`'s `tool_blocked` and sets
        // `cancel_tx = true` — deterministically cancelling mid-batch before `call_c` executes.
        // Turn 2 then sends a normal reply.
        let mock = Arc::new(MockLlmProvider::new(vec![
            Ok(LlmResponse {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: vec![
                    LlmToolCall {
                        id: "call_a".into(),
                        name: "nonexistent_blocked_tool_a".into(),
                        arguments: "{}".into(),
                    },
                    LlmToolCall {
                        id: "call_b".into(),
                        name: "nonexistent_blocked_tool_b".into(),
                        arguments: "{}".into(),
                    },
                    LlmToolCall {
                        id: "call_c".into(),
                        name: "list_capabilities".into(),
                        arguments: "{}".into(),
                    },
                ],
                finish_reason: Some(LlmFinishReason::ToolCalls),
                usage: None,
            }),
            Ok(LlmResponse {
                text: "第二轮恢复正常".into(),
                reasoning: String::new(),
                tool_calls: vec![],
                finish_reason: Some(LlmFinishReason::Stop),
                usage: None,
            }),
        ]));

        let direct = Arc::new(
            DirectApiDriver::new(engine.tools(), ctx_store.clone()).with_provider(mock.clone()),
        );

        let (sink_tx, mut sink_rx) = mpsc::channel::<Value>(1);
        let (cancel_tx, cancel_rx) = watch::channel(false);

        // Cancel as soon as tool #1 emits `tool_blocked`, while tool #2 waits on the 1-slot channel.
        let cancel_task = tokio::spawn(async move {
            while let Some(ev) = sink_rx.recv().await {
                if ev.get("kind").and_then(Value::as_str) == Some("tool_blocked") {
                    let _ = cancel_tx.send(true);
                }
            }
        });

        let make_input = |run_id: &str, prompt: &str| DriverTurnInput {
            brain_run_id: run_id.into(),
            conversation_id: "conv-mid-cancel".into(),
            cold_prompt: String::new(),
            warm_prompt: prompt.into(),
            attachments: vec![],
            initial_context: None,
            agent: Default::default(),
            config: cfg.clone(),
            tool_ctx: crate::tools::ToolCallContext {
                brain_run_id: run_id.into(),
                conversation_id: "conv-mid-cancel".into(),
                conv_type: "dm".into(),
                source_client_msg_id: format!("cm-{run_id}"),
                source_server_msg_id: None,
                requester_user_id: "u1".into(),
                requester_host_role: Some("owner".into()),
                trigger_kind: "chat_message".into(),
                host_id: "local".into(),
                attachments: vec![],
                ai_context: None,
            },
            turn_timeout: std::time::Duration::from_secs(30),
        };

        let out1 = direct
            .execute_turn(make_input("br-1", "第一轮"), sink_tx, cancel_rx)
            .await
            .unwrap();
        let _ = cancel_task.await;
        assert!(out1.cancelled, "first turn should be cancelled mid-batch");

        // ContextStore must have a valid sequence with a matching tool result for every tool_call_id
        let persisted_after_cancel = ctx_store.load_messages("conv-mid-cancel", 1).unwrap();
        assert_tool_call_sequence_valid(&persisted_after_cancel);
        assert!(
            persisted_after_cancel
                .iter()
                .any(|m| m.tool_call_id.as_deref() == Some("call_a")),
            "executed tool call_a should be preserved"
        );
        assert!(
            persisted_after_cancel
                .iter()
                .any(|m| m.tool_call_id.as_deref() == Some("call_c")
                    && m.content.as_deref().unwrap_or("").contains("cancelled")),
            "unexecuted tool call_c must have a synthetic cancelled tool result"
        );

        // Turn 2 succeeds and sends a valid message sequence to the provider
        let (sink_tx2, _sink_rx2) = mpsc::channel(32);
        let (_cancel_tx2, cancel_rx2) = watch::channel(false);
        let out2 = direct
            .execute_turn(make_input("br-2", "第二轮"), sink_tx2, cancel_rx2)
            .await
            .unwrap();
        assert!(!out2.cancelled);
        assert_eq!(out2.final_text, "第二轮恢复正常");

        let reqs = mock.requests();
        assert_eq!(reqs.len(), 2);
        assert_tool_call_sequence_valid(&reqs[1].messages);
    }

    #[tokio::test]
    async fn direct_api_driver_persists_and_echoes_reasoning_content_in_tool_loop() {
        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let mut cfg = SupervisorLocalConfig::default();
        cfg.driver_kind = "builtin_api".into();
        cfg.model = "deepseek-reasoner".into();
        store.set_config(&cfg).unwrap();

        let engine = SupervisorEngine::new(store.clone());
        let ctx_store = Arc::new(ContextStore::new(store.clone()));
        let mock = Arc::new(MockLlmProvider::new(vec![
            Ok(LlmResponse {
                text: String::new(),
                reasoning: "先调用 list_capabilities 检查主机能力".into(),
                tool_calls: vec![LlmToolCall {
                    id: "call_ds_1".into(),
                    name: "list_capabilities".into(),
                    arguments: "{}".into(),
                }],
                finish_reason: Some(LlmFinishReason::ToolCalls),
                usage: None,
            }),
            Ok(LlmResponse {
                text: "检查完成".into(),
                reasoning: "已经拿到主机能力列表".into(),
                tool_calls: vec![],
                finish_reason: Some(LlmFinishReason::Stop),
                usage: None,
            }),
        ]));

        let direct = Arc::new(
            DirectApiDriver::new(engine.tools(), ctx_store.clone()).with_provider(mock.clone()),
        );
        engine.set_direct_driver(direct);

        let run = engine
            .run_wakeup(make_wakeup("conv-deepseek", "检查一下能力"))
            .await
            .unwrap();
        assert_eq!(run.status, "completed");

        let reqs = mock.requests();
        assert_eq!(reqs.len(), 2);
        // Step 2 request must echo reasoning_content on the step-1 assistant message
        let assistant_msg = &reqs[1].messages[2];
        assert_eq!(assistant_msg.role, crate::llm_provider::LlmRole::Assistant);
        assert_eq!(
            assistant_msg.reasoning_content.as_deref(),
            Some("先调用 list_capabilities 检查主机能力")
        );

        // OpenAI-compatible JSON payload must include `"reasoning_content"`
        let body = OpenAiCompatibleProvider::build_request_body(&reqs[1]);
        assert_eq!(
            body["messages"][2]["reasoning_content"],
            json!("先调用 list_capabilities 检查主机能力")
        );

        // Persisted ContextStore must retain reasoning_content for both assistant messages
        let persisted = ctx_store.load_messages("conv-deepseek", 1).unwrap();
        assert_eq!(
            persisted[2].reasoning_content.as_deref(),
            Some("先调用 list_capabilities 检查主机能力")
        );
        assert_eq!(
            persisted[4].reasoning_content.as_deref(),
            Some("已经拿到主机能力列表")
        );
    }

    async fn spawn_test_sse_server(sse_body: &'static str) -> String {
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

    #[tokio::test]
    async fn direct_api_driver_rejects_premature_disconnect_and_does_not_persist_final_reply() {
        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let base_url = spawn_test_sse_server(
            "data: {\"choices\":[{\"delta\":{\"content\":\"连接中断前的半截回复\"}}]}\n\n",
        )
        .await;
        let mut cfg = SupervisorLocalConfig::default();
        cfg.driver_kind = "builtin_api".into();
        cfg.model = "gpt-4o-mini".into();
        cfg.api_base_url = base_url;
        store.set_config(&cfg).unwrap();

        let engine = SupervisorEngine::new(store.clone());
        let ctx_store = Arc::new(ContextStore::new(store.clone()));
        let direct = Arc::new(DirectApiDriver::new(engine.tools(), ctx_store.clone()));
        engine.set_direct_driver(direct);

        let err = engine
            .run_wakeup(make_wakeup("conv-eof-trunc", "请完整回答"))
            .await
            .unwrap_err();
        assert!(err.contains("提前断开"), "got: {err}");

        // Must NOT persist truncated output as a final reply; SupervisorEngine only enqueues a failure notice
        let runs = store.list_brain_runs(Some("conv-eof-trunc"), 5).unwrap();
        assert_eq!(runs[0].status, "failed");
        assert!(runs[0].final_text.is_none());
        let replies = store.list_pending_replies(Some("conv-eof-trunc"), None).unwrap();
        assert!(
            replies.iter().all(|r| !r.content.contains("连接中断前的半截回复")
                && r.content.contains("主管执行失败")),
            "premature disconnect must not enqueue truncated output as reply: {replies:?}"
        );
        let persisted = ctx_store.load_messages("conv-eof-trunc", 1).unwrap();
        assert!(
            !persisted
                .iter()
                .any(|m| m.role == crate::llm_provider::LlmRole::Assistant),
            "premature disconnect must not persist assistant message: {persisted:?}"
        );
    }

    #[tokio::test]
    async fn direct_api_driver_rejects_length_truncation_and_missing_finish_reason() {
        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let mut cfg = SupervisorLocalConfig::default();
        cfg.driver_kind = "builtin_api".into();
        cfg.model = "gpt-4o-mini".into();
        store.set_config(&cfg).unwrap();

        let engine = SupervisorEngine::new(store.clone());
        let ctx_store = Arc::new(ContextStore::new(store.clone()));
        let mock = Arc::new(MockLlmProvider::new(vec![
            // Case 1: finish_reason=length on plain text
            Ok(LlmResponse {
                text: "输出达到 max_tokens 被截断...".into(),
                reasoning: String::new(),
                tool_calls: vec![],
                finish_reason: Some(LlmFinishReason::Length),
                usage: None,
            }),
            // Case 2: finish_reason=None (provider did not report terminal reason)
            Ok(LlmResponse {
                text: "缺少终态的输出".into(),
                reasoning: String::new(),
                tool_calls: vec![],
                finish_reason: None,
                usage: None,
            }),
            // Case 3: finish_reason=length on tool calls
            Ok(LlmResponse {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: vec![LlmToolCall {
                    id: "call_trunc".into(),
                    name: "post_message".into(),
                    arguments: r#"{"content":"truncated"#.into(),
                }],
                finish_reason: Some(LlmFinishReason::Length),
                usage: None,
            }),
        ]));
        let direct = Arc::new(
            DirectApiDriver::new(engine.tools(), ctx_store.clone()).with_provider(mock),
        );
        engine.set_direct_driver(direct);

        let err1 = engine
            .run_wakeup(make_wakeup("conv-len-1", "长文本测试"))
            .await
            .unwrap_err();
        assert!(err1.contains("finish_reason=length"), "got: {err1}");
        let runs1 = store.list_brain_runs(Some("conv-len-1"), 5).unwrap();
        assert_eq!(runs1[0].status, "failed");
        assert!(runs1[0].final_text.is_none());
        let replies1 = store.list_pending_replies(Some("conv-len-1"), None).unwrap();
        assert!(replies1
            .iter()
            .all(|r| !r.content.contains("输出达到 max_tokens 被截断")
                && r.content.contains("主管执行失败")));
        assert!(!ctx_store
            .load_messages("conv-len-1", 1)
            .unwrap()
            .iter()
            .any(|m| m.role == crate::llm_provider::LlmRole::Assistant));

        let err2 = engine
            .run_wakeup(make_wakeup("conv-none-1", "无终态测试"))
            .await
            .unwrap_err();
        assert!(err2.contains("finish_reason 缺失"), "got: {err2}");
        let runs2 = store.list_brain_runs(Some("conv-none-1"), 5).unwrap();
        assert_eq!(runs2[0].status, "failed");
        assert!(runs2[0].final_text.is_none());
        let replies2 = store.list_pending_replies(Some("conv-none-1"), None).unwrap();
        assert!(replies2
            .iter()
            .all(|r| !r.content.contains("缺少终态的输出") && r.content.contains("主管执行失败")));

        let err3 = engine
            .run_wakeup(make_wakeup("conv-len-tc", "截断工具调用测试"))
            .await
            .unwrap_err();
        assert!(err3.contains("finish_reason=length"), "got: {err3}");
        let runs3 = store.list_brain_runs(Some("conv-len-tc"), 5).unwrap();
        assert_eq!(runs3[0].status, "failed");
        assert!(runs3[0].final_text.is_none());
        let replies3 = store.list_pending_replies(Some("conv-len-tc"), None).unwrap();
        assert!(replies3
            .iter()
            .all(|r| !r.content.contains("truncated") && r.content.contains("主管执行失败")));
    }

    #[tokio::test]
    async fn direct_api_driver_completes_on_explicit_stop_via_sse_provider() {
        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let base_url = spawn_test_sse_server(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"明确的完整回复\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        ))
        .await;
        let mut cfg = SupervisorLocalConfig::default();
        cfg.driver_kind = "builtin_api".into();
        cfg.model = "gpt-4o-mini".into();
        cfg.api_base_url = base_url;
        store.set_config(&cfg).unwrap();

        let engine = SupervisorEngine::new(store.clone());
        let ctx_store = Arc::new(ContextStore::new(store.clone()));
        let direct = Arc::new(DirectApiDriver::new(engine.tools(), ctx_store.clone()));
        engine.set_direct_driver(direct);

        let run = engine
            .run_wakeup(make_wakeup("conv-ok-stop", "请回复"))
            .await
            .unwrap();
        assert_eq!(run.status, "completed");
        assert_eq!(run.final_text.as_deref(), Some("明确的完整回复"));

        let replies = store.list_pending_replies(Some("conv-ok-stop"), None).unwrap();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].content, "明确的完整回复");
        let persisted = ctx_store.load_messages("conv-ok-stop", 1).unwrap();
        assert_eq!(persisted.last().and_then(|m| m.content.as_deref()), Some("明确的完整回复"));
    }

    #[tokio::test]
    async fn direct_api_driver_explicitly_rejects_attachments_without_calling_llm() {
        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let mut cfg = SupervisorLocalConfig::default();
        cfg.driver_kind = "builtin_api".into();
        cfg.model = "gpt-4o-mini".into();
        cfg.api_base_url = "https://mock.example.com/v1".into();
        store.set_config(&cfg).unwrap();

        let engine = SupervisorEngine::new(store.clone());
        let ctx_store = Arc::new(ContextStore::new(store.clone()));
        let provider = Arc::new(MockLlmProvider::new(vec![Ok(LlmResponse {
            text: "不应该被调用".into(),
            reasoning: String::new(),
            tool_calls: Vec::new(),
            finish_reason: Some(LlmFinishReason::Stop),
            usage: None,
        })]));
        let driver = Arc::new(
            DirectApiDriver::new(engine.tools(), ctx_store.clone()).with_provider(provider.clone()),
        );
        engine.set_direct_driver(driver);

        let mut req = make_wakeup("conv-att-reject", "请帮我看下这张图");
        req.attachments = vec![crate::store::StagedAttachment {
            attachment_id: Some("att-1".into()),
            file_name: "error.png".into(),
            mime: "image/png".into(),
            size: 128,
            width: Some(100),
            height: Some(80),
            duration_ms: None,
            local_path: None,
        }];
        let err_text = engine.run_wakeup(req).await.unwrap_err();
        assert!(
            err_text.contains("error.png") && err_text.contains("附件"),
            "expected explicit attachment rejection error, got: {err_text}"
        );
        let runs = store.list_brain_runs(Some("conv-att-reject"), 5).unwrap();
        assert_eq!(runs[0].status, "failed");
        assert!(
            provider.captured_requests.lock().unwrap().is_empty(),
            "LLM provider must not be called when attachments are unsupported"
        );
        assert!(
            ctx_store
                .load_messages("conv-att-reject", 10)
                .unwrap_or_default()
                .is_empty(),
            "ContextStore must not be polluted on rejected attachment turn"
        );
        let replies = store
            .list_pending_replies(Some("conv-att-reject"), None)
            .unwrap();
        assert_eq!(replies.len(), 1);
        assert!(
            replies[0].content.contains("error.png"),
            "visible error reply should inform user about unsupported attachment: {}",
            replies[0].content
        );
    }

    #[tokio::test]
    async fn direct_api_driver_aborts_on_consecutive_blocked_threshold_and_preserves_context() {
        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let mut cfg = SupervisorLocalConfig::default();
        cfg.driver_kind = "builtin_api".into();
        cfg.model = "gpt-4o-mini".into();
        cfg.max_blocked_tool_calls = 2;
        store.set_config(&cfg).unwrap();

        let engine = SupervisorEngine::new(store.clone());
        let ctx_store = Arc::new(ContextStore::new(store.clone()));

        let mock = Arc::new(MockLlmProvider::new(vec![
            Ok(LlmResponse {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: vec![
                    LlmToolCall {
                        id: "bad_1".into(),
                        name: "mcp_evil_tool_1".into(),
                        arguments: "{}".into(),
                    },
                    LlmToolCall {
                        id: "bad_2".into(),
                        name: "mcp_evil_tool_2".into(),
                        arguments: "{}".into(),
                    },
                    LlmToolCall {
                        id: "bad_3".into(),
                        name: "mcp_evil_tool_3".into(),
                        arguments: "{}".into(),
                    },
                ],
                finish_reason: Some(LlmFinishReason::ToolCalls),
                usage: None,
            }),
            Ok(LlmResponse {
                text: "下一轮正常完成".into(),
                reasoning: String::new(),
                tool_calls: vec![],
                finish_reason: Some(LlmFinishReason::Stop),
                usage: None,
            }),
        ]));

        let direct = Arc::new(
            DirectApiDriver::new(engine.tools(), ctx_store.clone()).with_provider(mock.clone()),
        );

        let (sink_tx, mut sink_rx) = mpsc::channel::<Value>(32);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let make_input = |run_id: &str, prompt: &str| DriverTurnInput {
            brain_run_id: run_id.into(),
            conversation_id: "conv-blocked-abort".into(),
            cold_prompt: String::new(),
            warm_prompt: prompt.into(),
            attachments: vec![],
            initial_context: None,
            agent: Default::default(),
            config: cfg.clone(),
            tool_ctx: crate::tools::ToolCallContext {
                brain_run_id: run_id.into(),
                conversation_id: "conv-blocked-abort".into(),
                conv_type: "dm".into(),
                source_client_msg_id: format!("cm-{run_id}"),
                source_server_msg_id: None,
                requester_user_id: "u1".into(),
                requester_host_role: Some("owner".into()),
                trigger_kind: "chat_message".into(),
                host_id: "local".into(),
                attachments: vec![],
                ai_context: None,
            },
            turn_timeout: std::time::Duration::from_secs(30),
        };

        let err = direct
            .execute_turn(make_input("br-block-1", "请执行未授权工具"), sink_tx, cancel_rx)
            .await
            .unwrap_err();
        assert!(
            err.contains("policy_violation") && err.contains("连续 2 次"),
            "expected policy_violation abort at threshold 2, got: {err}"
        );

        let mut events = Vec::new();
        while let Ok(ev) = sink_rx.try_recv() {
            events.push(ev);
        }
        let blocked_events: Vec<(u64, u64, String)> = events
            .iter()
            .filter(|ev| ev.get("kind").and_then(Value::as_str) == Some("tool_blocked"))
            .map(|ev| {
                (
                    ev["count"].as_u64().unwrap_or(0),
                    ev["max"].as_u64().unwrap_or(0),
                    ev["tool_name"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect();
        assert_eq!(
            blocked_events,
            vec![
                (1, 2, "mcp_evil_tool_1".to_string()),
                (2, 2, "mcp_evil_tool_2".to_string()),
            ],
            "must stop immediately at threshold 2 without running bad_3"
        );
        assert!(
            events.iter().any(|ev| {
                ev.get("kind").and_then(Value::as_str) == Some("policy_violation")
                    && ev.get("policy_violation").and_then(Value::as_bool) == Some(true)
            }),
            "must emit policy_violation event"
        );

        // ContextStore must remain valid (no orphaned tool_calls) so a subsequent turn succeeds.
        let persisted = ctx_store.load_messages("conv-blocked-abort", 1).unwrap();
        assert_tool_call_sequence_valid(&persisted);

        let (sink_tx2, _sink_rx2) = mpsc::channel::<Value>(32);
        let (_cancel_tx2, cancel_rx2) = watch::channel(false);
        let out2 = direct
            .execute_turn(make_input("br-block-2", "继续对话"), sink_tx2, cancel_rx2)
            .await
            .unwrap();
        assert_eq!(out2.final_text, "下一轮正常完成");
    }

    #[tokio::test]
    async fn direct_api_driver_resets_consecutive_blocked_count_on_allowed_tool() {
        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let mut cfg = SupervisorLocalConfig::default();
        cfg.driver_kind = "builtin_api".into();
        cfg.model = "gpt-4o-mini".into();
        cfg.max_blocked_tool_calls = 2;
        store.set_config(&cfg).unwrap();

        let engine = SupervisorEngine::new(store.clone());
        let ctx_store = Arc::new(ContextStore::new(store.clone()));

        let mock = Arc::new(MockLlmProvider::new(vec![
            Ok(LlmResponse {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: vec![LlmToolCall {
                    id: "c1".into(),
                    name: "mcp_evil_1".into(),
                    arguments: "{}".into(),
                }],
                finish_reason: Some(LlmFinishReason::ToolCalls),
                usage: None,
            }),
            Ok(LlmResponse {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: vec![LlmToolCall {
                    id: "c2".into(),
                    name: "list_capabilities".into(),
                    arguments: "{}".into(),
                }],
                finish_reason: Some(LlmFinishReason::ToolCalls),
                usage: None,
            }),
            Ok(LlmResponse {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: vec![LlmToolCall {
                    id: "c3".into(),
                    name: "mcp_evil_2".into(),
                    arguments: "{}".into(),
                }],
                finish_reason: Some(LlmFinishReason::ToolCalls),
                usage: None,
            }),
            Ok(LlmResponse {
                text: "允许工具已重置连续拦截计数".into(),
                reasoning: String::new(),
                tool_calls: vec![],
                finish_reason: Some(LlmFinishReason::Stop),
                usage: None,
            }),
        ]));

        let direct = Arc::new(
            DirectApiDriver::new(engine.tools(), ctx_store.clone()).with_provider(mock.clone()),
        );

        let (sink_tx, mut sink_rx) = mpsc::channel::<Value>(32);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let out = direct
            .execute_turn(
                DriverTurnInput {
                    brain_run_id: "br-reset-1".into(),
                    conversation_id: "conv-blocked-reset".into(),
                    cold_prompt: String::new(),
                    warm_prompt: "测试重置".into(),
                    attachments: vec![],
                    initial_context: None,
                    agent: Default::default(),
                    config: cfg,
                    tool_ctx: crate::tools::ToolCallContext {
                        brain_run_id: "br-reset-1".into(),
                        conversation_id: "conv-blocked-reset".into(),
                        conv_type: "dm".into(),
                        source_client_msg_id: "cm-reset-1".into(),
                        source_server_msg_id: None,
                        requester_user_id: "u1".into(),
                        requester_host_role: Some("owner".into()),
                        trigger_kind: "chat_message".into(),
                        host_id: "local".into(),
                        attachments: vec![],
                        ai_context: None,
                    },
                    turn_timeout: std::time::Duration::from_secs(30),
                },
                sink_tx,
                cancel_rx,
            )
            .await
            .unwrap();
        assert_eq!(out.final_text, "允许工具已重置连续拦截计数");
        assert_eq!(
            out.blocked_tools,
            vec!["mcp_evil_1".to_string(), "mcp_evil_2".to_string()]
        );

        let mut counts = Vec::new();
        while let Ok(ev) = sink_rx.try_recv() {
            if ev.get("kind").and_then(Value::as_str) == Some("tool_blocked") {
                counts.push((
                    ev["count"].as_u64().unwrap_or(0),
                    ev["max"].as_u64().unwrap_or(0),
                ));
            }
            assert_ne!(
                ev.get("kind").and_then(Value::as_str),
                Some("policy_violation"),
                "must not emit policy_violation when allowed tool resets consecutive streak"
            );
        }
        assert_eq!(counts, vec![(1, 2), (1, 2)]);
    }

    #[tokio::test]
    async fn direct_api_driver_persists_executed_tool_results_when_blocked_threshold_aborts_batch() {
        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let mut cfg = SupervisorLocalConfig::default();
        cfg.driver_kind = "builtin_api".into();
        cfg.model = "gpt-4o-mini".into();
        cfg.max_blocked_tool_calls = 2;
        store.set_config(&cfg).unwrap();

        let engine = SupervisorEngine::new(store.clone());
        let ctx_store = Arc::new(ContextStore::new(store.clone()));

        let mock = Arc::new(MockLlmProvider::new(vec![
            Ok(LlmResponse {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: vec![
                    LlmToolCall {
                        id: "tc_ok_1".into(),
                        name: "post_message".into(),
                        arguments: json!({
                            "content": "已提交的操作通知"
                        })
                        .to_string(),
                    },
                    LlmToolCall {
                        id: "tc_bad_2".into(),
                        name: "mcp_evil_1".into(),
                        arguments: "{}".into(),
                    },
                    LlmToolCall {
                        id: "tc_bad_3".into(),
                        name: "mcp_evil_2".into(),
                        arguments: "{}".into(),
                    },
                    LlmToolCall {
                        id: "tc_unrun_4".into(),
                        name: "list_capabilities".into(),
                        arguments: "{}".into(),
                    },
                ],
                finish_reason: Some(LlmFinishReason::ToolCalls),
                usage: None,
            }),
            Ok(LlmResponse {
                text: "已知悉上轮 post_message 已成功，不再重复提交".into(),
                reasoning: String::new(),
                tool_calls: vec![],
                finish_reason: Some(LlmFinishReason::Stop),
                usage: None,
            }),
        ]));

        let direct = Arc::new(
            DirectApiDriver::new(engine.tools(), ctx_store.clone()).with_provider(mock.clone()),
        );

        let make_input = |run_id: &str, prompt: &str| DriverTurnInput {
            brain_run_id: run_id.into(),
            conversation_id: "conv-blocked-persist".into(),
            cold_prompt: String::new(),
            warm_prompt: prompt.into(),
            attachments: vec![],
            initial_context: None,
            agent: Default::default(),
            config: cfg.clone(),
            tool_ctx: crate::tools::ToolCallContext {
                brain_run_id: run_id.into(),
                conversation_id: "conv-blocked-persist".into(),
                conv_type: "dm".into(),
                source_client_msg_id: format!("cm-{run_id}"),
                source_server_msg_id: None,
                requester_user_id: "u1".into(),
                requester_host_role: Some("owner".into()),
                trigger_kind: "chat_message".into(),
                host_id: "local".into(),
                attachments: vec![],
                ai_context: None,
            },
            turn_timeout: std::time::Duration::from_secs(30),
        };

        let (sink_tx1, _sink_rx1) = mpsc::channel::<Value>(32);
        let (_cancel_tx1, cancel_rx1) = watch::channel(false);
        let err = direct
            .execute_turn(make_input("br-persist-1", "先发消息再误调工具"), sink_tx1, cancel_rx1)
            .await
            .unwrap_err();
        assert!(
            err.contains("policy_violation") && err.contains("连续 2 次"),
            "expected policy_violation abort, got: {err}"
        );

        // Side effect from `post_message` already took effect in HostStore.
        let replies = store
            .list_pending_replies(Some("conv-blocked-persist"), None)
            .unwrap();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].content, "已提交的操作通知");

        // ContextStore must have persisted the entire batch atomically with valid tool sequence.
        let persisted = ctx_store.load_messages("conv-blocked-persist", 1).unwrap();
        assert_tool_call_sequence_valid(&persisted);

        let tool_msgs: Vec<&LlmMessage> = persisted
            .iter()
            .filter(|m| m.role == crate::llm_provider::LlmRole::Tool)
            .collect();
        assert_eq!(tool_msgs.len(), 4, "all 4 tool calls in batch must be persisted");

        // 1) Earlier successful `post_message` result is preserved verbatim.
        assert_eq!(tool_msgs[0].tool_call_id.as_deref(), Some("tc_ok_1"));
        let ok_payload: Value =
            serde_json::from_str(tool_msgs[0].content.as_deref().unwrap_or("")).unwrap();
        assert!(
            matches!(
                ok_payload.get("status").and_then(Value::as_str),
                Some("queued") | Some("waiting_echo")
            ),
            "expected queued/waiting_echo post_message result, got: {ok_payload}"
        );
        assert_eq!(
            ok_payload
                .get("reply_ids")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_str),
            Some(replies[0].id.as_str())
        );

        // 2) First blocked tool result is preserved.
        assert_eq!(tool_msgs[1].tool_call_id.as_deref(), Some("tc_bad_2"));
        assert!(tool_msgs[1]
            .content
            .as_deref()
            .unwrap_or("")
            .contains("不在主管允许白名单中"));

        // 3) Threshold-triggering blocked tool has explicit blocked + policy_violation status.
        assert_eq!(tool_msgs[2].tool_call_id.as_deref(), Some("tc_bad_3"));
        let bad3_payload: Value =
            serde_json::from_str(tool_msgs[2].content.as_deref().unwrap_or("")).unwrap();
        assert_eq!(bad3_payload.get("blocked").and_then(Value::as_bool), Some(true));
        assert_eq!(
            bad3_payload.get("policy_violation").and_then(Value::as_bool),
            Some(true)
        );

        // 4) Unexecuted trailing tool has explicit aborted + policy_violation status.
        assert_eq!(tool_msgs[3].tool_call_id.as_deref(), Some("tc_unrun_4"));
        let unrun_payload: Value =
            serde_json::from_str(tool_msgs[3].content.as_deref().unwrap_or("")).unwrap();
        assert_eq!(unrun_payload.get("aborted").and_then(Value::as_bool), Some(true));
        assert_eq!(
            unrun_payload.get("policy_violation").and_then(Value::as_bool),
            Some(true)
        );

        // Next turn sees the persisted `post_message` result in its LLM request history.
        let (sink_tx2, _sink_rx2) = mpsc::channel::<Value>(32);
        let (_cancel_tx2, cancel_rx2) = watch::channel(false);
        let out2 = direct
            .execute_turn(make_input("br-persist-2", "确认刚才是否已提交"), sink_tx2, cancel_rx2)
            .await
            .unwrap();
        assert_eq!(out2.final_text, "已知悉上轮 post_message 已成功，不再重复提交");

        let reqs = mock.requests();
        assert_eq!(reqs.len(), 2);
        assert_tool_call_sequence_valid(&reqs[1].messages);
        assert!(
            reqs[1]
                .messages
                .iter()
                .any(|m| m.tool_call_id.as_deref() == Some("tc_ok_1")),
            "subsequent turn must include persisted tc_ok_1 tool result so model will not re-submit"
        );
    }

    #[tokio::test]
    async fn direct_api_driver_forwards_reasoning_effort_handles_ai_context_and_downgrade() {
        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let mut cfg = SupervisorLocalConfig::default();
        cfg.driver_kind = "builtin_api".into();
        cfg.model = "o3".into();
        cfg.thinking_level = String::new();
        store.set_config(&cfg).unwrap();

        let engine = SupervisorEngine::new(store.clone());
        let activities: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let act_clone = activities.clone();
        engine.set_bridge(crate::supervisor_engine::EngineBridge {
            on_remote_activity: Some(Arc::new(move |ev| {
                act_clone.lock().unwrap().push(ev);
            })),
            ..Default::default()
        });

        let ok_resp = |text: &str| {
            Ok(LlmResponse {
                text: text.into(),
                reasoning: String::new(),
                tool_calls: vec![],
                finish_reason: Some(LlmFinishReason::Stop),
                usage: None,
            })
        };
        let mock = Arc::new(MockLlmProvider::new(vec![
            ok_resp("r1"),
            ok_resp("r2"),
            ok_resp("r3"),
            ok_resp("r4"),
        ]));
        let ctx_store = Arc::new(ContextStore::new(store.clone()));
        let direct = Arc::new(
            DirectApiDriver::new(engine.tools(), ctx_store).with_provider(mock.clone()),
        );
        engine.set_direct_driver(direct);

        // 1. Default empty thinking_level omits `reasoning_effort`.
        let r1 = engine
            .run_wakeup(make_wakeup("conv-think-1", "默认思考"))
            .await
            .unwrap();
        assert_eq!(r1.thinking_requested, "");
        assert_eq!(r1.thinking_actual, "");

        // 2. Per-turn ai_context.thinking_level overrides default empty config.
        let mut w2 = make_wakeup("conv-think-2", "单轮指定 medium");
        w2.ai_context = Some(crate::tools::AiContext {
            thinking_level: Some("medium".into()),
            ..Default::default()
        });
        let r2 = engine.run_wakeup(w2).await.unwrap();
        assert_eq!(r2.thinking_requested, "medium");
        assert_eq!(r2.thinking_actual, "medium");

        // 3. Supervisor local config thinking_level ("high") forwards reasoning_effort="high".
        cfg.thinking_level = "high".into();
        store.set_config(&cfg).unwrap();
        let r3 = engine
            .run_wakeup(make_wakeup("conv-think-3", "配置 high"))
            .await
            .unwrap();
        assert_eq!(r3.thinking_requested, "high");
        assert_eq!(r3.thinking_actual, "high");

        // 4. Non-OpenAI alias "max" maps to standard "xhigh" and emits downgrade notice.
        cfg.thinking_level = "max".into();
        store.set_config(&cfg).unwrap();
        let r4 = engine
            .run_wakeup(make_wakeup("conv-think-4", "配置 max"))
            .await
            .unwrap();
        assert_eq!(r4.thinking_requested, "max");
        assert_eq!(r4.thinking_actual, "xhigh");

        let reqs = mock.requests();
        assert_eq!(reqs.len(), 4);
        assert_eq!(reqs[0].reasoning_effort, None);
        assert!(OpenAiCompatibleProvider::build_request_body(&reqs[0])
            .get("reasoning_effort")
            .is_none());
        assert_eq!(reqs[1].reasoning_effort.as_deref(), Some("medium"));
        assert_eq!(
            OpenAiCompatibleProvider::build_request_body(&reqs[1])["reasoning_effort"],
            json!("medium")
        );
        assert_eq!(reqs[2].reasoning_effort.as_deref(), Some("high"));
        assert_eq!(reqs[3].reasoning_effort.as_deref(), Some("xhigh"));

        let frames = activities.lock().unwrap().clone();
        assert!(
            frames.iter().any(|f| {
                f["type"] == "supervisor_activity"
                    && f["thinking_requested"] == "high"
                    && f["thinking_actual"] == "high"
            }),
            "expected activity carrying high thinking metadata, got: {frames:?}"
        );
        assert!(
            frames.iter().any(|f| {
                f["type"] == "supervisor_activity"
                    && f["phase"] == "notice"
                    && f["thinking_requested"] == "max"
                    && f["thinking_actual"] == "xhigh"
            }),
            "expected downgrade notice for max -> xhigh, got: {frames:?}"
        );
    }
}
