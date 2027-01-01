use super::{outbox, Core, Session};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tauri::State;
use tokio::{
    net::TcpStream,
    sync::mpsc,
    time::{sleep, sleep_until, timeout, Instant},
};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(super) struct SyncJob {
    serial: Uuid,
    // 请求已发出后又收到了跳号消息，保留需再次检查的最早序号。
    repeat_from: Option<i64>,
}

async fn connect(s: &Session) -> Result<Socket, String> {
    let ticket = s.get("/ws/ticket").await?;
    let value = ticket["ticket"].as_str().ok_or("无效的 WebSocket 票据")?;
    let mut url =
        url::Url::parse(&format!("{}/v1/ws", s.account.server)).map_err(|_| "地址无效")?;
    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    url.set_scheme(scheme).map_err(|_| "地址无效")?;
    url.query_pairs_mut().append_pair("ticket", value);
    let (socket, _) = timeout(Duration::from_secs(10), connect_async(url.as_str()))
        .await
        .map_err(|_| "连接超时")?
        .map_err(|_| "WebSocket 握手失败")?;
    Ok(socket)
}

pub(super) async fn run(s: Arc<Session>, mut rx: mpsc::Receiver<Value>) {
    let mut backoff = 1;
    while !s.stopped() {
        // 重连后按状态恢复队列和订阅，丢弃上一连接已过时的 typing 等瞬时事件。
        while rx.try_recv().is_ok() {}
        if let Ok(mut socket) = connect(&s).await {
            backoff = 1;
            if let Err(e) = connected(&s, &mut socket, &mut rx).await {
                eprintln!("聊天连接中断 {e}")
            }
            let mut view = s.view.lock().unwrap();
            view.connected = false;
            view.online.clear();
            view.emit(json!({"event":"close"}));
        }
        if s.stopped() {
            break;
        }
        tokio::select! {
            _ = sleep(Duration::from_secs(backoff)) => {},
            _ = s.reconnect.notified() => backoff = 1,
        }
        backoff = (backoff * 2).min(15);
    }
}

async fn write(socket: &mut Socket, frame: &Value) -> Result<(), String> {
    timeout(
        Duration::from_secs(10),
        socket.send(Message::Text(frame.to_string().into())),
    )
    .await
    .map_err(|_| "发送超时")?
    .map_err(|_| "连接已关闭".to_owned())
}

async fn connected(
    s: &Arc<Session>,
    socket: &mut Socket,
    rx: &mut mpsc::Receiver<Value>,
) -> Result<(), String> {
    let connected_at = outbox::now();
    let (hidden, machine) = {
        let mut view = s.view.lock().unwrap();
        if s.stopped() {
            return Ok(());
        }
        view.connected = true;
        view.emit(json!({"event":"open"}));
        (view.channel.is_none(), view.machine.clone())
    };
    if hidden {
        if let Some(token_id) = machine {
            write(socket, &json!({"type":"harness_bind","token_id":token_id})).await?;
        }
        s.sync_background();
    }
    let mut deadline = Instant::now() + Duration::from_secs(35);
    let mut probing = false;
    let mut next_send = Some(Instant::now());
    loop {
        tokio::select! {
            outgoing = rx.recv() => {
                let Some(frame) = outgoing else { return Ok(()) };
                match frame["type"].as_str() {
                    Some("harness_bind") => {
                        s.view.lock().unwrap().machine = frame["token_id"].as_str().map(str::to_owned);
                    }
                    Some("harness_unbind") => s.view.lock().unwrap().machine = None,
                    _ => {}
                }
                write(socket, &frame).await?;
            },
            _ = s.queued.notified() => next_send = Some(Instant::now()),
            _ = sleep_until(next_send.unwrap_or(deadline)), if next_send.is_some() => {
                let now = outbox::now();
                let batch = {
                    let view = s.view.lock().unwrap();
                    if s.stopped() { return Ok(()) }
                    let batch = outbox::due(&s.store, &s.account, connected_at, now, &view.held_batches)?;
                    for event in &batch.events { view.emit(event.clone()); }
                    batch
                };
                next_send = batch.next.map(|at| {
                    let millis = at.saturating_sub(now).max(0) as u64;
                    Instant::now() + Duration::from_millis(millis)
                });
                for frame in batch.frames { write(socket, &frame).await?; }
            },
            _ = sleep_until(deadline) => {
                if probing { return Err("心跳超时".into()) }
                write(socket, &json!({"type":"ping"})).await?;
                probing = true;
                deadline = Instant::now() + Duration::from_secs(8);
            },
            packet = socket.next() => {
                let Some(Ok(packet)) = packet else { return Err("连接已关闭".into()) };
                // 服务端默认每 30 秒发送控制帧，tungstenite 自动回复。仅静默超过 35 秒时主动探测。
                probing = false;
                deadline = Instant::now() + Duration::from_secs(35);
                match packet {
                    Message::Close(_) => return Ok(()),
                    Message::Text(data) => {
                        let Ok(frame) = serde_json::from_str::<Value>(&data) else { continue };
                        if frame["type"] == "force_logout" {
                            s.revoke(frame["reason"].as_str().unwrap_or("session_revoked"));
                            return Ok(())
                        }
                        if frame["type"] != "pong" { s.receive(frame)?; }
                    },
                    _ => {}
                }
            }
        }
    }
}

impl Session {
    fn receive(self: &Arc<Self>, mut frame: Value) -> Result<(), String> {
        let mut view = self.view.lock().unwrap();
        if self.stopped() {
            return Ok(());
        }
        let kind = frame["type"].as_str().unwrap_or_default();
        let msg = &frame["message"];
        let mut gap = None;
        let mut confirmed = None;
        match kind {
            "presence_init" => {
                view.online = frame["online"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|id| id.as_str().map(str::to_owned))
                    .collect();
            }
            "presence" => {
                if let Some(id) = frame["user_id"].as_str() {
                    if frame["online"] == true {
                        view.online.insert(id.into());
                    } else {
                        view.online.remove(id);
                    }
                }
            }
            "harness_event" if view.channel.is_none() && frame["event"] == "presence_updated" => {
                if let Some(machine) = view.machine.as_deref() {
                    let present = &frame["data"]["present_token_id"];
                    let local = present == machine;
                    let away = present.is_null();
                    let app = self.app.clone();
                    tauri::async_runtime::spawn(async move {
                        crate::tray::set_presence(&app, true, local, away);
                    });
                }
            }
            "message" | "message_ack" => {
                if let (Some(conv), Some(seq)) =
                    (msg["conversation_id"].as_str(), msg["seq"].as_i64())
                {
                    let watermark = view.watermarks.entry(conv.to_owned()).or_insert(seq);
                    if seq > *watermark + 1 {
                        gap = Some((conv.to_owned(), *watermark));
                    } else {
                        *watermark = seq.max(*watermark);
                    }
                }
                if msg["sender_id"] == self.account.user_id {
                    confirmed = frame["client_msg_id"]
                        .as_str()
                        .or_else(|| msg["client_msg_id"].as_str())
                        .map(str::to_owned);
                    if confirmed.is_none() {
                        if let Some(request) = frame["request_id"].as_str() {
                            confirmed = self
                                .store
                                .pending(&self.account)?
                                .iter()
                                .find(|i| i["requestId"] == request)
                                .and_then(|i| i["clientMsgId"].as_str())
                                .map(str::to_owned);
                        }
                    }
                }
            }
            "error" => {
                if let Some(event) = outbox::handle_error(&self.store, &self.account, &frame)? {
                    view.emit(event);
                }
                self.queued.notify_one();
                return Ok(());
            }
            _ => {}
        }
        let refresh =
            view.channel.is_none() && kind == "invalidate" && frame["what"] == "conversations";
        if let Some(id) = confirmed {
            self.store.remove_item(&self.account, &id)?;
            // 老版本服务器只回 request_id 时，前端也能按同一幂等键移除乐观气泡。
            frame["client_msg_id"] = Value::String(id);
        }
        if view.channel.is_some() {
            view.emit(json!({"event":"frame","frame":frame}));
        } else {
            self.background(&frame, &mut view);
        }
        drop(view);
        if let Some((conv, seq)) = gap {
            self.sync_messages(conv, seq);
        }
        if refresh {
            let session = self.clone();
            tauri::async_runtime::spawn(async move { session.refresh_catalog().await });
        }
        Ok(())
    }

    fn sync_background(self: &Arc<Self>) {
        let s = self.clone();
        tauri::async_runtime::spawn(async move {
            s.refresh_catalog().await;
            if s.stopped() || s.view.lock().unwrap().channel.is_some() {
                return;
            }
            let Some(snapshot) = s.store.snapshot(&s.account) else {
                return;
            };
            if let Some(messages) = snapshot["messages"].as_object() {
                for (id, items) in messages {
                    if let Some(last) = items
                        .as_array()
                        .and_then(|v| v.last())
                        .and_then(|m| m["seq"].as_i64())
                    {
                        s.sync_messages(id.to_owned(), last);
                    }
                }
            }
        });
    }

    // 使用现有 HTTP 游标接口，限制并发和单页大小。退群、切号后在途页不得重新写回。
    fn sync_messages(self: &Arc<Self>, conv: String, mut cursor: i64) {
        if self.stopped() || cursor <= 0 || Uuid::parse_str(&conv).is_err() {
            return;
        }
        let serial = Uuid::new_v4();
        {
            let mut view = self.view.lock().unwrap();
            if let Some(job) = view.syncing.get_mut(&conv) {
                job.repeat_from = Some(job.repeat_from.map_or(cursor, |old| old.min(cursor)));
                return;
            }
            view.syncing.insert(
                conv.clone(),
                SyncJob {
                    serial,
                    repeat_from: None,
                },
            );
        }
        let s = self.clone();
        tauri::async_runtime::spawn(async move {
            let mut retry = 1;
            loop {
                if s.stopped()
                    || s.view.lock().unwrap().syncing.get(&conv).map(|j| j.serial) != Some(serial)
                {
                    break;
                }
                let result = {
                    let Ok(_permit) = s.sync.acquire().await else {
                        break;
                    };
                    s.get(&format!(
                        "/conversations/{conv}/messages?after_seq={cursor}&limit=100"
                    ))
                    .await
                };
                let page = match result {
                    Ok(page) => page,
                    Err(status) if matches!(status.as_str(), "403" | "404") || s.stopped() => break,
                    Err(_) => {
                        if !s.view.lock().unwrap().connected {
                            break;
                        }
                        sleep(Duration::from_secs(retry)).await;
                        retry = (retry * 2).min(30);
                        continue;
                    }
                };
                let Some(messages) = page["messages"].as_array() else {
                    break;
                };
                let Some(next) = messages
                    .last()
                    .and_then(|m| m["seq"].as_i64())
                    .filter(|&seq| seq > cursor)
                else {
                    break;
                };
                if messages.iter().any(|m| m["conversation_id"] != conv) {
                    break;
                }
                let mut view = s.view.lock().unwrap();
                if s.stopped() || view.syncing.get(&conv).map(|j| j.serial) != Some(serial) {
                    break;
                }
                let watermark = view.watermarks.entry(conv.clone()).or_default();
                *watermark = next.max(*watermark);
                if view.channel.is_some() {
                    view.emit(json!({"event":"history","conversation":conv,"messages":messages}));
                } else {
                    s.background_page(messages, &mut view);
                }
                cursor = next;
                retry = 1;
                if page["has_more"] != true {
                    break;
                }
            }
            let mut view = s.view.lock().unwrap();
            if view.syncing.get(&conv).map(|job| job.serial) != Some(serial) {
                return;
            }
            let again = view.syncing.remove(&conv).and_then(|job| job.repeat_from);
            if let Some(from) = again.filter(|_| view.connected) {
                drop(view);
                s.sync_messages(conv, from);
            }
        });
    }
}

#[tauri::command]
pub async fn native_sync(
    core: State<'_, Core>,
    id: String,
    cursors: std::collections::HashMap<String, i64>,
    seed_only: Option<bool>,
) -> Result<(), String> {
    let s = core.current(&id)?;
    for (conv, cursor) in cursors {
        if cursor > 0 {
            let mut view = s.view.lock().unwrap();
            if seed_only == Some(true) {
                view.watermarks.entry(conv).or_insert(cursor);
            } else {
                view.watermarks.insert(conv.clone(), cursor);
                drop(view);
                s.sync_messages(conv, cursor);
            }
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn native_forget_conversation(
    core: State<'_, Core>,
    id: String,
    conversation: String,
) -> Result<(), String> {
    let s = core.current(&id)?;
    let mut view = s.view.lock().unwrap();
    view.watermarks.remove(&conversation);
    view.syncing.remove(&conversation);
    Ok(())
}
