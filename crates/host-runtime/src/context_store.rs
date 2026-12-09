//! Prompt-cache-friendly append-only conversation context store (`ContextStore`)
//! and pluggable compaction strategy (`CompactionPolicy`).
//!
//! Design invariants:
//! 1. Each `conversation_id` has an active `epoch` (1, 2, ...).
//! 2. Within an epoch, the prefix `[static System Prompt + optional summary_prefix, ...existing turns]`
//!    is strictly append-only and byte-identical across turns so LLM prompt caching hits reliably.
//! 3. Oversized tool outputs are truncated ONCE at write time before persisting to SQLite.
//! 4. `CompactionPolicy` + `supervisor_compaction_drafts` reserve the hook and schema for future
//!    async staged rolling compaction without changing `DirectApiDriver`'s agent loop.

use crate::llm_provider::{LlmMessage, LlmRole, LlmToolCall};
use crate::store::HostStore;
use chrono::Utc;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use uuid::Uuid;

pub const DEFAULT_MAX_TOOL_OUTPUT_CHARS: usize = 12_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextEpoch {
    pub conversation_id: String,
    pub epoch: i64,
    pub system_prompt: String,
    pub system_prompt_hash: String,
    pub tools_hash: String,
    pub summary_prefix: Option<String>,
    pub is_new: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionDraft {
    pub id: String,
    pub conversation_id: String,
    pub source_epoch: i64,
    pub from_turn: i64,
    pub to_turn: i64,
    pub summary_text: String,
    pub status: String, // "pending" | "staged" | "applied" | "discarded"
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionSnapshot {
    pub conversation_id: String,
    pub epoch: i64,
    pub turn_count: i64,
    pub message_count: usize,
    pub approx_tokens: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactionAction {
    None,
    /// Stage an async summary draft covering `[from_turn, to_turn]` without mutating the live prefix.
    StageDraft { from_turn: i64, to_turn: i64 },
    /// Atomically swap staged drafts into a new epoch.
    SwapEpoch,
}

/// Pluggable compaction strategy evaluated after turns complete.
pub trait CompactionPolicy: Send + Sync {
    fn evaluate(&self, snapshot: &CompactionSnapshot) -> CompactionAction;
}

/// V1 no-op compaction policy: preserves the append-only prefix indefinitely.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopCompactionPolicy;

impl CompactionPolicy for NoopCompactionPolicy {
    fn evaluate(&self, _snapshot: &CompactionSnapshot) -> CompactionAction {
        CompactionAction::None
    }
}

pub fn sha256_hex(input: &str) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    hex::encode(h.finalize())
}

/// Single-pass UTF-8-safe truncation of oversized tool outputs at write time.
/// Preserves the head (70%) and tail (25%) with an explicit omission marker in the middle.
pub fn truncate_tool_output(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let total_chars = raw.chars().count();
    if total_chars <= max_chars {
        return raw.to_string();
    }
    if max_chars < 64 {
        return raw.chars().take(max_chars).collect();
    }
    let head_budget = (max_chars * 70) / 100;
    let tail_budget = (max_chars * 25) / 100;
    let omitted = total_chars.saturating_sub(head_budget + tail_budget);

    let head: String = raw.chars().take(head_budget).collect();
    let tail: String = raw
        .chars()
        .skip(total_chars.saturating_sub(tail_budget))
        .collect();
    format!("{head}\n...[truncated {omitted} chars]...\n{tail}")
}

fn estimate_tokens(msg: &LlmMessage) -> i64 {
    let mut chars = msg.content.as_deref().map(str::len).unwrap_or(0)
        + msg.reasoning_content.as_deref().map(str::len).unwrap_or(0);
    for tc in &msg.tool_calls {
        chars += tc.name.len() + tc.arguments.len() + tc.id.len();
    }
    ((chars / 4).max(1)) as i64
}

/// Append-only SQLite-backed conversation context store for `DirectApiDriver`.
pub struct ContextStore {
    store: Arc<HostStore>,
    max_tool_output_chars: usize,
}

impl ContextStore {
    pub fn new(store: Arc<HostStore>) -> Self {
        Self {
            store,
            max_tool_output_chars: DEFAULT_MAX_TOOL_OUTPUT_CHARS,
        }
    }

    pub fn with_max_tool_output_chars(mut self, max_chars: usize) -> Self {
        self.max_tool_output_chars = max_chars.max(64);
        self
    }

    pub fn max_tool_output_chars(&self) -> usize {
        self.max_tool_output_chars
    }

    /// Ensures an active epoch exists for `conversation_id`.
    /// Reuses the current active epoch if and only if `system_prompt_hash` and `tools_hash` match,
    /// guaranteeing a byte-identical prompt prefix across turns.
    pub fn ensure_epoch(
        &self,
        conversation_id: &str,
        system_prompt: &str,
        tools_hash: &str,
    ) -> Result<ContextEpoch, String> {
        let sys_hash = sha256_hex(system_prompt);
        let conn = self.store.conn.lock().expect("host store mutex poisoned");
        let active: Option<(i64, String, String, String, Option<String>)> = conn
            .query_row(
                "SELECT epoch, system_prompt, system_prompt_hash, tools_hash, summary_prefix
                 FROM supervisor_context_epochs
                 WHERE conversation_id = ?1 AND status = 'active'
                 ORDER BY epoch DESC
                 LIMIT 1",
                [conversation_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;

        if let Some((epoch, existing_sys, existing_sys_hash, existing_tools_hash, summary_prefix)) =
            active
        {
            if existing_sys_hash == sys_hash && existing_tools_hash == tools_hash {
                return Ok(ContextEpoch {
                    conversation_id: conversation_id.to_string(),
                    epoch,
                    system_prompt: existing_sys,
                    system_prompt_hash: existing_sys_hash,
                    tools_hash: existing_tools_hash,
                    summary_prefix,
                    is_new: false,
                });
            }
        }

        let max_epoch: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(epoch), 0) FROM supervisor_context_epochs WHERE conversation_id = ?1",
                [conversation_id],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        let next_epoch = max_epoch + 1;
        let now = Utc::now().to_rfc3339();
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE supervisor_context_epochs
             SET status = 'superseded', updated_at = ?2
             WHERE conversation_id = ?1 AND status = 'active'",
            params![conversation_id, now],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO supervisor_context_epochs(
                conversation_id, epoch, system_prompt, system_prompt_hash, tools_hash,
                summary_prefix, status, created_at, updated_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, NULL, 'active', ?6, ?6)",
            params![
                conversation_id,
                next_epoch,
                system_prompt,
                sys_hash,
                tools_hash,
                now
            ],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;

        Ok(ContextEpoch {
            conversation_id: conversation_id.to_string(),
            epoch: next_epoch,
            system_prompt: system_prompt.to_string(),
            system_prompt_hash: sys_hash,
            tools_hash: tools_hash.to_string(),
            summary_prefix: None,
            is_new: true,
        })
    }

    /// Marks any active epoch for `conversation_id` as superseded so the next turn starts cleanly.
    pub fn invalidate_conversation(&self, conversation_id: &str) -> Result<(), String> {
        let now = Utc::now().to_rfc3339();
        let conn = self.store.conn.lock().expect("host store mutex poisoned");
        conn.execute(
            "UPDATE supervisor_context_epochs
             SET status = 'superseded', updated_at = ?2
             WHERE conversation_id = ?1 AND status = 'active'",
            params![conversation_id, now],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Returns the next 1-based user turn index for `(conversation_id, epoch)`.
    pub fn next_turn_index(&self, conversation_id: &str, epoch: i64) -> Result<i64, String> {
        let conn = self.store.conn.lock().expect("host store mutex poisoned");
        let max_turn: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(turn_index), 0)
                 FROM supervisor_context_messages
                 WHERE conversation_id = ?1 AND epoch = ?2",
                params![conversation_id, epoch],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        Ok(max_turn + 1)
    }

    /// Appends a single message to `(conversation_id, epoch)`.
    /// If `msg.role == LlmRole::Tool`, applies single-pass truncation before persisting.
    pub fn append_message(
        &self,
        conversation_id: &str,
        epoch: i64,
        turn_index: i64,
        msg: LlmMessage,
    ) -> Result<i64, String> {
        self.append_messages(conversation_id, epoch, turn_index, vec![msg])
    }

    /// Atomically appends a batch of messages to `(conversation_id, epoch)` in a single transaction.
    /// Ensures an `assistant(tool_calls)` message and all its matching `tool` results are either
    /// committed together or not at all.
    pub fn append_messages(
        &self,
        conversation_id: &str,
        epoch: i64,
        turn_index: i64,
        msgs: Vec<LlmMessage>,
    ) -> Result<i64, String> {
        if msgs.is_empty() {
            return Ok(0);
        }
        let now = Utc::now().to_rfc3339();
        let conn = self.store.conn.lock().expect("host store mutex poisoned");
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        let mut next_seq: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(seq), 0)
                 FROM supervisor_context_messages
                 WHERE conversation_id = ?1 AND epoch = ?2",
                params![conversation_id, epoch],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        for mut msg in msgs {
            if msg.role == LlmRole::Tool {
                if let Some(content) = msg.content.as_deref() {
                    msg.content = Some(truncate_tool_output(content, self.max_tool_output_chars));
                }
            }
            let approx_tokens = estimate_tokens(&msg);
            let tool_calls_json = if msg.tool_calls.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&msg.tool_calls).map_err(|e| e.to_string())?)
            };
            let reasoning_content = msg.reasoning_content.filter(|s| !s.is_empty());
            next_seq += 1;
            tx.execute(
                "INSERT INTO supervisor_context_messages(
                    conversation_id, epoch, seq, turn_index, role, content, reasoning_content,
                    tool_calls_json, tool_call_id, tool_name, approx_tokens, created_at
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    conversation_id,
                    epoch,
                    next_seq,
                    turn_index,
                    msg.role.as_str(),
                    msg.content,
                    reasoning_content,
                    tool_calls_json,
                    msg.tool_call_id,
                    msg.name,
                    approx_tokens,
                    now,
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(next_seq)
    }

    /// Convenience helper for appending a tool result with single-pass write-time truncation.
    pub fn append_tool_output(
        &self,
        conversation_id: &str,
        epoch: i64,
        turn_index: i64,
        tool_call_id: &str,
        tool_name: &str,
        raw_output: &str,
    ) -> Result<i64, String> {
        let truncated = truncate_tool_output(raw_output, self.max_tool_output_chars);
        self.append_message(
            conversation_id,
            epoch,
            turn_index,
            LlmMessage::tool(tool_call_id, Some(tool_name.to_string()), truncated),
        )
    }

    /// Reconstructs the full message list `[System, (optional compacted summary), ...messages]`
    /// in strict append-only order so the prefix stays immutable across turns.
    pub fn load_messages(&self, conversation_id: &str, epoch: i64) -> Result<Vec<LlmMessage>, String> {
        let conn = self.store.conn.lock().expect("host store mutex poisoned");
        let (system_prompt, summary_prefix): (String, Option<String>) = conn
            .query_row(
                "SELECT system_prompt, summary_prefix
                 FROM supervisor_context_epochs
                 WHERE conversation_id = ?1 AND epoch = ?2",
                params![conversation_id, epoch],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| format!("读取上下文 epoch 失败：{e}"))?;

        let mut out = Vec::new();
        let full_system = match summary_prefix.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(summary) => format!("{system_prompt}\n\n## 历史对话摘要\n{summary}"),
            None => system_prompt,
        };
        out.push(LlmMessage::system(full_system));

        let mut stmt = conn
            .prepare(
                "SELECT role, content, reasoning_content, tool_calls_json, tool_call_id, tool_name
                 FROM supervisor_context_messages
                 WHERE conversation_id = ?1 AND epoch = ?2
                 ORDER BY seq ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![conversation_id, epoch], |r| {
                let role_str: String = r.get(0)?;
                let content: Option<String> = r.get(1)?;
                let reasoning_content: Option<String> = r.get(2)?;
                let tc_json: Option<String> = r.get(3)?;
                let tool_call_id: Option<String> = r.get(4)?;
                let name: Option<String> = r.get(5)?;
                let tool_calls: Vec<LlmToolCall> = tc_json
                    .as_deref()
                    .and_then(|raw| serde_json::from_str(raw).ok())
                    .unwrap_or_default();
                Ok(LlmMessage {
                    role: LlmRole::parse(&role_str),
                    content,
                    reasoning_content,
                    tool_calls,
                    tool_call_id,
                    name,
                })
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            out.push(row.map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    /// Computes a lightweight snapshot of the active epoch for `CompactionPolicy::evaluate`.
    pub fn snapshot(&self, conversation_id: &str, epoch: i64) -> Result<CompactionSnapshot, String> {
        let conn = self.store.conn.lock().expect("host store mutex poisoned");
        let (turn_count, message_count, approx_tokens): (i64, i64, i64) = conn
            .query_row(
                "SELECT COALESCE(MAX(turn_index), 0), COUNT(*), COALESCE(SUM(approx_tokens), 0)
                 FROM supervisor_context_messages
                 WHERE conversation_id = ?1 AND epoch = ?2",
                params![conversation_id, epoch],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|e| e.to_string())?;
        Ok(CompactionSnapshot {
            conversation_id: conversation_id.to_string(),
            epoch,
            turn_count,
            message_count: message_count.max(0) as usize,
            approx_tokens: approx_tokens.max(0) as usize,
        })
    }

    /// Persists a staged compaction summary draft (reserved for future async rolling compaction).
    pub fn upsert_compaction_draft(
        &self,
        conversation_id: &str,
        source_epoch: i64,
        from_turn: i64,
        to_turn: i64,
        summary_text: &str,
        status: &str,
    ) -> Result<CompactionDraft, String> {
        let id = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        let conn = self.store.conn.lock().expect("host store mutex poisoned");
        conn.execute(
            "INSERT INTO supervisor_compaction_drafts(
                id, conversation_id, source_epoch, from_turn, to_turn, summary_text,
                status, created_at, updated_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
            params![
                id,
                conversation_id,
                source_epoch,
                from_turn,
                to_turn,
                summary_text,
                status,
                now
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(CompactionDraft {
            id,
            conversation_id: conversation_id.to_string(),
            source_epoch,
            from_turn,
            to_turn,
            summary_text: summary_text.to_string(),
            status: status.to_string(),
            created_at: now.clone(),
            updated_at: now,
        })
    }

    pub fn list_staged_drafts(
        &self,
        conversation_id: &str,
        source_epoch: i64,
    ) -> Result<Vec<CompactionDraft>, String> {
        let conn = self.store.conn.lock().expect("host store mutex poisoned");
        let mut stmt = conn
            .prepare(
                "SELECT id, conversation_id, source_epoch, from_turn, to_turn, summary_text, status, created_at, updated_at
                 FROM supervisor_compaction_drafts
                 WHERE conversation_id = ?1 AND source_epoch = ?2 AND status = 'staged'
                 ORDER BY from_turn ASC, to_turn ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![conversation_id, source_epoch], |r| {
                Ok(CompactionDraft {
                    id: r.get(0)?,
                    conversation_id: r.get(1)?,
                    source_epoch: r.get(2)?,
                    from_turn: r.get(3)?,
                    to_turn: r.get(4)?,
                    summary_text: r.get(5)?,
                    status: r.get(6)?,
                    created_at: r.get(7)?,
                    updated_at: r.get(8)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn append_only_persistence_and_prefix_stability() {
        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let ctx = ContextStore::new(store);

        let sys = "Static system prompt";
        let tools_hash = sha256_hex("[{\"name\":\"post_message\"}]");

        // Turn 1: creates epoch 1
        let ep1 = ctx.ensure_epoch("conv-1", sys, &tools_hash).unwrap();
        assert_eq!(ep1.epoch, 1);
        assert!(ep1.is_new);

        let t1 = ctx.next_turn_index("conv-1", ep1.epoch).unwrap();
        assert_eq!(t1, 1);
        ctx.append_message("conv-1", ep1.epoch, t1, LlmMessage::user("hello"))
            .unwrap();
        ctx.append_message(
            "conv-1",
            ep1.epoch,
            t1,
            LlmMessage::assistant(Some("hi there".into()), vec![]),
        )
        .unwrap();
        let msgs_after_t1 = ctx.load_messages("conv-1", ep1.epoch).unwrap();
        assert_eq!(msgs_after_t1.len(), 3);

        // Turn 2 with identical static system prompt & tools_hash: reuses epoch 1 and preserves exact prefix!
        let ep2 = ctx.ensure_epoch("conv-1", sys, &tools_hash).unwrap();
        assert_eq!(ep2.epoch, 1);
        assert!(!ep2.is_new);
        let t2 = ctx.next_turn_index("conv-1", ep2.epoch).unwrap();
        assert_eq!(t2, 2);
        ctx.append_message("conv-1", ep2.epoch, t2, LlmMessage::user("second turn"))
            .unwrap();
        let msgs_after_t2 = ctx.load_messages("conv-1", ep2.epoch).unwrap();
        assert_eq!(msgs_after_t2.len(), 4);
        assert_eq!(
            &msgs_after_t2[..3],
            &msgs_after_t1[..],
            "immutable prefix must remain byte-identical across turns"
        );

        // System prompt change bumps epoch cleanly
        let ep3 = ctx
            .ensure_epoch("conv-1", "Updated system prompt", &tools_hash)
            .unwrap();
        assert_eq!(ep3.epoch, 2);
        assert!(ep3.is_new);
        let msgs_ep2 = ctx.load_messages("conv-1", ep3.epoch).unwrap();
        assert_eq!(msgs_ep2.len(), 1);
        assert_eq!(
            msgs_ep2[0].content.as_deref(),
            Some("Updated system prompt")
        );

        // Invalidation forces a new epoch on next ensure_epoch
        ctx.invalidate_conversation("conv-1").unwrap();
        let ep4 = ctx
            .ensure_epoch("conv-1", "Updated system prompt", &tools_hash)
            .unwrap();
        assert_eq!(ep4.epoch, 3);
        assert!(ep4.is_new);
    }

    #[test]
    fn truncates_oversized_tool_output_once_at_write_time() {
        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let ctx = ContextStore::new(store).with_max_tool_output_chars(200);

        let ep = ctx.ensure_epoch("conv-trunc", "sys", "th").unwrap();
        let huge = format!("HEAD-{}--TAIL", "中文输出".repeat(150));
        ctx.append_tool_output("conv-trunc", ep.epoch, 1, "call_1", "read_subagent_output", &huge)
            .unwrap();

        let msgs = ctx.load_messages("conv-trunc", ep.epoch).unwrap();
        assert_eq!(msgs.len(), 2);
        let saved = msgs[1].content.as_deref().unwrap();
        assert!(saved.starts_with("HEAD-"), "should preserve head");
        assert!(saved.ends_with("--TAIL"), "should preserve tail");
        assert!(saved.contains("...[truncated "), "should include omission marker");
        assert!(
            saved.chars().count() < huge.chars().count(),
            "saved output must be truncated"
        );
    }

    #[test]
    fn compaction_drafts_schema_and_noop_policy() {
        let dir = tempdir().unwrap();
        let store = Arc::new(HostStore::open(dir.path()).unwrap());
        let ctx = ContextStore::new(store);
        let ep = ctx.ensure_epoch("conv-c", "sys", "th").unwrap();
        ctx.upsert_compaction_draft("conv-c", ep.epoch, 1, 15, "Summary 1-15", "staged")
            .unwrap();
        let drafts = ctx.list_staged_drafts("conv-c", ep.epoch).unwrap();
        assert_eq!(drafts.len(), 1);
        assert_eq!(drafts[0].from_turn, 1);
        assert_eq!(drafts[0].to_turn, 15);
        assert_eq!(drafts[0].summary_text, "Summary 1-15");

        let snap = ctx.snapshot("conv-c", ep.epoch).unwrap();
        assert_eq!(NoopCompactionPolicy.evaluate(&snap), CompactionAction::None);
    }
}
