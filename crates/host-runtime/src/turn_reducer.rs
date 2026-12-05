use crate::store::SubagentTurn;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum TurnTarget {
    Subagent,
    Direct,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionReadyMeta {
    pub session_id: String,
    pub acp_session_key: Option<String>,
    pub thinking_requested: Option<String>,
    pub thinking_actual: Option<String>,
    pub model_actual: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FinishedMeta {
    pub status: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReducedDelta {
    pub upserted_turns: Vec<SubagentTurn>,
    pub activity: Option<Value>,
    pub session_ready: Option<SessionReadyMeta>,
    pub diff: Option<Value>,
    pub finished: Option<FinishedMeta>,
}

#[derive(Debug, Clone)]
pub struct TurnReducer {
    session_id: String,
    run_id: String,
    target: TurnTarget,
    next_seq: i64,
    turns: HashMap<String, SubagentTurn>,
}

impl TurnReducer {
    pub fn new(session_id: impl Into<String>, run_id: impl Into<String>) -> Self {
        Self::with_target(session_id, run_id, TurnTarget::Subagent)
    }

    pub fn with_target(
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        target: TurnTarget,
    ) -> Self {
        Self::with_start_seq(session_id, run_id, target, 1)
    }

    pub fn with_start_seq(
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        target: TurnTarget,
        start_seq: i64,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            run_id: run_id.into(),
            target,
            next_seq: start_seq.max(1),
            turns: HashMap::new(),
        }
    }

    pub fn target(&self) -> TurnTarget {
        self.target
    }

    pub fn apply(&mut self, event: &Value) -> ReducedDelta {
        if event
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t != "session_update")
        {
            return ReducedDelta::default();
        }
        let kind = event
            .get("kind")
            .or_else(|| event.get("sessionUpdate"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut out = ReducedDelta::default();
        match kind {
            "text_delta" | "text" | "agent_text" => {
                let key = stream_key("agent_text", event);
                if let Some((text, authoritative)) = stream_text(event) {
                    let current = self.upsert_stream(
                        key.clone(),
                        "agent_text",
                        text,
                        authoritative,
                        event,
                    );
                    out.upserted_turns.push(current);
                    self.settle_other_streams(&mut out, Some(&key));
                }
            }
            "thinking_delta" | "thought_delta" | "thinking" | "thought" => {
                let key = stream_key("agent_thought", event);
                if let Some((text, authoritative)) = stream_text(event) {
                    let current = self.upsert_stream(
                        key.clone(),
                        "agent_thought",
                        text,
                        authoritative,
                        event,
                    );
                    out.upserted_turns.push(current);
                    self.settle_other_streams(&mut out, Some(&key));
                }
            }
            "tool_call" | "tool_call_update" => {
                let id = event
                    .get("tool_call_id")
                    .or_else(|| event.get("toolCallId"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("tool");
                let key = format!("tool:{id}");
                let status =
                    event
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or(if kind == "tool_call" {
                            "pending"
                        } else {
                            "running"
                        });
                let turn = self.upsert_value(key, "tool_call", status, event.clone(), Some(id));
                out.upserted_turns.push(turn);
                if kind == "tool_call" {
                    self.settle_other_streams(&mut out, None);
                }
            }
            "plan" => {
                let key = format!(
                    "plan:{}",
                    event
                        .get("run_key")
                        .and_then(Value::as_str)
                        .unwrap_or("default")
                );
                out.upserted_turns.push(self.upsert_value(
                    key,
                    "agent_plan",
                    "done",
                    event.clone(),
                    None,
                ));
            }
            "permission_request" => {
                let id = event
                    .get("request_id")
                    .or_else(|| event.get("permission_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("permission");
                out.upserted_turns.push(self.upsert_value(
                    format!("permission:{id}"),
                    "permission",
                    "pending",
                    event.clone(),
                    Some(id),
                ));
            }
            "permission_resolved" => {
                let id = event
                    .get("request_id")
                    .or_else(|| event.get("permission_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("permission");
                out.upserted_turns.push(self.upsert_value(
                    format!("permission:{id}"),
                    "permission",
                    "done",
                    event.clone(),
                    Some(id),
                ));
            }
            "session_ready" => {
                out.session_ready = Some(SessionReadyMeta {
                    session_id: self.session_id.clone(),
                    acp_session_key: event
                        .get("acp_session_key")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    thinking_requested: event
                        .get("thinking_requested")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    thinking_actual: event
                        .get("thinking_actual")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    model_actual: event
                        .get("model_actual")
                        .or_else(|| event.get("model"))
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                });
            }
            "diff" => out.diff = Some(event.get("diff").cloned().unwrap_or_else(|| event.clone())),
            "activity" => out.activity = Some(event.clone()),
            "prompt_done" => {
                self.settle(
                    &mut out,
                    "completed",
                    event
                        .get("error")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                );
            }
            "error" | "policy_violation" => {
                let error = event
                    .get("error")
                    .and_then(Value::as_str)
                    .or_else(|| event.get("message").and_then(Value::as_str))
                    .map(str::to_owned);
                self.settle(&mut out, "failed", error);
            }
            _ => {}
        }
        out
    }

    pub fn finish(&mut self, status: &str, error: Option<String>) -> ReducedDelta {
        let mut delta = ReducedDelta::default();
        self.settle(&mut delta, status, error);
        delta
    }

    pub fn active_turns(&self) -> Vec<SubagentTurn> {
        self.turns.values().cloned().collect()
    }

    /// 切换到新一段文本/思考或发起工具调用时，将此前仍处于 `streaming` 的文本/思考轮次收口为 `completed`。
    fn settle_other_streams(&mut self, out: &mut ReducedDelta, keep_key: Option<&str>) {
        let ts = now();
        for (k, turn) in self.turns.iter_mut() {
            if keep_key.is_some_and(|keep| keep == k.as_str()) {
                continue;
            }
            if matches!(turn.role.as_str(), "agent_text" | "agent_thought")
                && turn.status == "streaming"
            {
                turn.status = "completed".into();
                turn.updated_at = ts.clone();
                out.upserted_turns.push(turn.clone());
            }
        }
    }

    fn settle(&mut self, out: &mut ReducedDelta, status: &str, error: Option<String>) {
        for turn in self.turns.values_mut() {
            if matches!(
                turn.status.as_str(),
                "streaming" | "running" | "pending" | "in_progress"
            ) {
                turn.status = if turn.role == "permission" && status != "completed" {
                    "cancelled".into()
                } else {
                    status.into()
                };
                turn.updated_at = now();
                out.upserted_turns.push(turn.clone());
            }
        }
        out.finished = Some(FinishedMeta {
            status: status.into(),
            error,
        });
    }

    fn upsert_stream(
        &mut self,
        key: String,
        role: &str,
        text: String,
        authoritative: bool,
        event: &Value,
    ) -> SubagentTurn {
        if let Some(turn) = self.turns.get_mut(&key) {
            let payload = turn.payload.as_object_mut().expect("stream payload object");
            let old = payload
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let next = if authoritative {
                text
            } else {
                format!("{old}{text}")
            };
            payload.insert("text".into(), Value::String(next));
            turn.status = "streaming".into();
            turn.updated_at = now();
            return turn.clone();
        }
        self.upsert_value(
            key,
            role,
            "streaming",
            json!({"text": text, "run_id": self.run_id, "event": event}),
            None,
        )
    }

    fn upsert_value(
        &mut self,
        key: String,
        role: &str,
        status: &str,
        payload: Value,
        event_id: Option<&str>,
    ) -> SubagentTurn {
        if let Some(turn) = self.turns.get_mut(&key) {
            turn.status = status.into();
            turn.payload = merge_payload(&turn.payload, &payload);
            turn.updated_at = now();
            return turn.clone();
        }
        let id = Uuid::new_v4().to_string();
        let mut payload = payload;
        if let Some(event_id) = event_id {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("tool_call_id".into(), json!(event_id));
            }
        }
        let timestamp = now();
        let turn = SubagentTurn {
            id,
            session_id: self.session_id.clone(),
            seq: self.next_seq,
            role: role.into(),
            status: status.into(),
            payload,
            created_at: timestamp.clone(),
            updated_at: timestamp,
        };
        self.next_seq += 1;
        self.turns.insert(key, turn.clone());
        turn
    }
}

fn merge_payload(old: &Value, new: &Value) -> Value {
    let (Some(a), Some(b)) = (old.as_object(), new.as_object()) else {
        return new.clone();
    };
    let mut merged = a.clone();
    for (k, v) in b {
        merged.insert(k.clone(), v.clone());
    }
    Value::Object(merged)
}

fn stream_key(role: &str, event: &Value) -> String {
    event
        .get("turn_key")
        .and_then(Value::as_str)
        .map(|key| format!("{role}:{key}"))
        .unwrap_or_else(|| role.to_owned())
}

fn stream_text(event: &Value) -> Option<(String, bool)> {
    if let Some(delta) = event
        .get("delta")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some((delta.to_owned(), false));
    }
    if let Some(text) = event.get("text").and_then(Value::as_str) {
        let authoritative = event.get("turn_key").is_some()
            || event
                .get("replace")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            || !event
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .contains("delta");
        return Some((text.to_owned(), authoritative));
    }
    None
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn merges_stream_and_settles() {
        let mut r = TurnReducer::new("s", "r");
        let a = r.apply(&json!({"type":"session_update","kind":"text_delta","text":"hi"}));
        assert_eq!(a.upserted_turns[0].role, "agent_text");
        let b = r.apply(&json!({"type":"session_update","kind":"text_delta","text":"!"}));
        assert_eq!(b.upserted_turns[0].payload["text"], "hi!");
        let c = r.apply(&json!({"type":"session_update","kind":"prompt_done"}));
        assert_eq!(c.finished.unwrap().status, "completed");
        assert_eq!(c.upserted_turns[0].status, "completed");
    }
    #[test]
    fn tool_updates_same_turn_and_errors_cancel_permissions() {
        let mut r = TurnReducer::new("s", "r");
        let a = r.apply(&json!({"kind":"tool_call","tool_call_id":"x","title":"run"}));
        let b = r.apply(&json!({"kind":"tool_call_update","tool_call_id":"x","status":"completed","output":"ok"}));
        assert_eq!(a.upserted_turns[0].id, b.upserted_turns[0].id);
        r.apply(&json!({"kind":"permission_request","request_id":"p"}));
        let c = r.apply(&json!({"kind":"error","error":"boom"}));
        assert!(c
            .upserted_turns
            .iter()
            .any(|t| t.role == "permission" && t.status == "cancelled"));
    }

    #[test]
    fn authoritative_text_replaces_delta_and_turn_key_rotates() {
        let mut r = TurnReducer::new("s", "r");
        r.apply(&json!({"kind":"text_delta","delta":"a"}));
        r.apply(&json!({"kind":"text_delta","delta":"b"}));
        let replaced = r.apply(&json!({"kind":"text","text":"server total"}));
        assert_eq!(replaced.upserted_turns[0].payload["text"], "server total");
        let rotated = r.apply(&json!({"kind":"text_delta","turn_key":"2","delta":"next"}));
        assert_eq!(rotated.upserted_turns[0].payload["text"], "next");
        assert_ne!(replaced.upserted_turns[0].id, rotated.upserted_turns[0].id);
        assert!(
            rotated
                .upserted_turns
                .iter()
                .any(|t| t.id == replaced.upserted_turns[0].id && t.status == "completed"),
            "previous streaming turn should settle on key rotation"
        );
    }

    #[test]
    fn switching_to_tool_or_thought_settles_previous_streaming_turn() {
        let mut r = TurnReducer::new("s", "r");
        let t1 = r.apply(&json!({"kind":"text_delta","turn_key":"k1","delta":"hello"}));
        assert_eq!(t1.upserted_turns[0].status, "streaming");
        let th = r.apply(&json!({"kind":"thought_delta","turn_key":"th1","delta":"hmm"}));
        assert_eq!(th.upserted_turns[0].status, "streaming");
        assert!(th
            .upserted_turns
            .iter()
            .any(|t| t.id == t1.upserted_turns[0].id && t.status == "completed"));
        let tc = r.apply(&json!({"kind":"tool_call","tool_call_id":"tc1","title":"read"}));
        assert!(tc
            .upserted_turns
            .iter()
            .any(|t| t.id == th.upserted_turns[0].id && t.status == "completed"));
    }
}
