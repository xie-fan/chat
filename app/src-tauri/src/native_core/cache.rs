//! 只在界面卸载时维护最近会话的离线快照。前台由已有的 UI 合并逻辑生成相同格式的快照。
use super::{Session, View};
use crate::notifications::Target;
use host_runtime::chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

fn number(v: &Value) -> i64 {
    v.as_i64().unwrap_or_default()
}
fn mentioned(message: &Value, user: &str) -> bool {
    message["mentions"]
        .as_array()
        .is_some_and(|list| list.iter().any(|id| id == user))
}

fn is_notify_silent(message: &Value) -> bool {
    message["notify_silent"] == true
}

fn should_notify_background_message(
    notify: bool,
    frame: &Value,
    user: &str,
    fresh: bool,
    conv: Option<&Value>,
) -> bool {
    if !notify || frame["type"] != "message" {
        return false;
    }
    let message = &frame["message"];
    if message["sender_id"] == user || is_notify_silent(message) {
        return false;
    }
    if !fresh && conv.is_some() {
        return false;
    }
    let mention = mentioned(message, user);
    mention || !muted(conv.unwrap_or(&Value::Null))
}

fn is_terminal_pa_status(status: Option<&str>) -> bool {
    matches!(
        status,
        Some("completed" | "failed" | "canceled" | "superseded")
    )
}

fn record_bounded(set: &mut HashSet<String>, key: String) {
    if set.len() >= 512 {
        set.clear();
    }
    set.insert(key);
}

fn record_task_resolution(frame: &Value, resolved: &mut HashSet<String>) {
    if frame["type"] != "personal_agent_task_updated" {
        return;
    }
    let task_resolved = is_terminal_pa_status(frame["task_status"].as_str())
        || frame["cancel_requested"] == true
        || matches!(
            frame["approval_status"].as_str(),
            Some("approved" | "rejected")
        );
    if task_resolved {
        if let Some(ids) = frame["message_ids"].as_array() {
            for id in ids.iter().filter_map(Value::as_str) {
                record_bounded(resolved, id.to_owned());
            }
        }
    }
    if let Some(updates) = frame["message_updates"].as_array() {
        for u in updates {
            if u["approval_pending"] == false && is_terminal_pa_status(u["status"].as_str()) {
                if let Some(id) = u["message_id"].as_str() {
                    record_bounded(resolved, id.to_owned());
                }
            }
        }
    }
}

struct ReminderNotice {
    conv_id: String,
    message_id: String,
    message_seq: Option<i64>,
    title: String,
    body: String,
}

fn reminder_desktop_notification(
    notify: bool,
    preview: bool,
    frame: &Value,
    conv: Option<&Value>,
    cached_msg: Option<&Value>,
    shown: &mut HashSet<String>,
    resolved: &HashSet<String>,
) -> Option<ReminderNotice> {
    if !notify || frame["type"] != "personal_agent_reminder" {
        return None;
    }
    let conv_id = frame["conversation_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let msg_id = frame["message_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if conv.is_some_and(muted) || resolved.contains(msg_id) {
        return None;
    }
    if let Some(msg) = cached_msg {
        if !msg["deleted_at"].is_null() {
            return None;
        }
        if let Some(task) = msg.get("personal_agent_task").filter(|v| v.is_object()) {
            if task["approval_pending"] == false
                || task["cancel_requested"] == true
                || is_terminal_pa_status(task["status"].as_str())
                || is_terminal_pa_status(task["task_status"].as_str())
            {
                return None;
            }
        }
    }
    let msg_key = format!("msg:{msg_id}");
    let ev_key = frame["event_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|id| format!("rem:{id}"));
    if shown.contains(&msg_key) || ev_key.as_ref().is_some_and(|k| shown.contains(k)) {
        return None;
    }
    record_bounded(shown, msg_key);
    if let Some(k) = ev_key {
        record_bounded(shown, k);
    }
    let message_seq = frame["message_seq"].as_i64().filter(|&s| s > 0);
    let header = frame["title"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| title(conv.unwrap_or(&Value::Null)));
    let summary = frame["summary"].as_str().unwrap_or_default().trim();
    let content = if preview && !summary.is_empty() {
        format!(
            "待审批提醒：{}",
            summary.chars().take(120).collect::<String>()
        )
    } else {
        "有待审批任务需要你处理".to_string()
    };
    Some(ReminderNotice {
        conv_id: conv_id.to_owned(),
        message_id: msg_id.to_owned(),
        message_seq,
        title: header,
        body: content,
    })
}

fn muted(conv: &Value) -> bool {
    let pref = &conv["preference"];
    pref["mute_forever"] == true
        || pref["muted_until"]
            .as_str()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .is_some_and(|t| t > Utc::now())
}

fn title(conv: &Value) -> String {
    match conv["kind"].as_str() {
        Some("self") => "文件传输助手".into(),
        Some("group") => conv["name"].as_str().unwrap_or("群聊").into(),
        _ => conv["peer"]["display_name"]
            .as_str()
            .or_else(|| conv["name"].as_str())
            .unwrap_or("新消息")
            .into(),
    }
}

fn body(message: &Value, mention: bool, preview: bool) -> String {
    if !preview {
        return if mention {
            "有人@了你"
        } else {
            "你收到一条新消息"
        }
        .into();
    }
    let content = message["content"].as_str().unwrap_or_default();
    let excerpt = match message["kind"].as_str() {
        Some("image") => "[图片]".into(),
        Some("audio") => "[语音]".into(),
        Some("poll") => "[投票]".into(),
        Some("file") => format!(
            "[文件] {}",
            message["attachment"]["file_name"]
                .as_str()
                .unwrap_or_default()
        ),
        Some("meeting") => "[视频会议]".into(),
        Some("chat_record") => "[聊天记录]".into(),
        Some("system") => {
            return serde_json::from_str::<Value>(content)
                .ok()
                .and_then(|p| p["text"].as_str().map(str::to_owned))
                .unwrap_or_else(|| "[系统消息]".into())
        }
        _ => content.chars().take(80).collect::<String>(),
    };
    let prefix = if mention { "[有人@我] " } else { "" };
    format!(
        "{prefix}{}: {excerpt}",
        message["sender_name"].as_str().unwrap_or_default()
    )
}

fn update(snapshot: &mut Value, frame: &Value, user: &str) -> bool {
    let kind = frame["type"].as_str().unwrap_or_default();
    let message = &frame["message"];
    let Some(id) = frame["conversation_id"]
        .as_str()
        .or_else(|| message["conversation_id"].as_str())
    else {
        return false;
    };
    let mut fresh = false;
    if let Some(conv) = snapshot["conversations"]
        .as_array_mut()
        .and_then(|items| items.iter_mut().find(|v| v["id"] == id))
    {
        match kind {
            "preference_updated" => conv["preference"] = frame["preference"].clone(),
            "read_sync" => {
                let unread = (number(&conv["last_seq"]) - number(&frame["seq"]))
                    .max(0)
                    .min(number(&conv["unread_count"]));
                conv["unread_count"] = json!(unread);
                if unread == 0 {
                    conv["has_mention"] = Value::Bool(false)
                }
            }
            _ if message.is_object() => {
                let seq = number(&message["seq"]);
                let last = number(&conv["last_seq"]);
                fresh = seq > last && kind == "message" && message["sender_id"] != user;
                // 服务端未读数按 last_seq - last_read_seq 计算。收到跨越缺口的帧也要计入中间序号。
                if fresh {
                    conv["unread_count"] = json!(number(&conv["unread_count"]) + seq - last);
                } else if seq > last
                    && message["sender_id"] == user
                    && matches!(kind, "message" | "message_ack")
                {
                    conv["unread_count"] = json!(0);
                    conv["has_mention"] = Value::Bool(false);
                }
                let read_through = seq.max(last) - number(&conv["unread_count"]);
                if seq > read_through && mentioned(message, user) {
                    conv["has_mention"] = Value::Bool(true);
                }
                if seq > last
                    || (seq == last
                        && number(&message["edit_version"])
                            >= number(&conv["last_message"]["edit_version"]))
                {
                    conv["last_seq"] = json!(seq);
                    conv["last_message"] = message.clone();
                }
            }
            _ => {}
        }
    }
    if message.is_object() {
        if let Some(messages) = snapshot["messages"][id].as_array_mut() {
            let existing = messages.iter_mut().find(|m| m["id"] == message["id"]);
            if let Some(existing) = existing {
                if number(&message["edit_version"]) >= number(&existing["edit_version"]) {
                    *existing = message.clone()
                }
            } else if matches!(kind, "message" | "message_ack" | "history") {
                messages.push(message.clone());
                messages.sort_by_key(|m| number(&m["seq"]));
                messages.drain(..messages.len().saturating_sub(50));
            }
        }
    }
    fresh
}

impl Session {
    // 定时器从本批第一条消息开始计时。持续有新消息也会定期写盘，静默时没有轮询。
    // 发送队列和凭据单独同步提交，只有可重新拉取的目录、消息快照可以合并写。
    fn background_snapshot<'v>(self: &Arc<Self>, view: &'v mut View) -> Option<&'v mut Value> {
        if view.dirty_snapshot.is_none() {
            view.dirty_snapshot = Some(self.store.snapshot(&self.account)?);
            let session = Arc::downgrade(self);
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                if let Some(session) = session.upgrade() {
                    session.flush_background(&mut session.view.lock().unwrap());
                }
            });
        }
        view.dirty_snapshot.as_mut()
    }

    pub(super) fn flush_background(&self, view: &mut View) {
        if let Some(snapshot) = view.dirty_snapshot.take() {
            self.persist_background(snapshot);
        }
    }

    fn persist_background(&self, mut snapshot: Value) {
        let mut text = snapshot.to_string();
        if text.len() > 1024 * 1024 {
            snapshot["messages"] = json!({});
            snapshot["recent"] = json!([]);
            text = snapshot.to_string();
        }
        // 超大目录保留前面的近期会话，避免一条长消息清空全部离线数据。
        for field in ["conversations", "friends"] {
            while text.len() > 1024 * 1024 {
                let Some(rows) = snapshot[field]
                    .as_array_mut()
                    .filter(|rows| !rows.is_empty())
                else {
                    break;
                };
                rows.truncate(rows.len() * 3 / 4);
                text = snapshot.to_string();
            }
        }
        if let Err(e) = self.store.save_snapshot(&self.account, &self.login, &text) {
            eprintln!("保存托盘快照失败 {e}")
        }
    }

    pub(super) fn background_page(self: &Arc<Self>, messages: &[Value], view: &mut View) {
        let Some(snapshot) = self.background_snapshot(view) else {
            return;
        };
        for message in messages {
            update(
                snapshot,
                &json!({"type":"history","message":message}),
                &self.account.user_id,
            );
        }
    }

    pub(super) fn background(self: &Arc<Self>, frame: &Value, view: &mut View) {
        if frame["type"] == "personal_agent_task_updated" {
            record_task_resolution(frame, &mut view.resolved_reminders);
            return;
        }
        if frame["type"] == "personal_agent_reminder" {
            let (notify, preview, generation) = (view.notify, view.preview, view.generation);
            let stored = if view.dirty_snapshot.is_none() {
                self.store.snapshot(&self.account)
            } else {
                None
            };
            let snap = view.dirty_snapshot.as_ref().or(stored.as_ref());
            let conv_id = frame["conversation_id"].as_str().unwrap_or_default();
            let msg_id = frame["message_id"].as_str().unwrap_or_default();
            let conv = snap
                .and_then(|s| s["conversations"].as_array())
                .and_then(|items| items.iter().find(|c| c["id"] == conv_id));
            let cached_msg = snap
                .and_then(|s| s["messages"][conv_id].as_array())
                .and_then(|items| items.iter().find(|m| m["id"] == msg_id));
            let resolved = &view.resolved_reminders;
            let notice = reminder_desktop_notification(
                notify,
                preview,
                frame,
                conv,
                cached_msg,
                &mut view.shown_reminders,
                resolved,
            );
            if let Some(notice) = notice {
                let app = self.app.clone();
                let target = Target {
                    conv_id: notice.conv_id,
                    session: generation,
                    message_id: Some(notice.message_id),
                    message_seq: notice.message_seq,
                    server_url: crate::notifications::normalize_server_url(&self.account.server)
                        .or_else(|| Some(self.account.server.clone())),
                    user_id: Some(self.account.user_id.clone()),
                };
                tauri::async_runtime::spawn(async move {
                    let _ = crate::notifications::show_desktop(
                        app,
                        notice.title,
                        notice.body,
                        Some(target),
                    )
                    .await;
                });
            }
            return;
        }
        if !matches!(
            frame["type"].as_str(),
            Some(
                "message"
                    | "message_ack"
                    | "message_deleted"
                    | "message_updated"
                    | "reaction_update"
                    | "read_sync"
                    | "preference_updated"
            )
        ) {
            return;
        }
        if frame["type"] == "message_deleted" {
            if let Some(mid) = frame["message"]["id"].as_str() {
                record_bounded(&mut view.resolved_reminders, mid.to_owned());
            }
        }
        let (notify, preview, generation) = (view.notify, view.preview, view.generation);
        let msg_key = frame["message"]["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|id| format!("msg:{id}"));
        let not_duplicate = msg_key
            .as_ref()
            .is_none_or(|k| !view.shown_reminders.contains(k));
        let pending_notice = {
            let Some(snapshot) = self.background_snapshot(view) else {
                return;
            };
            let fresh = update(snapshot, frame, &self.account.user_id);
            let message = &frame["message"];
            let conversation = snapshot["conversations"]
                .as_array()
                .and_then(|items| items.iter().find(|c| c["id"] == message["conversation_id"]));
            if not_duplicate
                && should_notify_background_message(
                    notify,
                    frame,
                    &self.account.user_id,
                    fresh,
                    conversation,
                )
            {
                let conv = conversation.unwrap_or(&Value::Null);
                let mention = mentioned(message, &self.account.user_id);
                Some((
                    title(conv),
                    body(message, mention, preview),
                    Target {
                        conv_id: message["conversation_id"]
                            .as_str()
                            .unwrap_or_default()
                            .into(),
                        session: generation,
                        message_id: None,
                        message_seq: None,
                        server_url: crate::notifications::normalize_server_url(
                            &self.account.server,
                        )
                        .or_else(|| Some(self.account.server.clone())),
                        user_id: Some(self.account.user_id.clone()),
                    },
                ))
            } else {
                None
            }
        };
        if let Some((title, body, target)) = pending_notice {
            if let Some(key) = msg_key {
                record_bounded(&mut view.shown_reminders, key);
            }
            let app = self.app.clone();
            tauri::async_runtime::spawn(async move {
                let _ = crate::notifications::show_desktop(app, title, body, Some(target)).await;
            });
        }
    }

    pub(super) async fn refresh_catalog(&self) {
        let Ok(mut conversations) = self.get("/conversations").await else {
            return;
        };
        let mut view = self.view.lock().unwrap();
        if self.stopped() || view.channel.is_some() {
            return;
        }
        let Some(catalog) = conversations.as_array_mut() else {
            return;
        };
        let Some(mut snapshot) = view
            .dirty_snapshot
            .take()
            .or_else(|| self.store.snapshot(&self.account))
        else {
            return;
        };
        // 目录请求在途时仍可能收到 WS 新消息，保留更新的预览。
        if let Some(previous) = snapshot["conversations"].as_array() {
            let by_id: HashMap<_, _> = previous
                .iter()
                .filter_map(|c| Some((c["id"].as_str()?, c)))
                .collect();
            for conv in catalog.iter_mut() {
                let Some(old) = conv["id"].as_str().and_then(|id| by_id.get(id)) else {
                    continue;
                };
                if number(&old["last_seq"]) > number(&conv["last_seq"]) {
                    *conv = (*old).clone();
                }
            }
        }
        let allowed: HashSet<_> = catalog.iter().filter_map(|c| c["id"].as_str()).collect();
        if let Some(threads) = snapshot["messages"].as_object_mut() {
            threads.retain(|k, _| allowed.contains(k.as_str()))
        }
        if let Some(recent) = snapshot["recent"].as_array_mut() {
            recent.retain(|v| v.as_str().is_some_and(|id| allowed.contains(id)))
        }
        snapshot["conversations"] = conversations;
        self.persist_background(snapshot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hidden_gap_preserves_unread_watermark() {
        let mut cache = json!({"conversations":[{"id":"x","last_seq":10,"unread_count":2}],"messages":{"x":[]}});
        let msg = json!({"type":"message","message":{"id":"late","sender_id":"other","conversation_id":"x","seq":12}});
        update(&mut cache, &msg, "me");
        update(
            &mut cache,
            &json!({"type":"history","message":{"id":"gap","seq":11,"conversation_id":"x","mentions":["me"]}}),
            "me",
        );
        assert_eq!(cache["conversations"][0]["unread_count"], 4);
        assert_eq!(cache["conversations"][0]["has_mention"], true);
        update(
            &mut cache,
            &json!({"type":"read_sync","conversation_id":"x","seq":12}),
            "me",
        );
        update(&mut cache, &msg, "me");
        assert_eq!(cache["conversations"][0]["unread_count"], 0);
        assert_eq!(cache["conversations"][0]["has_mention"], false);
    }

    #[test]
    fn hidden_messages_are_unread_once_and_tombstones_win() {
        let mut cache = json!({"conversations":[{"id":"group","last_seq":3,"unread_count":1}],"messages":{"group":[]}});
        let mut msg = json!({"type":"message","message":{"id":"m","conversation_id":"group","seq":4,"sender_id":"other","content":"hi","mentions":["me"]}});
        assert!(update(&mut cache, &msg, "me"));
        assert!(!update(&mut cache, &msg, "me"));
        assert_eq!(cache["conversations"][0]["unread_count"], 2);
        assert_eq!(cache["conversations"][0]["has_mention"], true);
        let old = msg.clone();
        msg["type"] = json!("message_deleted");
        msg["message"]["edit_version"] = json!(1);
        msg["message"]["content"] = json!("");
        update(&mut cache, &msg, "me");
        update(&mut cache, &old, "me");
        assert_eq!(cache["messages"]["group"][0]["content"], "");
        assert_eq!(body(&old["message"], true, false), "有人@了你");
    }

    #[test]
    fn background_respects_unified_notify_silent_and_deferred_reminders() {
        let mut cache = json!({
            "conversations":[{"id":"pa-dm","kind":"dm","peer":{"display_name":"个人 Agent"},"last_seq":5,"unread_count":0}],
            "messages":{"pa-dm":[]}
        });
        let silent_frame = json!({
            "type":"message",
            "message":{
                "id":"m-silent","conversation_id":"pa-dm","seq":6,"sender_id":"agent",
                "sender_name":"个人 Agent","content":"桌面任务已完成","notify_silent":true
            }
        });
        let fresh = update(&mut cache, &silent_frame, "me");
        assert!(fresh);
        assert_eq!(cache["conversations"][0]["last_seq"], 6);
        assert_eq!(cache["conversations"][0]["unread_count"], 1);
        assert!(!should_notify_background_message(
            true,
            &silent_frame,
            "me",
            fresh,
            Some(&cache["conversations"][0])
        ));

        let normal_frame = json!({
            "type":"message",
            "message":{
                "id":"m-loud","conversation_id":"pa-dm","seq":7,"sender_id":"agent",
                "sender_name":"个人 Agent","content":"需要你确认"
            }
        });
        let fresh2 = update(&mut cache, &normal_frame, "me");
        assert!(should_notify_background_message(
            true,
            &normal_frame,
            "me",
            fresh2,
            Some(&cache["conversations"][0])
        ));

        let reminder_frame = json!({
            "type":"personal_agent_reminder",
            "conversation_id":"pa-dm",
            "message_id":"m-silent",
            "message_seq":6,
            "event_id":"ev-1",
            "title":"个人 Agent",
            "summary":"允许执行 cargo test？"
        });
        let mut shown = HashSet::new();
        let mut resolved = HashSet::new();
        let first = reminder_desktop_notification(
            true,
            true,
            &reminder_frame,
            Some(&cache["conversations"][0]),
            cache["messages"]["pa-dm"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["id"] == "m-silent"),
            &mut shown,
            &resolved,
        )
        .unwrap();
        assert_eq!(first.conv_id, "pa-dm");
        assert_eq!(first.message_id, "m-silent");
        assert_eq!(first.message_seq, Some(6));
        assert_eq!(first.title, "个人 Agent");
        assert_eq!(first.body, "待审批提醒：允许执行 cargo test？");
        // 同事件/同消息重放去重：只提醒一次
        assert!(reminder_desktop_notification(
            true,
            true,
            &reminder_frame,
            Some(&cache["conversations"][0]),
            None,
            &mut shown,
            &resolved,
        )
        .is_none());

        // 隐私预览关闭时脱敏
        let mut shown_privacy = HashSet::new();
        let hidden = reminder_desktop_notification(
            true,
            false,
            &reminder_frame,
            Some(&cache["conversations"][0]),
            None,
            &mut shown_privacy,
            &resolved,
        )
        .unwrap();
        assert_eq!(hidden.body, "有待审批任务需要你处理");
        assert!(reminder_desktop_notification(
            false,
            true,
            &reminder_frame,
            None,
            None,
            &mut HashSet::new(),
            &resolved,
        )
        .is_none());

        // 静音会话、已撤回消息、已审批/终态任务均抑制补提醒
        let muted_conv = json!({"id":"pa-dm","preference":{"mute_forever":true}});
        assert!(reminder_desktop_notification(
            true,
            true,
            &reminder_frame,
            Some(&muted_conv),
            None,
            &mut HashSet::new(),
            &resolved,
        )
        .is_none());
        let deleted_msg = json!({"id":"m-silent","deleted_at":"2027-01-01T00:00:00Z"});
        assert!(reminder_desktop_notification(
            true,
            true,
            &reminder_frame,
            Some(&cache["conversations"][0]),
            Some(&deleted_msg),
            &mut HashSet::new(),
            &resolved,
        )
        .is_none());
        record_task_resolution(
            &json!({
                "type":"personal_agent_task_updated",
                "task_status":"completed",
                "cancel_requested":false,
                "message_ids":["m-silent"]
            }),
            &mut resolved,
        );
        assert!(reminder_desktop_notification(
            true,
            true,
            &reminder_frame,
            Some(&cache["conversations"][0]),
            None,
            &mut HashSet::new(),
            &resolved,
        )
        .is_none());
        // 补提醒绝不往消息缓存塞重复聊天消息
        assert_eq!(cache["messages"]["pa-dm"].as_array().unwrap().len(), 2);
    }
}
