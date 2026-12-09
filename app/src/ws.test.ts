import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { clearSession, saveSession } from "./api";
import { getState, isReadonlyDm, setState } from "./store";
import type { ConversationView, MessageView } from "./types";
import { discardSend, kickReasonText, leaveGroup, openConversationFromNotification, refreshCatalogs, retrySend, sendChat, startWs, stopWs } from "./ws";

const me = { id: "me", username: "me", display_name: "Me", role: "user" as const, last_seen_at: null };
const message = (seq: number, mentions: string[] = []): MessageView => ({ id: `m${seq}`, seq, conversation_id: "c", sender_id: "other", sender_username: "other", sender_name: "Other", content: "hello", kind: "text", attachment: null, mentions, created_at: "2026-01-01T00:00:00Z" });
const conversation = (): ConversationView => ({ id: "c", kind: "group", name: "C", owner_id: "me", member_count: 2, peer: null, last_seq: 0, unread_count: 0, has_mention: false, last_message: null, created_at: "2026-01-01T00:00:00Z" });
class Socket {
  static CONNECTING = 0;
  static OPEN = 1;
  static all: Socket[] = [];
  readyState = 1;
  onopen: (() => void) | null = null;
  onclose: (() => void) | null = null;
  onmessage: ((event: { data: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  sent: Record<string, unknown>[] = [];
  respondPing = true;
  constructor() { Socket.all.push(this); }
  send(data: string) {
    const frame = JSON.parse(data);
    this.sent.push(frame);
    if (frame.type === "ping" && this.respondPing) queueMicrotask(() => this.frame({ type: "pong" }));
  }
  close() { this.readyState = 3; this.onclose?.(); }
  frame(data: unknown) { this.onmessage?.({ data: JSON.stringify(data) }); }
}
let refreshStatus = 200;
beforeEach(() => {
  vi.useFakeTimers();
  const storage = new Map<string, string>();
  vi.stubGlobal("localStorage", { getItem: (k: string) => storage.get(k) ?? null, setItem: (k: string, v: string) => storage.set(k, v), removeItem: (k: string) => storage.delete(k) });
  const events = new EventTarget();
  vi.stubGlobal("window", { setTimeout, dispatchEvent: events.dispatchEvent.bind(events), addEventListener: events.addEventListener.bind(events), removeEventListener: events.removeEventListener.bind(events) });
  vi.stubGlobal("location", { origin: "http://localhost" });
  vi.stubGlobal("WebSocket", Socket);
  Socket.all = [];
  refreshStatus = 200;
  vi.stubGlobal("fetch", vi.fn(async (url: string) => {
    if (url.endsWith("/ws/ticket")) return Response.json({ ticket: "t" });
    if (url.endsWith("/users/me")) return Response.json(me);
    if (url.endsWith("/messages/refresh")) return new Response(refreshStatus === 200 ? JSON.stringify({ messages: [], has_more: false }) : "", { status: refreshStatus });
    if (url.endsWith("/conversations/c")) return Response.json({ id: "c" });
    if (url.endsWith("/conversations")) return Response.json(getState().conversations);
    if (url.endsWith("/friends/requests")) return Response.json({ incoming: [], outgoing: [] });
    return Response.json([]);
  }));
  saveSession({ user: me, access_token: "a", refresh_token: "r", access_expires_in: 900 });
  setState({ me, conversations: [conversation()], messages: {}, historyLoaded: {}, hasMore: {}, activeConv: null, tab: "chats", toasts: [], typing: {} });
});
afterEach(() => { stopWs(); clearSession(); vi.clearAllTimers(); vi.useRealTimers(); vi.unstubAllGlobals(); });
const open = async () => {
  await startWs();
  const socket = Socket.all[Socket.all.length - 1];
  socket.onopen?.();
  await vi.waitFor(() => expect(getState().wsReady).toBe(true));
  await vi.advanceTimersByTimeAsync(0);
  return socket;
};

describe("WebSocket delivery", () => {
  it("sends each outstanding item once per connection and replays only on reconnect", async () => {
    const first = await open();
    sendChat("c", "one"); sendChat("c", "two"); sendChat("c", "three");
    const sent = first.sent.filter((f) => f.type === "send_message");
    expect(sent).toHaveLength(3);
    first.frame({ type: "message_ack", client_msg_id: sent[0].client_msg_id, message: message(1) });
    expect(getState().messages.c.filter((m) => m.id.startsWith("client:"))).toHaveLength(2);
    first.close();
    await vi.advanceTimersByTimeAsync(1000);
    const second = Socket.all[Socket.all.length - 1];
    second.onopen?.();
    await vi.advanceTimersByTimeAsync(0);
    expect(second.sent.filter((f) => f.type === "send_message").map((f) => f.client_msg_id)).toEqual(sent.slice(1).map((f) => f.client_msg_id));
    sendChat("c", "four");
    expect(second.sent.filter((f) => f.type === "send_message")).toHaveLength(3);
  });

  it("keeps unsent messages across a reload and resends them with the same client_msg_id", async () => {
    (await open()).close(); // 断网
    sendChat("c", "offline"); // 连接不在：只进队列
    const id = getState().messages.c[0].id;
    stopWs(); // 模拟刷新：内存清空，只剩本地存储
    setState({ messages: {} });
    const sock = await open();
    expect(getState().messages.c.map((m) => m.id)).toEqual([id]);
    const sent = sock.sent.filter((f) => f.type === "send_message");
    expect(sent.map((f) => f.client_msg_id)).toEqual([id.slice("client:".length)]);
    sock.frame({ type: "message_ack", client_msg_id: sent[0].client_msg_id, message: message(1) });
    stopWs();
    setState({ messages: {} });
    await open();
    expect(getState().messages.c ?? []).toEqual([]); // ack 后不再恢复
  });

  it("keeps a permanently rejected message as a failed bubble that can be retried or discarded", async () => {
    const sock = await open();
    sendChat("c", "nope");
    const [frame] = sock.sent.filter((f) => f.type === "send_message");
    const cid = frame.client_msg_id as string;
    sock.frame({ type: "error", code: "not_friends", message: "x", client_msg_id: cid });
    expect(getState().messages.c[0].send_error).toBe("对方已不是你的好友");
    retrySend(cid);
    expect(getState().messages.c[0].send_error).toBeUndefined();
    sock.frame({ type: "error", code: "not_friends", message: "x", client_msg_id: cid });
    discardSend(cid);
    expect(getState().messages.c).toEqual([]);
    stopWs();
    await open();
    expect(getState().messages.c).toEqual([]); // 删掉的不会被恢复
  });

  it("backs off and auto-resends an ack timeout on the same healthy socket with the same client_msg_id, converging duplicate acks", async () => {
    const sock = await open();
    sendChat("c", "lost-ack");
    const [frame] = sock.sent.filter((f) => f.type === "send_message");
    const cid = frame.client_msg_id as string;
    const firstReqId = frame.request_id as string;
    expect(firstReqId).toBeTruthy();

    // Heartbeat is healthy, ack is lost -> watchdog triggers backoff + resend on SAME socket (no reconnect)
    await vi.advanceTimersByTimeAsync(13_000);
    expect(getState().wsReady).toBe(true);
    expect(Socket.all).toEqual([sock]);
    expect(getState().messages.c[0].send_error).toBeUndefined();

    const resent = sock.sent.filter((f) => f.type === "send_message");
    expect(resent).toHaveLength(2);
    expect(resent[1].client_msg_id).toBe(cid);
    expect(resent[1].request_id).not.toBe(firstReqId);

    const ack = {
      type: "message_ack",
      client_msg_id: cid,
      request_id: resent[1].request_id,
      message: { ...message(1), sender_id: "me", sender_name: "Me" },
    };
    sock.frame(ack);
    sock.frame(ack);
    expect(getState().messages.c.map((m) => m.id)).toEqual(["m1"]);
  });

  it("detects a silent dead socket within seven seconds even without sending a message", async () => {
    const sock = await open();
    sock.respondPing = false;
    await vi.advanceTimersByTimeAsync(4_000);
    expect(sock.sent).toContainEqual({ type: "ping" });
    expect(getState().wsReady).toBe(true);
    await vi.advanceTimersByTimeAsync(3_000);
    expect(getState().wsReady).toBe(false);
    expect(sock.readyState).toBe(3);
  });

  it("responds immediately to browser offline and online events", async () => {
    await open();
    window.dispatchEvent(new Event("offline"));
    expect(getState().wsReady).toBe(false);
    window.dispatchEvent(new Event("online"));
    await vi.advanceTimersByTimeAsync(0);
    const second = Socket.all[Socket.all.length - 1];
    second.onopen?.();
    await vi.advanceTimersByTimeAsync(0);
    expect(getState().wsReady).toBe(true);
  });

  it("does not orphan a reconnect socket still connecting when the browser goes online", async () => {
    const first = await open();
    first.close();
    await vi.advanceTimersByTimeAsync(1_000);
    const reconnect = Socket.all[Socket.all.length - 1];
    reconnect.readyState = Socket.CONNECTING;
    const count = Socket.all.length;
    window.dispatchEvent(new Event("online"));
    await vi.advanceTimersByTimeAsync(0);
    expect(Socket.all).toHaveLength(count);
    stopWs();
    expect(Socket.all.every((socket) => socket.readyState === 3)).toBe(true);
  });

  it("closes and detaches any previous socket before replacing it", async () => {
    await startWs();
    const first = Socket.all[Socket.all.length - 1];
    first.readyState = Socket.CONNECTING;
    await startWs();
    expect(first.readyState).toBe(3);
    expect([first.onopen, first.onmessage, first.onclose, first.onerror]).toEqual([null, null, null, null]);
    stopWs();
    expect(Socket.all.every((socket) => socket.readyState === 3)).toBe(true);
  });

  it("does not treat a failed startup friendship fetch as a confirmed removal", async () => {
    const peer = { ...me, id: "friend" };
    const dm = { ...conversation(), kind: "dm", peer };
    setState({ conversations: [dm], friends: [{ user: peer, since: "2026-01-01" }], friendsLoaded: false });
    vi.stubGlobal("fetch", vi.fn().mockRejectedValue(new TypeError("offline")));
    await expect(refreshCatalogs()).rejects.toThrow("offline");
    expect(isReadonlyDm(dm, getState())).toBe(false);
    expect(getState().friends.map((f) => f.user.id)).toEqual([peer.id]);
    sendChat("c", "queued offline");
    expect(getState().messages.c[0].send_error).toBeUndefined();
  });

  it.each([false, true])("marks a cold-start notification chat read after connecting (cached=%s)", async (cached) => {
    const unread = { ...conversation(), last_seq: 7, unread_count: 1, has_mention: true };
    setState({ conversations: cached ? [{ ...unread, last_seq: 6 }] : [], friendsLoaded: false });
    const fetchBefore = fetch;
    vi.stubGlobal("fetch", vi.fn(async (url: string) =>
      url.endsWith("/conversations") ? Response.json([unread]) : fetchBefore(url),
    ));

    openConversationFromNotification("c");
    expect(getState().activeConv).toBe("c");
    if (cached) expect(getState().conversations[0].unread_count).toBe(1);
    const sock = await open();

    expect(sock.sent.filter((f) => f.type === "read")).toEqual([{ type: "read", conversation_id: "c", seq: 7 }]);
    expect(getState().conversations[0]).toMatchObject({ unread_count: 0, has_mention: false });
  });

  it("confirms a pending send from its exact echoed id when the ack is lost", async () => {
    const sock = await open();
    sendChat("c", "echo me");
    const [frame] = sock.sent.filter((f) => f.type === "send_message");
    sock.frame({
      type: "message",
      client_msg_id: frame.client_msg_id,
      message: { ...message(1), sender_id: "me", content: "echo me" },
    });
    await vi.advanceTimersByTimeAsync(12_000);
    expect(getState().messages.c.map((m) => m.id)).toEqual(["m1"]);
    expect(Socket.all).toEqual([sock]);
  });

  it("replays a new send even when an earlier message has the same content", async () => {
    const sock = await open();
    const prior = { ...message(1), sender_id: "me", content: "same text" };
    sock.frame({ type: "message", message: prior });
    const clientMsgId = sendChat("c", "same text");
    const [sent] = sock.sent.filter((frame) => frame.type === "send_message");
    expect(clientMsgId).toBe(sent.client_msg_id);

    await vi.advanceTimersByTimeAsync(3_000);
    expect(getState().messages.c.map((m) => m.id)).toEqual(["m1", `client:${clientMsgId}`]);
    await vi.advanceTimersByTimeAsync(10_000);
    // Retries on the same open socket without forcing a reconnect
    expect(Socket.all).toEqual([sock]);
    const attempts = sock.sent.filter((f) => f.type === "send_message");
    expect(attempts.map((f) => f.client_msg_id)).toEqual([sent.client_msg_id, sent.client_msg_id]);
    sock.frame({
      type: "message_ack",
      client_msg_id: sent.client_msg_id,
      request_id: attempts[1].request_id,
      message: { ...prior, id: "m2", seq: 2 },
    });
    expect(getState().messages.c.map((m) => m.id)).toEqual(["m1", "m2"]);
  });

  it("sends distinct UUID v4 keys on LAN HTTP without crypto.randomUUID", async () => {
    const getRandomValues = globalThis.crypto.getRandomValues.bind(globalThis.crypto);
    vi.stubGlobal("crypto", { getRandomValues });
    const sock = await open();
    sendChat("c", "same text");
    sendChat("c", "same text");
    const ids = sock.sent.filter((f) => f.type === "send_message").map((f) => f.client_msg_id);
    expect(ids).toHaveLength(2);
    for (const id of ids) {
      expect(id).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
    }
    expect(new Set(ids).size).toBe(2);
  });

  it("keeps an unsent offline message pending for the reconnect flush instead of failing it", async () => {
    const sock = await open();
    sock.close(); // 断网后才写：从没上过任何 socket
    sendChat("c", "queued");
    await vi.advanceTimersByTimeAsync(30_000);
    expect(getState().messages.c[0].send_error).toBeUndefined();
    const second = Socket.all[Socket.all.length - 1];
    second.onopen?.();
    await vi.advanceTimersByTimeAsync(0);
    expect(second.sent.filter((f) => f.type === "send_message")).toHaveLength(1);
  });

  it("does not toast or count a duplicate message twice", async () => {
    const sock = await open();
    sock.frame({ type: "message", message: message(1) });
    sock.frame({ type: "message", message: message(1) });
    expect(getState().toasts).toHaveLength(1);
    expect(getState().conversations[0].unread_count).toBe(1);
  });

  it("read_sync clears only the covered range and preserves later mentions", async () => {
    const sock = await open();
    sock.frame({ type: "message", message: message(1) });
    sock.frame({ type: "message", message: message(2, ["me"]) });
    sock.frame({ type: "read_sync", conversation_id: "c", seq: 1 });
    expect(getState().conversations[0]).toMatchObject({ unread_count: 1, has_mention: true });
    sock.frame({ type: "read_sync", conversation_id: "c", seq: 2 });
    expect(getState().conversations[0]).toMatchObject({ unread_count: 0, has_mention: false });
  });

  it("preserves history when a legacy server lacks refresh but still grants conversation access", async () => {
    refreshStatus = 404;
    setState({ messages: { c: [message(1)] }, historyLoaded: { c: true } });
    await open();
    await vi.advanceTimersByTimeAsync(0);
    expect(getState().messages.c).toEqual([message(1)]);
    expect(getState().historyLoaded.c).toBe(true);
  });

  it("recovers only the affected conversation via HTTP convs.messages on correlated sync error or timeout", async () => {
    const c2 = { ...conversation(), id: "c2" };
    setState({
      conversations: [conversation(), c2],
      messages: {
        c: [message(1)],
        c2: [{ ...message(10), conversation_id: "c2", id: "c2-m10" }],
      },
    });
    const fetchBefore = fetch;
    const httpFallbacks: string[] = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string) => {
        if (url.includes("/conversations/c/messages?")) {
          httpFallbacks.push(url);
          return Response.json({ messages: [message(2), message(3)], has_more: false });
        }
        if (url.includes("/conversations/c2/messages?")) {
          httpFallbacks.push(url);
          return Response.json({
            messages: [{ ...message(11), conversation_id: "c2", id: "c2-m11" }],
            has_more: false,
          });
        }
        return fetchBefore(url);
      }),
    );

    const sock = await open();
    const syncs = sock.sent.filter((f) => f.type === "sync");
    expect(syncs).toHaveLength(2);
    const syncC = syncs.find((f) => f.conversation_id === "c")!;
    const syncC2 = syncs.find((f) => f.conversation_id === "c2")!;
    expect(syncC.request_id).toBeTruthy();
    expect(syncC2.request_id).toBeTruthy();

    // Correlated error on c triggers HTTP fallback ONLY for c; c2 stays independent
    sock.frame({
      type: "error",
      code: "internal",
      message: "db error",
      request_id: syncC.request_id,
      conversation_id: "c",
    });
    await vi.waitFor(() =>
      expect(getState().messages.c.map((m) => m.seq)).toEqual([1, 2, 3]),
    );
    expect(httpFallbacks).toHaveLength(1);
    expect(httpFallbacks[0]).toContain("/conversations/c/messages?after_seq=1");

    // c's lock is cleared, so a subsequent gap on c can sync again immediately
    sock.frame({ type: "message", message: message(5) });
    const resyncC = sock.sent.filter((f) => f.type === "sync" && f.conversation_id === "c");
    expect(resyncC).toHaveLength(2);
    expect(resyncC[1].last_seq).toBe(3);

    // c2's initial sync times out -> triggers HTTP fallback ONLY for c2
    await vi.advanceTimersByTimeAsync(10_000);
    await vi.waitFor(() =>
      expect(getState().messages.c2.map((m) => m.seq)).toEqual([10, 11]),
    );
    expect(httpFallbacks.some((u) => u.includes("/conversations/c2/messages?after_seq=10"))).toBe(true);
  });

  it("emits zero last_seq: 0 sync frames on reconnect when cache holds only optimistic messages", async () => {
    const first = await open();
    first.close(); // offline
    sendChat("c", "offline-1");
    sendChat("c", "offline-2");
    expect(getState().messages.c.every((m) => m.id.startsWith("client:"))).toBe(true);

    // Reconnect
    await vi.advanceTimersByTimeAsync(1_000);
    const second = Socket.all[Socket.all.length - 1];
    second.onopen?.();
    await vi.advanceTimersByTimeAsync(0);

    const syncFrames = second.sent.filter((f) => f.type === "sync");
    expect(syncFrames).toEqual([]);
    // Outbox messages are still flushed in creation order
    const sends = second.sent.filter((f) => f.type === "send_message");
    expect(sends.map((f) => f.content)).toEqual(["offline-1", "offline-2"]);
  });

  it("keeps confirmed and optimistic messages strictly ordered across send, refresh, and restoreOutbox", async () => {
    const first = await open();
    first.frame({ type: "message", message: message(1) });
    first.close();

    // Queue three offline sends
    const id1 = sendChat("c", "opt-1")!;
    const id2 = sendChat("c", "opt-2")!;
    const id3 = sendChat("c", "opt-3")!;
    expect(getState().messages.c.map((m) => m.id)).toEqual([
      "m1",
      `client:${id1}`,
      `client:${id2}`,
      `client:${id3}`,
    ]);

    // Simulate reload: restoreOutbox + incoming confirmed messages via sync/live
    stopWs();
    setState({ messages: { c: [message(2), message(1)] } });
    const second = await open();
    second.frame({ type: "message", message: message(3) });

    expect(getState().messages.c.map((m) => m.id)).toEqual([
      "m1",
      "m2",
      "m3",
      `client:${id1}`,
      `client:${id2}`,
      `client:${id3}`,
    ]);
  });

  it("backs off non-permanent internal send errors and caps at failed without calling reconnectNow", async () => {
    const sock = await open();
    sendChat("c", "flaky");

    // 5 attempts: 1 initial + 4 backoff retries (1s, 2s, 4s, 8s) -> capped at failed on 5th error
    const delays = [1_000, 2_000, 4_000, 8_000];
    for (let attempt = 1; attempt <= 5; attempt++) {
      const sends = sock.sent.filter((f) => f.type === "send_message");
      expect(sends).toHaveLength(attempt);
      const last = sends[sends.length - 1];
      sock.frame({
        type: "error",
        code: "internal",
        message: "db error",
        client_msg_id: last.client_msg_id,
        request_id: last.request_id,
      });
      if (attempt < 5) {
        expect(getState().messages.c[0].send_error).toBeUndefined();
        await vi.advanceTimersByTimeAsync(delays[attempt - 1]);
      }
    }

    expect(getState().messages.c[0].send_error).toBe("db error");
    // Socket stayed connected the entire time: zero reconnects
    expect(getState().wsReady).toBe(true);
    expect(Socket.all).toEqual([sock]);

    // No further retries after hitting cap
    await vi.advanceTimersByTimeAsync(60_000);
    expect(sock.sent.filter((f) => f.type === "send_message")).toHaveLength(5);
    expect(Socket.all).toEqual([sock]);
  });

  it("re-confirms a 5th-attempt disconnect idempotently on reconnect so no failed bubble lingers", async () => {
    const first = await open();
    first.frame({ type: "message", message: message(1) });
    const cid = sendChat("c", "committed-before-drop")!;

    // First 4 attempts fail with transient internal errors
    const delays = [1_000, 2_000, 4_000, 8_000];
    for (let attempt = 1; attempt <= 4; attempt++) {
      const sends = first.sent.filter((f) => f.type === "send_message");
      expect(sends).toHaveLength(attempt);
      const last = sends[sends.length - 1];
      first.frame({
        type: "error",
        code: "internal",
        message: "db error",
        client_msg_id: last.client_msg_id,
        request_id: last.request_id,
      });
      await vi.advanceTimersByTimeAsync(delays[attempt - 1]);
    }

    // 5th attempt is sent, server commits it, but socket drops before ACK/echo arrives
    expect(first.sent.filter((f) => f.type === "send_message")).toHaveLength(5);
    first.close();

    // Reconnect
    await vi.advanceTimersByTimeAsync(1_000);
    const second = Socket.all[Socket.all.length - 1];
    second.onopen?.();
    await vi.advanceTimersByTimeAsync(0);

    // Sync pulls back the already-committed real message (seq 2)
    const committed = { ...message(2), sender_id: "me", content: "committed-before-drop" };
    const syncReq = second.sent.find((f) => f.type === "sync");
    second.frame({
      type: "sync_messages",
      conversation_id: "c",
      request_id: syncReq?.request_id,
      messages: [committed],
      has_more: false,
    });

    // Outbox still resends with the same client_msg_id instead of marking failed
    const resent = second.sent.filter((f) => f.type === "send_message");
    expect(resent).toHaveLength(1);
    expect(resent[0].client_msg_id).toBe(cid);
    expect(getState().messages.c.some((m) => m.send_error)).toBe(false);

    // Server returns idempotent message_ack -> optimistic bubble is replaced cleanly
    second.frame({
      type: "message_ack",
      client_msg_id: cid,
      request_id: resent[0].request_id,
      message: committed,
    });
    expect(getState().messages.c.map((m) => m.id)).toEqual(["m1", "m2"]);
    expect(getState().messages.c.some((m) => m.id.startsWith("client:"))).toBe(false);
  });
});


// ===== P0-1：退群后列表更新 + 错误中文化 =====
describe("leaveGroup", () => {
  it("removes the group locally without re-fetching its detail and clears the selection", async () => {
    setState({ conversations: [conversation(), { ...conversation(), id: "d" }], activeConv: "c" });
    const fetcher = vi.fn(async (_url: string, _init?: RequestInit) => new Response(null, { status: 204 }));
    vi.stubGlobal("fetch", fetcher);
    await expect(leaveGroup("c")).resolves.toBe("left");
    expect(getState().conversations.map((c) => c.id)).toEqual(["d"]);
    expect(getState().activeConv).toBeNull();
    // 退群成功后不得再回拉 detail/list：已非成员只会 403，把整次刷新拖垮
    expect(fetcher).toHaveBeenCalledTimes(1);
    expect(String(fetcher.mock.calls[0][0])).toContain("/conversations/c/members/me");
    expect(fetcher.mock.calls[0][1]?.method).toBe("DELETE");
  });

  it("keeps the selection when a different conversation is open", async () => {
    setState({ conversations: [conversation(), { ...conversation(), id: "d" }], activeConv: "d" });
    vi.stubGlobal("fetch", vi.fn(async () => new Response(null, { status: 204 })));
    await expect(leaveGroup("c")).resolves.toBe("left");
    expect(getState().conversations.map((c) => c.id)).toEqual(["d"]);
    expect(getState().activeConv).toBe("d");
  });

  it("treats a not-member 403 as already gone: still removes locally and reports it", async () => {
    setState({ conversations: [conversation()], activeConv: "c" });
    vi.stubGlobal("fetch", vi.fn(async () =>
      Response.json({ error: "not a member of this conversation" }, { status: 403 })));
    await expect(leaveGroup("c")).resolves.toBe("already_left");
    expect(getState().conversations).toEqual([]);
    expect(getState().activeConv).toBeNull();
  });

  it("propagates other failures and keeps the list untouched", async () => {
    setState({ conversations: [conversation()], activeConv: "c" });
    vi.stubGlobal("fetch", vi.fn(async () =>
      Response.json({ error: "boom" }, { status: 500 })));
    await expect(leaveGroup("c")).rejects.toMatchObject({ status: 500 });
    expect(getState().conversations).toHaveLength(1);
    expect(getState().activeConv).toBe("c");
  });

  it("ignores late sync_messages after leaveGroup so cleared conversation cache is not restored", async () => {
    setState({
      conversations: [conversation()],
      messages: { c: [message(1)] },
      activeConv: "c",
    });
    const baseFetch = globalThis.fetch;
    vi.stubGlobal("fetch", vi.fn(async (url: string, init?: RequestInit) => {
      if (String(url).includes("/conversations/c/members/me") && init?.method === "DELETE") {
        return new Response(null, { status: 204 });
      }
      return (baseFetch as typeof fetch)(url, init);
    }));

    const sock = await open();
    const syncReq = sock.sent.find((f) => f.type === "sync" && f.conversation_id === "c");
    expect(syncReq).toBeDefined();

    await expect(leaveGroup("c")).resolves.toBe("left");
    expect(getState().messages.c).toBeUndefined();

    // Late correlated sync_messages arrives after group was left
    sock.frame({
      type: "sync_messages",
      conversation_id: "c",
      request_id: syncReq?.request_id,
      messages: [message(2)],
      has_more: true,
    });
    expect(getState().messages.c).toBeUndefined();
    expect(sock.sent.filter((f) => f.type === "sync" && f.conversation_id === "c")).toHaveLength(1);
  });
});

// ===== V2 P1-5 =====
describe("force_logout reason copy", () => {
  it.each([
    ["disabled", "账号已被禁用，请联系管理员"],
    ["password_reset", "密码已被管理员重置，请重新登录"],
    ["password_changed", "密码已在其他设备修改，请重新登录"],
    ["session_revoked", "该设备已被移出登录，请重新登录"],
    ["maintenance", "服务器维护中，请稍后重新登录"],
    ["restoring", "正在恢复备份，完成后请重新登录"],
    ["unknown_reason", "登录已失效，请重新登录"],
  ])("kickReasonText(%j) → %s", (reason, want) => {
    expect(kickReasonText(reason)).toBe(want);
  });
});
