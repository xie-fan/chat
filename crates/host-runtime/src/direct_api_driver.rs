//! Embedded Machine Supervisor driver (`driver_kind = "builtin_api"` / `DirectApiDriver`).
//!
//! Connects directly in-memory to:
//! - `LlmProvider` (default: `OpenAiCompatibleProvider`)
//! - `LocalToolExecutor` (using the exact supervisor tool schemas from `mcp_bridge`)
//! - `ContextStore` + `CompactionPolicy` (append-only, prompt-cache-friendly SQLite context)

use crate::context_store::{sha256_hex, CompactionPolicy, ContextStore, NoopCompactionPolicy};
use crate::llm_provider::{
    LlmMessage, LlmProvider, LlmRequest, LlmStreamEvent, LlmToolDefinition,
    OpenAiCompatibleProvider, OpenAiProviderConfig,
};
use crate::mcp_bridge::{
    canonical_name, supervisor_tool_definitions, supervisor_tool_path, SUPERVISOR_TOOL_NAMES,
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
            let thinking_requested = input.config.thinking_level.clone();

            let loop_fut = async move {
                let mut blocked_tools: Vec<String> = Vec::new();
                for step in 0..max_steps {
                    if *cancel.borrow() {
                        return Ok(DriverTurnOutput {
                            final_text: String::new(),
                            resumed,
                            model: model.clone(),
                            thinking_requested: thinking_requested.clone(),
                            thinking_actual: String::new(),
                            blocked_tools,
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
                            thinking_actual: String::new(),
                            blocked_tools,
                            cancelled: true,
                        });
                    }

                    let llm_resp = stream_res?;
                    let assistant_content = if llm_resp.text.is_empty() {
                        None
                    } else {
                        Some(llm_resp.text.clone())
                    };
                    context_store.append_message(
                        &conversation_id,
                        epoch.epoch,
                        turn_index,
                        LlmMessage::assistant(assistant_content, llm_resp.tool_calls.clone()),
                    )?;

                    if llm_resp.tool_calls.is_empty() {
                        if let Ok(snap) = context_store.snapshot(&conversation_id, epoch.epoch) {
                            let _action = compaction_policy.evaluate(&snap);
                        }
                        return Ok(DriverTurnOutput {
                            final_text: llm_resp.text,
                            resumed,
                            model: model.clone(),
                            thinking_requested: thinking_requested.clone(),
                            thinking_actual: String::new(),
                            blocked_tools,
                            cancelled: false,
                        });
                    }

                    // Execute each requested tool call in-memory via `LocalToolExecutor`.
                    for tc in &llm_resp.tool_calls {
                        if *cancel.borrow() {
                            return Ok(DriverTurnOutput {
                                final_text: String::new(),
                                resumed,
                                model: model.clone(),
                                thinking_requested: thinking_requested.clone(),
                                thinking_actual: String::new(),
                                blocked_tools,
                                cancelled: true,
                            });
                        }

                        let canonical = canonical_name(&tc.name);
                        let raw_output = if !SUPERVISOR_TOOL_NAMES.contains(&canonical) {
                            blocked_tools.push(tc.name.clone());
                            let _ = event_sink
                                .send(json!({
                                    "type": "session_update",
                                    "session_id": brain_run_id,
                                    "kind": "tool_blocked",
                                    "tool_name": tc.name,
                                    "count": blocked_tools.len(),
                                    "max": input.config.max_blocked_tool_calls.max(1),
                                    "native": false,
                                }))
                                .await;
                            json!({
                                "error": format!("工具 `{}` 不在主管允许白名单中", tc.name)
                            })
                            .to_string()
                        } else {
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

                        context_store.append_tool_output(
                            &conversation_id,
                            epoch.epoch,
                            turn_index,
                            &tc.id,
                            canonical,
                            &raw_output,
                        )?;
                    }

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
            extra_subagent_refs: vec![],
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
        cfg.api_max_steps = 2;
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
}
