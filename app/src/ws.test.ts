import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { bootstrap, clearSession, convs, files, getServer, resetBootstrapFallback, saveSession, session, setServer } from "./api";
import { hostBridge } from "./hostBridge";
import { getState, isReadonlyDm, setState } from "./store";
import type { ConversationView, HostGrantView, MessageView } from "./types";
import {
  applyLocalHostGrantsPatch,
  beginHostGrantMutation,
  discardSend,
  getHostGrantEventGen,
  getHostGrantFetchGen,
  getPendingLocalFile,
  getPendingLocalPreviewUrl,
  isLocalAttachmentId,
  kickReasonText,
  leaveGroup,
  openConversation,
  openConversationFromNotification,
  refreshAcpBootstrap,
  refreshCatalogs,
  refreshHostGrants,
  refreshSupervisors,
  retrySend,
  runBootstrap,
  sendChat,
  startWs,
  stopWs,
} from "./ws";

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
    if (url.includes("/v1/bootstrap")) {
      return Response.json({
        me,
        conversations: getState().conversations,
        friends: getState().friends,
        requests: { incoming: [], outgoing: [] },
        supervisors: [],
      });
    }
    if (url.endsWith("/users/me")) return Response.json(me);
    if (url.endsWith("/messages/refresh")) return new Response(refreshStatus === 200 ? JSON.stringify({ messages: [], has_more: false }) : "", { status: refreshStatus });
    if (url.endsWith("/conversations/c")) return Response.json({ id: "c" });
    if (url.endsWith("/conversations")) return Response.json(getState().conversations);
    if (url.endsWith("/friends/requests")) return Response.json({ incoming: [], outgoing: [] });
    return Response.json([]);
  }));
  resetBootstrapFallback();
  saveSession({ user: me, access_token: "a", refresh_token: "r", access_expires_in: 900 });
  setState({ me, conversations: [conversation()], messages: {}, historyLoaded: {}, hasMore: {}, activeConv: null, tab: "chats", toasts: [], typing: {} });
});
afterEach(() => { stopWs(); clearSession(); resetBootstrapFallback(); delete (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__; vi.clearAllTimers(); vi.useRealTimers(); vi.unstubAllGlobals(); });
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

  it.each([
    ["envelope", true], ["envelope", false],
    ["request only", true], ["request only", false],
  ] as const)("binds a normalized ACK (%s, echo first=%s) and ordinary echo to exactly the acknowledged send", async (mode, echoFirst) => {
    const sock = await open();
    const unrelated = sendChat("c", "same");
    const acknowledged = sendChat("c", "same");
    const sent = sock.sent.find((f) => f.type === "send_message" && f.client_msg_id === acknowledged)!;
    expect(sent.request_id).toEqual(expect.any(String));
    const real = { ...message(1), sender_id: "me", content: "same" };
    if (echoFirst) sock.frame({ type: "message", message: real });
    sock.frame({
      type: "message_ack", request_id: sent.request_id,
      client_msg_id: mode === "envelope" ? acknowledged : null, message: real,
    });
    const ids = () => getState().messages.c.map((m) => m.id);
    expect(ids()).toEqual(["m1", `client:${unrelated}`]);
    expect(getState().messages.c[0].client_msg_id).toBe(acknowledged);
    if (!echoFirst) sock.frame({ type: "message", message: real });
    expect(ids()).toEqual(["m1", `client:${unrelated}`]);
    expect(getState().messages.c[0].client_msg_id).toBe(acknowledged);
    // Reload the durable queue: only the unrelated send may be replayed.
    stopWs();
    setState({ messages: {} });
    const restored = await open();
    expect(restored.sent.filter((f) => f.type === "send_message").map((f) => f.client_msg_id)).toEqual([unrelated]);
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
    vi.stubGlobal("fetch", vi.fn(async (url: string) => {
      if (url.includes("/v1/bootstrap")) {
        return Response.json({
          me,
          conversations: [unread],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        });
      }
      return url.endsWith("/conversations") ? Response.json([unread]) : fetchBefore(url);
    }));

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
describe("conversation catalogs and read receipts", () => {
  const unread = (seq: number, id = "c"): ConversationView => ({
    ...conversation(), id, last_seq: seq, unread_count: seq, has_mention: true,
    last_message: { ...message(seq, ["me"]), conversation_id: id },
  });
  const reads = (socket: Socket) => socket.sent.filter((frame) => frame.type === "read");
  const read = (seq: number, id = "c") => ({ type: "read", conversation_id: id, seq });
  let remote: ConversationView[];

  beforeEach(() => {
    remote = [unread(7)];
    setState({ conversations: [], friendsLoaded: false, pendingJump: null });
    vi.spyOn(bootstrap, "fetch").mockImplementation(async () => ({ conversations: remote, friends: [] }));
    vi.spyOn(convs, "list").mockImplementation(async () => remote);
  });
  afterEach(() => vi.restoreAllMocks());

  async function reconnect() {
    await vi.advanceTimersByTimeAsync(1_000);
    const socket = Socket.all[Socket.all.length - 1];
    socket.onopen?.();
    await vi.advanceTimersByTimeAsync(0);
    return socket;
  }

  it.each(["removed", "dissolved"])("drops the active group and its sync state when %s", async (reason) => {
    setState({ messages: { c: [message(1)] }, historyLoaded: { c: true }, hasMore: { c: true } });
    const socket = await open();
    openConversation("c");
    setState({ pendingJump: { convId: "c", messageId: "m1", seq: 1 } });
    remote = [unread(2, "other")];
    if (reason === "removed") {
      socket.frame({ type: "invalidate", what: "conversations" });
      await vi.advanceTimersByTimeAsync(0);
    } else {
      await runBootstrap();
    }
    expect(getState()).toMatchObject({ activeConv: null, pendingJump: null });
    socket.frame({
      type: "sync_messages", conversation_id: "c", messages: [message(2)], has_more: false,
      request_id: socket.sent.find((frame) => frame.type === "sync")?.request_id,
    });
    expect(getState().messages.c).toBeUndefined();
    expect(getState().historyLoaded.c).toBeUndefined();
    expect(getState().hasMore.c).toBeUndefined();
    socket.close();
    expect(reads(await reconnect())).toEqual([]);
  });

  it("keeps a startup notification through partial bootstrap until a catalog excludes it", async () => {
    openConversationFromNotification("gone");
    expect(convs.list).not.toHaveBeenCalled();
    vi.mocked(bootstrap.fetch).mockResolvedValueOnce({ friends: [] });
    await runBootstrap();
    expect(getState().activeConv).toBe("gone");
    const socket = await open();
    expect(getState().activeConv).toBeNull();
    expect(reads(socket)).toEqual([]);
  });

  it("waits for the first conversation catalog even if a cached notification target and friends are available", async () => {
    setState({ conversations: [unread(4)] });
    openConversationFromNotification("c");
    vi.mocked(bootstrap.fetch).mockResolvedValueOnce({ friends: [] });
    const socket = await open();
    expect(getState().activeConv).toBe("c");
    expect(reads(socket)).toEqual([]);
    await refreshCatalogs();
    expect(reads(socket)).toEqual([read(7)]);
    expect(getState().conversations[0].unread_count).toBe(0);
  });

  it("reads a notification after refresh and rechecks a missing target against a fresh catalog", async () => {
    const socket = await open();
    await refreshCatalogs();
    openConversationFromNotification("c");
    expect(reads(socket)).toEqual([read(7)]);
    await refreshCatalogs();
    expect(getState().conversations[0].unread_count).toBe(0);
    openConversationFromNotification("gone");
    await vi.advanceTimersByTimeAsync(0);
    expect(getState().activeConv).toBeNull();
    expect(reads(socket)).toEqual([read(7)]);
  });

  it.each(["bootstrap", "refresh"])("keeps a new notification target when an older %s finishes before the fresh catalog", async (request) => {
    let finishOld!: (value: ConversationView[]) => void;
    let finishFresh!: (value: ConversationView[]) => void;
    const old = new Promise<ConversationView[]>((resolve) => { finishOld = resolve; });
    const fresh = new Promise<ConversationView[]>((resolve) => { finishFresh = resolve; });
    if (request === "bootstrap") {
      vi.mocked(bootstrap.fetch).mockImplementationOnce(async () => ({ conversations: await old }));
    }
    const socket = await open();
    if (request === "refresh") {
      vi.mocked(convs.list).mockReturnValueOnce(old);
      void refreshCatalogs();
    }
    vi.mocked(convs.list).mockReturnValueOnce(fresh);
    openConversationFromNotification("new-group");
    finishOld([unread(8)]);
    await vi.advanceTimersByTimeAsync(0);
    expect(getState().conversations[0].last_seq).toBe(8);
    expect(getState().activeConv).toBe("new-group");
    expect(reads(socket)).toEqual([]);
    finishFresh([unread(8), unread(3, "new-group")]);
    await vi.advanceTimersByTimeAsync(0);
    expect(getState().activeConv).toBe("new-group");
    expect(reads(socket)).toEqual([read(3, "new-group")]);
    expect(getState().conversations.find((c) => c.id === "new-group")?.unread_count).toBe(0);
  });

  it("retires a lost read_sync when the reconnect catalog confirms the pending read", async () => {
    remote = [unread(100)];
    const first = await open();
    openConversation("c");
    expect(reads(first)).toEqual([read(100)]);
    first.close();
    remote = [{ ...unread(100), unread_count: 0, has_mention: false }];
    const second = await reconnect();
    expect(reads(second)).toEqual([]);
    second.close();
    expect(reads(await reconnect())).toEqual([]);
  });

  it.each([7, 9])("replays offline reads through the latest foreground seq %i exactly once", async (seq) => {
    (await open()).close();
    openConversation("c");
    expect(getState().conversations[0].unread_count).toBe(0);
    await refreshCatalogs();
    expect(getState().conversations[0]).toMatchObject({ unread_count: 0, has_mention: false });
    remote = [unread(seq)];
    const socket = await reconnect();
    expect(reads(socket)).toEqual([read(seq)]);
    expect(getState().conversations[0]).toMatchObject({ unread_count: 0, has_mention: false });
    socket.frame({ type: "read_sync", conversation_id: "c", seq });
    socket.close();
    await refreshCatalogs();
    expect(getState().conversations[0].unread_count).toBe(0);
    expect(reads(await reconnect())).toEqual([]);
  });

  it("preserves only newer unread messages in background and replays independent unconfirmed maxima", async () => {
    remote.push(unread(4, "d"));
    (await open()).close();
    openConversation("c");
    openConversation("d");
    vi.stubGlobal("document", { hidden: true, hasFocus: () => false });
    remote = [unread(8), unread(6, "d")];
    const socket = await reconnect();
    expect(reads(socket)).toEqual([read(7), read(4, "d")]);
    expect(getState().conversations.map((c) => c.unread_count)).toEqual([1, 2]);
    socket.frame({ type: "read_sync", conversation_id: "c", seq: 7 });
    socket.frame({ type: "read_sync", conversation_id: "d", seq: 3 });
    socket.close();
    expect(reads(await reconnect())).toEqual([read(4, "d")]);
  });

  it("replays the highest live or sync read even when its confirmation was lost", async () => {
    setState({ messages: { c: [message(7)] } });
    const socket = await open();
    openConversation("c");
    socket.frame({ type: "message", message: message(8) });
    socket.frame({
      type: "sync_messages", conversation_id: "c", messages: [message(9)], has_more: false,
      request_id: socket.sent.find((frame) => frame.type === "sync")?.request_id,
    });
    expect(reads(socket)).toEqual([read(7), read(8), read(9)]);
    socket.frame({ type: "read_sync", conversation_id: "c", seq: 8 });
    setState({ activeConv: null });
    socket.close();
    remote = [unread(9)];
    expect(reads(await reconnect())).toEqual([read(9)]);
  });

  it("reads new messages on foreground reconnect even without an earlier pending read", async () => {
    remote = [{ ...unread(7), unread_count: 0, has_mention: false }];
    const first = await open();
    openConversation("c");
    expect(reads(first)).toEqual([]);
    first.close();
    remote = [unread(8)];
    expect(reads(await reconnect())).toEqual([read(8)]);
    expect(getState().conversations[0].unread_count).toBe(0);
  });

  it("forgets unconfirmed reads when leaving a group even if the next bootstrap is partial", async () => {
    const socket = await open();
    openConversation("c");
    expect(reads(socket)).toEqual([read(7)]);
    vi.spyOn(convs, "leave").mockResolvedValue(undefined);
    await leaveGroup("c");
    socket.close();
    vi.mocked(bootstrap.fetch).mockResolvedValueOnce({ friends: [] });
    expect(reads(await reconnect())).toEqual([]);
  });

  it.each(["account", "server"])("isolates unconfirmed reads after a %s switch", async (change) => {
    const originalServer = getServer();
    const oldSocket = await open();
    oldSocket.close();
    openConversation("c");
    try {
      if (change === "server") setServer("https://second.example.test");
      const user = change === "account" ? { ...me, id: "second" } : me;
      saveSession({ user, access_token: "b", refresh_token: "s", access_expires_in: 900 });
      setState({ me: user, activeConv: null, conversations: [] });
      const socket = await open();
      oldSocket.frame({ type: "read_sync", conversation_id: "c", seq: 7 });
      expect(reads(socket)).toEqual([]);
      expect(getState().conversations[0].unread_count).toBe(7);
    } finally {
      setServer(originalServer);
    }
  });

  it.each(["account", "server"])("drops pending notification read when %s changes before catalog flush (H-22)", async (change) => {
    const originalServer = getServer();
    let finishCatalog!: (v: ConversationView[]) => void;
    const socket = await open();
    vi.mocked(convs.list).mockReturnValueOnce(new Promise((r) => { finishCatalog = r; }));
    openConversationFromNotification("new-group");
    expect(getState().activeConv).toBe("new-group");
    try {
      if (change === "account") {
        setState({ me: { ...me, id: "second" } });
      } else {
        setServer("https://second.example.test");
      }
      finishCatalog([unread(7), unread(3, "new-group")]);
      await vi.advanceTimersByTimeAsync(0);
      expect(reads(socket)).toEqual([]);
    } finally {
      setServer(originalServer);
    }
  });
});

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
  it("persists aiContext from sendChat across reload and sends ai_context on WS frames", async () => {
    const aiContext = {
      project_id: "proj-1",
      identity_id: "ident-1",
      model_override: "claude-3.7-sonnet",
      thinking_level: "high",
      permission_policy: "auto_read" as const,
      referenced_message_ids: ["m1", "m2"],
    };
    const first = await open();
    sendChat("c", "review this", undefined, undefined, false, { aiContext });
    expect(getState().messages.c[0].ai_context).toEqual(aiContext);
    const sent1 = first.sent.filter((f) => f.type === "send_message");
    expect(sent1).toHaveLength(1);
    expect(sent1[0].ai_context).toEqual(aiContext);

    // 模拟刷新重启（未收到 ack）：outbox 持久化并重放 ai_context
    stopWs();
    setState({ messages: {} });
    const second = await open();
    expect(getState().messages.c[0].ai_context).toEqual(aiContext);
    const sent2 = second.sent.filter((f) => f.type === "send_message");
    expect(sent2).toHaveLength(1);
    expect(sent2[0].ai_context).toEqual(aiContext);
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

describe("offline staged attachment outbox", () => {
  it("uploads staged local attachment via POST /v1/files on reconnect before sending WS frame", async () => {
    const uploadedAtt = {
      id: "att-srv-42",
      file_name: "shot.png",
      mime: "image/png",
      size: 4,
      width: 1,
      height: 1,
      duration_ms: null,
    };
    const baseFetch = globalThis.fetch;
    const uploadSpy = vi.fn();
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string, init?: RequestInit) => {
        if (String(url).endsWith("/v1/files") && init?.method === "POST") {
          uploadSpy(url, init);
          return Response.json(uploadedAtt);
        }
        return (baseFetch as unknown as (u: string, i?: RequestInit) => Promise<Response>)(url, init);
      }),
    );

    const first = await open();
    first.close(); // 离线状态

    const aiContext = { project_id: "stage-project", referenced_message_ids: ["ref-1"] };
    const fakeFile = new File([new Uint8Array([1, 2, 3, 4])], "shot.png", { type: "image/png" });
    sendChat(
      "c",
      "",
      {
        id: "local:tmp-1",
        file_name: "shot.png",
        mime: "image/png",
        size: 4,
        width: null,
        height: null,
        duration_ms: null,
      },
      undefined,
      false,
      {
        aiContext,
        file: fakeFile,
        staged: {
          file_name: "shot.png",
          mime: "image/png",
          size: 4,
          local_path: "/tmp/staged/shot.png",
        },
      },
    );

    // 离线期间未发任何 WS 帧
    expect(uploadSpy).not.toHaveBeenCalled();

    // 重连后自动先上传附件，再发送带服务端 attachment_id 的 send_message
    await vi.advanceTimersByTimeAsync(1000);
    const second = Socket.all[Socket.all.length - 1];
    second.onopen?.();
    await vi.waitFor(() => {
      const sent = second.sent.filter((f) => f.type === "send_message");
      expect(sent).toHaveLength(1);
      expect(sent[0].attachment_id).toBe("att-srv-42");
      expect(sent[0].content).toBe("");
      expect(sent[0].ai_context).toEqual(aiContext);
    });
    expect(uploadSpy).toHaveBeenCalledTimes(1);
    expect(getState().messages.c[0].ai_context).toEqual(aiContext);
    expect(getState().messages.c[0].attachment?.id).toBe("att-srv-42");
  });

  it("flushes on the current WebSocket if a reconnect happens while staged upload is in-flight", async () => {
    const uploadedAtt = {
      id: "att-srv-reconnect",
      file_name: "shot.png",
      mime: "image/png",
      size: 4,
      width: 1,
      height: 1,
      duration_ms: null,
    };
    const baseFetch = globalThis.fetch;
    let resolveUpload!: (res: Response) => void;
    const uploadSpy = vi.fn();
    vi.stubGlobal(
      "fetch",
      vi.fn((url: string, init?: RequestInit) => {
        if (String(url).endsWith("/v1/files") && init?.method === "POST") {
          uploadSpy(url, init);
          return new Promise<Response>((resolve) => {
            resolveUpload = resolve;
          });
        }
        return (baseFetch as unknown as (u: string, i?: RequestInit) => Promise<Response>)(url, init);
      }),
    );

    const first = await open();
    first.close(); // offline

    const fakeFile = new File([new Uint8Array([1, 2, 3, 4])], "shot.png", { type: "image/png" });
    sendChat(
      "c",
      "hi",
      {
        id: "local:tmp-reconn",
        file_name: "shot.png",
        mime: "image/png",
        size: 4,
        width: null,
        height: null,
        duration_ms: null,
      },
      undefined,
      false,
      {
        file: fakeFile,
        staged: {
          file_name: "shot.png",
          mime: "image/png",
          size: 4,
          local_path: "/tmp/staged/shot.png",
        },
      },
    );

    // Reconnect #1 starts the HTTP upload
    await vi.advanceTimersByTimeAsync(1000);
    const second = Socket.all[Socket.all.length - 1];
    second.onopen?.();
    await vi.waitFor(() => expect(uploadSpy).toHaveBeenCalledTimes(1));

    // While HTTP upload is still in-flight, WebSocket reconnects to a third socket
    second.close();
    await vi.advanceTimersByTimeAsync(1000);
    const third = Socket.all[Socket.all.length - 1];
    expect(third).not.toBe(second);
    third.onopen?.();
    await vi.waitFor(() => expect(getState().wsReady).toBe(true));
    // Still only 1 upload (not duplicated) and no send_message yet
    expect(uploadSpy).toHaveBeenCalledTimes(1);
    expect(third.sent.filter((f) => f.type === "send_message")).toHaveLength(0);

    // Now finish the HTTP upload -> must immediately flush on `third`
    resolveUpload(Response.json(uploadedAtt));
    await vi.waitFor(() => {
      const sent = third.sent.filter((f) => f.type === "send_message");
      expect(sent).toHaveLength(1);
      expect(sent[0]).not.toHaveProperty("ai_context");
      expect(sent[0].attachment_id).toBe("att-srv-reconnect");
      expect(sent[0].content).toBe("hi");
    });
  });

  it("retries transient 503 upload errors with backoff and eventually sends", async () => {
    const uploadedAtt = {
      id: "att-srv-retry-ok",
      file_name: "retry.png",
      mime: "image/png",
      size: 4,
      width: 1,
      height: 1,
      duration_ms: null,
    };
    const baseFetch = globalThis.fetch;
    let uploadAttempts = 0;
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string, init?: RequestInit) => {
        if (String(url).endsWith("/v1/files") && init?.method === "POST") {
          uploadAttempts++;
          if (uploadAttempts === 1) {
            return Response.json({ error: "service unavailable" }, { status: 503 });
          }
          return Response.json(uploadedAtt);
        }
        return (baseFetch as unknown as (u: string, i?: RequestInit) => Promise<Response>)(url, init);
      }),
    );

    const first = await open();
    first.close();

    const fakeFile = new File([new Uint8Array([1, 2, 3, 4])], "retry.png", { type: "image/png" });
    sendChat(
      "c",
      "",
      {
        id: "local:tmp-503",
        file_name: "retry.png",
        mime: "image/png",
        size: 4,
        width: null,
        height: null,
        duration_ms: null,
      },
      undefined,
      false,
      {
        file: fakeFile,
        staged: {
          file_name: "retry.png",
          mime: "image/png",
          size: 4,
          local_path: "/tmp/staged/retry.png",
        },
      },
    );

    await vi.advanceTimersByTimeAsync(1000);
    const second = Socket.all[Socket.all.length - 1];
    second.onopen?.();
    await vi.waitFor(() => expect(uploadAttempts).toBe(1));
    expect(second.sent.filter((f) => f.type === "send_message")).toHaveLength(0);

    // Advance past first backoff delay (1000ms) -> retries and succeeds
    await vi.advanceTimersByTimeAsync(1000);
    await vi.waitFor(() => {
      expect(uploadAttempts).toBe(2);
      const sent = second.sent.filter((f) => f.type === "send_message");
      expect(sent).toHaveLength(1);
      expect(sent[0].attachment_id).toBe("att-srv-retry-ok");
    });
  });

  it("marks staged attachment failed after exhausting transient 503 retries", async () => {
    const baseFetch = globalThis.fetch;
    let uploadAttempts = 0;
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string, init?: RequestInit) => {
        if (String(url).endsWith("/v1/files") && init?.method === "POST") {
          uploadAttempts++;
          return Response.json({ error: "temporary outage" }, { status: 503 });
        }
        return (baseFetch as unknown as (u: string, i?: RequestInit) => Promise<Response>)(url, init);
      }),
    );

    const first = await open();
    first.close();

    const fakeFile = new File([new Uint8Array([1, 2, 3, 4])], "fail.png", { type: "image/png" });
    sendChat(
      "c",
      "",
      {
        id: "local:tmp-503-max",
        file_name: "fail.png",
        mime: "image/png",
        size: 4,
        width: null,
        height: null,
        duration_ms: null,
      },
      undefined,
      false,
      {
        file: fakeFile,
        staged: {
          file_name: "fail.png",
          mime: "image/png",
          size: 4,
          local_path: "/tmp/staged/fail.png",
        },
      },
    );

    await vi.advanceTimersByTimeAsync(1000);
    const second = Socket.all[Socket.all.length - 1];
    second.onopen?.();
    await vi.waitFor(() => expect(uploadAttempts).toBe(1));

    // Advance through all backoff delays (1s + 2s + 4s + 8s)
    for (const delay of [1000, 2000, 4000, 8000]) {
      await vi.advanceTimersByTimeAsync(delay);
    }
    await vi.waitFor(() => {
      expect(uploadAttempts).toBe(5);
      expect(getState().messages.c[0].send_error).toBeTruthy();
    });
  });

  it("preserves selection order for offline queued attachments and trailing text in the same conversation", async () => {
    const baseFetch = globalThis.fetch;
    const uploadResolvers: Array<() => void> = [];
    const uploadedNames: string[] = [];
    vi.stubGlobal(
      "fetch",
      vi.fn((url: string, init?: RequestInit) => {
        if (String(url).endsWith("/v1/files") && init?.method === "POST") {
          const idx = uploadResolvers.length;
          const fileName = idx === 0 ? "first.png" : "second.png";
          uploadedNames.push(fileName);
          return new Promise<Response>((resolve) => {
            uploadResolvers.push(() =>
              resolve(
                Response.json({
                  id: `att-srv-${idx + 1}`,
                  file_name: fileName,
                  mime: "image/png",
                  size: 4,
                  width: 1,
                  height: 1,
                  duration_ms: null,
                }),
              ),
            );
          });
        }
        return (baseFetch as unknown as (u: string, i?: RequestInit) => Promise<Response>)(url, init);
      }),
    );

    const first = await open();
    first.close(); // offline

    const file1 = new File([new Uint8Array([1])], "first.png", { type: "image/png" });
    const file2 = new File([new Uint8Array([2])], "second.png", { type: "image/png" });
    sendChat(
      "c",
      "",
      { id: "local:1", file_name: "first.png", mime: "image/png", size: 1, width: null, height: null, duration_ms: null },
      undefined,
      false,
      { file: file1, staged: { file_name: "first.png", mime: "image/png", size: 1, local_path: "/tmp/staged/first.png" } },
    );
    sendChat(
      "c",
      "",
      { id: "local:2", file_name: "second.png", mime: "image/png", size: 1, width: null, height: null, duration_ms: null },
      undefined,
      false,
      { file: file2, staged: { file_name: "second.png", mime: "image/png", size: 1, local_path: "/tmp/staged/second.png" } },
    );
    sendChat("c", "trailing text");

    await vi.advanceTimersByTimeAsync(1000);
    const second = Socket.all[Socket.all.length - 1];
    second.onopen?.();

    // Only the first attachment upload starts; second attachment and trailing text must wait
    await vi.waitFor(() => expect(uploadResolvers).toHaveLength(1));
    expect(uploadedNames).toEqual(["first.png"]);
    expect(second.sent.filter((f) => f.type === "send_message")).toHaveLength(0);

    // Finish first upload -> sends first message, then starts second upload
    uploadResolvers[0]();
    await vi.waitFor(() => {
      const sent = second.sent.filter((f) => f.type === "send_message");
      expect(sent).toHaveLength(1);
      expect(sent[0].attachment_id).toBe("att-srv-1");
      expect(uploadResolvers).toHaveLength(2);
    });
    expect(uploadedNames).toEqual(["first.png", "second.png"]);

    // Finish second upload -> sends second message, then trailing text in exact order
    uploadResolvers[1]();
    await vi.waitFor(() => {
      const sent = second.sent.filter((f) => f.type === "send_message");
      expect(sent).toHaveLength(3);
      expect(sent[0].attachment_id).toBe("att-srv-1");
      expect(sent[1].attachment_id).toBe("att-srv-2");
      expect(sent[2].content).toBe("trailing text");
      expect(sent[2].attachment_id).toBeUndefined();
    });
  });

  it("provides local preview for offline queued attachments and revokes URLs on confirmation or discard", async () => {
    const createdUrls: string[] = [];
    const revokedUrls: string[] = [];
    const createSpy = vi.spyOn(URL, "createObjectURL").mockImplementation(() => {
      const url = `blob:mock-${createdUrls.length + 1}`;
      createdUrls.push(url);
      return url;
    });
    const revokeSpy = vi.spyOn(URL, "revokeObjectURL").mockImplementation((url) => {
      revokedUrls.push(url);
    });
    try {
      const first = await open();
      first.close(); // offline

      const fileA = new File([new Uint8Array([1, 2, 3])], "a.png", { type: "image/png" });
      const fileB = new File([new Uint8Array([4, 5, 6])], "b.png", { type: "image/png" });
      const cidA = sendChat(
        "c",
        "",
        { id: "local:att-a", file_name: "a.png", mime: "image/png", size: 3, width: null, height: null, duration_ms: null },
        undefined,
        false,
        { file: fileA, staged: { file_name: "a.png", mime: "image/png", size: 3, local_path: "/tmp/staged/a.png" } },
      )!;
      const cidB = sendChat(
        "c",
        "",
        { id: "local:att-b", file_name: "b.png", mime: "image/png", size: 3, width: null, height: null, duration_ms: null },
        undefined,
        false,
        { file: fileB, staged: { file_name: "b.png", mime: "image/png", size: 3, local_path: "/tmp/staged/b.png" } },
      )!;

      expect(isLocalAttachmentId("local:att-a")).toBe(true);
      expect(getPendingLocalFile("local:att-a")).toBe(fileA);
      const urlA = getPendingLocalPreviewUrl("local:att-a");
      expect(urlA).toBe("blob:mock-1");
      // Second call reuses cached object URL instead of allocating a duplicate
      expect(getPendingLocalPreviewUrl("local:att-a")).toBe("blob:mock-1");
      const urlB = getPendingLocalPreviewUrl("local:att-b");
      expect(urlB).toBe("blob:mock-2");

      // Discarding item B immediately revokes its object URL and releases its File
      discardSend(cidB);
      expect(revokedUrls).toEqual(["blob:mock-2"]);
      expect(getPendingLocalFile("local:att-b")).toBeUndefined();
      expect(getPendingLocalPreviewUrl("local:att-b")).toBeUndefined();

      // Confirming item A via message_ack revokes its object URL and releases its File
      first.frame({
        type: "message_ack",
        client_msg_id: cidA,
        message: {
          ...message(99),
          id: "srv-msg-99",
          client_msg_id: cidA,
          attachment: { id: "srv-att-99", file_name: "a.png", mime: "image/png", size: 3, width: null, height: null, duration_ms: null },
        },
      });
      expect(revokedUrls).toEqual(["blob:mock-2", "blob:mock-1"]);
      expect(getPendingLocalFile("local:att-a")).toBeUndefined();
      expect(getPendingLocalPreviewUrl("local:att-a")).toBeUndefined();
    } finally {
      createSpy.mockRestore();
      revokeSpy.mockRestore();
    }
  });

  it.each(["discard", "stop", "change session"])("does not upload a canceled staged file after its read resolves (%s)", async (action) => {
    const socket = await open();
    const attachment = { id: "local:held", file_name: "held.txt", mime: "text/plain", size: 1, width: null, height: null, duration_ms: null };
    let release!: (encoded: string) => void;
    const read = vi.spyOn(hostBridge, "readStagedAttachment")
      .mockImplementation(() => new Promise<string>((resolve) => { release = resolve; }));
    const upload = vi.spyOn(files, "upload").mockResolvedValue({ ...attachment, id: "uploaded" });
    try {
      const id = sendChat("c", "", attachment, undefined, false, {
        staged: { ...attachment, local_path: "fixture/held.txt" },
      })!;
      expect(read).toHaveBeenCalledWith("fixture/held.txt");
      if (action === "discard") discardSend(id);
      else if (action === "stop") stopWs();
      else clearSession();
      release("eA==");
      await vi.advanceTimersByTimeAsync(0);
      expect(upload).not.toHaveBeenCalled();
      expect(socket.sent.filter((f) => f.type === "send_message")).toEqual([]);
    } finally {
      read.mockRestore();
      upload.mockRestore();
    }
  });

  it("times out hanging staged uploads and unblocks subsequent messages in the same conversation", async () => {
    const baseFetch = globalThis.fetch;
    let uploadAttempts = 0;
    vi.stubGlobal(
      "fetch",
      vi.fn((url: string, init?: RequestInit) => {
        if (String(url).endsWith("/v1/files") && init?.method === "POST") {
          uploadAttempts += 1;
          // Simulate a hanging HTTP upload that never resolves
          return new Promise<Response>(() => {});
        }
        return (baseFetch as unknown as (u: string, i?: RequestInit) => Promise<Response>)(url, init);
      }),
    );

    const first = await open();
    first.close(); // offline

    const file = new File([new Uint8Array([9, 8, 7])], "hang.png", { type: "image/png" });
    sendChat(
      "c",
      "",
      { id: "local:hang", file_name: "hang.png", mime: "image/png", size: 3, width: null, height: null, duration_ms: null },
      undefined,
      false,
      { file, staged: { file_name: "hang.png", mime: "image/png", size: 3, local_path: "/tmp/staged/hang.png" } },
    );
    sendChat("c", "after hanging upload");

    await vi.advanceTimersByTimeAsync(1000);
    const second = Socket.all[Socket.all.length - 1];
    second.onopen?.();

    // Initially blocked by the hanging upload
    await vi.waitFor(() => expect(uploadAttempts).toBe(1));
    expect(second.sent.filter((f) => f.type === "send_message")).toHaveLength(0);

    // Advance through initial timeout (60s) + 4 retries ([1s, 2s, 4s, 8s] each timing out at 60s)
    for (const retryDelay of [1_000, 2_000, 4_000, 8_000]) {
      await vi.advanceTimersByTimeAsync(60_000);
      await vi.advanceTimersByTimeAsync(retryDelay);
    }
    await vi.advanceTimersByTimeAsync(60_000);

    await vi.waitFor(() => {
      expect(uploadAttempts).toBe(5);
      expect(getState().messages.c[0].send_error).toContain("超时");
      const sent = second.sent.filter((f) => f.type === "send_message");
      expect(sent).toHaveLength(1);
      expect(sent[0].content).toBe("after hanging upload");
    });
  });

  it("allows slow staged uploads with continuous progress to exceed 60s without timing out", async () => {
    const uploadInstances: Array<{
      upload: { onprogress: ((e: { loaded: number; total: number; lengthComputable: boolean }) => void) | null };
      onload: (() => void) | null;
      onerror: (() => void) | null;
      onabort: (() => void) | null;
      status: number;
      responseText: string;
      aborted: boolean;
      open: () => void;
      setRequestHeader: () => void;
      send: () => void;
      abort: () => void;
    }> = [];

    class FakeXHR {
      upload = {
        onprogress: null as ((e: { loaded: number; total: number; lengthComputable: boolean }) => void) | null,
      };
      onload: (() => void) | null = null;
      onerror: (() => void) | null = null;
      onabort: (() => void) | null = null;
      status = 0;
      responseText = "";
      aborted = false;
      open() {}
      setRequestHeader() {}
      send() {
        uploadInstances.push(this);
      }
      abort() {
        this.aborted = true;
        this.onabort?.();
      }
    }

    const prevXhr = (globalThis as Record<string, unknown>).XMLHttpRequest;
    vi.stubGlobal("XMLHttpRequest", FakeXHR);
    try {
      const first = await open();
      first.close(); // offline

      const payload = new Uint8Array(2 * 1024 * 1024); // 2 MiB
      const file = new File([payload], "slow-video.bin", { type: "application/octet-stream" });
      sendChat(
        "c",
        "",
        {
          id: "local:slow",
          file_name: "slow-video.bin",
          mime: "application/octet-stream",
          size: payload.byteLength,
          width: null,
          height: null,
          duration_ms: null,
        },
        undefined,
        false,
        {
          file,
          staged: {
            file_name: "slow-video.bin",
            mime: "application/octet-stream",
            size: payload.byteLength,
            local_path: "/tmp/staged/slow-video.bin",
          },
        },
      );

      await vi.advanceTimersByTimeAsync(1000);
      const second = Socket.all[Socket.all.length - 1];
      second.onopen?.();

      await vi.waitFor(() => expect(uploadInstances).toHaveLength(1));
      const xhr = uploadInstances[0];

      // Simulate slow upload taking 95 seconds (> 60s stall limit) with progress every 20s
      let loaded = 0;
      for (let step = 1; step <= 4; step++) {
        await vi.advanceTimersByTimeAsync(20_000);
        loaded += 400_000;
        xhr.upload.onprogress?.({ loaded, total: payload.byteLength, lengthComputable: true });
      }
      await vi.advanceTimersByTimeAsync(15_000);
      expect(xhr.aborted).toBe(false);
      expect(uploadInstances).toHaveLength(1);

      // Complete upload at t = 95s
      xhr.status = 200;
      xhr.responseText = JSON.stringify({
        id: "srv-slow-1",
        file_name: "slow-video.bin",
        mime: "application/octet-stream",
        size: payload.byteLength,
        width: null,
        height: null,
        duration_ms: null,
      });
      xhr.onload?.();

      await vi.waitFor(() => {
        const sent = second.sent.filter((f) => f.type === "send_message");
        expect(sent).toHaveLength(1);
        expect(sent[0].attachment_id).toBe("srv-slow-1");
      });
      expect(uploadInstances).toHaveLength(1);
    } finally {
      if (prevXhr === undefined) {
        delete (globalThis as Record<string, unknown>).XMLHttpRequest;
      } else {
        vi.stubGlobal("XMLHttpRequest", prevXhr);
      }
    }
  });

  it.each(["complete", "reach total limit"])("tracks upload progress per HTTP request after 401 token refresh retry while keeping total budget (%s)", async (outcome) => {
    const uploadInstances: Array<{
      upload: { onprogress: ((e: { loaded: number; total: number; lengthComputable: boolean }) => void) | null };
      onload: (() => void) | null;
      onerror: (() => void) | null;
      onabort: (() => void) | null;
      status: number;
      responseText: string;
      aborted: boolean;
      open: () => void;
      setRequestHeader: () => void;
      send: () => void;
      abort: () => void;
    }> = [];

    class FakeXHR {
      upload = {
        onprogress: null as ((e: { loaded: number; total: number; lengthComputable: boolean }) => void) | null,
      };
      onload: (() => void) | null = null;
      onerror: (() => void) | null = null;
      onabort: (() => void) | null = null;
      status = 0;
      responseText = "";
      aborted = false;
      open() {}
      setRequestHeader() {}
      send() {
        uploadInstances.push(this);
      }
      abort() {
        this.aborted = true;
        this.onabort?.();
      }
    }

    const baseFetch = globalThis.fetch;
    vi.stubGlobal(
      "fetch",
      vi.fn((url: string, init?: RequestInit) => {
        if (String(url).endsWith("/v1/auth/refresh")) {
          return Promise.resolve(
            new Response(
              JSON.stringify({
                access_token: "fresh-access",
                refresh_token: "fresh-refresh",
                access_expires_in: 900,
                user: me,
              }),
              { status: 200, headers: { "Content-Type": "application/json" } },
            ),
          );
        }
        return (baseFetch as unknown as (u: string, i?: RequestInit) => Promise<Response>)(url, init);
      }),
    );

    const prevXhr = (globalThis as Record<string, unknown>).XMLHttpRequest;
    vi.stubGlobal("XMLHttpRequest", FakeXHR);
    try {
      const first = await open();
      first.close(); // offline

      const payload = new Uint8Array(2 * 1024 * 1024); // 2 MiB
      const file = new File([payload], "retry-after-401.bin", { type: "application/octet-stream" });
      sendChat(
        "c",
        "",
        {
          id: "local:retry401",
          file_name: "retry-after-401.bin",
          mime: "application/octet-stream",
          size: payload.byteLength,
          width: null,
          height: null,
          duration_ms: null,
        },
        undefined,
        false,
        {
          file,
          staged: {
            file_name: "retry-after-401.bin",
            mime: "application/octet-stream",
            size: payload.byteLength,
            local_path: "/tmp/staged/retry-after-401.bin",
          },
        },
      );

      await vi.advanceTimersByTimeAsync(1000);
      const second = Socket.all[Socket.all.length - 1];
      second.onopen?.();

      await vi.waitFor(() => expect(uploadInstances).toHaveLength(1));
      const xhr1 = uploadInstances[0];
      await vi.advanceTimersByTimeAsync(30_000);
      // First XHR reports high progress (1.5 MiB), then gets 401 triggering token refresh
      xhr1.upload.onprogress?.({ loaded: 1_500_000, total: payload.byteLength, lengthComputable: true });
      xhr1.status = 401;
      xhr1.responseText = JSON.stringify({ error: "token expired" });
      xhr1.onload?.();

      await vi.waitFor(() => expect(uploadInstances).toHaveLength(2));
      const xhr2 = uploadInstances[1];

      // Second XHR starts from 0 and reports smaller loaded values (< 1.5 MiB) every 15s for 75s (> 60s stall window)
      for (let step = 1; step <= 5; step++) {
        await vi.advanceTimersByTimeAsync(15_000);
        xhr2.upload.onprogress?.({
          loaded: step * 200_000,
          total: payload.byteLength,
          lengthComputable: true,
        });
      }
      expect(xhr2.aborted).toBe(false);
      expect(uploadInstances).toHaveLength(2);
      if (outcome === "reach total limit") {
        // 2 MiB has one 152s budget across both requests. Progress through 150s
        // cannot extend it, and counting from the retry would incorrectly allow 182s.
        for (let step = 6; step <= 8; step++) {
          await vi.advanceTimersByTimeAsync(15_000);
          xhr2.upload.onprogress?.({ loaded: step * 200_000, total: payload.byteLength, lengthComputable: true });
        }
        expect(xhr2.aborted).toBe(false);
        await vi.advanceTimersByTimeAsync(2_500);
        expect(xhr2.aborted).toBe(true);
        expect(second.sent.filter((f) => f.type === "send_message")).toHaveLength(0);
        return;
      }

      xhr2.status = 200;
      xhr2.responseText = JSON.stringify({
        id: "srv-retry401-ok",
        file_name: "retry-after-401.bin",
        mime: "application/octet-stream",
        size: payload.byteLength,
        width: null,
        height: null,
        duration_ms: null,
      });
      xhr2.onload?.();

      await vi.waitFor(() => {
        const sent = second.sent.filter((f) => f.type === "send_message");
        expect(sent).toHaveLength(1);
        expect(sent[0].attachment_id).toBe("srv-retry401-ok");
      });
    } finally {
      if (prevXhr === undefined) {
        delete (globalThis as Record<string, unknown>).XMLHttpRequest;
      } else {
        vi.stubGlobal("XMLHttpRequest", prevXhr);
      }
    }
  });
});

describe("unified bootstrap in ws.afterOpen", () => {
  it("fetches /v1/bootstrap once without include_acp on non-desktop and issues zero duplicate catalog/profile/supervisor calls", async () => {
    const urls: string[] = [];
    vi.stubGlobal("fetch", vi.fn(async (url: string) => {
      urls.push(url);
      if (url.endsWith("/ws/ticket")) return Response.json({ ticket: "t" });
      if (url.endsWith("/v1/bootstrap")) {
        return Response.json({
          me: { ...me, display_name: "Updated Me" },
          conversations: [conversation()],
          friends: [{ user: { ...me, id: "f1", username: "f1" }, since: "2026-01-01" }],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        });
      }
      return new Response("unexpected", { status: 500 });
    }));

    await open();

    const nonTicket = urls.filter((u) => !u.endsWith("/ws/ticket"));
    expect(nonTicket).toHaveLength(1);
    expect(nonTicket[0]).toMatch(/\/v1\/bootstrap$/);
    expect(nonTicket[0]).not.toContain("include_acp");
    expect(getState().me?.display_name).toBe("Updated Me");
    expect(getState().friendsLoaded).toBe(true);
    expect(getState().friends).toHaveLength(1);
    expect(getState().acpLoaded).toBe(false);
  });

  it("passes include_acp=1 on desktop shell and hydrates acp + supervisors in one request", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    vi.stubGlobal("navigator", { userAgent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64)" });
    const urls: string[] = [];
    vi.stubGlobal("fetch", vi.fn(async (url: string) => {
      urls.push(url);
      if (url.endsWith("/ws/ticket")) return Response.json({ ticket: "t" });
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        return Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [
            {
              bot_user_id: "bot-1",
              username: "sup_1",
              display_name: "Sup 1",
              host_id: "h1",
              host_name: "Mac",
              host_online: true,
              my_role: "owner",
              driver_kind: "acp_cli",
              driver_config: {},
              trigger_policy: "owner_only",
              allowed_sender_ids: [],
              notify_conv_ids: [],
              profile_md: "",
              profile_version: 1,
              max_parallel_workers: 2,
              max_hop_depth: 2,
              disabled_at: null,
              created_at: "2026-01-01",
              updated_at: "2026-01-01",
            },
          ],
          acp: {
            settings: { default_permission: "ask" },
            hosts: [],
            agents: [],
            workspaces: [],
            sessions: [],
          },
        });
      }
      return new Response("unexpected", { status: 500 });
    }));

    await open();

    const nonTicket = urls.filter((u) => !u.endsWith("/ws/ticket"));
    expect(nonTicket).toHaveLength(1);
    expect(nonTicket[0]).toMatch(/\/v1\/bootstrap\?include_acp=1$/);
    expect(getState().supervisors.map((s) => s.bot_user_id)).toEqual(["bot-1"]);
    expect(getState().acpLoaded).toBe(true);
    expect(getState().acpSettings.default_permission).toBe("ask");
  });

  it("falls back to deduplicated legacy endpoints on 404 and skips /v1/bootstrap on reconnect", async () => {
    const urls: string[] = [];
    vi.stubGlobal("fetch", vi.fn(async (url: string) => {
      urls.push(url);
      if (url.endsWith("/ws/ticket")) return Response.json({ ticket: "t" });
      if (url.includes("/v1/bootstrap")) {
        return Response.json({ error: "unknown_api" }, { status: 404 });
      }
      if (url.endsWith("/users/me")) return Response.json({ ...me, display_name: "Legacy Me" });
      if (url.endsWith("/conversations")) return Response.json([conversation()]);
      if (url.endsWith("/friends")) return Response.json([]);
      if (url.endsWith("/friends/requests")) return Response.json({ incoming: [], outgoing: [] });
      if (url.endsWith("/supervisors")) return Response.json([]);
      return new Response("unexpected", { status: 500 });
    }));

    const first = await open();
    expect(urls.filter((u) => u.includes("/v1/bootstrap"))).toHaveLength(1);
    expect(urls.filter((u) => u.endsWith("/users/me"))).toHaveLength(1);
    expect(urls.filter((u) => u.endsWith("/conversations"))).toHaveLength(1);
    expect(urls.filter((u) => u.includes("/acp/bootstrap"))).toHaveLength(0);
    expect(getState().me?.display_name).toBe("Legacy Me");

    // Reconnect should go directly to legacy endpoints without hitting /v1/bootstrap again
    urls.length = 0;
    first.close();
    await vi.advanceTimersByTimeAsync(1_000);
    const second = Socket.all[Socket.all.length - 1];
    second.onopen?.();
    await vi.advanceTimersByTimeAsync(0);

    expect(urls.filter((u) => u.includes("/v1/bootstrap"))).toHaveLength(0);
    expect(urls.filter((u) => u.endsWith("/users/me"))).toHaveLength(1);
  });

  it("discards an in-flight bootstrap response when the session generation changes", async () => {
    let resolveBootstrap!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.includes("/v1/bootstrap")) {
        return new Promise<Response>((resolve) => {
          resolveBootstrap = resolve;
        });
      }
      return Promise.resolve(Response.json([]));
    }));

    await startWs();
    const sock = Socket.all[Socket.all.length - 1];
    sock.onopen?.();
    await vi.advanceTimersByTimeAsync(0);

    // Switch session while bootstrap is in flight
    saveSession({
      user: { ...me, id: "other", username: "other", display_name: "Other" },
      access_token: "b",
      refresh_token: "rb",
      access_expires_in: 900,
    });
    setState({ me: { ...me, id: "other", username: "other", display_name: "Other" } });

    resolveBootstrap(Response.json({
      me: { ...me, display_name: "Stale Me" },
      conversations: [],
      friends: [],
      requests: { incoming: [], outgoing: [] },
      supervisors: [],
    }));
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().me?.id).toBe("other");
    expect(getState().me?.display_name).toBe("Other");
  });

  it("hydrates profile, catalogs, and friendsLoaded via runBootstrap even when WebSocket never opens", async () => {
    setState({ conversations: [], friends: [], friendsLoaded: false });
    const urls: string[] = [];
    vi.stubGlobal("fetch", vi.fn(async (url: string) => {
      urls.push(url);
      if (url.endsWith("/ws/ticket")) return Response.json({ ticket: "t" });
      if (url.endsWith("/v1/bootstrap")) {
        return Response.json({
          me: { ...me, display_name: "HTTP Only Me" },
          conversations: [conversation()],
          friends: [{ user: { ...me, id: "f1", username: "f1" }, since: "2026-01-01" }],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        });
      }
      return new Response("unexpected", { status: 500 });
    }));

    // Kick off bootstrap and WS in parallel; never fire sock.onopen
    const bootP = runBootstrap();
    await startWs();
    await bootP;

    expect(getState().wsReady).toBe(false);
    expect(urls.filter((u) => u.endsWith("/v1/bootstrap"))).toHaveLength(1);
    expect(getState().me?.display_name).toBe("HTTP Only Me");
    expect(getState().conversations).toHaveLength(1);
    expect(getState().friends).toHaveLength(1);
    expect(getState().friendsLoaded).toBe(true);
  });

  it("runs a fresh post-open bootstrap on WS onopen so conversations created after boot bootstrap become visible and discards stale out-of-order responses", async () => {
    const newGroup = {
      ...conversation(),
      id: "g-new",
      kind: "group" as const,
      peer: null,
      name: "New Group",
    };

    // Case 1: boot bootstrap finishes BEFORE WS onopen, and a new group is created in the gap
    let bootCount = 0;
    vi.stubGlobal("fetch", vi.fn(async (url: string) => {
      if (url.endsWith("/ws/ticket")) return Response.json({ ticket: "t" });
      if (url.endsWith("/v1/bootstrap")) {
        bootCount++;
        return Response.json({
          me: { ...me, display_name: `Boot ${bootCount}` },
          conversations: bootCount === 1 ? [conversation()] : [conversation(), newGroup],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        });
      }
      return new Response("unexpected", { status: 500 });
    }));

    await runBootstrap();
    expect(bootCount).toBe(1);
    expect(getState().conversations.map((c) => c.id)).toEqual(["c"]);

    await open();
    expect(bootCount).toBe(2);
    expect(getState().conversations.map((c) => c.id)).toEqual(["c", "g-new"]);
    expect(getState().me?.display_name).toBe("Boot 2");

    // Case 2: pre-open boot bootstrap is still in-flight when WS opens and resolves AFTER post-open bootstrap
    stopWs();
    setState({ conversations: [], friends: [], friendsLoaded: false });
    bootCount = 0;
    let resolvePreOpen!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        bootCount++;
        if (bootCount === 1) {
          return new Promise<Response>((resolve) => {
            resolvePreOpen = resolve;
          });
        }
        return Promise.resolve(Response.json({
          me: { ...me, display_name: "Post-Open Fresh" },
          conversations: [conversation(), newGroup],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const preOpenP = runBootstrap();
    await open();
    expect(bootCount).toBe(2);
    expect(getState().me?.display_name).toBe("Post-Open Fresh");
    expect(getState().conversations.map((c) => c.id)).toEqual(["c", "g-new"]);

    // Stale pre-open response arrives later and must be discarded
    resolvePreOpen(Response.json({
      me: { ...me, display_name: "Stale Pre-Open" },
      conversations: [conversation()],
      friends: [],
      requests: { incoming: [], outgoing: [] },
      supervisors: [],
    }));
    await preOpenP;
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().me?.display_name).toBe("Post-Open Fresh");
    expect(getState().conversations.map((c) => c.id)).toEqual(["c", "g-new"]);
  });

  it.each([false, true])(
    "flushes pending notification read once WS opens when clicked after boot bootstrap completes (postOpenFails=%s)",
    async (postOpenFails) => {
      const unread = { ...conversation(), last_seq: 9, unread_count: 2, has_mention: true };
      setState({ conversations: [], friendsLoaded: false });
      let bootCount = 0;
      vi.stubGlobal("fetch", vi.fn(async (url: string) => {
        if (url.endsWith("/ws/ticket")) return Response.json({ ticket: "t" });
        if (url.endsWith("/v1/bootstrap")) {
          bootCount++;
          if (bootCount > 1 && postOpenFails) {
            return new Response("server error", { status: 500 });
          }
          return Response.json({
            me,
            conversations: [bootCount === 1 ? unread : { ...unread, last_seq: 10 }],
            friends: [],
            requests: { incoming: [], outgoing: [] },
            supervisors: [],
          });
        }
        return new Response("unexpected", { status: 500 });
      }));

      // 1. Boot bootstrap completes before WS opens
      await runBootstrap();
      expect(getState().wsReady).toBe(false);
      expect(getState().friendsLoaded).toBe(true);
      expect(getState().conversations[0].unread_count).toBe(2);

      // 2. User clicks notification while wsReady === false
      openConversationFromNotification("c");
      expect(getState().activeConv).toBe("c");
      expect(getState().conversations[0].unread_count).toBe(2);

      // 3. WS opens -> read frame must be sent and unread cleared
      const sock = await open();
      expect(sock.sent.filter((f) => f.type === "read")).toEqual([
        { type: "read", conversation_id: "c", seq: postOpenFails ? 9 : 10 },
      ]);
      expect(getState().conversations[0]).toMatchObject({ unread_count: 0, has_mention: false });
    },
  );

  it("applies fulfilled domains independently on 404 legacy fallback when /conversations returns 500", async () => {
    setState({ me: { ...me, display_name: "Cached Me" }, supervisors: [], friendsLoaded: false });
    vi.stubGlobal("fetch", vi.fn(async (url: string) => {
      if (url.endsWith("/ws/ticket")) return Response.json({ ticket: "t" });
      if (url.includes("/v1/bootstrap")) {
        return Response.json({ error: "unknown_api" }, { status: 404 });
      }
      if (url.endsWith("/users/me")) {
        return Response.json({ ...me, display_name: "Fresh Me" });
      }
      if (url.endsWith("/conversations")) {
        return new Response("internal error", { status: 500 });
      }
      if (url.endsWith("/friends")) return Response.json([]);
      if (url.endsWith("/friends/requests")) return Response.json({ incoming: [], outgoing: [] });
      if (url.endsWith("/supervisors")) {
        return Response.json([
          {
            bot_user_id: "sup-1",
            username: "sup_1",
            display_name: "Supervisor 1",
            host_id: "h1",
            host_name: "Mac",
            host_online: true,
            my_role: "owner",
            driver_kind: "acp_cli",
            driver_config: {},
            trigger_policy: "owner_only",
            allowed_sender_ids: [],
            notify_conv_ids: [],
            profile_md: "",
            profile_version: 1,
            max_parallel_workers: 2,
            max_hop_depth: 2,
            disabled_at: null,
            created_at: "2026-01-01",
            updated_at: "2026-01-01",
          },
        ]);
      }
      return new Response("unexpected", { status: 500 });
    }));

    await open();

    expect(getState().me?.display_name).toBe("Fresh Me");
    expect(getState().supervisors.map((s) => s.bot_user_id)).toEqual(["sup-1"]);
    expect(getState().friendsLoaded).toBe(true);
    // Cached conversations are preserved when /conversations returned 500
    expect(getState().conversations).toHaveLength(1);
  });

  it("hydrates healthy chat catalog when /v1/bootstrap returns degraded acp and independently retries acp", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    setState({ me: { ...me, display_name: "Cached" }, conversations: [], friendsLoaded: false, acpLoaded: false });
    let acpRetryCalls = 0;
    let acpShouldSucceed = false;
    vi.stubGlobal("fetch", vi.fn(async (url: string) => {
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        return Response.json({
          me: { ...me, display_name: "Healthy Core" },
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
          degraded: ["acp"],
        });
      }
      if (url.includes("/v1/acp/bootstrap?include_turns=0")) {
        acpRetryCalls++;
        if (!acpShouldSucceed) return new Response("acp unavailable", { status: 500 });
        return Response.json({
          settings: { default_permission: "ask" },
          hosts: [{ id: "h1", name: "Mac", os: "macos", ip: "127.0.0.1", roots: [], online: true, latency_ms: 1, last_seen: "2026-01-01" }],
          agents: [],
          workspaces: [],
          sessions: [],
        });
      }
      return new Response("unexpected", { status: 500 });
    }));

    // 1. ACP degraded in bootstrap AND independent retry fails -> core catalog still healthy
    await runBootstrap();
    await vi.advanceTimersByTimeAsync(0);
    expect(getState().me?.display_name).toBe("Healthy Core");
    expect(getState().conversations.map((c) => c.id)).toEqual(["c"]);
    expect(getState().friendsLoaded).toBe(true);
    expect(getState().acpLoaded).toBe(false);
    expect(acpRetryCalls).toBe(1);

    // 2. Next bootstrap where ACP is still degraded in /v1/bootstrap but independent retry succeeds
    acpShouldSucceed = true;
    await runBootstrap();
    await vi.advanceTimersByTimeAsync(0);
    expect(acpRetryCalls).toBe(2);
    expect(getState().acpLoaded).toBe(true);
    expect(getState().acpHosts.map((h) => h.id)).toEqual(["h1"]);
  });

  it("hydrates healthy chat catalog on desktop when /v1/bootstrap returns 500 and /acp/bootstrap fails", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    setState({ me: { ...me, display_name: "Cached" }, conversations: [], friendsLoaded: false, acpLoaded: false });
    vi.stubGlobal("fetch", vi.fn(async (url: string) => {
      if (url.endsWith("/v1/bootstrap?include_acp=1")) return new Response("boom", { status: 500 });
      if (url.endsWith("/users/me")) return Response.json({ ...me, display_name: "Recovered Me" });
      if (url.endsWith("/conversations")) return Response.json([conversation()]);
      if (url.endsWith("/friends")) return Response.json([]);
      if (url.endsWith("/friends/requests")) return Response.json({ incoming: [], outgoing: [] });
      if (url.endsWith("/supervisors")) return Response.json([]);
      if (url.includes("/acp/bootstrap")) return new Response("acp down", { status: 500 });
      return new Response("unexpected", { status: 500 });
    }));

    await runBootstrap();
    expect(getState().me?.display_name).toBe("Recovered Me");
    expect(getState().conversations.map((c) => c.id)).toEqual(["c"]);
    expect(getState().friendsLoaded).toBe(true);
    expect(getState().acpLoaded).toBe(false);
  });

  it("applies earlier successful bootstrap when a newer post-open bootstrap fails with 500", async () => {
    setState({
      me: { ...me, display_name: "Cached" },
      conversations: [],
      friends: [],
      friendsLoaded: false,
    });
    let bootCount = 0;
    let resolveFirst!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        bootCount++;
        if (bootCount === 1) {
          return new Promise<Response>((resolve) => {
            resolveFirst = resolve;
          });
        }
        return Promise.resolve(new Response("server error", { status: 500 }));
      }
      // All fallback endpoints for request #2 also return 500 so request #2 fails completely
      return Promise.resolve(new Response("server error", { status: 500 }));
    }));

    // 1. Boot bootstrap (#1) starts and stays in-flight
    const firstP = runBootstrap();
    // 2. WS opens and triggers post-open bootstrap (#2) which fails with 500
    await open();
    expect(bootCount).toBe(2);
    expect(getState().me?.display_name).toBe("Cached");
    expect(getState().friendsLoaded).toBe(false);

    // 3. Boot bootstrap (#1) resolves with 200 -> must still apply me & friendsLoaded
    resolveFirst(Response.json({
      me: { ...me, display_name: "Fresh From #1" },
      conversations: [conversation()],
      friends: [],
      requests: { incoming: [], outgoing: [] },
      supervisors: [],
    }));
    await firstP;
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().me?.display_name).toBe("Fresh From #1");
    expect(getState().conversations.map((c) => c.id)).toEqual(["c"]);
    expect(getState().friendsLoaded).toBe(true);
  });

  it("applies missing domains from an earlier full 200 bootstrap without overwriting newer me from a partial fallback", async () => {
    setState({
      me: { ...me, display_name: "Cached" },
      conversations: [],
      friends: [],
      friendsLoaded: false,
    });
    let bootCount = 0;
    let resolveFirst!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        bootCount++;
        if (bootCount === 1) {
          return new Promise<Response>((resolve) => {
            resolveFirst = resolve;
          });
        }
        return Promise.resolve(new Response("server error", { status: 500 }));
      }
      // Legacy fallback for request #2: only /users/me succeeds; all other endpoints fail
      if (url.endsWith("/users/me")) {
        return Promise.resolve(Response.json({ ...me, display_name: "Newer Me #2" }));
      }
      return Promise.resolve(new Response("server error", { status: 500 }));
    }));

    // 1. Full bootstrap #1 starts and stays in-flight
    const firstP = runBootstrap();
    // 2. WS opens and triggers bootstrap #2 -> 500 -> legacy fallback only succeeds on /users/me
    await open();
    expect(bootCount).toBe(2);
    expect(getState().me?.display_name).toBe("Newer Me #2");
    expect(getState().conversations).toHaveLength(0);
    expect(getState().friendsLoaded).toBe(false);

    // 3. Full bootstrap #1 resolves with 200 -> preserves newer me from #2 while applying conversations & friendsLoaded from #1
    resolveFirst(Response.json({
      me: { ...me, display_name: "Older Me #1" },
      conversations: [conversation()],
      friends: [{ user: { ...me, id: "f1", username: "f1" }, since: "2026-01-01" }],
      requests: { incoming: [], outgoing: [] },
      supervisors: [],
    }));
    await firstP;
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().me?.display_name).toBe("Newer Me #2");
    expect(getState().conversations.map((c) => c.id)).toEqual(["c"]);
    expect(getState().friends).toHaveLength(1);
    expect(getState().friendsLoaded).toBe(true);
  });

  it("does not overwrite a live supervisor_upserted WS event when a degraded supervisors.list() retry resolves with an empty list", async () => {
    setState({ supervisors: [] });
    let resolveSupRetry!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
          degraded: ["supervisors"],
        }));
      }
      if (url.endsWith("/supervisors")) {
        return new Promise<Response>((resolve) => {
          resolveSupRetry = resolve;
        });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    // 1. WS opens -> bootstrap returns degraded: ["supervisors"] -> supervisors.list() retry is in-flight
    const sock = await open();
    expect(resolveSupRetry).toBeTypeOf("function");

    // 2. While retry is in-flight, WS delivers supervisor_upserted
    sock.frame({
      type: "acp_event",
      event: "supervisor_upserted",
      data: {
        supervisor: {
          bot_user_id: "sup-live-1",
          username: "sup_live",
          display_name: "Live Supervisor",
          host_id: "h-live",
          host_name: "Mac",
          host_online: true,
          my_role: "owner",
          driver_kind: "acp_cli",
          driver_config: {},
          trigger_policy: "owner_only",
          allowed_sender_ids: [],
          notify_conv_ids: [],
          profile_md: "",
          profile_version: 1,
          max_parallel_workers: 2,
          max_hop_depth: 2,
          disabled_at: null,
          created_at: "2026-01-01",
          updated_at: "2026-01-01",
        },
      },
    });
    expect(getState().supervisors.map((s) => s.bot_user_id)).toEqual(["sup-live-1"]);

    // 3. Stale empty supervisors.list() resolves -> must NOT wipe out the live supervisor
    resolveSupRetry(Response.json([]));
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().supervisors.map((s) => s.bot_user_id)).toEqual(["sup-live-1"]);
  });

  it("flushes queued outbox messages and cached conversation sync immediately on reconnect without waiting for a slow bootstrap", async () => {
    const first = await open();
    first.frame({ type: "message", message: message(1) });
    first.close();

    // Queue an outgoing message while disconnected
    const cid = sendChat("c", "urgent offline msg");
    expect(cid).toBeTruthy();

    // Make the reconnect /v1/bootstrap hang until we manually resolve it
    let resolveSlowBootstrap!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.includes("/v1/bootstrap")) {
        return new Promise<Response>((resolve) => {
          resolveSlowBootstrap = resolve;
        });
      }
      if (url.endsWith("/messages/refresh")) {
        return Promise.resolve(Response.json({ messages: [], has_more: false }));
      }
      return Promise.resolve(Response.json([]));
    }));

    // Trigger reconnect timer and open the second socket
    await vi.advanceTimersByTimeAsync(1_000);
    const second = Socket.all[Socket.all.length - 1];
    expect(second).not.toBe(first);
    second.onopen?.();

    // Before /v1/bootstrap resolves, outbox and sync must already be sent
    expect(second.sent.filter((f) => f.type === "send_message").map((f) => f.client_msg_id)).toEqual([cid]);
    expect(second.sent.filter((f) => f.type === "sync")).toEqual([
      { type: "sync", conversation_id: "c", last_seq: 1, request_id: expect.any(String) },
    ]);

    // Resolving the slow bootstrap afterwards still hydrates profile & catalogs
    resolveSlowBootstrap(Response.json({
      me: { ...me, display_name: "Slow Boot Me" },
      conversations: [conversation()],
      friends: [],
      requests: { incoming: [], outgoing: [] },
      supervisors: [],
    }));
    await vi.advanceTimersByTimeAsync(0);
    expect(getState().me?.display_name).toBe("Slow Boot Me");
  });

  it("shares ACP domain generation across main bootstrap, acp_event bootstrap_changed, and refreshAcpBootstrap within the same account", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const host1 = { id: "h1", name: "Host 1", os: "macos", ip: "127.0.0.1", roots: [], online: true, latency_ms: 1, last_seen: "2026-01-01" };
    const host2 = { id: "h2", name: "Host 2", os: "linux", ip: "127.0.0.2", roots: [], online: true, latency_ms: 2, last_seen: "2026-01-01" };

    // Case 1: Slow main bootstrap (#1) is overtaken by WS acp_event bootstrap_changed (#2)
    let resolveSlowMain!: (res: Response) => void;
    let acpCallCount = 0;
    let resolveSlowEvent!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        return new Promise<Response>((resolve) => {
          resolveSlowMain = resolve;
        });
      }
      if (url.includes("/v1/acp/bootstrap?include_turns=0")) {
        acpCallCount++;
        if (acpCallCount === 1) {
          // Fast bootstrap_changed (#2)
          return Promise.resolve(Response.json({
            settings: { default_permission: "ask" },
            hosts: [host1, host2],
            agents: [],
            workspaces: [],
            sessions: [],
          }));
        }
        if (acpCallCount === 2) {
          // Slow bootstrap_changed (#3)
          return new Promise<Response>((resolve) => {
            resolveSlowEvent = resolve;
          });
        }
        // Fast refreshAcpBootstrap (#4)
        return Promise.resolve(Response.json({
          settings: { default_permission: "auto_read" },
          hosts: [host2],
          agents: [],
          workspaces: [],
          sessions: [],
        }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    // Main post-open bootstrap (#1) is still in-flight; WS delivers bootstrap_changed (#2)
    sock.frame({ type: "acp_event", event: "bootstrap_changed", data: {} });
    await vi.advanceTimersByTimeAsync(0);
    expect(getState().acpHosts.map((h) => h.id)).toEqual(["h1", "h2"]);

    // Main bootstrap (#1) resolves later with stale ACP hosts [h1] -> ACP must be ignored, while me still applies
    resolveSlowMain(Response.json({
      me: { ...me, display_name: "Main Boot Me" },
      conversations: [conversation()],
      friends: [],
      requests: { incoming: [], outgoing: [] },
      supervisors: [],
      acp: {
        settings: { default_permission: "ask" },
        hosts: [host1],
        agents: [],
        workspaces: [],
        sessions: [],
      },
    }));
    await vi.advanceTimersByTimeAsync(0);
    expect(getState().me?.display_name).toBe("Main Boot Me");
    expect(getState().acpHosts.map((h) => h.id)).toEqual(["h1", "h2"]);

    // Case 2: Slow acp_event bootstrap_changed (#3) is overtaken by refreshAcpBootstrap (#4)
    sock.frame({ type: "acp_event", event: "bootstrap_changed", data: {} });
    const newerRes = await refreshAcpBootstrap();
    expect(newerRes.applied).toBe(true);
    expect(getState().acpHosts.map((h) => h.id)).toEqual(["h2"]);
    expect(getState().acpSettings.default_permission).toBe("auto_read");

    // Stale bootstrap_changed (#3) resolves later -> must NOT overwrite #4
    resolveSlowEvent(Response.json({
      settings: { default_permission: "ask" },
      hosts: [host1],
      agents: [],
      workspaces: [],
      sessions: [],
    }));
    await vi.advanceTimersByTimeAsync(0);
    expect(getState().acpHosts.map((h) => h.id)).toEqual(["h2"]);
    expect(getState().acpSettings.default_permission).toBe("auto_read");
  });

  it("merges HTTP supervisors snapshot per supervisor ID when WS supervisor_upserted updates B during cold-start HTTP [A, B]", async () => {
    setState({ supervisors: [] });
    const makeSup = (id: string, name: string) => ({
      bot_user_id: id,
      username: id,
      display_name: name,
      host_id: `h-${id}`,
      host_name: `Host ${id}`,
      host_online: true,
      my_role: "owner" as const,
      driver_kind: "acp_cli" as const,
      driver_config: {},
      trigger_policy: "owner_only" as const,
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "",
      profile_version: 1,
      max_parallel_workers: 2,
      max_hop_depth: 2,
      disabled_at: null,
      created_at: "2026-01-01",
      updated_at: "2026-01-01",
    });

    let resolveBootstrap!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return new Promise<Response>((resolve) => {
          resolveBootstrap = resolve;
        });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    expect(resolveBootstrap).toBeTypeOf("function");

    // While HTTP [A, B] is in flight, WS delivers supervisor_upserted for B (with updated display_name)
    sock.frame({
      type: "acp_event",
      event: "supervisor_upserted",
      data: { supervisor: makeSup("sup-b", "B Live Updated") },
    });
    expect(getState().supervisors.map((s) => `${s.bot_user_id}:${s.display_name}`)).toEqual([
      "sup-b:B Live Updated",
    ]);

    // Cold-start HTTP [A, B (stale)] resolves -> must keep A from HTTP AND updated B from WS
    resolveBootstrap(Response.json({
      me,
      conversations: [conversation()],
      friends: [],
      requests: { incoming: [], outgoing: [] },
      supervisors: [makeSup("sup-a", "A From HTTP"), makeSup("sup-b", "B Stale HTTP")],
    }));
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().supervisors.map((s) => `${s.bot_user_id}:${s.display_name}`)).toEqual([
      "sup-a:A From HTTP",
      "sup-b:B Live Updated",
    ]);
  });

  it("merges HTTP supervisors snapshot per supervisor ID when WS supervisor_deleted removes A during HTTP [A, B]", async () => {
    const makeSup = (id: string, name: string) => ({
      bot_user_id: id,
      username: id,
      display_name: name,
      host_id: `h-${id}`,
      host_name: `Host ${id}`,
      host_online: true,
      my_role: "owner" as const,
      driver_kind: "acp_cli" as const,
      driver_config: {},
      trigger_policy: "owner_only" as const,
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "",
      profile_version: 1,
      max_parallel_workers: 2,
      max_hop_depth: 2,
      disabled_at: null,
      created_at: "2026-01-01",
      updated_at: "2026-01-01",
    });
    setState({ supervisors: [makeSup("sup-a", "A Cached"), makeSup("sup-b", "B Cached")] });

    let resolveBootstrap!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return new Promise<Response>((resolve) => {
          resolveBootstrap = resolve;
        });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    expect(resolveBootstrap).toBeTypeOf("function");

    // While HTTP [A, B] is in flight, WS delivers supervisor_deleted for A
    sock.frame({
      type: "acp_event",
      event: "supervisor_deleted",
      data: { bot_user_id: "sup-a", host_id: "h-sup-a" },
    });
    expect(getState().supervisors.map((s) => s.bot_user_id)).toEqual(["sup-b"]);

    // Stale HTTP [A, B] resolves -> must NOT re-add deleted A, while updating B
    resolveBootstrap(Response.json({
      me,
      conversations: [conversation()],
      friends: [],
      requests: { incoming: [], outgoing: [] },
      supervisors: [makeSup("sup-a", "A Stale"), makeSup("sup-b", "B Fresh")],
    }));
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().supervisors.map((s) => `${s.bot_user_id}:${s.display_name}`)).toEqual([
      "sup-b:B Fresh",
    ]);
  });

  it("invalidates in-flight desktop ACP degraded retry on WS host_deleted so a revoked host is never resurrected", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const host1 = {
      id: "h1",
      name: "Host 1",
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 1,
      last_seen: "2026-01-01",
    };
    setState({ acpHosts: [host1], acpLoaded: true });

    let acpRetryCount = 0;
    let resolveOldRetry!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        // Both boot bootstrap (#1) and post-open bootstrap (#2) return degraded: ["acp"]
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
          degraded: ["acp"],
        }));
      }
      if (url.includes("/v1/acp/bootstrap?include_turns=0")) {
        acpRetryCount++;
        if (acpRetryCount === 1) {
          // Old boot degraded retry stays in flight
          return new Promise<Response>((resolve) => {
            resolveOldRetry = resolve;
          });
        }
        // Newer post-open degraded retry fails
        return Promise.resolve(new Response("acp retry failed", { status: 500 }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    // 1. Desktop boot bootstrap degrades -> old ACP retry is in flight
    await runBootstrap();
    expect(acpRetryCount).toBe(1);
    expect(resolveOldRetry).toBeTypeOf("function");

    // 2. WS opens -> newer bootstrap degrades and its retry fails (500)
    const sock = await open();
    await vi.advanceTimersByTimeAsync(0);
    expect(acpRetryCount).toBe(2);

    // 3. WS delivers host_deleted removing h1
    sock.frame({
      type: "acp_event",
      event: "host_deleted",
      data: { host_id: "h1" },
    });
    expect(getState().acpHosts.map((h) => h.id)).toEqual([]);

    // 4. Old pre-revocation ACP retry resolves with h1 -> must be discarded, h1 must NOT be restored
    resolveOldRetry(Response.json({
      settings: { default_permission: "ask" },
      hosts: [host1],
      agents: [],
      workspaces: [],
      sessions: [],
    }));
    await vi.advanceTimersByTimeAsync(0);
    expect(getState().acpHosts.map((h) => h.id)).toEqual([]);
  });

  it("keeps unaffected hosts and sets acpLoaded=true when WS host_deleted(h1) arrives before cold-start bootstrap snapshots containing [h2]", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const host2 = {
      id: "h2",
      name: "Host 2",
      os: "macos",
      ip: "127.0.0.2",
      roots: [],
      online: true,
      latency_ms: 2,
      last_seen: "2026-01-01",
    };
    setState({ acpHosts: [], acpLoaded: false });

    const pendingBootstraps: Array<(res: Response) => void> = [];
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        return new Promise<Response>((resolve) => {
          pendingBootstraps.push(resolve);
        });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    // 1. Cold-start boot bootstrap (#1) and post-open bootstrap (#2) are both in flight
    const p1 = runBootstrap();
    const sock = await open();
    expect(pendingBootstraps.length).toBe(2);

    // 2. WS delivers host_deleted for h1 before either HTTP bootstrap resolves
    sock.frame({
      type: "acp_event",
      event: "host_deleted",
      data: { host_id: "h1" },
    });

    // 3. Both snapshots resolve with [h2] (server already committed revocation of h1)
    const body = {
      me,
      conversations: [conversation()],
      friends: [],
      requests: { incoming: [], outgoing: [] },
      supervisors: [],
      acp: {
        settings: { default_permission: "ask" },
        hosts: [host2],
        agents: [],
        workspaces: [],
        sessions: [],
      },
    };
    pendingBootstraps[0](Response.json(body));
    pendingBootstraps[1](Response.json(body));
    await p1;
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().acpLoaded).toBe(true);
    expect(getState().acpHosts.map((h) => h.id)).toEqual(["h2"]);
  });

  it("merges HTTP ACP snapshot per host ID when WS host_upserted updates h1 online status during in-flight bootstrap [h1(offline), h2]", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const makeHost = (id: string, online: boolean) => ({
      id,
      name: `Host ${id}`,
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online,
      latency_ms: 1,
      last_seen: "2026-01-01",
    });
    setState({ acpHosts: [makeHost("h1", false)], acpLoaded: false });

    let resolveBootstrap!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        return new Promise<Response>((resolve) => {
          resolveBootstrap = resolve;
        });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    expect(resolveBootstrap).toBeTypeOf("function");

    // While HTTP bootstrap [h1(offline), h2(online)] is in flight, WS marks h1 online
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: { host: makeHost("h1", true) },
    });
    expect(getState().acpHosts.find((h) => h.id === "h1")?.online).toBe(true);

    // Stale HTTP snapshot resolves -> must keep h1 online=true AND hydrate h2
    resolveBootstrap(Response.json({
      me,
      conversations: [conversation()],
      friends: [],
      requests: { incoming: [], outgoing: [] },
      supervisors: [],
      acp: {
        settings: { default_permission: "ask" },
        hosts: [makeHost("h1", false), makeHost("h2", true)],
        agents: [],
        workspaces: [],
        sessions: [],
      },
    }));
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().acpLoaded).toBe(true);
    expect(getState().acpHosts.map((h) => `${h.id}:${h.online}`)).toEqual([
      "h1:true",
      "h2:true",
    ]);
  });

  it("preserves newly added host from WS host_upserted when an older HTTP ACP snapshot [h1] resolves", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const makeHost = (id: string, online: boolean) => ({
      id,
      name: `Host ${id}`,
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online,
      latency_ms: 1,
      last_seen: "2026-01-01",
    });
    setState({ acpHosts: [], acpLoaded: false });

    let resolveBootstrap!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        return new Promise<Response>((resolve) => {
          resolveBootstrap = resolve;
        });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    expect(resolveBootstrap).toBeTypeOf("function");

    // While HTTP bootstrap [h1] is in flight, WS adds brand-new host h2
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: { host: makeHost("h2", true) },
    });
    expect(getState().acpHosts.map((h) => h.id)).toEqual(["h2"]);

    // Older HTTP snapshot [h1] resolves -> must keep both h1 and newly added h2
    resolveBootstrap(Response.json({
      me,
      conversations: [conversation()],
      friends: [],
      requests: { incoming: [], outgoing: [] },
      supervisors: [],
      acp: {
        settings: { default_permission: "ask" },
        hosts: [makeHost("h1", true)],
        agents: [],
        workspaces: [],
        sessions: [],
      },
    }));
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().acpLoaded).toBe(true);
    expect(getState().acpHosts.map((h) => h.id)).toEqual(["h1", "h2"]);
  });

  it("does not let in-flight host_upserted(my_role=owner) overwrite demoted viewer role from host_grants_updated and HTTP snapshot", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const coOwner = { ...me, id: "u-co-owner", username: "coowner", display_name: "CoOwner" };
    const makeHost = (name: string, my_role: "owner" | "viewer", owner_count: number) => ({
      id: "h1",
      name,
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 1,
      last_seen: "2026-01-01",
      my_role,
      owner_count,
      is_team: true,
    });
    setState({ acpHosts: [makeHost("Original", "owner", 2)], acpLoaded: false });

    let resolveBootstrap!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        return new Promise<Response>((resolve) => {
          resolveBootstrap = resolve;
        });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    expect(resolveBootstrap).toBeTypeOf("function");

    // 1. Another session renames host while user is still owner -> host_upserted carries my_role=owner
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: { host: makeHost("Renamed", "owner", 2) },
    });
    expect(getState().acpHosts[0]?.name).toBe("Renamed");
    expect(getState().acpHosts[0]?.my_role).toBe("owner");

    // 2. Co-owner demotes current user to viewer -> host_grants_updated arrives
    sock.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: {
        host_id: "h1",
        grants: [
          { host_id: "h1", user: coOwner, role: "owner", created_at: "2026-01-01" },
          { host_id: "h1", user: me, role: "viewer", created_at: "2026-01-01" },
        ],
      },
    });
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");

    // 3. HTTP snapshot resolves with viewer role -> must keep renamed name AND viewer role
    resolveBootstrap(Response.json({
      me,
      conversations: [conversation()],
      friends: [],
      requests: { incoming: [], outgoing: [] },
      supervisors: [],
      acp: {
        settings: { default_permission: "ask" },
        hosts: [makeHost("Original", "viewer", 1)],
        agents: [],
        workspaces: [],
        sessions: [],
      },
    }));
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().acpHosts[0]?.name).toBe("Renamed");
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().acpHosts[0]?.owner_count).toBe(1);
    expect(getState().acpHosts[0]?.is_team).toBe(true);
  });

  it("preserves promoted host_upserted(my_role=owner) when a late stale boot snapshot(viewer) resolves and post-open refresh fails (#4851894827)", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const makeHost = (name: string, my_role: "owner" | "viewer", owner_count: number) => ({
      id: "h1",
      name,
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 1,
      last_seen: "2026-01-01",
      my_role,
      owner_count,
      is_team: true,
    });
    setState({ acpHosts: [makeHost("Original", "viewer", 1)], acpLoaded: false });

    let bootCall = 0;
    let resolveBoot1!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        bootCall++;
        if (bootCall === 1) {
          return new Promise<Response>((resolve) => {
            resolveBoot1 = resolve;
          });
        }
        // Post-open ACP refresh fails
        return Promise.resolve(new Response("boom", { status: 500 }));
      }
      return Promise.resolve(new Response("boom", { status: 500 }));
    }));

    // 1. Boot bootstrap (#1) starts before user is promoted to owner
    const boot1 = runBootstrap();
    await vi.advanceTimersByTimeAsync(0);
    expect(resolveBoot1).toBeTypeOf("function");

    // 2. User is promoted to owner before WS connects; WS opens and post-open refresh (#2) fails
    const sock = await open();
    await vi.advanceTimersByTimeAsync(0);

    // 3. Another session renames host -> host_upserted arrives with my_role=owner (no host_grants_updated)
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: { host: makeHost("Renamed", "owner", 2) },
    });
    expect(getState().acpHosts[0]?.name).toBe("Renamed");
    expect(getState().acpHosts[0]?.my_role).toBe("owner");

    // 4. Late stale boot snapshot (#1) resolves with viewer -> must NOT downgrade owner back to viewer
    resolveBoot1(Response.json({
      me,
      conversations: [conversation()],
      friends: [],
      requests: { incoming: [], outgoing: [] },
      supervisors: [],
      acp: {
        settings: { default_permission: "ask" },
        hosts: [makeHost("Original", "viewer", 1)],
        agents: [],
        workspaces: [],
        sessions: [],
      },
    }));
    await boot1;
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().acpHosts[0]?.name).toBe("Renamed");
    expect(getState().acpHosts[0]?.my_role).toBe("owner");
    expect(getState().acpHosts[0]?.owner_count).toBe(2);
  });

  it("ignores stale out-of-order versioned host_grants_updated(operator) after newer host_grants_updated(viewer) (#4851894823)", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const coOwner = { ...me, id: "u-co-owner", username: "coowner", display_name: "CoOwner" };
    const makeHost = (my_role: "owner" | "operator" | "viewer") => ({
      id: "h1",
      name: "Host 1",
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 1,
      last_seen: "2026-01-01",
      my_role,
      owner_count: 1,
      is_team: true,
    });
    const makeSupervisor = (my_role: "owner" | "operator" | "viewer") => ({
      bot_user_id: "bot-1",
      username: "sup1",
      display_name: "Sup 1",
      host_id: "h1",
      host_name: "Host 1",
      host_online: true,
      my_role,
      driver_kind: "acp_cli" as const,
      driver_config: {},
      trigger_policy: "owner_only" as const,
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "",
      profile_version: 1,
      max_parallel_workers: 2,
      max_hop_depth: 2,
      disabled_at: null,
      created_at: "2026-01-01",
      updated_at: "2026-01-01",
    });
    setState({ acpHosts: [makeHost("owner")], supervisors: [makeSupervisor("owner")], acpLoaded: false });

    let resolveBootstrap!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        return new Promise<Response>((resolve) => {
          resolveBootstrap = resolve;
        });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    expect(resolveBootstrap).toBeTypeOf("function");

    // 1. Newer viewer event (version 2) arrives first
    sock.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: {
        host_id: "h1",
        version: 2,
        grants: [
          { host_id: "h1", user: coOwner, role: "owner", created_at: "2026-01-01" },
          { host_id: "h1", user: me, role: "viewer", created_at: "2026-01-01" },
        ],
      },
    });
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().supervisors[0]?.my_role).toBe("viewer");

    // 2. Older operator event (version 1) arrives out of order -> must be ignored
    sock.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: {
        host_id: "h1",
        version: 1,
        grants: [
          { host_id: "h1", user: coOwner, role: "owner", created_at: "2026-01-01" },
          { host_id: "h1", user: me, role: "operator", created_at: "2026-01-01" },
        ],
      },
    });
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().supervisors[0]?.my_role).toBe("viewer");

    // 3. HTTP bootstrap resolves with viewer -> stays viewer
    resolveBootstrap(Response.json({
      me,
      conversations: [conversation()],
      friends: [],
      requests: { incoming: [], outgoing: [] },
      supervisors: [makeSupervisor("viewer")],
      acp: {
        settings: { default_permission: "ask" },
        hosts: [makeHost("viewer")],
        agents: [],
        workspaces: [],
        sessions: [],
      },
    }));
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().supervisors[0]?.my_role).toBe("viewer");
  });

  it("converges to authoritative HTTP viewer role when unversioned host_grants_updated events arrive out of order (#4851894823)", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const coOwner = { ...me, id: "u-co-owner", username: "coowner", display_name: "CoOwner" };
    const makeHost = (my_role: "owner" | "operator" | "viewer") => ({
      id: "h1",
      name: "Host 1",
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 1,
      last_seen: "2026-01-01",
      my_role,
      owner_count: 1,
      is_team: true,
    });
    const makeSupervisor = (my_role: "owner" | "operator" | "viewer") => ({
      bot_user_id: "bot-1",
      username: "sup1",
      display_name: "Sup 1",
      host_id: "h1",
      host_name: "Host 1",
      host_online: true,
      my_role,
      driver_kind: "acp_cli" as const,
      driver_config: {},
      trigger_policy: "owner_only" as const,
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "",
      profile_version: 1,
      max_parallel_workers: 2,
      max_hop_depth: 2,
      disabled_at: null,
      created_at: "2026-01-01",
      updated_at: "2026-01-01",
    });
    setState({ acpHosts: [makeHost("owner")], supervisors: [makeSupervisor("owner")], acpLoaded: false });

    let resolveBootstrap!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        return new Promise<Response>((resolve) => {
          resolveBootstrap = resolve;
        });
      }
      if (url.endsWith("/v1/acp/bootstrap?include_turns=0")) {
        return Promise.resolve(Response.json({
          settings: { default_permission: "ask" },
          hosts: [makeHost("viewer")],
          agents: [],
          workspaces: [],
          sessions: [],
        }));
      }
      if (url.endsWith("/v1/supervisors")) {
        return Promise.resolve(Response.json([makeSupervisor("viewer")]));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    expect(resolveBootstrap).toBeTypeOf("function");

    // 1. Unversioned viewer arrives first, then stale unversioned operator arrives second
    sock.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: {
        host_id: "h1",
        grants: [
          { host_id: "h1", user: coOwner, role: "owner", created_at: "2026-01-01" },
          { host_id: "h1", user: me, role: "viewer", created_at: "2026-01-01" },
        ],
      },
    });
    sock.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: {
        host_id: "h1",
        grants: [
          { host_id: "h1", user: coOwner, role: "owner", created_at: "2026-01-01" },
          { host_id: "h1", user: me, role: "operator", created_at: "2026-01-01" },
        ],
      },
    });

    // 2. Initial bootstrap and authoritative refreshes settle
    resolveBootstrap(Response.json({
      me,
      conversations: [conversation()],
      friends: [],
      requests: { incoming: [], outgoing: [] },
      supervisors: [makeSupervisor("viewer")],
      acp: {
        settings: { default_permission: "ask" },
        hosts: [makeHost("viewer")],
        agents: [],
        workspaces: [],
        sessions: [],
      },
    }));
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().supervisors[0]?.my_role).toBe("viewer");
  });

  it("preserves live host_grants_updated viewer role over a stale in-flight HTTP bootstrap snapshot", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const coOwner = { ...me, id: "u-co-owner", username: "coowner", display_name: "CoOwner" };
    const staleHost = {
      id: "h1",
      name: "Host 1",
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 1,
      last_seen: "2026-01-01",
      my_role: "owner" as const,
      owner_count: 2,
      is_team: true,
    };
    const staleSupervisor = {
      bot_user_id: "bot-1",
      username: "sup1",
      display_name: "Sup 1",
      host_id: "h1",
      host_name: "Host 1",
      host_online: true,
      my_role: "owner" as const,
      driver_kind: "acp_agent" as const,
      driver_config: {},
      trigger_policy: "mention" as const,
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "",
      profile_version: 1,
      max_parallel_workers: 2,
      max_hop_depth: 2,
      disabled_at: null,
      created_at: "2026-01-01",
      updated_at: "2026-01-01",
    };
    setState({ acpHosts: [], supervisors: [], acpLoaded: false });

    let resolveBootstrap!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        return new Promise<Response>((resolve) => {
          resolveBootstrap = resolve;
        });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    expect(resolveBootstrap).toBeTypeOf("function");

    // Live demotion arrives before stale HTTP snapshot resolves
    sock.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: {
        host_id: "h1",
        grants: [
          { host_id: "h1", user: coOwner, role: "owner", created_at: "2026-01-01" },
          { host_id: "h1", user: me, role: "viewer", created_at: "2026-01-01" },
        ],
      },
    });

    resolveBootstrap(Response.json({
      me,
      conversations: [conversation()],
      friends: [],
      requests: { incoming: [], outgoing: [] },
      supervisors: [staleSupervisor],
      acp: {
        settings: { default_permission: "ask" },
        hosts: [staleHost],
        agents: [],
        workspaces: [],
        sessions: [],
      },
    }));
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().acpHosts[0]?.owner_count).toBe(1);
    expect(getState().supervisors[0]?.my_role).toBe("viewer");
  });

  it("drops delayed lower-version host_grants_updated(v1) arriving after WS reconnect (#4852009012)", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const coOwner = { ...me, id: "u-co-owner", username: "coowner", display_name: "CoOwner" };
    const hostV2 = {
      id: "h1",
      name: "Host 1",
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 1,
      last_seen: "2026-01-01",
      my_role: "viewer" as const,
      owner_count: 1,
      is_team: true,
      grant_version: 2,
    };
    const supV2 = {
      bot_user_id: "bot-1",
      username: "sup1",
      display_name: "Sup 1",
      host_id: "h1",
      host_name: "Host 1",
      host_online: true,
      my_role: "viewer" as const,
      grant_version: 2,
      driver_kind: "acp_agent" as const,
      driver_config: {},
      trigger_policy: "mention" as const,
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "",
      profile_version: 1,
      max_parallel_workers: 2,
      max_hop_depth: 2,
      disabled_at: null,
      created_at: "2026-01-01",
      updated_at: "2026-01-01",
    };

    let bootstrapCount = 0;
    let resolveReconnectBootstrap!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        bootstrapCount++;
        if (bootstrapCount === 1) {
          return Promise.resolve(Response.json({
            me,
            conversations: [conversation()],
            friends: [],
            requests: { incoming: [], outgoing: [] },
            supervisors: [{ ...supV2, my_role: "operator", grant_version: 1 }],
            acp: {
              settings: { default_permission: "ask" },
              hosts: [{ ...hostV2, my_role: "operator", grant_version: 1 }],
              agents: [],
              workspaces: [],
              sessions: [],
            },
          }));
        }
        return new Promise<Response>((resolve) => {
          resolveReconnectBootstrap = resolve;
        });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    // 1. Initial connection receives newer host_grants_updated(viewer, v2)
    const sock1 = await open();
    sock1.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: {
        host_id: "h1",
        version: 2,
        grants: [
          { host_id: "h1", user: coOwner, role: "owner", created_at: "2026-01-01" },
          { host_id: "h1", user: me, role: "viewer", created_at: "2026-01-01" },
        ],
      },
    });
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().supervisors[0]?.my_role).toBe("viewer");

    // 2. WS disconnects and reconnects
    sock1.close();
    await vi.advanceTimersByTimeAsync(1_500);
    const sock2 = Socket.all[Socket.all.length - 1]!;
    expect(sock2).not.toBe(sock1);
    sock2.onopen?.();
    await vi.advanceTimersByTimeAsync(0);

    // 3. Delayed host_grants_updated(operator, v1) arrives on the reconnected socket
    sock2.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: {
        host_id: "h1",
        version: 1,
        grants: [
          { host_id: "h1", user: coOwner, role: "owner", created_at: "2026-01-01" },
          { host_id: "h1", user: me, role: "operator", created_at: "2026-01-01" },
        ],
      },
    });

    // 4. Reconnect bootstrap resolves with authoritative viewer (v2)
    resolveReconnectBootstrap(Response.json({
      me,
      conversations: [conversation()],
      friends: [],
      requests: { incoming: [], outgoing: [] },
      supervisors: [supV2],
      acp: {
        settings: { default_permission: "ask" },
        hosts: [hostV2],
        agents: [],
        workspaces: [],
        sessions: [],
      },
    }));
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().acpHosts[0]?.grant_version).toBe(2);
    expect(getState().supervisors[0]?.my_role).toBe("viewer");
    expect(getState().supervisors[0]?.grant_version).toBe(2);
  });

  it("reconciles delayed host_upserted(renamed, owner, v1) with bootstrap(old_name, viewer, v2) to keep renamed name and viewer role (#4852009017)", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const hostOldNameViewerV2 = {
      id: "h1",
      name: "Host 1",
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 1,
      last_seen: "2026-01-01",
      my_role: "viewer" as const,
      owner_count: 1,
      is_team: true,
      grant_version: 2,
    };
    const hostRenamedOwnerV1 = {
      ...hostOldNameViewerV2,
      name: "Host 1 Renamed",
      my_role: "owner" as const,
      owner_count: 2,
      grant_version: 1,
    };
    setState({ acpHosts: [], supervisors: [], acpLoaded: false });

    let resolveBootstrap!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        return new Promise<Response>((resolve) => {
          resolveBootstrap = resolve;
        });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    expect(resolveBootstrap).toBeTypeOf("function");

    // 1. Delayed rename_host broadcast (read owner at v1 before demotion committed v2) arrives first
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: { host: hostRenamedOwnerV1 },
    });
    expect(getState().acpHosts[0]?.name).toBe("Host 1 Renamed");
    expect(getState().acpHosts[0]?.my_role).toBe("owner");

    // 2. Reconnect bootstrap resolves with viewer at v2 (older name, newer grant_version)
    resolveBootstrap(Response.json({
      me,
      conversations: [conversation()],
      friends: [],
      requests: { incoming: [], outgoing: [] },
      supervisors: [],
      acp: {
        settings: { default_permission: "ask" },
        hosts: [hostOldNameViewerV2],
        agents: [],
        workspaces: [],
        sessions: [],
      },
    }));
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().acpHosts[0]?.name).toBe("Host 1 Renamed");
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().acpHosts[0]?.owner_count).toBe(1);
    expect(getState().acpHosts[0]?.grant_version).toBe(2);

    // 3. Even if another delayed host_upserted(v1) arrives after bootstrap, grant_version=2 is preserved
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: { host: { ...hostRenamedOwnerV1, name: "Host 1 Renamed Again" } },
    });
    expect(getState().acpHosts[0]?.name).toBe("Host 1 Renamed Again");
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().acpHosts[0]?.grant_version).toBe(2);
  });

  it("allows unapplied same-version host_grants_updated(v2) full member list after HTTP bootstrap summary(v2) while still dropping stale v1 and duplicate v2", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const coOwner = { ...me, id: "u-co-owner", username: "coowner", display_name: "CoOwner" };
    const newMember = { ...me, id: "u-member", username: "member", display_name: "Member" };
    const hostSummaryV2 = {
      id: "h1",
      name: "Host 1",
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 1,
      last_seen: "2026-01-01",
      my_role: "viewer" as const,
      owner_count: 1,
      is_team: true,
      grant_version: 2,
    };
    const supSummaryV2 = {
      bot_user_id: "bot-1",
      username: "sup1",
      display_name: "Sup 1",
      host_id: "h1",
      host_name: "Host 1",
      host_online: true,
      my_role: "viewer" as const,
      grant_version: 2,
      driver_kind: "acp_cli" as const,
      driver_config: {},
      trigger_policy: "owner_only" as const,
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "",
      profile_version: 1,
      max_parallel_workers: 2,
      max_hop_depth: 2,
      disabled_at: null,
      created_at: "2026-01-01",
      updated_at: "2026-01-01",
    };

    // Pre-existing cached v1 member list (e.g. from previously opening HostGrantsModal)
    const cachedV1Grants = [
      { host_id: "h1", user: coOwner, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: me, role: "owner" as const, created_at: "2026-01-01" },
    ];
    setState({
      acpHosts: [{ ...hostSummaryV2, my_role: "owner", owner_count: 2, grant_version: 1 }],
      supervisors: [{ ...supSummaryV2, my_role: "owner", grant_version: 1 }],
      hostGrants: { h1: cachedV1Grants },
    });

    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [supSummaryV2],
          acp: {
            settings: { default_permission: "ask" },
            hosts: [hostSummaryV2],
            agents: [],
            workspaces: [],
            sessions: [],
          },
        }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    // 1. WS opens and HTTP bootstrap resolves with v2 summary only (my_role=viewer, owner_count=1)
    const sock = await open();
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().acpHosts[0]?.grant_version).toBe(2);
    expect(getState().supervisors[0]?.my_role).toBe("viewer");
    // Cached member list is still the old v1 list until full host_grants_updated(v2) arrives
    expect(getState().hostGrants.h1).toEqual(cachedV1Grants);

    // 2. A delayed stale v1 full list must still be dropped (version 1 < summary version 2)
    sock.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: {
        host_id: "h1",
        version: 1,
        grants: [
          { host_id: "h1", user: coOwner, role: "owner", created_at: "2026-01-01" },
          { host_id: "h1", user: me, role: "operator", created_at: "2026-01-01" },
        ],
      },
    });
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().supervisors[0]?.my_role).toBe("viewer");
    expect(getState().hostGrants.h1).toEqual(cachedV1Grants);

    // 3. Same-version v2 full member list arrives -> MUST be applied to refresh hostGrants cache
    const v2Grants = [
      { host_id: "h1", user: coOwner, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: me, role: "viewer" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: newMember, role: "operator" as const, created_at: "2026-01-02" },
    ];
    sock.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: {
        host_id: "h1",
        version: 2,
        grants: v2Grants,
      },
    });
    expect(getState().hostGrants.h1).toEqual(v2Grants);
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().acpHosts[0]?.grant_version).toBe(2);
    expect(getState().supervisors[0]?.my_role).toBe("viewer");

    // 4. Duplicate v2 full member list after v2 was already applied -> MUST be dropped
    const duplicateV2Marker = [
      { host_id: "h1", user: coOwner, role: "owner" as const, created_at: "2026-01-01" },
    ];
    sock.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: {
        host_id: "h1",
        version: 2,
        grants: duplicateV2Marker,
      },
    });
    expect(getState().hostGrants.h1).toEqual(v2Grants);
  });

  it("preserves rename while preventing delayed host_upserted(v2 owner) from overwriting Web bootstrap supervisor summary(v3 viewer) and hydrates full v3 host", async () => {
    delete (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    const coOwner = { ...me, id: "u-co-owner", username: "coowner", display_name: "CoOwner" };
    const cachedHostV1 = {
      id: "h1",
      name: "Host 1",
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 1,
      last_seen: "2026-01-01",
      my_role: "operator" as const,
      owner_count: 1,
      is_team: true,
      grant_version: 1,
    };
    const cachedV1Grants = [
      { host_id: "h1", user: coOwner, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: me, role: "operator" as const, created_at: "2026-01-01" },
    ];
    const supSummaryV3 = {
      bot_user_id: "bot-1",
      username: "sup1",
      display_name: "Sup 1",
      host_id: "h1",
      host_name: "Host 1",
      host_online: true,
      my_role: "viewer" as const,
      grant_version: 3,
      driver_kind: "acp_cli" as const,
      driver_config: {},
      trigger_policy: "owner_only" as const,
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "",
      profile_version: 1,
      max_parallel_workers: 2,
      max_hop_depth: 2,
      disabled_at: null,
      created_at: "2026-01-01",
      updated_at: "2026-01-01",
    };

    // Web client has cached v1 acpHosts and v1 hostGrants before reconnect
    setState({
      acpHosts: [cachedHostV1],
      supervisors: [{ ...supSummaryV3, my_role: "operator", grant_version: 1 }],
      hostGrants: { h1: cachedV1Grants },
      acpLoaded: true,
    });

    let acpBootstrapCalls = 0;
    let resolveAcpBootstrap!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        // Web bootstrap omits `acp`, returning supervisor summary at v3 (viewer)
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [supSummaryV3],
        }));
      }
      if (url.includes("/v1/acp/bootstrap")) {
        acpBootstrapCalls++;
        return new Promise<Response>((resolve) => {
          resolveAcpBootstrap = resolve;
        });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    // 1. Reconnect on Web: bootstrap updates supervisors to v3 viewer without refreshing acpHosts
    const sock = await open();
    expect(getState().supervisors[0]?.my_role).toBe("viewer");
    expect(getState().supervisors[0]?.grant_version).toBe(3);
    expect(getState().acpHosts[0]?.grant_version).toBe(1);
    expect(acpBootstrapCalls).toBe(0);

    // 2. Delayed host_upserted from v2 (promoted to owner + renamed host) arrives
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: {
        host: {
          ...cachedHostV1,
          name: "Renamed Host",
          my_role: "owner",
          owner_count: 2,
          is_team: true,
          grant_version: 2,
        },
      },
    });

    // Must keep the rename, MUST NOT regress to owner (keeps v3 viewer), keep full-host grant_version at 2 until acp.bootstrap resolves, and trigger acp.bootstrap
    expect(getState().acpHosts[0]?.name).toBe("Renamed Host");
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().acpHosts[0]?.grant_version).toBe(2);
    expect(acpBootstrapCalls).toBe(1);

    // 3. acp.bootstrap resolves with full v3 host fields (my_role=viewer, owner_count=1, is_team=true)
    resolveAcpBootstrap(Response.json({
      settings: { default_permission: "ask" },
      hosts: [{
        ...cachedHostV1,
        name: "Renamed Host",
        my_role: "viewer",
        owner_count: 1,
        is_team: true,
        grant_version: 3,
      }],
      agents: [],
      workspaces: [],
      sessions: [],
    }));
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().acpHosts[0]?.name).toBe("Renamed Host");
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().acpHosts[0]?.owner_count).toBe(1);
    expect(getState().acpHosts[0]?.is_team).toBe(true);
    expect(getState().acpHosts[0]?.grant_version).toBe(3);
  });

  it("fills in v3 is_team and owner_count from acp.bootstrap even when two delayed v2 host_upserted renames arrive before and during the refresh", async () => {
    delete (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    const coOwner = { ...me, id: "u-co-owner", username: "coowner", display_name: "CoOwner" };
    const cachedHostV1 = {
      id: "h1",
      name: "Host 1",
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 1,
      last_seen: "2026-01-01",
      my_role: "operator" as const,
      owner_count: 1,
      is_team: true,
      grant_version: 1,
    };
    const cachedV1Grants = [
      { host_id: "h1", user: coOwner, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: me, role: "operator" as const, created_at: "2026-01-01" },
    ];
    const supSummaryV3 = {
      bot_user_id: "bot-1",
      username: "sup1",
      display_name: "Sup 1",
      host_id: "h1",
      host_name: "Host 1",
      host_online: true,
      my_role: "viewer" as const,
      grant_version: 3,
      driver_kind: "acp_cli" as const,
      driver_config: {},
      trigger_policy: "owner_only" as const,
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "",
      profile_version: 1,
      max_parallel_workers: 2,
      max_hop_depth: 2,
      disabled_at: null,
      created_at: "2026-01-01",
      updated_at: "2026-01-01",
    };

    setState({
      acpHosts: [cachedHostV1],
      supervisors: [{ ...supSummaryV3, my_role: "operator", grant_version: 1 }],
      hostGrants: { h1: cachedV1Grants },
      acpLoaded: true,
    });

    const acpResolvers: Array<(res: Response) => void> = [];
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [supSummaryV3],
        }));
      }
      if (url.includes("/v1/acp/bootstrap")) {
        return new Promise<Response>((resolve) => {
          acpResolvers.push(resolve);
        });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    // 1. Web reconnect receives v3 supervisor summary (viewer) without acp payload
    const sock = await open();
    expect(getState().supervisors[0]?.my_role).toBe("viewer");
    expect(getState().supervisors[0]?.grant_version).toBe(3);
    expect(acpResolvers).toHaveLength(0);

    // 2. First delayed v2 host_upserted arrives (owner, is_team: true, owner_count: 2) -> triggers acp.bootstrap #1
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: {
        host: {
          ...cachedHostV1,
          name: "Renamed Once",
          my_role: "owner",
          owner_count: 2,
          is_team: true,
          grant_version: 2,
        },
      },
    });

    expect(getState().acpHosts[0]?.name).toBe("Renamed Once");
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().acpHosts[0]?.grant_version).toBe(2);
    expect(acpResolvers).toHaveLength(1);

    // 3. Second delayed v2 host_upserted arrives while acp.bootstrap #1 is still in flight
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: {
        host: {
          ...cachedHostV1,
          name: "Renamed Twice",
          my_role: "owner",
          owner_count: 2,
          is_team: true,
          grant_version: 2,
        },
      },
    });

    expect(getState().acpHosts[0]?.name).toBe("Renamed Twice");
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().acpHosts[0]?.grant_version).toBe(2);

    // 4. acp.bootstrap #1 resolves with full v3 host fields (viewer, is_team: false, owner_count: 1)
    acpResolvers[0](Response.json({
      settings: { default_permission: "ask" },
      hosts: [{
        ...cachedHostV1,
        name: "Renamed Once",
        my_role: "viewer",
        owner_count: 1,
        is_team: false,
        grant_version: 3,
      }],
      agents: [],
      workspaces: [],
      sessions: [],
    }));
    await vi.advanceTimersByTimeAsync(0);

    // Must keep the latest rename AND converge to full v3 grant fields (is_team: false, owner_count: 1)
    expect(getState().acpHosts[0]?.name).toBe("Renamed Twice");
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().acpHosts[0]?.is_team).toBe(false);
    expect(getState().acpHosts[0]?.owner_count).toBe(1);
    expect(getState().acpHosts[0]?.grant_version).toBe(3);
  });

  it("rejects stale unversioned HTTP listGrants response that straddles a newer WS host_grants_updated list", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    setState({ acpHosts: [], supervisors: [], hostGrants: {}, hostGrantVersions: {}, acpLoaded: false });
    const coOwner = { ...me, id: "u-co-owner", username: "coowner", display_name: "CoOwner" };
    const newMember = { ...me, id: "u-member", username: "member", display_name: "Member" };
    const hostV1 = {
      id: "h1",
      name: "Host 1",
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 1,
      last_seen: "2026-01-01",
      my_role: "owner" as const,
      owner_count: 2,
      is_team: true,
      grant_version: 1,
    };
    const supV1 = {
      bot_user_id: "bot-1",
      username: "sup1",
      display_name: "Sup 1",
      host_id: "h1",
      host_name: "Host 1",
      host_online: true,
      my_role: "owner" as const,
      grant_version: 1,
      driver_kind: "acp_cli" as const,
      driver_config: {},
      trigger_policy: "allowlist" as const,
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "",
      profile_version: 1,
      max_parallel_workers: 2,
      max_hop_depth: 2,
      disabled_at: null,
      created_at: "2026-01-01",
      updated_at: "2026-01-01",
    };

    let resolveGrantsGet!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [supV1],
          acp: {
            settings: { default_permission: "ask" },
            hosts: [hostV1],
            agents: [],
            workspaces: [],
            sessions: [],
          },
        }));
      }
      if (url.endsWith("/acp/hosts/h1/grants")) {
        return new Promise<Response>((resolve) => {
          resolveGrantsGet = resolve;
        });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    expect(getState().acpHosts[0]?.my_role).toBe("owner");

    // 1. Start unversioned HTTP GET /acp/hosts/h1/grants first (e.g. SupervisorConfigModal / HostGrantsModal)
    const beforeMutationEvGen = getHostGrantEventGen("h1");
    const beforeMutationSess = session();
    const pendingGet = refreshHostGrants("h1");

    // 2. While HTTP GET is in flight, WS delivers newer v2 host_grants_updated (me demoted to viewer)
    const v2Grants = [
      { host_id: "h1", user: coOwner, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: me, role: "viewer" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: newMember, role: "operator" as const, created_at: "2026-01-02" },
    ];
    sock.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: {
        host_id: "h1",
        version: 2,
        grants: v2Grants,
      },
    });
    expect(getState().hostGrants.h1).toEqual(v2Grants);
    expect(getState().hostGrantVersions?.h1).toBe(2);
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().supervisors[0]?.my_role).toBe("viewer");

    // 3. Earlier unversioned HTTP GET finally resolves with stale v1 list (me still owner)
    const staleV1Grants = [
      { host_id: "h1", user: coOwner, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: me, role: "owner" as const, created_at: "2026-01-01" },
    ];
    resolveGrantsGet(Response.json(staleV1Grants));
    const applied = await pendingGet;
    expect(applied).toBeNull();

    // Must NOT overwrite newer WS list or its paired version
    expect(getState().hostGrants.h1).toEqual(v2Grants);
    expect(getState().hostGrantVersions?.h1).toBe(2);

    // Local mutation patch started before the WS update must also be rejected
    expect(
      applyLocalHostGrantsPatch("h1", beforeMutationEvGen, beforeMutationSess, () => staleV1Grants),
    ).toBe(false);
    expect(getState().hostGrants.h1).toEqual(v2Grants);
    expect(getState().hostGrantVersions?.h1).toBe(2);

    // 4. Subsequent delayed v1 host_upserted still reconciles against authoritative v2 grants
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: {
        host: {
          ...hostV1,
          name: "Renamed Host",
          my_role: "owner",
          owner_count: 2,
          is_team: true,
          grant_version: 1,
        },
      },
    });
    expect(getState().acpHosts[0]?.name).toBe("Renamed Host");
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().acpHosts[0]?.owner_count).toBe(1);
    expect(getState().acpHosts[0]?.grant_version).toBe(2);
  });

  it("clears paired hostGrantVersions on unversioned hostGrants writes so overlays never treat unversioned lists as higher version", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    setState({ acpHosts: [], supervisors: [], hostGrants: {}, hostGrantVersions: {}, acpLoaded: false });
    const coOwner = { ...me, id: "u-co-owner", username: "coowner", display_name: "CoOwner" };
    const hostV1 = {
      id: "h1",
      name: "Host 1",
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 1,
      last_seen: "2026-01-01",
      my_role: "owner" as const,
      owner_count: 2,
      is_team: true,
      grant_version: 1,
    };
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
          acp: {
            settings: { default_permission: "ask" },
            hosts: [hostV1],
            agents: [],
            workspaces: [],
            sessions: [],
          },
        }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    // WS delivers authoritative v2 grants (me = viewer, owner_count = 1)
    sock.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: {
        host_id: "h1",
        version: 2,
        grants: [
          { host_id: "h1", user: coOwner, role: "owner", created_at: "2026-01-01" },
          { host_id: "h1", user: me, role: "viewer", created_at: "2026-01-01" },
        ],
      },
    });
    expect(getState().hostGrantVersions?.h1).toBe(2);
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");

    // Simulate an unversioned direct write to hostGrants with stale owner list
    setState((cur) => ({
      hostGrants: {
        ...cur.hostGrants,
        h1: [
          { host_id: "h1", user: coOwner, role: "owner", created_at: "2026-01-01" },
          { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01" },
        ],
      },
    }));
    // Paired version must be cleared automatically
    expect(getState().hostGrantVersions?.h1).toBeUndefined();

    // Delayed v1 host_upserted must NOT treat the unversioned hostGrants array as v2;
    // it falls back to acpHosts[0] which still holds authoritative v2 (viewer, owner_count=1)
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: {
        host: {
          ...hostV1,
          name: "Renamed Again",
          my_role: "owner",
          owner_count: 2,
          is_team: true,
          grant_version: 1,
        },
      },
    });
    expect(getState().acpHosts[0]?.name).toBe("Renamed Again");
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().acpHosts[0]?.owner_count).toBe(1);
    expect(getState().acpHosts[0]?.grant_version).toBe(2);
  });

  it("retains known v3 viewer role on delayed v2 host_upserted after supervisor_deleted even when acp.bootstrap fails 500", async () => {
    delete (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    const coOwner = { ...me, id: "u-co-owner", username: "coowner", display_name: "CoOwner" };
    const cachedHostV1 = {
      id: "h1",
      name: "Host 1",
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 1,
      last_seen: "2026-01-01",
      my_role: "operator" as const,
      owner_count: 1,
      is_team: false,
      grant_version: 1,
    };
    const cachedV1Grants = [
      { host_id: "h1", user: coOwner, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: me, role: "operator" as const, created_at: "2026-01-01" },
    ];
    const supSummaryV3 = {
      bot_user_id: "bot-1",
      username: "sup1",
      display_name: "Sup 1",
      host_id: "h1",
      host_name: "Host 1",
      host_online: true,
      my_role: "viewer" as const,
      grant_version: 3,
      driver_kind: "acp_cli" as const,
      driver_config: {},
      trigger_policy: "owner_only" as const,
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "",
      profile_version: 1,
      max_parallel_workers: 2,
      max_hop_depth: 2,
      disabled_at: null,
      created_at: "2026-01-01",
      updated_at: "2026-01-01",
    };

    setState({
      acpHosts: [cachedHostV1],
      supervisors: [{ ...supSummaryV3, my_role: "operator", grant_version: 1 }],
      hostGrants: { h1: cachedV1Grants },
      hostGrantVersions: { h1: 1 },
      acpLoaded: true,
    });

    let acpBootstrapCalls = 0;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [supSummaryV3],
        }));
      }
      if (url.includes("/v1/acp/bootstrap")) {
        acpBootstrapCalls++;
        return Promise.resolve(new Response("internal error", { status: 500 }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    // 1. Web reconnect receives v3 supervisor summary (viewer) without acp payload
    const sock = await open();
    expect(getState().supervisors[0]?.my_role).toBe("viewer");
    expect(getState().supervisors[0]?.grant_version).toBe(3);

    // 2. First delayed v2 host_upserted arrives (owner) -> keeps viewer and triggers acp.bootstrap (500)
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: {
        host: {
          ...cachedHostV1,
          name: "Renamed Once",
          my_role: "owner",
          owner_count: 2,
          is_team: true,
          grant_version: 2,
        },
      },
    });
    await vi.advanceTimersByTimeAsync(0);

    expect(getState().acpHosts[0]?.name).toBe("Renamed Once");
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(acpBootstrapCalls).toBe(1);

    // 3. Supervisor is deleted, removing the v3 summary record from state.supervisors
    sock.frame({
      type: "acp_event",
      event: "supervisor_deleted",
      data: { bot_user_id: "bot-1" },
    });
    expect(getState().supervisors).toHaveLength(0);

    // 4. Second delayed v2 host_upserted arrives (owner) while acp.bootstrap still fails 500
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: {
        host: {
          ...cachedHostV1,
          name: "Renamed Twice",
          my_role: "owner",
          owner_count: 2,
          is_team: true,
          grant_version: 2,
        },
      },
    });
    await vi.advanceTimersByTimeAsync(0);

    // Must apply latest rename AND keep known v3 viewer role (never revert to owner)
    expect(getState().acpHosts[0]?.name).toBe("Renamed Twice");
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().acpHosts[0]?.grant_version).toBe(2);
    expect(acpBootstrapCalls).toBe(2);
  });

  it("applies newer versioned HTTP listGrants(v3, operator) over delayed WS host_grants_updated(v2, viewer) after reconnect while still rejecting stale v1 (#4852461484)", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    setState({ acpHosts: [], supervisors: [], hostGrants: {}, hostGrantVersions: {}, acpLoaded: false });
    const coOwner = { ...me, id: "u-co-owner", username: "coowner", display_name: "CoOwner" };
    const member = { ...me, id: "u-member", username: "member", display_name: "Member" };
    const hostV1 = {
      id: "h1",
      name: "Host 1",
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 1,
      last_seen: "2026-01-01",
      my_role: "owner" as const,
      owner_count: 2,
      is_team: true,
      grant_version: 1,
    };
    const supV1 = {
      bot_user_id: "bot-1",
      username: "sup1",
      display_name: "Sup 1",
      host_id: "h1",
      host_name: "Host 1",
      host_online: true,
      my_role: "owner" as const,
      grant_version: 1,
      driver_kind: "acp_cli" as const,
      driver_config: {},
      trigger_policy: "allowlist" as const,
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "",
      profile_version: 1,
      max_parallel_workers: 2,
      max_hop_depth: 2,
      disabled_at: null,
      created_at: "2026-01-01",
      updated_at: "2026-01-01",
    };

    const pendingGrantsResolvers: Array<(res: Response) => void> = [];
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [supV1],
          acp: {
            settings: { default_permission: "ask" },
            hosts: [hostV1],
            agents: [],
            workspaces: [],
            sessions: [],
          },
        }));
      }
      if (url.endsWith("/acp/hosts/h1/grants")) {
        return new Promise<Response>((resolve) => {
          pendingGrantsResolvers.push(resolve);
        });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock1 = await open();
    expect(getState().acpHosts[0]?.grant_version).toBe(1);

    // 1. WS disconnects; user opens 「团队授权」 -> GET reads server v3 (member is operator)
    sock1.close();
    expect(getState().wsReady).toBe(false);
    const pendingV3Get = refreshHostGrants("h1");
    expect(pendingGrantsResolvers).toHaveLength(1);

    // 2. WS reconnects and delivers delayed v2 host_grants_updated (member is viewer) before HTTP response arrives
    await vi.advanceTimersByTimeAsync(1_500);
    const sock2 = Socket.all[Socket.all.length - 1]!;
    expect(sock2).not.toBe(sock1);
    sock2.onopen?.();
    await vi.advanceTimersByTimeAsync(0);

    const v2Grants = [
      { host_id: "h1", user: coOwner, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: me, role: "viewer" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: member, role: "viewer" as const, created_at: "2026-01-02" },
    ];
    sock2.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: { host_id: "h1", version: 2, grants: v2Grants },
    });
    expect(getState().hostGrants.h1).toEqual(v2Grants);
    expect(getState().hostGrantVersions?.h1).toBe(2);
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");

    // 3. HTTP GET resolves with v3 (X-Grant-Version: 3, member & me promoted to operator) -> v3 must WIN
    const v3Grants = [
      { host_id: "h1", user: coOwner, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: me, role: "operator" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: member, role: "operator" as const, created_at: "2026-01-02" },
    ];
    pendingGrantsResolvers[0]!(
      Response.json(v3Grants, { headers: { "X-Grant-Version": "3" } }),
    );
    const appliedV3 = await pendingV3Get;
    expect(appliedV3).toEqual(v3Grants);
    expect(getState().hostGrants.h1).toEqual(v3Grants);
    expect(getState().hostGrantVersions?.h1).toBe(3);
    expect(getState().acpHosts[0]?.my_role).toBe("operator");
    expect(getState().acpHosts[0]?.grant_version).toBe(3);
    expect(getState().supervisors[0]?.my_role).toBe("operator");
    expect(getState().supervisors[0]?.grant_version).toBe(3);

    // 4. A genuinely older v1 HTTP response arriving later is still discarded
    const pendingV1Get = refreshHostGrants("h1");
    expect(pendingGrantsResolvers).toHaveLength(2);
    const staleV1Grants = [
      { host_id: "h1", user: coOwner, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: me, role: "owner" as const, created_at: "2026-01-01" },
    ];
    pendingGrantsResolvers[1]!(
      Response.json(staleV1Grants, { headers: { "X-Grant-Version": "1" } }),
    );
    const appliedV1 = await pendingV1Get;
    expect(appliedV1).toBeNull();
    expect(getState().hostGrants.h1).toEqual(v3Grants);
    expect(getState().hostGrantVersions?.h1).toBe(3);
  });

  it("triggers a bounded follow-up re-fetch when an unversioned legacy HTTP listGrants straddles a WS host_grants_updated (#4852461484)", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    setState({ acpHosts: [], supervisors: [], hostGrants: {}, hostGrantVersions: {}, acpLoaded: false });
    const coOwner = { ...me, id: "u-co-owner", username: "coowner", display_name: "CoOwner" };
    const member = { ...me, id: "u-member", username: "member", display_name: "Member" };
    const hostV1 = {
      id: "h1",
      name: "Host 1",
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 1,
      last_seen: "2026-01-01",
      my_role: "owner" as const,
      owner_count: 2,
      is_team: true,
    };

    const pendingGrantsResolvers: Array<(res: Response) => void> = [];
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap?include_acp=1")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
          acp: {
            settings: { default_permission: "ask" },
            hosts: [hostV1],
            agents: [],
            workspaces: [],
            sessions: [],
          },
        }));
      }
      if (url.endsWith("/v1/supervisors")) {
        return Promise.resolve(Response.json([]));
      }
      if (url.endsWith("/v1/acp/bootstrap?include_turns=0")) {
        return Promise.resolve(Response.json({
          settings: { default_permission: "ask" },
          hosts: [hostV1],
          agents: [],
          workspaces: [],
          sessions: [],
        }));
      }
      if (url.endsWith("/acp/hosts/h1/grants")) {
        return new Promise<Response>((resolve) => {
          pendingGrantsResolvers.push(resolve);
        });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();

    // 1. Start unversioned GET /acp/hosts/h1/grants (legacy server, no X-Grant-Version header)
    const pendingGet = refreshHostGrants("h1");
    expect(pendingGrantsResolvers).toHaveLength(1);

    // 2. While GET is in flight, delayed unversioned WS host_grants_updated (member = viewer) arrives
    const delayedWsGrants = [
      { host_id: "h1", user: coOwner, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: me, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: member, role: "viewer" as const, created_at: "2026-01-02" },
    ];
    sock.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: { host_id: "h1", grants: delayedWsGrants },
    });
    expect(getState().hostGrants.h1).toEqual(delayedWsGrants);

    // 3. First unversioned HTTP response arrives -> discarded, and triggers 1 bounded follow-up re-fetch
    const latestGrants = [
      { host_id: "h1", user: coOwner, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: me, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: member, role: "operator" as const, created_at: "2026-01-02" },
    ];
    pendingGrantsResolvers[0]!(Response.json(latestGrants));
    expect(await pendingGet).toBeNull();
    await vi.advanceTimersByTimeAsync(0);
    expect(pendingGrantsResolvers).toHaveLength(2);

    // 4. Follow-up re-fetch resolves with latest server list (operator) -> store converges!
    pendingGrantsResolvers[1]!(Response.json(latestGrants));
    await vi.advanceTimersByTimeAsync(0);
    expect(getState().hostGrants.h1).toEqual(latestGrants);
    expect(pendingGrantsResolvers).toHaveLength(2);
  });

  it("does not resurrect a host deleted by host_deleted when a delayed v2 host_upserted arrives and clears cached pre-revocation role (#4852497689)", async () => {
    delete (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    setState({ acpHosts: [], supervisors: [], hostGrants: {}, hostGrantVersions: {}, acpLoaded: false });

    const hostV3Owner = {
      id: "h1",
      name: "Host 1",
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 1,
      last_seen: "2026-01-01",
      my_role: "owner" as const,
      owner_count: 2,
      is_team: true,
      grant_version: 3,
    };

    let acpBootstrapCalls = 0;
    let acpBootstrapMode: "initial_v3" | "fail_500" | "confirm_v4" = "initial_v3";
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        }));
      }
      if (url.includes("/v1/acp/bootstrap")) {
        acpBootstrapCalls++;
        if (acpBootstrapMode === "initial_v3") {
          return Promise.resolve(Response.json({
            settings: { default_permission: "ask" },
            hosts: [hostV3Owner],
            agents: [],
            workspaces: [],
            sessions: [],
          }));
        }
        if (acpBootstrapMode === "confirm_v4") {
          return Promise.resolve(Response.json({
            settings: { default_permission: "ask" },
            hosts: [{ ...hostV3Owner, my_role: "viewer", owner_count: 1, grant_version: 4 }],
            agents: [],
            workspaces: [],
            sessions: [],
          }));
        }
        return Promise.resolve(new Response("acp bootstrap failed", { status: 500 }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    // 1. Web settings page loads host h1 at v3 owner
    const sock = await open();
    const initial = await refreshAcpBootstrap();
    expect(initial.applied).toBe(true);
    expect(getState().acpHosts).toHaveLength(1);
    expect(getState().acpHosts[0]?.my_role).toBe("owner");
    expect(getState().acpHosts[0]?.grant_version).toBe(3);
    expect(acpBootstrapCalls).toBe(1);

    // 2. Authorization revoked -> host_deleted removes h1
    sock.frame({
      type: "acp_event",
      event: "host_deleted",
      data: { host_id: "h1" },
    });
    expect(getState().acpHosts).toHaveLength(0);

    // 3. Delayed v2 viewer host_upserted arrives while acp.bootstrap fails 500
    acpBootstrapMode = "fail_500";
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: {
        host: {
          ...hostV3Owner,
          my_role: "viewer",
          owner_count: 1,
          grant_version: 2,
        },
      },
    });
    await vi.advanceTimersByTimeAsync(0);

    // Must NOT resurrect h1 (especially not as cached pre-revocation owner) and must trigger authoritative refreshAcpBootstrap
    expect(getState().acpHosts).toHaveLength(0);
    expect(acpBootstrapCalls).toBe(2);

    // 4. Even a delayed v3 heartbeat (equal to deletedVer) is dropped and triggers refreshAcpBootstrap
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: {
        host: {
          ...hostV3Owner,
          grant_version: 3,
        },
      },
    });
    await vi.advanceTimersByTimeAsync(0);
    expect(getState().acpHosts).toHaveLength(0);
    expect(acpBootstrapCalls).toBe(3);

    // 5. Once authoritative HTTP acp.bootstrap confirms re-granted access (v4 viewer), h1 is restored as viewer (never owner)
    acpBootstrapMode = "confirm_v4";
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: {
        host: {
          ...hostV3Owner,
          my_role: "viewer",
          grant_version: 2,
        },
      },
    });
    await vi.advanceTimersByTimeAsync(0);
    expect(acpBootstrapCalls).toBe(4);
    expect(getState().acpHosts).toHaveLength(1);
    expect(getState().acpHosts[0]?.my_role).toBe("viewer");
    expect(getState().acpHosts[0]?.grant_version).toBe(4);

    // 6. Revoke again at v4 (versioned), then a strictly newer v5 host_upserted (re-grant) immediately restores h1 with its new role
    sock.frame({
      type: "acp_event",
      event: "host_deleted",
      data: { host_id: "h1", grant_version: 4 },
    });
    expect(getState().acpHosts).toHaveLength(0);
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: {
        host: {
          ...hostV3Owner,
          my_role: "operator",
          owner_count: 1,
          grant_version: 5,
        },
      },
    });
    expect(getState().acpHosts).toHaveLength(1);
    expect(getState().acpHosts[0]?.my_role).toBe("operator");
    expect(getState().acpHosts[0]?.grant_version).toBe(5);
  });

  it("prevents an earlier in-flight GET /grants from overwriting a successful local grant mutation before WS arrives (#7540086597)", async () => {
    const bob = { id: "u2", username: "bob", display_name: "Bob", role: "user" as const, last_seen_at: null };
    const carol = { id: "u3", username: "carol", display_name: "Carol", role: "user" as const, last_seen_at: null };
    const v1Grants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01T00:00:00Z" },
    ];
    const bobGrant: HostGrantView = { host_id: "h1", user: bob, role: "operator", created_at: "2026-01-01T00:01:00Z" };
    const v2FullGrants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01T00:00:00Z" },
      bobGrant,
      { host_id: "h1", user: carol, role: "viewer", created_at: "2026-01-01T00:01:00Z" },
    ];

    let resolveVersionedGet!: (res: Response) => void;
    let resolveLegacyGet!: (res: Response) => void;
    let getCount = 0;

    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        }));
      }
      if (url.endsWith("/v1/acp/hosts/h1/grants")) {
        getCount++;
        if (getCount === 1) {
          return new Promise<Response>((r) => { resolveVersionedGet = r; });
        }
        return new Promise<Response>((r) => { resolveLegacyGet = r; });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    setState({ hostGrants: { h1: v1Grants }, hostGrantVersions: { h1: 1 } });

    // --- Part A: Versioned server ---
    // 1. Earlier GET(v1) is in flight
    const staleGetP = refreshHostGrants("h1");
    await vi.advanceTimersByTimeAsync(0);

    // 2. Local mutation succeeds (X-Grant-Version: 2) before WS arrives
    const applied = applyLocalHostGrantsPatch(
      "h1",
      getHostGrantEventGen("h1"),
      session(),
      (prev) => [...prev, bobGrant],
      { version: 2, beforeFetchGen: getHostGrantFetchGen("h1") },
    );
    expect(applied).toBe(true);
    expect(getState().hostGrants.h1?.map((g) => g.user.id)).toEqual(["me", "u2"]);

    // 3. Earlier GET(v1) resolves later -> MUST be discarded and NOT overwrite the local write
    resolveVersionedGet(new Response(JSON.stringify(v1Grants), {
      status: 200,
      headers: { "content-type": "application/json", "x-grant-version": "1" },
    }));
    const staleRes = await staleGetP;
    expect(staleRes).toBeNull();
    expect(getState().hostGrants.h1?.map((g) => g.user.id)).toEqual(["me", "u2"]);

    // 4. Same-version full WS host_grants_updated(v2) still applies (including concurrent member Carol)
    sock.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: { host_id: "h1", version: 2, grants: v2FullGrants },
    });
    expect(getState().hostGrants.h1?.map((g) => g.user.id)).toEqual(["me", "u2", "u3"]);
    expect(getState().hostGrantVersions?.h1).toBe(2);

    // --- Part B: Legacy unversioned server ---
    const legacyGetP = refreshHostGrants("h1");
    await vi.advanceTimersByTimeAsync(0);

    const legacyApplied = applyLocalHostGrantsPatch(
      "h1",
      getHostGrantEventGen("h1"),
      session(),
      (prev) => prev.filter((g) => g.user.id !== "u3"),
      { version: null, beforeFetchGen: getHostGrantFetchGen("h1") },
    );
    expect(legacyApplied).toBe(true);
    expect(getState().hostGrants.h1?.map((g) => g.user.id)).toEqual(["me", "u2"]);

    resolveLegacyGet(Response.json(v2FullGrants));
    const legacyRes = await legacyGetP;
    expect(legacyRes).toBeNull();
    expect(getState().hostGrants.h1?.map((g) => g.user.id)).toEqual(["me", "u2"]);
  });

  it("prevents a delayed local grant mutation receipt from overwriting a newer applied GET /grants (#7540086597)", async () => {
    const bob = { id: "u2", username: "bob", display_name: "Bob", role: "user" as const, last_seen_at: null };
    const carol = { id: "u3", username: "carol", display_name: "Carol", role: "user" as const, last_seen_at: null };
    const v1Grants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01T00:00:00Z" },
    ];
    const bobViewer: HostGrantView = { host_id: "h1", user: bob, role: "viewer", created_at: "2026-01-01T00:01:00Z" };
    const v3Grants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01T00:00:00Z" },
      { host_id: "h1", user: bob, role: "operator", created_at: "2026-01-01T00:01:00Z" },
      { host_id: "h1", user: carol, role: "viewer", created_at: "2026-01-01T00:02:00Z" },
    ];
    const legacyLatestGrants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01T00:00:00Z" },
      { host_id: "h1", user: carol, role: "operator", created_at: "2026-01-01T00:03:00Z" },
    ];

    let getCount = 0;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        }));
      }
      if (url.endsWith("/v1/acp/hosts/h1/grants")) {
        getCount++;
        if (getCount === 1) {
          return Promise.resolve(new Response(JSON.stringify(v3Grants), {
            status: 200,
            headers: { "content-type": "application/json", "x-grant-version": "3" },
          }));
        }
        return Promise.resolve(Response.json(legacyLatestGrants));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    await open();
    setState({ hostGrants: { h1: v1Grants }, hostGrantVersions: { h1: 1 } });

    // --- Part A: Versioned server ---
    // 1. Local mutation starts before GET(v3)
    const beforeEvGen = getHostGrantEventGen("h1");
    const beforeFetchGen = getHostGrantFetchGen("h1");
    const beforeSess = session();

    // 2. Newer GET(v3) resolves and applies (bob=operator, carol=viewer)
    const appliedV3 = await refreshHostGrants("h1");
    expect(appliedV3).toEqual(v3Grants);
    expect(getState().hostGrantVersions?.h1).toBe(3);

    // 3. Delayed local mutation receipt (X-Grant-Version: 2, bob=viewer) arrives -> MUST be discarded
    const appliedStaleWrite = applyLocalHostGrantsPatch(
      "h1",
      beforeEvGen,
      beforeSess,
      (prev) => prev.map((g) => (g.user.id === "u2" ? bobViewer : g)),
      { version: 2, beforeFetchGen },
    );
    expect(appliedStaleWrite).toBe(false);
    expect(getState().hostGrants.h1?.find((g) => g.user.id === "u2")?.role).toBe("operator");
    expect(getState().hostGrants.h1?.map((g) => g.user.id)).toEqual(["me", "u2", "u3"]);
    expect(getState().hostGrantVersions?.h1).toBe(3);

    // --- Part B: Legacy unversioned server ---
    stopWs();
    getCount = 1; // next GET returns unversioned legacyLatestGrants
    await open();
    setState({ hostGrants: { h1: v1Grants } });

    const legacyBeforeEvGen = getHostGrantEventGen("h1");
    const legacyBeforeFetchGen = getHostGrantFetchGen("h1");
    const legacyBeforeSess = session();

    // Newer unversioned GET resolves and applies
    const appliedLegacyGet = await refreshHostGrants("h1");
    expect(appliedLegacyGet).toEqual(legacyLatestGrants);
    const getsBeforeStaleReceipt = getCount;

    // Delayed unversioned local write receipt arrives -> MUST be discarded and trigger convergence re-fetch
    const appliedStaleLegacy = applyLocalHostGrantsPatch(
      "h1",
      legacyBeforeEvGen,
      legacyBeforeSess,
      () => [v1Grants[0]!, bobViewer],
      { version: null, beforeFetchGen: legacyBeforeFetchGen },
    );
    expect(appliedStaleLegacy).toBe(false);
    await vi.advanceTimersByTimeAsync(0);
    expect(getCount).toBe(getsBeforeStaleReceipt + 1);
    expect(getState().hostGrants.h1).toEqual(legacyLatestGrants);
  });

  it("drops delayed pre-revocation host_upserted newer than last-seen version for both versioned and legacy unversioned host_deleted (#7540086597)", async () => {
    delete (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    setState({ acpHosts: [], supervisors: [], hostGrants: {}, hostGrantVersions: {}, acpLoaded: false });

    const baseHost = {
      id: "h1",
      name: "Host 1",
      os: "macos",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 1,
      last_seen: "2026-01-01",
      my_role: "viewer" as const,
      owner_count: 1,
      is_team: true,
      grant_version: 1,
    };

    let acpBootstrapCalls = 0;
    let bootstrapResponse: "v1" | "fail_500" | "empty" | "regranted_v5" = "v1";
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        }));
      }
      if (url.includes("/v1/acp/bootstrap")) {
        acpBootstrapCalls++;
        if (bootstrapResponse === "v1") {
          return Promise.resolve(Response.json({
            settings: { default_permission: "ask" },
            hosts: [baseHost],
            agents: [],
            workspaces: [],
            sessions: [],
          }));
        }
        if (bootstrapResponse === "empty") {
          return Promise.resolve(Response.json({
            settings: { default_permission: "ask" },
            hosts: [],
            agents: [],
            workspaces: [],
            sessions: [],
          }));
        }
        if (bootstrapResponse === "regranted_v5") {
          return Promise.resolve(Response.json({
            settings: { default_permission: "ask" },
            hosts: [{ ...baseHost, my_role: "operator", grant_version: 5 }],
            agents: [],
            workspaces: [],
            sessions: [],
          }));
        }
        return Promise.resolve(new Response("acp bootstrap failed", { status: 500 }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    // --- Part A: Versioned host_deleted (new server) ---
    // Client last saw h1 at v1; server updated grant to v2, then revoked at v3
    const sock = await open();
    await refreshAcpBootstrap();
    expect(getState().acpHosts[0]?.grant_version).toBe(1);

    sock.frame({
      type: "acp_event",
      event: "host_deleted",
      data: { host_id: "h1", grant_version: 3 },
    });
    expect(getState().acpHosts).toHaveLength(0);

    // Delayed v2 host_upserted (newer than last-seen v1, but older than revocation v3) must NOT resurrect h1
    bootstrapResponse = "fail_500";
    const callsBeforeV2 = acpBootstrapCalls;
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: { host: { ...baseHost, my_role: "operator", grant_version: 2 } },
    });
    await vi.advanceTimersByTimeAsync(0);
    expect(getState().acpHosts).toHaveLength(0);
    expect(acpBootstrapCalls).toBe(callsBeforeV2 + 1);

    // Strictly newer v4 re-grant immediately restores h1
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: { host: { ...baseHost, my_role: "operator", grant_version: 4 } },
    });
    expect(getState().acpHosts).toHaveLength(1);
    expect(getState().acpHosts[0]?.grant_version).toBe(4);

    // --- Part B: Unversioned host_deleted (legacy server) ---
    // Reset to v1, then receive unversioned host_deleted
    stopWs();
    setState({ acpHosts: [], supervisors: [], hostGrants: {}, hostGrantVersions: {}, acpLoaded: false });
    bootstrapResponse = "v1";
    const sock2 = await open();
    await refreshAcpBootstrap();
    expect(getState().acpHosts[0]?.grant_version).toBe(1);

    sock2.frame({
      type: "acp_event",
      event: "host_deleted",
      data: { host_id: "h1" },
    });
    expect(getState().acpHosts).toHaveLength(0);

    // Delayed v2 host_upserted (higher than last-seen v1!) MUST NOT restore h1 on its own;
    // it triggers an authoritative HTTP acp.bootstrap, which confirms h1 is still revoked (empty)
    bootstrapResponse = "empty";
    const callsBeforeLegacyV2 = acpBootstrapCalls;
    sock2.frame({
      type: "acp_event",
      event: "host_upserted",
      data: { host: { ...baseHost, my_role: "operator", grant_version: 2 } },
    });
    await vi.advanceTimersByTimeAsync(0);
    expect(acpBootstrapCalls).toBe(callsBeforeLegacyV2 + 1);
    expect(getState().acpHosts).toHaveLength(0);

    // Once user is genuinely re-granted and fresh authoritative HTTP acp.bootstrap returns h1 (v5), h1 is restored
    bootstrapResponse = "regranted_v5";
    sock2.frame({
      type: "acp_event",
      event: "host_upserted",
      data: { host: { ...baseHost, my_role: "operator", grant_version: 5 } },
    });
    await vi.advanceTimersByTimeAsync(0);
    expect(acpBootstrapCalls).toBe(callsBeforeLegacyV2 + 2);
    expect(getState().acpHosts).toHaveLength(1);
    expect(getState().acpHosts[0]?.my_role).toBe("operator");
    expect(getState().acpHosts[0]?.grant_version).toBe(5);
  });

  it("retries boundedly when versioned refreshHostGrants lags behind currentSummaryVer and keeps hostGrants undefined if retries exhaust (#4852612077)", async () => {
    delete (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    setState({ acpHosts: [], supervisors: [], hostGrants: {}, hostGrantVersions: {}, acpLoaded: false });

    const grantV2 = [
      {
        user: { ...me, id: "u1", username: "u1", display_name: "Me" },
        role: "owner" as const,
        created_at: "2026-01-01",
      },
    ];
    const grantV3 = [
      {
        user: { ...me, id: "u1", username: "u1", display_name: "Me" },
        role: "owner" as const,
        created_at: "2026-01-01",
      },
      {
        user: { ...me, id: "u2", username: "bob", display_name: "Bob" },
        role: "operator" as const,
        created_at: "2026-01-02",
      },
    ];
    const supV3 = {
      bot_user_id: "bot-1",
      host_id: "h1",
      host_name: "Host 1",
      host_online: true,
      my_role: "owner" as const,
      grant_version: 3,
      display_name: "Sup 1",
      username: "sup1",
      avatar_version: 0,
      has_avatar: false,
      active_model_alias: null,
      subagent_count: 0,
    };

    let getCount = 0;
    let resolveGet1!: (res: Response) => void;
    let secondGetVersion: 2 | 3 = 3;
    let bootstrapPhase: "initial" | "reconnect_v3" = "initial";

    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: bootstrapPhase === "reconnect_v3" ? [supV3] : [],
        }));
      }
      if (url.endsWith("/v1/acp/hosts/h1/grants")) {
        getCount++;
        if (getCount === 1) {
          return new Promise<Response>((resolve) => {
            resolveGet1 = resolve;
          });
        }
        const body = secondGetVersion === 3 ? grantV3 : grantV2;
        return Promise.resolve(new Response(JSON.stringify(body), {
          status: 200,
          headers: {
            "content-type": "application/json",
            "x-grant-version": String(secondGetVersion),
          },
        }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    // --- Part A: Stale v2 GET discarded after reconnect v3 summary -> bounded retry converges to v3 ---
    await open();
    expect(getState().hostGrants.h1).toBeUndefined();

    // Start GET #1 (will return stale v2)
    const fetchPromise = refreshHostGrants("h1");
    await vi.advanceTimersByTimeAsync(0);
    expect(getCount).toBe(1);

    // Reconnect bootstrap delivers v3 supervisor summary (advancing currentSummaryVer to 3 while hostGrants.h1 is still undefined)
    bootstrapPhase = "reconnect_v3";
    await runBootstrap();
    expect(getState().supervisors[0]?.grant_version).toBe(3);
    expect(getState().hostGrants.h1).toBeUndefined();

    // Now GET #1 resolves with stale v2 -> discarded, bounded retry (GET #2) automatically fetches v3 and hydrates store
    resolveGet1(new Response(JSON.stringify(grantV2), {
      status: 200,
      headers: { "content-type": "application/json", "x-grant-version": "2" },
    }));
    const result = await fetchPromise;
    expect(getCount).toBe(2);
    expect(result).toEqual(grantV3);
    expect(getState().hostGrants.h1).toEqual(grantV3);
    expect(getState().hostGrantVersions?.h1).toBe(3);

    // --- Part B: Retries exhausted on stale v2 -> returns null and leaves hostGrants.h1 undefined (not []) ---
    stopWs();
    setState({ acpHosts: [], supervisors: [], hostGrants: {}, hostGrantVersions: {}, acpLoaded: false });
    getCount = 0;
    secondGetVersion = 2;
    bootstrapPhase = "reconnect_v3";
    await open();
    expect(getState().supervisors[0]?.grant_version).toBe(3);
    expect(getState().hostGrants.h1).toBeUndefined();

    const exhaustedPromise = refreshHostGrants("h1");
    await vi.advanceTimersByTimeAsync(0);
    expect(getCount).toBe(1);
    resolveGet1(new Response(JSON.stringify(grantV2), {
      status: 200,
      headers: { "content-type": "application/json", "x-grant-version": "2" },
    }));
    const exhaustedResult = await exhaustedPromise;
    expect(getCount).toBe(2); // initial GET + 1 bounded retry
    expect(exhaustedResult).toBeNull();
    expect(getState().hostGrants.h1).toBeUndefined();
  });

  it("applies concurrent single-member local grant patches out of order and surfaces fallback refresh errors (#4852791812)", async () => {
    const mate = { id: "u2", username: "mate", display_name: "Mate", role: "user" as const, last_seen_at: null };
    const carol = { id: "u3", username: "carol", display_name: "Carol", role: "user" as const, last_seen_at: null };
    const v1Grants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01T00:00:00Z" },
      { host_id: "h1", user: mate, role: "viewer", created_at: "2026-01-01T00:01:00Z" },
      { host_id: "h1", user: carol, role: "viewer", created_at: "2026-01-01T00:02:00Z" },
    ];
    let getCount = 0;
    let failNextGet = false;
    let bootstrapSupVersion = 1;

    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [
            {
              bot_user_id: "sup-1",
              host_id: "h1",
              host_name: "Host 1",
              host_online: true,
              my_role: "owner",
              grant_version: bootstrapSupVersion,
              name: "Sup",
              username: "sup_1",
              avatar_version: 0,
              has_avatar: false,
            },
          ],
        }));
      }
      if (url.endsWith("/v1/acp/hosts/h1/grants")) {
        getCount++;
        if (failNextGet) {
          return Promise.resolve(new Response(JSON.stringify({ code: "internal", message: "db error" }), {
            status: 500,
            headers: { "content-type": "application/json" },
          }));
        }
        return Promise.resolve(new Response(JSON.stringify(v1Grants), {
          status: 200,
          headers: { "content-type": "application/json", "x-grant-version": "1" },
        }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    const initial = await refreshHostGrants("h1");
    expect(initial).toEqual(v1Grants);
    expect(getCount).toBe(1);

    // WS disconnects and fallback GET would return 500
    sock.close();
    failNextGet = true;

    const beforeEvGen = getHostGrantEventGen("h1");
    const beforeFetchGen = getHostGrantFetchGen("h1");
    const beforeSess = session();

    // Start two concurrent local mutations (Mate v2 and Carol v3)
    const endMateMutation = beginHostGrantMutation("h1");
    const endCarolMutation = beginHostGrantMutation("h1");

    // Carol's v3 response arrives first (Mate is still in flight -> missing v2 is explained)
    endCarolMutation();
    let carolRefresh: Promise<HostGrantView[] | null> | null = null;
    const carolApplied = applyLocalHostGrantsPatch(
      "h1",
      beforeEvGen,
      beforeSess,
      (prev) => prev.map((g) => (g.user.id === carol.id ? { ...g, role: "operator" } : g)),
      {
        version: 3,
        beforeFetchGen,
        targetUserId: carol.id,
        onRefresh: (p) => { carolRefresh = p; },
      },
    );
    expect(carolApplied).toBe(true);
    expect(carolRefresh).toBeNull();

    // Mate's concurrent v2 response arrives second -> MUST still apply (different member!) without needing fallback GET
    endMateMutation();
    let mateRefresh: Promise<HostGrantView[] | null> | null = null;
    const mateApplied = applyLocalHostGrantsPatch(
      "h1",
      beforeEvGen,
      beforeSess,
      (prev) => prev.map((g) => (g.user.id === mate.id ? { ...g, role: "operator" } : g)),
      {
        version: 2,
        beforeFetchGen,
        targetUserId: mate.id,
        onRefresh: (p) => { mateRefresh = p; },
      },
    );
    expect(mateApplied).toBe(true);
    expect(mateRefresh).toBeNull();
    expect(getCount).toBe(1);
    expect(getState().hostGrants.h1?.find((g) => g.user.id === carol.id)?.role).toBe("operator");
    expect(getState().hostGrants.h1?.find((g) => g.user.id === mate.id)?.role).toBe("operator");

    // Same-member stale receipt (Mate v2 again after Mate v4) -> MUST be discarded
    const mateV4Applied = applyLocalHostGrantsPatch(
      "h1",
      beforeEvGen,
      beforeSess,
      (prev) => prev.map((g) => (g.user.id === mate.id ? { ...g, role: "owner" } : g)),
      { version: 4, beforeFetchGen, targetUserId: mate.id },
    );
    expect(mateV4Applied).toBe(true);
    const mateStaleApplied = applyLocalHostGrantsPatch(
      "h1",
      beforeEvGen,
      beforeSess,
      (prev) => prev.map((g) => (g.user.id === mate.id ? { ...g, role: "viewer" } : g)),
      { version: 3, beforeFetchGen, targetUserId: mate.id },
    );
    expect(mateStaleApplied).toBe(false);
    expect(getState().hostGrants.h1?.find((g) => g.user.id === mate.id)?.role).toBe("owner");

    // External v5 summary arrives -> a delayed v4 write for Carol cannot be applied blindly;
    // fallback refresh is passed to onRefresh and its 500 failure is NOT silently swallowed
    bootstrapSupVersion = 5;
    await runBootstrap();
    let externalRefresh: Promise<HostGrantView[] | null> | null = null;
    const carolBehindExternal = applyLocalHostGrantsPatch(
      "h1",
      beforeEvGen,
      beforeSess,
      (prev) => prev.map((g) => (g.user.id === carol.id ? { ...g, role: "viewer" } : g)),
      {
        version: 4,
        beforeFetchGen,
        targetUserId: carol.id,
        onRefresh: (p) => { externalRefresh = p; },
      },
    );
    expect(carolBehindExternal).toBe(false);
    expect(externalRefresh).not.toBeNull();
    await expect(externalRefresh!).rejects.toThrow();
  });

  it("ignores delayed lower-version host_deleted after authoritative re-authorization and preserves v5 refresh (#7540086597, #4852876930)", async () => {
    const hostV5 = {
      id: "h1",
      name: "Host 1",
      os: "linux",
      ip: "127.0.0.1",
      roots: ["/repo"],
      online: true,
      latency_ms: 5,
      last_seen: "2026-01-01T00:00:00Z",
      my_role: "operator" as const,
      owner_count: 1,
      is_team: true,
      grant_version: 5,
    };
    const ws1 = {
      id: "ws1",
      host_id: "h1",
      name: "repo",
      path: "/repo",
      created_at: "2026-01-01T00:00:00Z",
    };
    const sess1 = {
      id: "s1",
      workspace_id: "ws1",
      agent_id: "a1",
      title: "Session 1",
      created_at: "2026-01-01T00:00:00Z",
      updated_at: "2026-01-01T00:00:00Z",
      status: "idle" as const,
    };
    const acpSnapshotV5 = {
      hosts: [hostV5],
      agents: [{ id: "a1", host_id: "h1", name: "Claude", kind: "claude", available: true }],
      workspaces: [ws1],
      sessions: [sess1],
    };

    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        }));
      }
      if (url.includes("/v1/acp/bootstrap")) {
        return Promise.resolve(Response.json(acpSnapshotV5));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();

    // Web client receives authoritative v5 ACP snapshot after re-authorization
    const first = await refreshAcpBootstrap();
    expect(first.applied).toBe(true);
    expect(getState().acpHosts.map((h) => `${h.id}:v${h.grant_version}`)).toEqual(["h1:v5"]);
    expect(getState().acpSessions.map((s) => s.id)).toEqual(["s1"]);

    // Queued v4 host_deleted from the earlier revocation arrives late -> MUST be ignored
    sock.frame({
      type: "acp_event",
      event: "host_deleted",
      data: { host_id: "h1", grant_version: 4 },
    });
    expect(getState().acpHosts.map((h) => `${h.id}:v${h.grant_version}`)).toEqual(["h1:v5"]);
    expect(getState().acpWorkspaces.map((w) => w.id)).toEqual(["ws1"]);
    expect(getState().acpSessions.map((s) => s.id)).toEqual(["s1"]);

    // Subsequent v5 host_upserted and v5 ACP refresh MUST NOT be blocked by a bogus v5 deletion watermark
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: { host: { ...hostV5, name: "Host 1 Renamed" } },
    });
    expect(getState().acpHosts.find((h) => h.id === "h1")?.name).toBe("Host 1 Renamed");

    const second = await refreshAcpBootstrap();
    expect(second.applied).toBe(true);
    expect(getState().acpHosts.map((h) => `${h.id}:v${h.grant_version}`)).toEqual(["h1:v5"]);
    expect(getState().acpSessions.map((s) => s.id)).toEqual(["s1"]);

    // A genuine deletion at the same version (e.g. delete_host at v5) or newer (v6) STILL deletes the host
    sock.frame({
      type: "acp_event",
      event: "host_deleted",
      data: { host_id: "h1", grant_version: 5 },
    });
    expect(getState().acpHosts).toEqual([]);
    expect(getState().acpSessions).toEqual([]);
  });

  it("suppresses retry 500 error in refreshHostGrants when WS already delivered the full current grant list (#4852876925)", async () => {
    const mate = { id: "u2", username: "mate", display_name: "Mate", role: "user" as const, last_seen_at: null };
    const grantV2: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01T00:00:00Z" },
    ];
    const grantV3: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01T00:00:00Z" },
      { host_id: "h1", user: mate, role: "operator", created_at: "2026-01-01T00:01:00Z" },
    ];
    const supV3 = {
      bot_user_id: "sup-1",
      host_id: "h1",
      host_name: "Host 1",
      host_online: true,
      my_role: "owner" as const,
      grant_version: 3,
      name: "Sup",
      username: "sup_1",
      avatar_version: 0,
      has_avatar: false,
    };

    let getCount = 0;
    let resolveRetryGet!: (res: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [supV3],
        }));
      }
      if (url.endsWith("/v1/acp/hosts/h1/grants")) {
        getCount++;
        if (getCount === 1) {
          return Promise.resolve(new Response(JSON.stringify(grantV2), {
            status: 200,
            headers: { "content-type": "application/json", "x-grant-version": "2" },
          }));
        }
        return new Promise<Response>((resolve) => {
          resolveRetryGet = resolve;
        });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    setState({ acpHosts: [], supervisors: [], hostGrants: {}, hostGrantVersions: {}, acpLoaded: false });
    const sock = await open();
    expect(getState().supervisors[0]?.grant_version).toBe(3);
    expect(getState().hostGrants.h1).toBeUndefined();

    // Initial GET returns stale v2 -> automatically triggers retry GET #2
    const refreshP = refreshHostGrants("h1");
    await vi.advanceTimersByTimeAsync(0);
    expect(getCount).toBe(2);

    // While retry GET #2 is in flight, WS delivers the full authoritative v3 list
    sock.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: { host_id: "h1", version: 3, grants: grantV3 },
    });
    expect(getState().hostGrants.h1).toEqual(grantV3);
    expect(getState().hostGrantVersions?.h1).toBe(3);

    // Retry GET #2 fails with 500 -> refreshHostGrants resolves cleanly with the v3 list instead of throwing
    resolveRetryGet(new Response(JSON.stringify({ code: "internal", message: "internal error" }), {
      status: 500,
      headers: { "content-type": "application/json" },
    }));
    const result = await refreshP;
    expect(result).toEqual(grantV3);
    expect(getState().hostGrants.h1).toEqual(grantV3);
  });

  it("detects unexplained version gaps between local single-member patches during WS disconnect and converges via refreshHostGrants (#4852876917)", async () => {
    const mate = { id: "u2", username: "mate", display_name: "Mate", role: "user" as const, last_seen_at: null };
    const carol = { id: "u3", username: "carol", display_name: "Carol", role: "user" as const, last_seen_at: null };
    const v1Grants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01T00:00:00Z" },
      { host_id: "h1", user: mate, role: "viewer", created_at: "2026-01-01T00:01:00Z" },
      { host_id: "h1", user: carol, role: "viewer", created_at: "2026-01-01T00:02:00Z" },
    ];
    const v4AuthoritativeGrants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01T00:00:00Z" },
      { host_id: "h1", user: mate, role: "owner", created_at: "2026-01-01T00:01:00Z" },
      { host_id: "h1", user: carol, role: "operator", created_at: "2026-01-01T00:02:00Z" },
    ];

    let getCount = 0;
    let getMode: "v1" | "fail" | "v4" = "v1";
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        }));
      }
      if (url.endsWith("/v1/acp/hosts/h1/grants")) {
        getCount++;
        if (getMode === "fail") {
          return Promise.resolve(new Response(JSON.stringify({ code: "internal", message: "db error" }), {
            status: 500,
            headers: { "content-type": "application/json" },
          }));
        }
        const body = getMode === "v4" ? v4AuthoritativeGrants : v1Grants;
        const ver = getMode === "v4" ? "4" : "1";
        return Promise.resolve(new Response(JSON.stringify(body), {
          status: 200,
          headers: { "content-type": "application/json", "x-grant-version": ver },
        }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    expect(await refreshHostGrants("h1")).toEqual(v1Grants);
    expect(getCount).toBe(1);

    // WS disconnects; local Mate (v2) + external Mate->owner (v3) + local Carol (v4)
    sock.close();
    const beforeEvGen = getHostGrantEventGen("h1");
    const beforeFetchGen = getHostGrantFetchGen("h1");
    const beforeSess = session();

    const endMate = beginHostGrantMutation("h1");
    const endCarol = beginHostGrantMutation("h1");

    // Carol v4 arrives first while first refresh fails 500 -> gap (v2,v3 missing > 1 inflight) triggers refresh
    getMode = "fail";
    endCarol();
    let carolRefresh: Promise<HostGrantView[] | null> | null = null;
    const carolApplied = applyLocalHostGrantsPatch(
      "h1",
      beforeEvGen,
      beforeSess,
      (prev) => prev.map((g) => (g.user.id === carol.id ? { ...g, role: "operator" } : g)),
      {
        version: 4,
        beforeFetchGen,
        targetUserId: carol.id,
        onRefresh: (p) => { carolRefresh = p; },
      },
    );
    expect(carolApplied).toBe(true);
    expect(carolRefresh).not.toBeNull();
    await expect(carolRefresh!).rejects.toThrow();

    // Mate's delayed v2 receipt arrives next -> v3 is still unexplained (missingCount=1 > inflight=0)
    // and version 2 < maxLocalVer 4 -> MUST NOT overwrite Mate with stale operator, MUST refresh and converge to v4
    getMode = "v4";
    endMate();
    let mateRefresh: Promise<HostGrantView[] | null> | null = null;
    const mateApplied = applyLocalHostGrantsPatch(
      "h1",
      beforeEvGen,
      beforeSess,
      (prev) => prev.map((g) => (g.user.id === mate.id ? { ...g, role: "operator" } : g)),
      {
        version: 2,
        beforeFetchGen,
        targetUserId: mate.id,
        onRefresh: (p) => { mateRefresh = p; },
      },
    );
    expect(mateApplied).toBe(false);
    expect(mateRefresh).not.toBeNull();
    expect(getState().hostGrants.h1?.find((g) => g.user.id === mate.id)?.role).toBe("viewer");

    const refreshed = await mateRefresh!;
    expect(refreshed).toEqual(v4AuthoritativeGrants);
    expect(getState().hostGrants.h1?.find((g) => g.user.id === mate.id)?.role).toBe("owner");
    expect(getState().hostGrants.h1?.find((g) => g.user.id === carol.id)?.role).toBe("operator");
  });

  it("does not ignore delayed v4 host_deleted when in-flight v5 GET /grants omits current user (#4852963630)", async () => {
    const mate = { id: "u2", username: "mate", display_name: "Mate", role: "user" as const, last_seen_at: null };
    const hostV3 = {
      id: "h1",
      name: "Host 1",
      os: "linux",
      ip: "127.0.0.1",
      roots: ["/repo"],
      online: true,
      latency_ms: 5,
      last_seen: "2026-01-01T00:00:00Z",
      my_role: "owner" as const,
      owner_count: 2,
      is_team: true,
      grant_version: 3,
    };
    const grantsV5WithoutMe: HostGrantView[] = [
      { host_id: "h1", user: mate, role: "owner", created_at: "2026-01-01T00:00:00Z" },
    ];

    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        }));
      }
      if (url.includes("/v1/acp/bootstrap")) {
        return Promise.resolve(Response.json({
          hosts: [hostV3],
          agents: [],
          workspaces: [],
          sessions: [],
        }));
      }
      if (url.endsWith("/v1/acp/hosts/h1/grants")) {
        return Promise.resolve(new Response(JSON.stringify(grantsV5WithoutMe), {
          status: 200,
          headers: { "content-type": "application/json", "x-grant-version": "5" },
        }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    const boot = await refreshAcpBootstrap();
    expect(boot.applied).toBe(true);
    expect(getState().acpHosts.map((h) => `${h.id}:v${h.grant_version}`)).toEqual(["h1:v3"]);

    // In-flight GET /grants resolves at v5 without current user (revoked at v4, another member changed at v5)
    expect(await refreshHostGrants("h1")).toEqual(grantsV5WithoutMe);
    expect(getState().hostGrantVersions?.h1).toBe(5);
    // Must not falsely bump acpHosts grant_version to 5 when current user is absent
    expect(getState().acpHosts.find((h) => h.id === "h1")?.grant_version).toBe(3);

    // Delayed v4 host_deleted arrives -> MUST NOT be ignored; host must be removed
    sock.frame({
      type: "acp_event",
      event: "host_deleted",
      data: { host_id: "h1", grant_version: 4 },
    });
    expect(getState().acpHosts).toEqual([]);
  });

  it("ignores delayed v4 host_deleted when v5 GET /grants explicitly includes current user (#4852963630)", async () => {
    const mate = { id: "u2", username: "mate", display_name: "Mate", role: "user" as const, last_seen_at: null };
    const hostV3 = {
      id: "h1",
      name: "Host 1",
      os: "linux",
      ip: "127.0.0.1",
      roots: ["/repo"],
      online: true,
      latency_ms: 5,
      last_seen: "2026-01-01T00:00:00Z",
      my_role: "owner" as const,
      owner_count: 2,
      is_team: true,
      grant_version: 3,
    };
    const grantsV5WithMe: HostGrantView[] = [
      { host_id: "h1", user: mate, role: "owner", created_at: "2026-01-01T00:00:00Z" },
      { host_id: "h1", user: me, role: "operator", created_at: "2026-01-01T00:05:00Z" },
    ];

    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        }));
      }
      if (url.includes("/v1/acp/bootstrap")) {
        return Promise.resolve(Response.json({
          hosts: [hostV3],
          agents: [],
          workspaces: [],
          sessions: [],
        }));
      }
      if (url.endsWith("/v1/acp/hosts/h1/grants")) {
        return Promise.resolve(new Response(JSON.stringify(grantsV5WithMe), {
          status: 200,
          headers: { "content-type": "application/json", "x-grant-version": "5" },
        }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    const boot = await refreshAcpBootstrap();
    expect(boot.applied).toBe(true);
    expect(getState().acpHosts.map((h) => `${h.id}:v${h.grant_version}`)).toEqual(["h1:v3"]);

    // v5 GET /grants confirms current user has operator access after re-authorization
    expect(await refreshHostGrants("h1")).toEqual(grantsV5WithMe);
    expect(getState().hostGrantVersions?.h1).toBe(5);
    expect(getState().acpHosts.find((h) => h.id === "h1")?.grant_version).toBe(5);
    expect(getState().acpHosts.find((h) => h.id === "h1")?.my_role).toBe("operator");

    // Delayed v4 host_deleted from earlier revocation -> MUST be ignored; host remains visible
    sock.frame({
      type: "acp_event",
      event: "host_deleted",
      data: { host_id: "h1", grant_version: 4 },
    });
    expect(getState().acpHosts.map((h) => `${h.id}:v${h.grant_version}:${h.my_role}`)).toEqual([
      "h1:v5:operator",
    ]);
  });

  it("reconciles unexplained grant version gap via refreshHostGrants when a concurrent in-flight mutation fails (#7540086597)", async () => {
    const mate = { id: "u2", username: "mate", display_name: "Mate", role: "user" as const, last_seen_at: null };
    const carol = { id: "u3", username: "carol", display_name: "Carol", role: "user" as const, last_seen_at: null };
    const v1Grants = [
      { host_id: "h1", user: me, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "viewer" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "viewer" as const, created_at: "2026-01-01" },
    ];
    const v3AuthoritativeGrants = [
      { host_id: "h1", user: me, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "operator" as const, created_at: "2026-01-01" },
    ];
    let getCount = 0;
    vi.stubGlobal("fetch", vi.fn((input: RequestInfo | URL) => {
      const url = String(input);
      if (url.endsWith("/ws/ticket")) {
        return Promise.resolve(Response.json({ ticket: "t1" }));
      }
      if (url.includes("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        }));
      }
      if (url.endsWith("/v1/acp/hosts/h1/grants")) {
        getCount++;
        if (getCount === 1) {
          return Promise.resolve(new Response(JSON.stringify(v1Grants), {
            status: 200,
            headers: { "content-type": "application/json", "x-grant-version": "1" },
          }));
        }
        return Promise.resolve(new Response(JSON.stringify(v3AuthoritativeGrants), {
          status: 200,
          headers: { "content-type": "application/json", "x-grant-version": "3" },
        }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    expect(await refreshHostGrants("h1")).toEqual(v1Grants);
    expect(getCount).toBe(1);

    // WS disconnects; two concurrent local edits start (Mate + Carol), external admin updates Mate->owner (v2)
    sock.close();
    const beforeEvGen = getHostGrantEventGen("h1");
    const beforeFetchGen = getHostGrantFetchGen("h1");
    const beforeSess = session();

    const endMate = beginHostGrantMutation("h1");
    const endCarol = beginHostGrantMutation("h1");

    // Carol succeeds with v3; missing v2 is temporarily explained by in-flight Mate mutation
    endCarol({ reconcile: false });
    let carolRefresh: Promise<HostGrantView[] | null> | null = null;
    const carolApplied = applyLocalHostGrantsPatch(
      "h1",
      beforeEvGen,
      beforeSess,
      (prev) => prev.map((g) => (g.user.id === carol.id ? { ...g, role: "operator" } : g)),
      {
        version: 3,
        beforeFetchGen,
        targetUserId: carol.id,
        onRefresh: (p) => { carolRefresh = p; },
      },
    );
    expect(carolApplied).toBe(true);
    expect(carolRefresh).toBeNull();
    expect(getCount).toBe(1);

    // Mate's mutation now FAILS -> endMate({ reconcile: true }) rechecks gap (v2 missing, inflight=0) and refreshes
    let failRefresh: Promise<HostGrantView[] | null> | null = null;
    endMate({
      reconcile: true,
      onRefresh: (p) => { failRefresh = p; },
    });
    expect(failRefresh).not.toBeNull();
    expect(await failRefresh!).toEqual(v3AuthoritativeGrants);
    expect(getCount).toBe(2);
    expect(getState().hostGrants.h1?.find((g) => g.user.id === mate.id)?.role).toBe("owner");
    expect(getState().hostGrants.h1?.find((g) => g.user.id === carol.id)?.role).toBe("operator");
    expect(getState().hostGrantVersions?.h1).toBe(3);
  });

  it("auto-reconciles unexplained gap on microtask when endMutation() is called without args on failure (#7540086597)", async () => {
    const mate = { id: "u2", username: "mate", display_name: "Mate", role: "user" as const, last_seen_at: null };
    const carol = { id: "u3", username: "carol", display_name: "Carol", role: "user" as const, last_seen_at: null };
    const v1Grants = [
      { host_id: "h1", user: me, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "viewer" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "viewer" as const, created_at: "2026-01-01" },
    ];
    const v3AuthoritativeGrants = [
      { host_id: "h1", user: me, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "operator" as const, created_at: "2026-01-01" },
    ];
    let getCount = 0;
    vi.stubGlobal("fetch", vi.fn((input: RequestInfo | URL) => {
      const url = String(input);
      if (url.endsWith("/ws/ticket")) {
        return Promise.resolve(Response.json({ ticket: "t1" }));
      }
      if (url.includes("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        }));
      }
      if (url.endsWith("/v1/acp/hosts/h1/grants")) {
        getCount++;
        return Promise.resolve(new Response(JSON.stringify(getCount === 1 ? v1Grants : v3AuthoritativeGrants), {
          status: 200,
          headers: { "content-type": "application/json", "x-grant-version": getCount === 1 ? "1" : "3" },
        }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    expect(await refreshHostGrants("h1")).toEqual(v1Grants);
    sock.close();

    const beforeEvGen = getHostGrantEventGen("h1");
    const beforeFetchGen = getHostGrantFetchGen("h1");
    const beforeSess = session();
    const endMate = beginHostGrantMutation("h1");
    const endCarol = beginHostGrantMutation("h1");

    endCarol();
    applyLocalHostGrantsPatch(
      "h1",
      beforeEvGen,
      beforeSess,
      (prev) => prev.map((g) => (g.user.id === carol.id ? { ...g, role: "operator" } : g)),
      { version: 3, beforeFetchGen, targetUserId: carol.id },
    );
    expect(getCount).toBe(1);

    // Mate fails and calls endMate() without explicit options -> microtask detects gap and refreshes
    endMate();
    await vi.advanceTimersByTimeAsync(0);
    expect(getCount).toBe(2);
    expect(getState().hostGrants.h1?.find((g) => g.user.id === mate.id)?.role).toBe("owner");
    expect(getState().hostGrants.h1?.find((g) => g.user.id === carol.id)?.role).toBe("operator");
  });

  it("reconciles v3 gap masked by a 3rd in-flight mutation once that 3rd mutation fails (#4853030876)", async () => {
    const mate = { id: "u2", username: "mate", display_name: "Mate", role: "user" as const, last_seen_at: null };
    const carol = { id: "u3", username: "carol", display_name: "Carol", role: "user" as const, last_seen_at: null };
    const dana = { id: "u4", username: "dana", display_name: "Dana", role: "user" as const, last_seen_at: null };
    const v1Grants = [
      { host_id: "h1", user: me, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "viewer" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "viewer" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: dana, role: "viewer" as const, created_at: "2026-01-01" },
    ];
    const v4AuthoritativeGrants = [
      { host_id: "h1", user: me, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "operator" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: dana, role: "viewer" as const, created_at: "2026-01-01" },
    ];
    let getCount = 0;
    vi.stubGlobal("fetch", vi.fn((input: RequestInfo | URL) => {
      const url = String(input);
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t1" }));
      if (url.includes("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        }));
      }
      if (url.endsWith("/v1/acp/hosts/h1/grants")) {
        getCount++;
        return Promise.resolve(new Response(JSON.stringify(getCount === 1 ? v1Grants : v4AuthoritativeGrants), {
          status: 200,
          headers: { "content-type": "application/json", "x-grant-version": getCount === 1 ? "1" : "4" },
        }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    expect(await refreshHostGrants("h1")).toEqual(v1Grants);
    sock.close();

    const beforeEvGen = getHostGrantEventGen("h1");
    const beforeFetchGen = getHostGrantFetchGen("h1");
    const beforeSess = session();

    // 3 concurrent mutations: Mate (v2), Carol (v4), Dana (will fail 500); external admin updates Mate->owner (v3)
    const endMate = beginHostGrantMutation("h1");
    const endCarol = beginHostGrantMutation("h1");
    const endDana = beginHostGrantMutation("h1");

    // Carol v4 arrives first: missing {2, 3} = 2 <= inflight (2)
    endCarol({ reconcile: false });
    let carolRefresh: Promise<HostGrantView[] | null> | null = null;
    expect(applyLocalHostGrantsPatch(
      "h1",
      beforeEvGen,
      beforeSess,
      (prev) => prev.map((g) => (g.user.id === carol.id ? { ...g, role: "operator" } : g)),
      { version: 4, beforeFetchGen, targetUserId: carol.id, onRefresh: (p) => { carolRefresh = p; } },
    )).toBe(true);
    expect(carolRefresh).toBeNull();

    // Mate v2 arrives second: missing {3} = 1 <= inflight (1) (masked by in-flight Dana)
    endMate({ reconcile: false });
    let mateRefresh: Promise<HostGrantView[] | null> | null = null;
    expect(applyLocalHostGrantsPatch(
      "h1",
      beforeEvGen,
      beforeSess,
      (prev) => prev.map((g) => (g.user.id === mate.id ? { ...g, role: "operator" } : g)),
      { version: 2, beforeFetchGen, targetUserId: mate.id, onRefresh: (p) => { mateRefresh = p; } },
    )).toBe(true);
    expect(mateRefresh).toBeNull();
    expect(getCount).toBe(1);

    // 3rd mutation (Dana) fails 500 -> endDana exposes v3 gap (missing=1 > inflight=0) and refreshes
    let danaFailRefresh: Promise<HostGrantView[] | null> | null = null;
    endDana({ reconcile: true, onRefresh: (p) => { danaFailRefresh = p; } });
    expect(danaFailRefresh).not.toBeNull();
    expect(await danaFailRefresh!).toEqual(v4AuthoritativeGrants);
    expect(getCount).toBe(2);
    expect(getState().hostGrants.h1?.find((g) => g.user.id === mate.id)?.role).toBe("owner");
    expect(getState().hostGrants.h1?.find((g) => g.user.id === carol.id)?.role).toBe("operator");
    expect(getState().hostGrantVersions?.h1).toBe(4);
  });

  it("applies older local receipt when unexplained gap is strictly before its version while still triggering refresh (#4853030889)", async () => {
    const mate = { id: "u2", username: "mate", display_name: "Mate", role: "user" as const, last_seen_at: null };
    const carol = { id: "u3", username: "carol", display_name: "Carol", role: "user" as const, last_seen_at: null };
    const dana = { id: "u4", username: "dana", display_name: "Dana", role: "user" as const, last_seen_at: null };
    const v1Grants = [
      { host_id: "h1", user: me, role: "owner" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "viewer" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "viewer" as const, created_at: "2026-01-01" },
      { host_id: "h1", user: dana, role: "viewer" as const, created_at: "2026-01-01" },
    ];
    let getCount = 0;
    vi.stubGlobal("fetch", vi.fn((input: RequestInfo | URL) => {
      const url = String(input);
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t1" }));
      if (url.includes("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        }));
      }
      if (url.endsWith("/v1/acp/hosts/h1/grants")) {
        getCount++;
        if (getCount === 1) {
          return Promise.resolve(new Response(JSON.stringify(v1Grants), {
            status: 200,
            headers: { "content-type": "application/json", "x-grant-version": "1" },
          }));
        }
        // Fallback GET /grants returns 500
        return Promise.resolve(new Response(JSON.stringify({ code: "internal", message: "boom" }), {
          status: 500,
          headers: { "content-type": "application/json" },
        }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    expect(await refreshHostGrants("h1")).toEqual(v1Grants);
    expect(getCount).toBe(1);

    // WS disconnects; external edit to Dana is v2, local Mate is v3 (operator), local Carol is v4 (operator)
    sock.close();
    const beforeEvGen = getHostGrantEventGen("h1");
    const beforeFetchGen = getHostGrantFetchGen("h1");
    const beforeSess = session();
    const endMate = beginHostGrantMutation("h1");
    const endCarol = beginHostGrantMutation("h1");

    // Carol v4 arrives first -> applied, and triggers refresh (missing {2, 3} = 2 > inflight 1)
    endCarol({ reconcile: false });
    let carolRefresh: Promise<HostGrantView[] | null> | null = null;
    expect(applyLocalHostGrantsPatch(
      "h1",
      beforeEvGen,
      beforeSess,
      (prev) => prev.map((g) => (g.user.id === carol.id ? { ...g, role: "operator" } : g)),
      { version: 4, beforeFetchGen, targetUserId: carol.id, onRefresh: (p) => { carolRefresh = p; } },
    )).toBe(true);
    expect(carolRefresh).not.toBeNull();
    await expect(carolRefresh!).rejects.toThrow();

    // Mate v3 arrives second -> only v2 (< 3) is missing; (3, 4] is fully covered locally by Carol v4
    // Must STILL apply Mate v3 (operator) AND trigger refresh to reconcile earlier v2 gap (Dana)
    endMate({ reconcile: false });
    let mateRefresh: Promise<HostGrantView[] | null> | null = null;
    expect(applyLocalHostGrantsPatch(
      "h1",
      beforeEvGen,
      beforeSess,
      (prev) => prev.map((g) => (g.user.id === mate.id ? { ...g, role: "operator" } : g)),
      { version: 3, beforeFetchGen, targetUserId: mate.id, onRefresh: (p) => { mateRefresh = p; } },
    )).toBe(true);
    expect(mateRefresh).not.toBeNull();
    await expect(mateRefresh!).rejects.toThrow();

    expect(getCount).toBe(3);
    expect(getState().hostGrants.h1?.find((g) => g.user.id === mate.id)?.role).toBe("operator");
    expect(getState().hostGrants.h1?.find((g) => g.user.id === carol.id)?.role).toBe("operator");
  });

  it("does not treat role-less merged host record as confirming access in delayed v4 host_deleted (#4853081648)", async () => {
    setState({ acpHosts: [], supervisors: [], hostGrants: {}, hostGrantVersions: {} });
    const mate = { id: "u2", username: "mate", display_name: "Mate", role: "user" as const, last_seen_at: null };
    const hostV3 = {
      id: "h1",
      name: "Host 1",
      os: "linux",
      ip: "127.0.0.1",
      roots: ["/repo"],
      online: true,
      latency_ms: 5,
      last_seen: "2026-01-01T00:00:00Z",
      my_role: "owner" as const,
      owner_count: 2,
      is_team: true,
      grant_version: 3,
    };
    const grantsV5WithoutMe: HostGrantView[] = [
      { host_id: "h1", user: mate, role: "owner", created_at: "2026-01-01T00:00:00Z" },
    ];

    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        }));
      }
      if (url.includes("/v1/acp/bootstrap")) {
        return Promise.resolve(Response.json({
          hosts: [hostV3],
          agents: [],
          workspaces: [],
          sessions: [],
        }));
      }
      if (url.endsWith("/v1/acp/hosts/h1/grants")) {
        return Promise.resolve(new Response(JSON.stringify(grantsV5WithoutMe), {
          status: 200,
          headers: { "content-type": "application/json", "x-grant-version": "5" },
        }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    const boot = await refreshAcpBootstrap();
    expect(boot.applied).toBe(true);
    expect(getState().acpHosts.map((h) => `${h.id}:v${h.grant_version}:${h.my_role}`)).toEqual(["h1:v3:owner"]);

    // 1. In-flight GET /grants resolves at v5 omitting current user
    expect(await refreshHostGrants("h1")).toEqual(grantsV5WithoutMe);
    expect(getState().hostGrantVersions?.h1).toBe(5);

    // 2. Queued v3 host_upserted (rename with stale my_role: "owner") arrives before v4 host_deleted
    sock.frame({
      type: "acp_event",
      event: "host_upserted",
      data: {
        host: {
          ...hostV3,
          name: "Host 1 Renamed",
        },
      },
    });
    const merged = getState().acpHosts.find((h) => h.id === "h1");
    expect(merged?.name).toBe("Host 1 Renamed");
    expect(merged?.my_role).toBeUndefined();

    // 3. Delayed v4 host_deleted arrives -> role-less merged host record must NOT confirm v5 access; host must be removed
    sock.frame({
      type: "acp_event",
      event: "host_deleted",
      data: { host_id: "h1", grant_version: 4 },
    });
    expect(getState().acpHosts).toEqual([]);
  });

  it("rechecks unexplained grant version gaps when the last in-flight mutation receipt is already covered by a full list (#7540086597)", async () => {
    const mate = { id: "u2", username: "mate", display_name: "Mate", role: "user" as const, last_seen_at: null };
    const carol = { id: "u3", username: "carol", display_name: "Carol", role: "user" as const, last_seen_at: null };
    const v1Grants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01T00:00:00Z" },
      { host_id: "h1", user: mate, role: "viewer", created_at: "2026-01-01T00:01:00Z" },
      { host_id: "h1", user: carol, role: "viewer", created_at: "2026-01-01T00:02:00Z" },
    ];
    const v2Grants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01T00:00:00Z" },
      { host_id: "h1", user: mate, role: "operator", created_at: "2026-01-01T00:01:00Z" },
      { host_id: "h1", user: carol, role: "viewer", created_at: "2026-01-01T00:02:00Z" },
    ];
    const v4AuthoritativeGrants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01T00:00:00Z" },
      { host_id: "h1", user: mate, role: "owner", created_at: "2026-01-01T00:01:00Z" },
      { host_id: "h1", user: carol, role: "operator", created_at: "2026-01-01T00:02:00Z" },
    ];

    let getCount = 0;
    let getMode: "v1" | "v4" = "v1";
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        }));
      }
      if (url.endsWith("/v1/acp/hosts/h1/grants")) {
        getCount++;
        const body = getMode === "v4" ? v4AuthoritativeGrants : v1Grants;
        const ver = getMode === "v4" ? "4" : "1";
        return Promise.resolve(new Response(JSON.stringify(body), {
          status: 200,
          headers: { "content-type": "application/json", "x-grant-version": ver },
        }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    expect(await refreshHostGrants("h1")).toEqual(v1Grants);
    expect(getCount).toBe(1);

    const beforeEvGen = getHostGrantEventGen("h1");
    const beforeFetchGen = getHostGrantFetchGen("h1");
    const beforeSess = session();

    // Start two concurrent local mutations (Mate -> v2, Carol -> v4; another admin commits Mate->owner at v3)
    const endMate = beginHostGrantMutation("h1");
    const endCarol = beginHostGrantMutation("h1");

    // Full v2 list arrives over WS before either HTTP receipt returns (covers Mate's v2 write), then WS drops
    sock.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: { host_id: "h1", version: 2, grants: v2Grants },
    });
    sock.close();
    getMode = "v4";

    // Carol's v4 receipt arrives first: v3 gap (missing=1) is temporarily explained by in-flight Mate (inflight=1)
    endCarol({ reconcile: false });
    let carolRefresh: Promise<HostGrantView[] | null> | null = null;
    const carolApplied = applyLocalHostGrantsPatch(
      "h1",
      beforeEvGen,
      beforeSess,
      (prev) => prev.map((g) => (g.user.id === carol.id ? { ...g, role: "operator" } : g)),
      {
        version: 4,
        beforeFetchGen,
        targetUserId: carol.id,
        onRefresh: (p) => { carolRefresh = p; },
      },
    );
    expect(carolApplied).toBe(true);
    expect(carolRefresh).toBeNull();
    expect(getCount).toBe(1);

    // Mate's v2 receipt arrives last: covered by currentListVer=2, discarded, yet MUST recheck gap (v3 missing, inflight=0)
    endMate({ reconcile: false });
    let mateRefresh: Promise<HostGrantView[] | null> | null = null;
    const mateApplied = applyLocalHostGrantsPatch(
      "h1",
      beforeEvGen,
      beforeSess,
      (prev) => prev.map((g) => (g.user.id === mate.id ? { ...g, role: "operator" } : g)),
      {
        version: 2,
        beforeFetchGen,
        targetUserId: mate.id,
        onRefresh: (p) => { mateRefresh = p; },
      },
    );
    expect(mateApplied).toBe(false);
    expect(mateRefresh).not.toBeNull();

    const refreshed = await mateRefresh!;
    expect(getCount).toBe(2);
    expect(refreshed).toEqual(v4AuthoritativeGrants);
    expect(getState().hostGrants.h1?.find((g) => g.user.id === mate.id)?.role).toBe("owner");
    expect(getState().hostGrants.h1?.find((g) => g.user.id === carol.id)?.role).toBe("operator");
  });

  it("clears stale my_role when overlaying a v5 grants list omitting current user onto an in-flight v3 ACP/supervisors snapshot before delayed v4 host_deleted (#4853272622)", async () => {
    setState({ acpHosts: [], supervisors: [], hostGrants: {}, hostGrantVersions: {} });
    const mate = { id: "u2", username: "mate", display_name: "Mate", role: "user" as const, last_seen_at: null };
    const hostV3 = {
      id: "h1",
      name: "Host 1",
      os: "linux",
      ip: "127.0.0.1",
      roots: ["/repo"],
      online: true,
      latency_ms: 5,
      last_seen: "2026-01-01T00:00:00Z",
      my_role: "owner" as const,
      owner_count: 2,
      is_team: true,
      grant_version: 3,
    };
    const supV3 = {
      bot_user_id: "bot-1",
      username: "sup1",
      display_name: "Sup 1",
      host_id: "h1",
      host_name: "Host 1",
      host_online: true,
      my_role: "owner" as const,
      grant_version: 3,
      driver_kind: "claude" as const,
      driver_config: {},
      trigger_policy: "dm_or_mention" as const,
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "",
      profile_version: 1,
      max_parallel_workers: 1,
      max_hop_depth: 1,
      disabled_at: null,
      created_at: "2026-01-01T00:00:00Z",
      updated_at: "2026-01-01T00:00:00Z",
    };
    const grantsV3WithMe: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01T00:00:00Z" },
      { host_id: "h1", user: mate, role: "owner", created_at: "2026-01-01T00:01:00Z" },
    ];
    const grantsV5WithoutMe: HostGrantView[] = [
      { host_id: "h1", user: mate, role: "owner", created_at: "2026-01-01T00:01:00Z" },
    ];

    let resolveAcpBoot!: (r: Response) => void;
    let resolveSups!: (r: Response) => void;

    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [],
        }));
      }
      if (url.includes("/v1/acp/bootstrap")) {
        return new Promise<Response>((resolve) => {
          resolveAcpBoot = resolve;
        });
      }
      if (url.endsWith("/v1/supervisors")) {
        return new Promise<Response>((resolve) => {
          resolveSups = resolve;
        });
      }
      if (url.endsWith("/v1/acp/hosts/h1/grants")) {
        return Promise.resolve(new Response(JSON.stringify(grantsV5WithoutMe), {
          status: 200,
          headers: { "content-type": "application/json", "x-grant-version": "5" },
        }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();

    // 1. Settings page starts in-flight v3 ACP bootstrap (and concurrent v3 supervisors refresh)
    const acpBootP = refreshAcpBootstrap();
    const supsP = refreshSupervisors();
    await Promise.resolve();

    // 2. Client receives v3 host_grants_updated (bumps acpHostGrantEventGenById)
    sock.frame({
      type: "acp_event",
      event: "host_grants_updated",
      data: { host_id: "h1", version: 3, grants: grantsV3WithMe },
    });

    // 3. Client receives v5 GET /grants full list omitting state.me.id
    expect(await refreshHostGrants("h1")).toEqual(grantsV5WithoutMe);
    expect(getState().hostGrantVersions?.h1).toBe(5);

    // 4. Older in-flight v3 ACP bootstrap and v3 supervisors resolve
    resolveAcpBoot(Response.json({
      hosts: [hostV3],
      agents: [],
      workspaces: [],
      sessions: [],
    }));
    resolveSups(Response.json([supV3]));
    const bootRes = await acpBootP;
    expect(bootRes.applied).toBe(true);
    expect(await supsP).toBe(true);

    // Neither acpHosts nor supervisors may pair old my_role: "owner" with grant_version: 5
    const overlaidHost = getState().acpHosts.find((h) => h.id === "h1");
    expect(overlaidHost?.grant_version).toBe(5);
    expect(overlaidHost?.my_role).toBeUndefined();
    const overlaidSup = getState().supervisors.find((s) => s.host_id === "h1");
    expect(overlaidSup?.grant_version).toBe(5);
    expect(overlaidSup?.my_role).toBeUndefined();

    // 5. Delayed v4 host_deleted arrives -> must NOT be ignored; host is removed from state.acpHosts
    sock.frame({
      type: "acp_event",
      event: "host_deleted",
      data: { host_id: "h1", grant_version: 4 },
    });
    expect(getState().acpHosts).toEqual([]);
  });

  it("ignores pre-revocation /v1/supervisors response on legacy unversioned servers while allowing post-revocation refresh to confirm recovery", async () => {
    setState({ acpHosts: [], supervisors: [], hostGrants: {}, hostGrantVersions: {}, acpLoaded: false });
    const legacySupH1 = {
      bot_user_id: "bot-h1",
      username: "sup_h1",
      display_name: "Sup H1",
      host_id: "h1",
      host_name: "Host 1",
      host_online: true,
      my_role: "operator" as const,
      driver_kind: "acp_cli" as const,
      driver_config: {},
      trigger_policy: "allowlist" as const,
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "",
      profile_version: 1,
      max_parallel_workers: 2,
      max_hop_depth: 2,
      disabled_at: null,
      created_at: "2026-01-01",
      updated_at: "2026-01-01",
    };
    const legacySupH2 = {
      ...legacySupH1,
      bot_user_id: "bot-h2",
      username: "sup_h2",
      display_name: "Sup H2",
      host_id: "h2",
      host_name: "Host 2",
    };

    const resolvers: Array<(r: Response) => void> = [];
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [legacySupH1, legacySupH2],
        }));
      }
      if (url.endsWith("/v1/supervisors")) {
        return new Promise<Response>((resolve) => {
          resolvers.push(resolve);
        });
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    expect(getState().supervisors.map((s) => s.host_id)).toEqual(["h1", "h2"]);

    // 1. Start /v1/supervisors BEFORE legacy unversioned host_deleted(h1)
    const preRevokeRefresh = refreshSupervisors();
    await Promise.resolve();
    expect(resolvers).toHaveLength(1);

    // 2. Legacy server sends host_deleted without grant_version
    sock.frame({
      type: "acp_event",
      event: "host_deleted",
      data: { host_id: "h1" },
    });
    expect(getState().supervisors.map((s) => s.host_id)).toEqual(["h2"]);

    // 3. Delayed pre-revocation /v1/supervisors resolves with h1 + h2 (no grant_version)
    resolvers[0](Response.json([legacySupH1, legacySupH2]));
    expect(await preRevokeRefresh).toBe(true);
    // h1 MUST NOT be resurrected by a response initiated before host_deleted; h2 remains
    expect(getState().supervisors.map((s) => s.host_id)).toEqual(["h2"]);

    // 4. A fresh /v1/supervisors started AFTER host_deleted confirms h1 was restored
    const postRevokeRefresh = refreshSupervisors();
    await Promise.resolve();
    expect(resolvers).toHaveLength(2);
    resolvers[1](Response.json([legacySupH1, legacySupH2]));
    expect(await postRevokeRefresh).toBe(true);
    expect(getState().supervisors.map((s) => s.host_id)).toEqual(["h1", "h2"]);
  });

  it("does not advance supervisorEventGenById when dropping stale supervisor_upserted so in-flight v6 /v1/supervisors still restores the supervisor", async () => {
    setState({ acpHosts: [], supervisors: [], hostGrants: {}, hostGrantVersions: {}, acpLoaded: false });
    const makeSup = (ver: number) => ({
      bot_user_id: "bot-h1",
      username: "sup_h1",
      display_name: "Sup H1",
      host_id: "h1",
      host_name: "Host 1",
      host_online: true,
      my_role: "operator" as const,
      grant_version: ver,
      driver_kind: "acp_cli" as const,
      driver_config: {},
      trigger_policy: "allowlist" as const,
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "",
      profile_version: 1,
      max_parallel_workers: 2,
      max_hop_depth: 2,
      disabled_at: null,
      created_at: "2026-01-01",
      updated_at: "2026-01-01",
    });

    let supReqCount = 0;
    let resolveFirstSupReq!: (r: Response) => void;
    vi.stubGlobal("fetch", vi.fn((url: string) => {
      if (url.endsWith("/ws/ticket")) return Promise.resolve(Response.json({ ticket: "t" }));
      if (url.endsWith("/v1/bootstrap")) {
        return Promise.resolve(Response.json({
          me,
          conversations: [conversation()],
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: [makeSup(4)],
        }));
      }
      if (url.endsWith("/v1/supervisors")) {
        supReqCount += 1;
        if (supReqCount === 1) {
          return new Promise<Response>((resolve) => {
            resolveFirstSupReq = resolve;
          });
        }
        // Secondary refresh triggered by dropped stale v4 supervisor_upserted fails with 500
        return Promise.resolve(new Response("boom", { status: 500 }));
      }
      return Promise.resolve(new Response("unexpected", { status: 500 }));
    }));

    const sock = await open();
    expect(getState().supervisors.map((s) => s.bot_user_id)).toEqual(["bot-h1"]);

    // 1. Revoked at v5
    sock.frame({
      type: "acp_event",
      event: "host_deleted",
      data: { host_id: "h1", grant_version: 5 },
    });
    expect(getState().supervisors).toEqual([]);

    // 2. Re-granted at v6: start /v1/supervisors #1
    const firstRefresh = refreshSupervisors();
    await Promise.resolve();
    expect(supReqCount).toBe(1);

    // 3. Delayed stale v4 supervisor_upserted arrives while #1 is in flight -> dropped
    //    (and triggers #2 which returns 500), must NOT advance supervisorEventGenById
    sock.frame({
      type: "acp_event",
      event: "supervisor_upserted",
      data: { supervisor: makeSup(4) },
    });
    await Promise.resolve();
    expect(supReqCount).toBe(2);
    expect(getState().supervisors).toEqual([]);

    // 4. First /v1/supervisors resolves with v6 -> must be applied and restore bot-h1
    resolveFirstSupReq(Response.json([makeSup(6)]));
    expect(await firstRefresh).toBe(true);
    expect(getState().supervisors).toHaveLength(1);
    expect(getState().supervisors[0]?.bot_user_id).toBe("bot-h1");
    expect(getState().supervisors[0]?.grant_version).toBe(6);
  });
});

describe("NativeCore lifecycle & batch hold integration (H-21, H-23, M-31)", () => {
  it("re-attaches NativeCore on native:core-reset when credentials are active and unlistens on stopWs (H-21)", async () => {
    const coreResetListeners: Array<() => void> = [];
    const unlistenSpy = vi.fn();
    const attachCalls: Array<Record<string, unknown>> = [];
    let latestChannel: { onmessage: ((e: unknown) => void) | null } | null = null;
    const getLatestChannel = () => latestChannel;

    vi.stubGlobal("__CHAT_NATIVE__", true);
    vi.stubGlobal("document", { hidden: false, hasFocus: () => true, addEventListener: vi.fn(), removeEventListener: vi.fn() });
    vi.doMock("@tauri-apps/api/event", () => ({
      listen: vi.fn(async (event: string, cb: () => void) => {
        if (event === "native:core-reset") coreResetListeners.push(cb);
        return unlistenSpy;
      }),
    }));
    vi.doMock("@tauri-apps/api/core", () => ({
      Channel: class {
        onmessage: ((e: unknown) => void) | null = null;
        constructor(fn?: (e: unknown) => void) {
          this.onmessage = fn ?? null;
          latestChannel = this;
        }
      },
      invoke: vi.fn(async (cmd: string, args: Record<string, unknown>) => {
        if (cmd === "native_save_login") return "native:tok-1";
        if (cmd === "native_attach") attachCalls.push(args);
        return undefined;
      }),
    }));

    try {
      vi.resetModules();
      const apiMod = await import("./api");
      const storeMod = await import("./store");
      const wsMod = await import("./ws");

      apiMod.setServer("http://localhost");
      await apiMod.saveSession({
        user: me,
        access_token: "a",
        refresh_token: "r",
        access_expires_in: 900,
      });
      storeMod.setState({ me, conversations: [], messages: {}, wsReady: false });

      await wsMod.startWs();
      expect(attachCalls).toHaveLength(1);
      expect(coreResetListeners).toHaveLength(1);

      getLatestChannel()?.onmessage?.({ event: "open" });
      expect(storeMod.getState().wsReady).toBe(true);

      // Core reset drops wsReady immediately and triggers re-attach
      coreResetListeners[0]();
      expect(storeMod.getState().wsReady).toBe(false);
      await vi.waitFor(() => expect(attachCalls).toHaveLength(2));

      // stopWs unregisters the native:core-reset listener and suppresses late triggers
      wsMod.stopWs();
      expect(unlistenSpy).toHaveBeenCalledTimes(1);
      coreResetListeners[0]();
      await vi.advanceTimersByTimeAsync(0);
      expect(attachCalls).toHaveLength(2);
    } finally {
      delete (globalThis as Record<string, unknown>).__CHAT_NATIVE__;
      vi.doUnmock("@tauri-apps/api/event");
      vi.doUnmock("@tauri-apps/api/core");
      vi.resetModules();
    }
  });

  it("awaits native_hold_batch(hold=true) before calling cancelBatch and unholds on error (H-23)", async () => {
    const order: string[] = [];
    let releaseHoldTrue!: () => void;
    let cancelReject = false;

    vi.stubGlobal("__CHAT_NATIVE__", true);
    vi.stubGlobal("document", { hidden: false, hasFocus: () => true, addEventListener: vi.fn(), removeEventListener: vi.fn() });
    vi.doMock("@tauri-apps/api/event", () => ({
      listen: vi.fn(async () => () => {}),
    }));
    vi.doMock("@tauri-apps/api/core", () => ({
      Channel: class {
        onmessage: ((e: unknown) => void) | null = null;
        constructor(fn?: (e: unknown) => void) {
          this.onmessage = fn ?? null;
        }
      },
      invoke: vi.fn(async (cmd: string, args: Record<string, unknown>) => {
        if (cmd === "native_save_login") return "native:tok-2";
        if (cmd === "native_hold_batch") {
          order.push(`ipc:hold:${String(args.hold)}`);
          if (args.hold === true) {
            await new Promise<void>((r) => { releaseHoldTrue = r; });
          }
        }
        if (cmd === "native_request" && String(args.path).includes("/personal-agent/batches/batch-h23/cancel")) {
          order.push("http:cancelBatch");
          if (cancelReject) {
            return { status: 500, body: JSON.stringify({ error: "boom" }) };
          }
          return {
            status: 200,
            body: JSON.stringify({ batch_id: "batch-h23", status: "cancelled", received_count: 1, item_count: 2 }),
          };
        }
        if (cmd === "native_request" && String(args.path).includes("/bootstrap")) {
          return {
            status: 200,
            body: JSON.stringify({
              me,
              conversations: [],
              friends: [],
              requests: { incoming: [], outgoing: [] },
              supervisors: [],
            }),
          };
        }
        return undefined;
      }),
    }));

    try {
      vi.resetModules();
      const apiMod = await import("./api");
      const storeMod = await import("./store");
      const wsMod = await import("./ws");
      const paChatMod = await import("./ui/chat/personalAgentChat");

      apiMod.setServer("http://localhost");
      await apiMod.saveSession({
        user: me,
        access_token: "a",
        refresh_token: "r",
        access_expires_in: 900,
      });
      storeMod.setState({ me, conversations: [], messages: {}, wsReady: true });
      await wsMod.startWs();

      // 1. Success path: cancelBatch must NOT fire until native_hold_batch(hold=true) settles
      const cancelP = paChatMod.cancelPersonalAgentBatch("dm-pa", "batch-h23");
      await vi.waitFor(() => expect(order).toEqual(["ipc:hold:true"]));
      releaseHoldTrue();
      const outcome = await cancelP;
      expect(outcome).toEqual({ status: "cancelled" });
      await vi.waitFor(() => expect(order).toEqual(["ipc:hold:true", "http:cancelBatch", "ipc:hold:false"]));

      // 2. Network/500 error path: finally unholds via native_hold_batch(hold=false)
      order.length = 0;
      cancelReject = true;
      const errP = paChatMod.cancelPersonalAgentBatch("dm-pa", "batch-h23");
      await vi.waitFor(() => expect(order).toEqual(["ipc:hold:true"]));
      releaseHoldTrue();
      const errOutcome = await errP;
      expect(errOutcome.status).toBe("error");
      await vi.waitFor(() => expect(order).toEqual(["ipc:hold:true", "http:cancelBatch", "ipc:hold:false"]));
      wsMod.stopWs();
    } finally {
      delete (globalThis as Record<string, unknown>).__CHAT_NATIVE__;
      vi.doUnmock("@tauri-apps/api/event");
      vi.doUnmock("@tauri-apps/api/core");
      vi.resetModules();
    }
  });

  it("logs out cleanly on native_attach force_logout without infinite reconnect (M-31)", async () => {
    const attachCalls: unknown[] = [];
    const logoutSpy = vi.fn();
    const sessStorage = new Map<string, string>();

    vi.stubGlobal("__CHAT_NATIVE__", true);
    vi.stubGlobal("document", { hidden: false, hasFocus: () => true, addEventListener: vi.fn(), removeEventListener: vi.fn() });
    vi.stubGlobal("sessionStorage", {
      getItem: (k: string) => sessStorage.get(k) ?? null,
      setItem: (k: string, v: string) => sessStorage.set(k, v),
      removeItem: (k: string) => sessStorage.delete(k),
    });
    vi.doMock("@tauri-apps/api/event", () => ({
      listen: vi.fn(async () => () => {}),
    }));
    vi.doMock("@tauri-apps/api/core", () => ({
      Channel: class {
        onmessage: ((e: unknown) => void) | null = null;
        constructor(fn?: (e: unknown) => void) {
          this.onmessage = fn ?? null;
        }
        send(e: unknown) {
          this.onmessage?.(e);
        }
      },
      invoke: vi.fn(async (cmd: string, args: Record<string, unknown>) => {
        if (cmd === "native_save_login") return "native:tok-3";
        if (cmd === "native_attach") {
          attachCalls.push(args);
          const ch = args.events as { send: (e: unknown) => void };
          ch.send({ event: "frame", frame: { type: "force_logout", reason: "session_revoked" } });
        }
        return undefined;
      }),
    }));

    try {
      vi.resetModules();
      const apiMod = await import("./api");
      const storeMod = await import("./store");
      const wsMod = await import("./ws");

      window.addEventListener("chat:logout", logoutSpy);
      apiMod.setServer("http://localhost");
      await apiMod.saveSession({
        user: me,
        access_token: "a",
        refresh_token: "r",
        access_expires_in: 900,
      });
      storeMod.setState({ me, conversations: [], messages: {}, wsReady: false });

      await wsMod.startWs();
      expect(attachCalls).toHaveLength(1);
      expect(logoutSpy).toHaveBeenCalledTimes(1);
      expect(apiMod.activeCredentials()).toBeNull();

      await vi.advanceTimersByTimeAsync(30_000);
      expect(attachCalls).toHaveLength(1);
    } finally {
      delete (globalThis as Record<string, unknown>).__CHAT_NATIVE__;
      vi.doUnmock("@tauri-apps/api/event");
      vi.doUnmock("@tauri-apps/api/core");
      vi.resetModules();
    }
  });
});
