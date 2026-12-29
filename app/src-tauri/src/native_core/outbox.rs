//! 每个待发项都先持久化，再交给当前连接。重试沿用 client_msg_id，单次请求另有 request_id。
use super::{store::Store, Account};
use host_runtime::chrono::Utc;
use serde_json::{json, Value};
use std::collections::HashSet;
use uuid::Uuid;

const MAX_ATTEMPTS: u64 = 5;
const ACK_MS: i64 = 10_000;

pub fn now() -> i64 {
    Utc::now().timestamp_millis()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn frame(item: &Value) -> Value {
    let mut frame = json!({
        "type":"send_message", "conversation_id":item["convId"],"client_msg_id":item["clientMsgId"],
        "request_id":item["requestId"],"content":item["content"],"reply_to_id":item["replyToId"],
        "ai_context":item["aiContext"],"kind":item["kind"]
    });
    let field = if item["reuse"] == true {
        "reuse_attachment_id"
    } else {
        "attachment_id"
    };
    if !item["attachment"]["id"].is_null() {
        frame[field] = item["attachment"]["id"].clone();
    }
    frame
}

fn failure(item: &mut Value, message: &str, reuse: bool) -> Value {
    item["status"] = json!("failed");
    item["error"] = json!(message);
    item["optimistic"]["send_error"] = json!(message);
    json!({"event":"failed", "id":item["clientMsgId"],"message":message,"reuse":reuse})
}

pub struct Batch {
    pub frames: Vec<Value>,
    pub events: Vec<Value>,
    pub next: Option<i64>,
}

pub fn due(store: &Store, account: &Account, connected_at: i64, now: i64) -> Result<Batch, String> {
    let mut batch = Batch {
        frames: vec![],
        events: vec![],
        next: None,
    };
    let mut blocked = HashSet::new();
    for mut item in store.pending(account)? {
        let conv = text(&item["convId"]).to_owned();
        if item["status"] == "failed" || blocked.contains(&conv) {
            continue;
        }
        if item["stagedLocalPath"].is_string() {
            blocked.insert(conv);
            continue;
        }
        let id = text(&item["clientMsgId"]).to_owned();
        let attempts = item["attemptCount"].as_u64().unwrap_or(0);
        let mut deadline = item["deadline"].as_i64().unwrap_or(0);
        let sending = item["status"] == "sending";
        let disconnected = sending && item["sentAt"].as_i64().unwrap_or(0) < connected_at;
        if sending && (disconnected || deadline <= now) && item["probed"] == true {
            batch
                .events
                .push(failure(&mut item, "发送超时，请重试", false));
            store.save_item(account, &id, &item)?;
            continue;
        }
        if disconnected {
            // 上一个连接结果未知，立即以原幂等键确认。
            deadline = 0;
        } else if sending && deadline <= now {
            item["status"] = json!("backoff");
            deadline = now + backoff(attempts);
            item["deadline"] = json!(deadline);
            store.save_item(account, &id, &item)?;
        }
        if deadline <= now {
            if attempts >= MAX_ATTEMPTS {
                item["probed"] = json!(true)
            }
            item["status"] = json!("sending");
            item["attemptCount"] = json!((attempts + 1).min(MAX_ATTEMPTS));
            item["requestId"] = json!(Uuid::new_v4());
            item["sentAt"] = json!(now);
            deadline = now + ACK_MS;
            item["deadline"] = json!(deadline);
            store.save_item(account, &id, &item)?;
            batch.frames.push(frame(&item));
        }
        batch.next = Some(batch.next.map_or(deadline, |old| old.min(deadline)));
    }
    Ok(batch)
}

fn backoff(attempts: u64) -> i64 {
    1000 << attempts.saturating_sub(1).min(4)
}

pub fn handle_error(
    store: &Store,
    account: &Account,
    frame: &Value,
) -> Result<Option<Value>, String> {
    let request = text(&frame["request_id"]);
    let client = text(&frame["client_msg_id"]);
    let Some(mut item) = store.pending(account)?.into_iter().find(|item| {
        if !request.is_empty() {
            item["requestId"] == request
        } else {
            !client.is_empty() && item["clientMsgId"] == client
        }
    }) else {
        return Ok(None);
    };
    let id = text(&item["clientMsgId"]).to_owned();
    let code = text(&frame["code"]);
    if item["reuse"] == true && matches!(code, "attachment_expired" | "forbidden" | "bad_request") {
        store.remove_item(account, &id)?;
        return Ok(Some(failure(&mut item, "附件已过期", true)));
    }
    let reason = match code {
        "bad_message" | "bad_request" => "内容不合法（1–4000 字）",
        "forbidden" => "没有权限",
        "not_friends" => "对方已不是你的好友",
        "bad_attachment" => "附件无效",
        "attachment_expired" => "附件已过期",
        "not_found" => "会话不存在",
        "bad_frame" => "客户端版本过旧",
        _ if item["attemptCount"].as_u64().unwrap_or_default() >= MAX_ATTEMPTS => {
            frame["message"].as_str().unwrap_or("发送失败，请重试")
        }
        _ => {
            item["status"] = json!("backoff");
            item["deadline"] =
                json!(now() + backoff(item["attemptCount"].as_u64().unwrap_or_default()));
            item["requestId"] = Value::Null;
            store.save_item(account, &id, &item)?;
            return Ok(None);
        }
    };
    let event = failure(&mut item, reason, false);
    store.save_item(account, &id, &item)?;
    Ok(Some(event))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_disconnects_exhaust_one_final_probe() {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let account = Account {
            server: "http://localhost".into(),
            user_id: "a".into(),
        };
        let item = json!({"clientMsgId":"id","convId":"c","optimistic":{}});
        store.save_item(&account, "id", &item).unwrap();
        for clock in 1..=MAX_ATTEMPTS as i64 + 1 {
            assert_eq!(due(&store, &account, clock, clock).unwrap().frames.len(), 1);
        }
        let expired = due(&store, &account, 100, 100).unwrap();
        assert!(expired.frames.is_empty());
        assert_eq!(expired.events.len(), 1);
        assert_eq!(store.pending(&account).unwrap()[0]["status"], "failed");
    }

    #[test]
    fn replays_unknown_outcome_and_rejects_superseded_errors() {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let account = Account {
            server: "http://localhost".into(),
            user_id: "a".into(),
        };
        let item = json!({"clientMsgId":"id","convId":"c","content":"hello","optimistic":{}});
        store.save_item(&account, "id", &item).unwrap();
        let first = due(&store, &account, 10, 11).unwrap().frames.remove(0);
        assert!(due(&store, &account, 10, 12).unwrap().frames.is_empty());
        let retry = due(&store, &account, 13, 14).unwrap().frames.remove(0);
        assert_eq!(first["client_msg_id"], retry["client_msg_id"]);
        assert_ne!(first["request_id"], retry["request_id"]);
        let mut error =
            json!({"code":"forbidden","request_id":first["request_id"],"client_msg_id":"id"});
        assert_eq!(handle_error(&store, &account, &error).unwrap(), None);
        error["request_id"] = retry["request_id"].clone();
        assert!(handle_error(&store, &account, &error).unwrap().is_some());
        assert!(due(&store, &account, 15, 16).unwrap().frames.is_empty());
    }
}
