import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { clearSession, saveSession } from "./api";
import { getState, isReadonlyDm, setState } from "./store";
import type { ConversationView, MessageView } from "./types";
import {
  discardSend,
  getPendingLocalFile,
  getPendingLocalPreviewUrl,
  isLocalAttachmentId,
  kickReasonText,
  leaveGroup,
  openConversationFromNotification,
  refreshCatalogs,
  retrySend,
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

  it("reconnects and auto-resends an ack timeout with the same id, converging duplicate acks", async () => {
    const sock = await open();
    sendChat("c", "lost-ack");
    const [frame] = sock.sent.filter((f) => f.type === "send_message");
    const cid = frame.client_msg_id as string;
    // 心跳正常但 ack 丢失，仍需重连重放。
    await vi.advanceTimersByTimeAsync(12_000);
    expect(getState().wsReady).toBe(false);
    expect(getState().messages.c[0].send_error).toBeUndefined();
    await vi.advanceTimersByTimeAsync(1_000);
    const second = Socket.all[Socket.all.length - 1];
    second.onopen?.();
    await vi.advanceTimersByTimeAsync(0);
    expect(second.sent.filter((f) => f.type === "send_message").map((f) => f.client_msg_id)).toEqual([cid]);
    const ack = { type: "message_ack", client_msg_id: cid, message: { ...message(1), sender_id: "me", sender_name: "Me" } };
    second.frame(ack);
    second.frame(ack);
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
    const second = Socket.all[Socket.all.length - 1];
    expect(second).not.toBe(sock);
    second.onopen?.();
    await vi.advanceTimersByTimeAsync(0);
    expect(second.sent.filter((f) => f.type === "send_message").map((f) => f.client_msg_id))
      .toEqual([sent.client_msg_id]);
    second.frame({
      type: "message_ack",
      client_msg_id: sent.client_msg_id,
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
    });
    expect(uploadSpy).toHaveBeenCalledTimes(1);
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

  it("tracks upload progress per HTTP request after 401 token refresh retry while keeping total budget", async () => {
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
