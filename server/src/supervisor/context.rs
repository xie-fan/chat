//! L0-L3 纯函数固定预算上下文打包器。
//! 主管每次唤醒冷启动（`session/new`），依赖本模块按确定性预算拼装上下文并记录输入哈希。

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

const L0_PROFILE_BUDGET: usize = 4_000;
const L1_ORIGIN_BUDGET: usize = 400;
const L1_TOTAL_BUDGET: usize = 5_000;
const L2_TOTAL_BUDGET: usize = 5_000;
const MAX_TOTAL_BUDGET: usize = 16_000;

#[derive(Debug, Clone)]
pub struct ContextTaskItem {
    pub id: String,
    pub title: String,
    pub state: String,
    pub hop_depth: i32,
    pub origin_prompt: String,
    pub plan_json: Value,
    pub progress_json: Value,
    pub handover_json: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct ContextEventItem {
    pub seq: i64,
    pub event_type: String,
    pub payload: Value,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct ContextInput<'a> {
    pub supervisor_name: &'a str,
    pub supervisor_username: &'a str,
    pub host_name: &'a str,
    pub host_online: bool,
    pub conversation_id: &'a str,
    pub source_kind: &'a str,
    pub profile_version: i32,
    pub profile_md: &'a str,
    pub tasks: &'a [ContextTaskItem],
    pub events: &'a [ContextEventItem],
}

#[derive(Debug, Clone, Serialize)]
pub struct BuiltContext {
    pub prompt: String,
    pub covered_seq_from: Option<i64>,
    pub covered_seq_to: Option<i64>,
    pub input_hash: String,
    pub char_budget: usize,
    pub generated_at: DateTime<Utc>,
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(14);
    let prefix: String = s.chars().take(keep).collect();
    format!("{prefix}…[truncated]")
}

pub fn build_wakeup_context(input: &ContextInput<'_>) -> BuiltContext {
    let mut out = String::with_capacity(4096);

    out.push_str(&format!(
        "# Machine Supervisor Wakeup\n\
         - Supervisor: {} (@{})\n\
         - Host: {} (online={})\n\
         - Target conversation_id: {}\n\
         - Source kind: {}\n\n\
         ## Hard Rules\n\
         1. Your final text response is stored ONLY in internal reasoning drawer; it is NEVER sent to chat.\n\
         2. To message humans in chat, you MUST explicitly call `post_message` (max 5 per wakeup).\n\
         3. For silent cron/monitor checks with nothing anomalous, finish without calling `post_message`.\n\
         4. Never attempt direct filesystem or terminal access; delegate execution via `dispatch_worker` / `followup_worker`.\n\
         5. Never approve permissions yourself; summarize risk via `post_message` and let humans approve.\n\n",
        input.supervisor_name,
        input.supervisor_username,
        input.host_name,
        input.host_online,
        input.conversation_id,
        input.source_kind,
    ));

    // L0: HOST.md (human-authored versioned profile)
    out.push_str(&format!("## L0 Host Profile (HOST.md v{})\n", input.profile_version));
    let prof = input.profile_md.trim();
    if prof.is_empty() {
        out.push_str("(empty)\n\n");
    } else {
        out.push_str(&truncate_chars(prof, L0_PROFILE_BUDGET));
        out.push_str("\n\n");
    }

    // L1: Task ledger summary (verbatim origin prompt capped, plan, progress, deterministic facts)
    out.push_str("## L1 Task Ledger\n");
    if input.tasks.is_empty() {
        out.push_str("(no active or recent tasks)\n\n");
    } else {
        let mut l1 = String::new();
        for t in input.tasks {
            let mut block = format!(
                "- [{}] id={} hop={} title={}\n  origin: {}\n",
                t.state,
                t.id,
                t.hop_depth,
                truncate_chars(&t.title, 120),
                truncate_chars(&t.origin_prompt, L1_ORIGIN_BUDGET),
            );
            if let Some(arr) = t.plan_json.as_array().filter(|a| !a.is_empty()) {
                let done = arr.iter().filter(|x| x["state"] == "done").count();
                block.push_str(&format!("  plan: {done}/{} done\n", arr.len()));
            }
            if let Some(arr) = t.progress_json.as_array().filter(|a| !a.is_empty()) {
                if let Some(last) = arr.last() {
                    block.push_str(&format!(
                        "  last_progress: [{}] {}\n",
                        last["kind"].as_str().unwrap_or("info"),
                        truncate_chars(last["summary"].as_str().unwrap_or(""), 180)
                    ));
                }
            }
            if let Some(ho) = &t.handover_json {
                let compact = ho.to_string();
                block.push_str(&format!("  handover: {}\n", truncate_chars(&compact, 500)));
            }
            if l1.chars().count() + block.chars().count() > L1_TOTAL_BUDGET {
                l1.push_str("…[more tasks omitted; use get_task]\n");
                break;
            }
            l1.push_str(&block);
        }
        out.push_str(&l1);
        out.push('\n');
    }

    // L2: Pending events batch
    out.push_str("## L2 Pending Events\n");
    let mut seq_from: Option<i64> = None;
    let mut seq_to: Option<i64> = None;
    let mut l2 = String::new();
    for ev in input.events {
        seq_from = Some(seq_from.map_or(ev.seq, |cur| cur.min(ev.seq)));
        seq_to = Some(seq_to.map_or(ev.seq, |cur| cur.max(ev.seq)));
        let line = format!(
            "- seq={} type={} at={} payload={}\n",
            ev.seq,
            ev.event_type,
            ev.created_at.to_rfc3339(),
            truncate_chars(&ev.payload.to_string(), 900),
        );
        if l2.chars().count() + line.chars().count() > L2_TOTAL_BUDGET {
            l2.push_str("…[event batch capped]\n");
            break;
        }
        l2.push_str(&line);
    }
    if l2.is_empty() {
        out.push_str("(none)\n\n");
    } else {
        out.push_str(&l2);
        out.push('\n');
    }

    // L3 pointer
    out.push_str(
        "## L3 On-Demand Inspection\n\
         Use `get_capabilities`, `get_task`, `get_task_turns`, and `get_task_diff` to inspect live worker details.\n",
    );

    let prompt = truncate_chars(&out, MAX_TOTAL_BUDGET);
    let mut hasher = Sha256::new();
    hasher.update(prompt.as_bytes());
    let input_hash = hex::encode(hasher.finalize());

    BuiltContext {
        char_budget: prompt.chars().count(),
        prompt,
        covered_seq_from: seq_from,
        covered_seq_to: seq_to,
        input_hash,
        generated_at: Utc::now(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn context_pack_is_bounded_utf8_safe_and_deterministic() {
        let huge_profile = "中".repeat(10_000);
        let events = vec![
            ContextEventItem {
                seq: 3,
                event_type: "user_message".into(),
                payload: json!({ "sender": "alice", "content": "跑测试" }),
                created_at: DateTime::parse_from_rfc3339("2026-12-04T00:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
            },
            ContextEventItem {
                seq: 4,
                event_type: "worker_completed".into(),
                payload: json!({ "task_id": "t1" }),
                created_at: DateTime::parse_from_rfc3339("2026-12-04T00:01:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
            },
        ];
        let input = ContextInput {
            supervisor_name: "DevBox 主管",
            supervisor_username: "sup_devbox",
            host_name: "devbox",
            host_online: true,
            conversation_id: "c1",
            source_kind: "chat",
            profile_version: 2,
            profile_md: &huge_profile,
            tasks: &[],
            events: &events,
        };
        let a = build_wakeup_context(&input);
        let b = build_wakeup_context(&input);
        assert_eq!(a.input_hash, b.input_hash);
        assert_eq!(a.covered_seq_from, Some(3));
        assert_eq!(a.covered_seq_to, Some(4));
        assert!(a.char_budget <= MAX_TOTAL_BUDGET);
        assert!(a.prompt.contains("post_message"));
        assert!(a.prompt.contains("[truncated]"));
    }
}
