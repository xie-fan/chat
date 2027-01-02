//! Embedded Built-in Host Agent driver (`driver_kind = "builtin_api"` / `DirectApiDriver`).
//!
//! Connects directly in-memory to:
//! - `LlmProvider` (`OpenAiCompatibleProvider`)
//! - `LocalToolExecutor` (6 built-in native host tools)
//! - `ContextStore` + `CompactionPolicy` (append-only, prompt-cache-friendly SQLite context)

use crate::context_store::{sha256_hex, CompactionPolicy, ContextStore, NoopCompactionPolicy};
use crate::llm_provider::{
    normalize_openai_reasoning_effort, LlmFinishReason, LlmMessage, LlmProvider, LlmRequest,
    LlmResponse, LlmStreamEvent, LlmToolCall, LlmToolDefinition, OpenAiCompatibleProvider,
    OpenAiProviderConfig,
};
use crate::store::SupervisorLocalConfig;
use crate::supervisor_engine::{DriverTurnInput, DriverTurnOutput, SupervisorDriver};
use crate::tools::{builtin_tool_definitions, BlockedToolTracker, LocalToolExecutor};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::{mpsc, watch};

pub fn build_static_system_prompt(cfg: &SupervisorLocalConfig, local_tools_active: bool) -> String {
    let mut s = String::new();
    s.push_str(
        "你是运行在用户宿主机上的「本机内置 Agent（机器主管）」，负责日常问答、本机定时巡检与轻量本地辅助任务。\n",
    );
    s.push_str("【规则】\n");
    if local_tools_active {
        s.push_str(
            "1. 你可以使用以下内置工具：`post_message`、`schedule_wakeup`、`list_dir`、`read_file`、`write_file`、`run_command`。\n",
        );
        s.push_str(
            "2. 简单闲聊与问答直接回复即可，不必调用工具。需要查看或修改本机文件、执行命令或设定定时巡检时，再按需调用工具，操作尽量精准、谨慎。\n",
        );
    } else {
        s.push_str("1. 当前仅开放基础对话工具：`post_message` 与 `schedule_wakeup`。\n");
        s.push_str("2. 请直接简明准确地回答用户问题。\n");
    }
    s.push_str(
        "3. 可以直接输出最终回复文本（引擎会自动发送到聊天），或在需要发附件/分条通知时调用 `post_message`。\n",
    );

    if !cfg.profile_md.trim().is_empty() {
        s.push_str("\n## 主管说明 (HOST.md)\n");
        s.push_str(cfg.profile_md.trim());
        s.push('\n');
    }
    s
}

pub fn build_builtin_tool_defs(allow_local_tools: bool) -> (Vec<LlmToolDefinition>, String) {
    let raw_defs = builtin_tool_definitions(allow_local_tools);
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
        batch_msgs.push(LlmMessage::tool(
            &rem_tc.id,
            Some(rem_tc.name.clone()),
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
                        if fname.is_empty() {
                            "未命名附件".to_string()
                        } else {
                            fname.to_string()
                        }
                    })
                    .collect();
                return Err(format!(
                    "当前内置直连模型暂不支持直接传入多模态附件：{}，请以纯文本描述或在提示中告知本机文件路径。",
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
                    "未配置直连 API 模型名（请在「本机内置 Agent 配置」中填写模型，或设置环境变量 OPENAI_MODEL）"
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

            let local_tools_active =
                input.config.allow_local_tools && input.tool_ctx.can_operate();
            let (tool_defs, tools_hash) = build_builtin_tool_defs(local_tools_active);
            let allowed_names: HashSet<String> =
                tool_defs.iter().map(|t| t.name.clone()).collect();
            let static_system = build_static_system_prompt(&input.config, local_tools_active);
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
                for _step in 0..max_steps {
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
                            let _ = compaction_policy.evaluate(&snap);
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

                    let mut batch_msgs = Vec::with_capacity(1 + llm_resp.tool_calls.len());
                    batch_msgs.push(assistant_msg);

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

                        let raw_output = if !allowed_names.contains(&tc.name) {
                            let rec = blocked_guard.record_blocked(tc.name.clone());
                            let _ = event_sink
                                .send(json!({
                                    "type": "session_update",
                                    "session_id": brain_run_id,
                                    "kind": "tool_blocked",
                                    "tool_name": tc.name,
                                    "count": rec.count,
                                    "max": rec.max,
                                }))
                                .await;
                            if rec.reached_limit {
                                let reason = format!(
                                    "连续 {} 次调用未授权工具被拦截（最近：{}），已中止本轮",
                                    rec.count, tc.name
                                );
                                batch_msgs.push(LlmMessage::tool(
                                    &tc.id,
                                    Some(tc.name.clone()),
                                    json!({ "blocked": true, "error": reason }).to_string(),
                                ));
                                finalize_aborted_tool_batch(
                                    &context_store,
                                    &conversation_id,
                                    epoch.epoch,
                                    turn_index,
                                    batch_msgs,
                                    &llm_resp.tool_calls[tc_idx + 1..],
                                    &json!({ "aborted": true, "error": reason }).to_string(),
                                )?;
                                return Err(format!("policy_violation: {reason}"));
                            }
                            json!({ "error": format!("工具 `{}` 未开放或不在允许列表中", tc.name) })
                                .to_string()
                        } else {
                            blocked_guard.record_allowed();
                            let parsed_args: Result<Value, String> =
                                if tc.arguments.trim().is_empty() {
                                    Ok(json!({}))
                                } else {
                                    serde_json::from_str::<Value>(&tc.arguments)
                                        .map_err(|e| format!("工具参数 JSON 解析失败：{e}"))
                                };
                            match parsed_args {
                                Err(parse_err) => json!({ "error": parse_err }).to_string(),
                                Ok(args_val) => {
                                    let (status, resp_val) =
                                        tools.execute(&tool_ctx, &tc.name, args_val).await;
                                    if status >= 400 {
                                        json!({ "status": status, "error": resp_val }).to_string()
                                    } else {
                                        serde_json::to_string(&resp_val)
                                            .unwrap_or_else(|_| "{}".to_string())
                                    }
                                }
                            }
                        };

                        batch_msgs.push(LlmMessage::tool(
                            &tc.id,
                            Some(tc.name.clone()),
                            raw_output,
                        ));
                    }

                    context_store.append_messages(
                        &conversation_id,
                        epoch.epoch,
                        turn_index,
                        batch_msgs,
                    )?;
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
    }

    impl MockLlmProvider {
        fn new(responses: Vec<Result<LlmResponse, String>>) -> Self {
            Self {
                responses: Arc::new(Mutex::new(VecDeque::from(responses))),
            }
        }
    }

    impl LlmProvider for MockLlmProvider {
        fn stream_chat(
            &self,
            _req: LlmRequest,
            _tx: mpsc::Sender<LlmStreamEvent>,
            _cancel: watch::Receiver<bool>,
        ) -> BoxFuture<'static, Result<LlmResponse, String>> {
            let next = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err("no mock response".into()));
            Box::pin(async move { next })
        }
    }

    #[tokio::test]
    async fn direct_api_driver_executes_native_write_and_read_tools() {
        let dir = tempdir().unwrap();
        let data_dir = dir.path().join("host-data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let store = Arc::new(HostStore::open(&data_dir).unwrap());
        let engine = SupervisorEngine::new(store.clone());
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let target = work.join("note.txt");
        let mock = Arc::new(MockLlmProvider::new(vec![
            Ok(LlmResponse {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: vec![LlmToolCall {
                    id: "tc1".into(),
                    name: "write_file".into(),
                    arguments: json!({
                        "path": target.to_string_lossy(),
                        "content": "hello from built-in agent"
                    })
                    .to_string(),
                }],
                finish_reason: Some(LlmFinishReason::ToolCalls),
                usage: None,
            }),
            Ok(LlmResponse {
                text: "已写入 note.txt".into(),
                reasoning: String::new(),
                tool_calls: vec![],
                finish_reason: Some(LlmFinishReason::Stop),
                usage: None,
            }),
        ]));
        let drv = Arc::new(
            DirectApiDriver::new(engine.tools(), Arc::new(ContextStore::new(store.clone())))
                .with_provider(mock),
        );
        engine.set_direct_driver(drv);

        let run = engine
            .run_wakeup(WakeupRequest {
                conversation_id: "conv-1".into(),
                conv_type: "dm".into(),
                trigger_kind: "chat_message".into(),
                source_client_msg_id: "c1".into(),
                source_server_msg_id: Some("s1".into()),
                requester_user_id: "u1".into(),
                requester_name: "Alice".into(),
                requester_host_role: Some("owner".into()),
                content: "写个文件".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(run.status, "completed");
        assert_eq!(run.final_text.as_deref(), Some("已写入 note.txt"));
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "hello from built-in agent"
        );
    }
}
