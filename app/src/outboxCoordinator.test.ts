import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { OutboxCoordinator } from "./outboxCoordinator";
import type { MessageView } from "./types";

const optimistic = (clientMsgId: string, content: string, seq = 0): MessageView => ({
  id: `client:${clientMsgId}`,
  conversation_id: "c",
  seq,
  sender_id: "me",
  sender_username: "me",
  sender_name: "Me",
  content,
  kind: "text",
  attachment: null,
  mentions: [],
  created_at: "2026-01-01T00:00:00Z",
});

describe("OutboxCoordinator", () => {
  let storage: Map<string, string>;

  beforeEach(() => {
    vi.useFakeTimers();
    storage = new Map<string, string>();
    vi.stubGlobal("localStorage", {
      getItem: (k: string) => storage.get(k) ?? null,
      setItem: (k: string, v: string) => storage.set(k, v),
      removeItem: (k: string) => storage.delete(k),
    });
  });

  afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("backs off exponentially on transient internal errors, persists attemptCount, and caps at failed", async () => {
    const sock = {} as WebSocket;
    const sent: Record<string, unknown>[] = [];
    const errors: Array<{ id: string; error: string | undefined }> = [];
    let reqSeq = 0;

    const coord = new OutboxCoordinator({
      isOpen: () => true,
      currentSocket: () => sock,
      sendFrame: (f) => sent.push(f),
      newRequestId: () => `req-${++reqSeq}`,
      onRestoreMessages: vi.fn(),
      onItemError: (item, error) => errors.push({ id: item.clientMsgId, error }),
      onReuseFailed: vi.fn(),
      maxRetryAttempts: 3,
      baseBackoffMs: 1_000,
      maxBackoffMs: 16_000,
    });

    coord.restore("outbox:k", "order:k");
    coord.enqueue({
      convId: "c",
      clientMsgId: "cm-1",
      content: "hello",
      optimistic: optimistic("cm-1", "hello"),
    });
    coord.flush();

    expect(sent).toHaveLength(1);
    expect(sent[0]).toMatchObject({ client_msg_id: "cm-1", request_id: "req-1" });
    expect(coord.find("cm-1")?.status).toBe("sending");
    expect(coord.find("cm-1")?.attemptCount).toBe(1);

    // Attempt 1 fails with internal -> backoff 1s
    coord.handleError({ code: "internal", message: "db error", client_msg_id: "cm-1", request_id: "req-1" });
    expect(coord.find("cm-1")?.status).toBe("backoff");
    expect(JSON.parse(storage.get("outbox:k")!)[0].attemptCount).toBe(1);

    await vi.advanceTimersByTimeAsync(999);
    expect(sent).toHaveLength(1);
    await vi.advanceTimersByTimeAsync(1);
    expect(sent).toHaveLength(2);
    expect(sent[1]).toMatchObject({ client_msg_id: "cm-1", request_id: "req-2" });
    expect(coord.find("cm-1")?.attemptCount).toBe(2);

    // Attempt 2 fails with internal -> backoff 2s
    coord.handleError({ code: "internal", message: "db error", client_msg_id: "cm-1", request_id: "req-2" });
    expect(coord.find("cm-1")?.status).toBe("backoff");
    await vi.advanceTimersByTimeAsync(1_999);
    expect(sent).toHaveLength(2);
    await vi.advanceTimersByTimeAsync(1);
    expect(sent).toHaveLength(3);
    expect(coord.find("cm-1")?.attemptCount).toBe(3);

    // Attempt 3 fails with internal -> hits cap -> failed
    coord.handleError({ code: "internal", message: "db error", client_msg_id: "cm-1", request_id: "req-3" });
    expect(coord.find("cm-1")?.status).toBe("failed");
    expect(coord.find("cm-1")?.error).toBe("db error");
    expect(errors).toEqual([{ id: "cm-1", error: "db error" }]);

    // No further automatic retries
    await vi.advanceTimersByTimeAsync(60_000);
    expect(sent).toHaveLength(3);

    // Manual retry resets attemptCount and resends with same client_msg_id
    coord.retrySend("cm-1");
    expect(sent).toHaveLength(4);
    expect(sent[3]).toMatchObject({ client_msg_id: "cm-1", request_id: "req-4" });
    expect(coord.find("cm-1")?.attemptCount).toBe(1);
    expect(coord.find("cm-1")?.status).toBe("sending");

    coord.stop();
  });

  it("persists batch metadata across restore/replay, fails conflict permanently, and scopes hold/retry/discard to target batch", () => {
    const sock = {} as WebSocket;
    const sent: Record<string, unknown>[] = [];
    let reqSeq = 0;

    const makeCoord = () =>
      new OutboxCoordinator({
        isOpen: () => true,
        currentSocket: () => sock,
        sendFrame: (f) => sent.push(f),
        newRequestId: () => `req-${++reqSeq}`,
        onRestoreMessages: vi.fn(),
        onItemError: vi.fn(),
        onReuseFailed: vi.fn(),
      });

    const coord = makeCoord();
    coord.restore("outbox:b", "order:b");
    const att = {
      id: "att-1",
      file_name: "a.png",
      mime: "image/png",
      size: 12,
      width: 10,
      height: 10,
      has_thumb: true,
      duration_ms: null,
    };
    const batchA0 = { id: "batch-a", index: 0, count: 2 };
    const batchA1 = { id: "batch-a", index: 1, count: 2 };
    const batchB0 = { id: "batch-b", index: 0, count: 2 };
    coord.enqueue({
      convId: "dm-pa",
      clientMsgId: "cm-a0",
      content: "",
      attachment: att,
      aiContext: { batch: batchA0 },
      optimistic: { ...optimistic("cm-a0", "[图片]"), ai_context: { batch: batchA0 } },
    });
    coord.enqueue({
      convId: "dm-pa",
      clientMsgId: "cm-a1",
      content: "最后一项要求",
      attachment: { ...att, id: "att-2" },
      replyToId: "msg-prev",
      aiContext: { batch: batchA1 },
      optimistic: { ...optimistic("cm-a1", "最后一项要求"), ai_context: { batch: batchA1 } },
    });
    coord.enqueue({
      convId: "dm-pa",
      clientMsgId: "cm-b0",
      content: "",
      attachment: { ...att, id: "att-3" },
      aiContext: { batch: batchB0 },
      optimistic: { ...optimistic("cm-b0", "[图片]"), ai_context: { batch: batchB0 } },
    });
    coord.flush();
    expect(sent).toHaveLength(3);
    expect(sent[1]).toMatchObject({
      client_msg_id: "cm-a1",
      reply_to_id: "msg-prev",
      ai_context: { batch: batchA1 },
    });

    // 断线重启后恢复：批次元数据、clientMsgId、replyToId 完整保留
    coord.onSocketClosed();
    coord.stop();
    const restored = makeCoord();
    restored.restore("outbox:b", "order:b");
    expect(restored.find("cm-a1")?.aiContext?.batch).toEqual(batchA1);
    expect(restored.find("cm-a1")?.replyToId).toBe("msg-prev");

    // 暂停 batch-a 时只发送 batch-b
    restored.holdBatch("batch-a", true);
    restored.flush();
    expect(sent).toHaveLength(4);
    expect(sent[3]).toMatchObject({ client_msg_id: "cm-b0", ai_context: { batch: batchB0 } });

    // 解除暂停后重放 batch-a，遇到服务端 conflict(batch already cancelled) 立刻 permanent failed
    restored.holdBatch("batch-a", false);
    expect(sent).toHaveLength(6);
    restored.handleError({
      code: "conflict",
      message: "batch already cancelled",
      client_msg_id: "cm-a0",
      request_id: String(sent[4].request_id),
    });
    expect(restored.find("cm-a0")?.status).toBe("failed");
    expect(restored.find("cm-a0")?.error).toBe("本批已取消");

    // retryBatch 只重试 batch-a 的失败项且沿用同一 client_msg_id 与批次元数据
    restored.retryBatch("batch-a");
    expect(sent).toHaveLength(7);
    expect(sent[6]).toMatchObject({ client_msg_id: "cm-a0", ai_context: { batch: batchA0 } });

    // discardBatch 只移除 batch-a，绝不影响 batch-b
    const dropped = restored.discardBatch("batch-a");
    expect(dropped.map((x) => x.clientMsgId)).toEqual(["cm-a0", "cm-a1"]);
    expect(restored.find("cm-b0")).toBeDefined();
    restored.stop();
  });

  it("migrates legacy localStorage outbox entries with monotonic localOrder on restore", () => {
    storage.set(
      "outbox:legacy",
      JSON.stringify([
        {
          convId: "c",
          clientMsgId: "old-1",
          content: "first",
          optimistic: optimistic("old-1", "first", Number.MAX_SAFE_INTEGER - 10),
        },
        {
          convId: "c",
          clientMsgId: "old-2",
          content: "second",
          optimistic: optimistic("old-2", "second", Number.MAX_SAFE_INTEGER - 500),
          error: "没有权限",
        },
      ]),
    );

    const restored: unknown[] = [];
    const coord = new OutboxCoordinator({
      isOpen: () => false,
      currentSocket: () => null,
      sendFrame: vi.fn(),
      onRestoreMessages: (items) => restored.push(...items),
      onItemError: vi.fn(),
      onReuseFailed: vi.fn(),
    });

    coord.restore("outbox:legacy", "order:legacy");
    expect(restored).toHaveLength(2);
    expect(coord.find("old-1")).toMatchObject({ localOrder: 1, attemptCount: 0, status: "queued" });
    expect(coord.find("old-2")).toMatchObject({ localOrder: 2, attemptCount: 0, status: "failed", error: "没有权限" });
    expect(coord.find("old-1")?.optimistic.localOrder).toBe(1);
    expect(coord.find("old-2")?.optimistic.localOrder).toBe(2);

    // Subsequent enqueue continues monotonically after migrated entries
    const next = coord.enqueue({
      convId: "c",
      clientMsgId: "new-3",
      content: "third",
      optimistic: optimistic("new-3", "third"),
    });
    expect(next.localOrder).toBe(3);
    expect(next.optimistic.localOrder).toBe(3);
    expect(next.optimistic.seq).toBe(0);

    coord.stop();
  });

  it("re-confirms an unknown-outcome final attempt idempotently after disconnect or restart instead of failing", async () => {
    let sock: WebSocket | null = {} as WebSocket;
    const sent: Record<string, unknown>[] = [];
    const errors: Array<{ id: string; error: string | undefined }> = [];
    let reqSeq = 0;

    const makeCoord = () =>
      new OutboxCoordinator({
        isOpen: () => sock != null,
        currentSocket: () => sock,
        sendFrame: (f) => sent.push(f),
        newRequestId: () => `req-${++reqSeq}`,
        onRestoreMessages: vi.fn(),
        onItemError: (item, error) => errors.push({ id: item.clientMsgId, error }),
        onReuseFailed: vi.fn(),
        maxRetryAttempts: 5,
        baseBackoffMs: 1_000,
        maxBackoffMs: 16_000,
      });

    const coord = makeCoord();
    coord.restore("outbox:u", "order:u");
    coord.enqueue({
      convId: "c",
      clientMsgId: "cm-final",
      content: "may have committed",
      optimistic: optimistic("cm-final", "may have committed"),
    });
    coord.flush();

    // Attempts 1..4 fail with explicit transient errors
    const delays = [1_000, 2_000, 4_000, 8_000];
    for (let attempt = 1; attempt <= 4; attempt++) {
      expect(coord.find("cm-final")?.attemptCount).toBe(attempt);
      coord.handleError({
        code: "internal",
        message: "db error",
        client_msg_id: "cm-final",
        request_id: `req-${attempt}`,
      });
      await vi.advanceTimersByTimeAsync(delays[attempt - 1]);
    }

    // Attempt 5 is in-flight when socket disconnects without ACK/echo
    expect(sent).toHaveLength(5);
    expect(coord.find("cm-final")?.attemptCount).toBe(5);
    expect(coord.find("cm-final")?.status).toBe("sending");

    sock = null;
    coord.onSocketClosed();
    expect(coord.find("cm-final")?.status).toBe("queued");
    expect(coord.find("cm-final")?.unconfirmed).toBe(true);
    expect(errors).toEqual([]);

    // Even after a full app restart, the unconfirmed 5th attempt is NOT marked failed
    coord.stop();
    const coord2 = makeCoord();
    coord2.restore("outbox:u", "order:u");
    expect(coord2.find("cm-final")?.status).toBe("queued");
    expect(coord2.find("cm-final")?.unconfirmed).toBe(true);

    // Reconnect flushes an idempotent confirmation with the same client_msg_id
    sock = {} as WebSocket;
    coord2.flush();
    expect(sent).toHaveLength(6);
    expect(sent[5]).toMatchObject({ client_msg_id: "cm-final", request_id: "req-6" });
    expect(coord2.find("cm-final")?.status).toBe("sending");
    expect(errors).toEqual([]);

    // Server replies with idempotent message_ack -> cleanly resolved
    const resolved = coord2.resolve("cm-final", "req-6");
    expect(resolved?.clientMsgId).toBe("cm-final");
    expect(coord2.find("cm-final")).toBeUndefined();
    expect(errors).toEqual([]);

    coord2.stop();
  });

  it("persists aiContext across restart and includes ai_context on initial send and retry", () => {
    const sock = {} as WebSocket;
    const sent: Record<string, unknown>[] = [];
    let reqSeq = 0;

    const makeCoord = () =>
      new OutboxCoordinator({
        isOpen: () => true,
        currentSocket: () => sock,
        sendFrame: (f) => sent.push(f),
        newRequestId: () => `req-${++reqSeq}`,
        onRestoreMessages: vi.fn(),
        onItemError: vi.fn(),
        onReuseFailed: vi.fn(),
      });

    const aiContext = {
      project_id: "proj-1",
      identity_id: "ident-1",
      model_override: "claude-opus",
      thinking_level: "high",
    };

    const coord = makeCoord();
    coord.restore("outbox:ai", "order:ai");
    coord.enqueue({
      convId: "c",
      clientMsgId: "cm-ai",
      content: "review this",
      aiContext,
      optimistic: optimistic("cm-ai", "review this"),
    });
    coord.flush();

    expect(sent).toHaveLength(1);
    expect(sent[0]).toMatchObject({
      client_msg_id: "cm-ai",
      ai_context: aiContext,
    });

    // Simulate restart before ACK
    coord.stop();
    const coord2 = makeCoord();
    coord2.restore("outbox:ai", "order:ai");
    expect(coord2.find("cm-ai")?.aiContext).toEqual(aiContext);

    coord2.flush();
    expect(sent).toHaveLength(2);
    expect(sent[1]).toMatchObject({
      client_msg_id: "cm-ai",
      ai_context: aiContext,
    });

    // Simulate permanent failure followed by manual retry
    coord2.handleError({
      code: "bad_request",
      message: "bad",
      client_msg_id: "cm-ai",
      request_id: "req-2",
    });
    coord2.retrySend("cm-ai");
    expect(sent).toHaveLength(3);
    expect(sent[2]).toMatchObject({
      client_msg_id: "cm-ai",
      ai_context: aiContext,
    });

    coord2.stop();
  });

  it("marks attemptCount >= 1 on nativeFailure so failed native batch items are never treated as zero-attempt unsent", () => {
    const errors: Array<{ id: string; error: string | undefined }> = [];
    const coord = new OutboxCoordinator({
      isOpen: () => true,
      currentSocket: () => null,
      sendFrame: vi.fn(),
      onRestoreMessages: vi.fn(),
      onItemError: (item, error) => errors.push({ id: item.clientMsgId, error }),
      onReuseFailed: vi.fn(),
    });
    coord.restore("outbox:nf", "order:nf");
    coord.enqueue({
      convId: "dm-pa",
      clientMsgId: "cm-n1",
      content: "",
      aiContext: { batch: { id: "batch-n", index: 0, count: 2 } },
      optimistic: optimistic("cm-n1", "[图片]"),
    });
    expect(coord.find("cm-n1")?.attemptCount).toBe(0);

    coord.nativeFailure("cm-n1", "发送超时，请重试", false);
    expect(coord.find("cm-n1")?.status).toBe("failed");
    expect(coord.find("cm-n1")?.attemptCount).toBe(1);
    expect(errors).toEqual([{ id: "cm-n1", error: "发送超时，请重试" }]);
    coord.stop();
  });

  it("awaits native_hold_batch on hold, flushes synchronously before native release on unhold, and clears holds on stop (H-23)", async () => {
    let resolveHoldTrue!: () => void;
    let resolveHoldFalse!: () => void;
    const invokeCalls: Array<{ cmd: string; args: Record<string, unknown> }> = [];
    vi.stubGlobal("__CHAT_NATIVE__", true);
    vi.doMock("@tauri-apps/api/core", () => ({
      Channel: class {
        onmessage: ((e: unknown) => void) | null = null;
        constructor(fn?: (e: unknown) => void) {
          this.onmessage = fn ?? null;
        }
      },
      invoke: vi.fn((cmd: string, args: Record<string, unknown>) => {
        invokeCalls.push({ cmd, args });
        if (cmd === "native_hold_batch" && args.hold === true) {
          return new Promise<void>((r) => { resolveHoldTrue = r; });
        }
        if (cmd === "native_hold_batch" && args.hold === false) {
          return new Promise<void>((r) => { resolveHoldFalse = r; });
        }
        return Promise.resolve();
      }),
    }));

    try {
      vi.resetModules();
      const nativeCore = await import("./nativeCore");
      const { OutboxCoordinator: NativeOutboxCoordinator } = await import("./outboxCoordinator");

      // Attach a fake native session
      const attachP = nativeCore.attachNative({ server: "http://test.local", userId: "me" }, "native:1", 1, vi.fn());
      await vi.waitFor(() => expect(invokeCalls.some((c) => c.cmd === "native_attach")).toBe(true));
      await attachP;

      const prepared: string[] = [];
      const coord = new NativeOutboxCoordinator({
        isOpen: () => true,
        currentSocket: () => null,
        sendFrame: vi.fn(),
        onRestoreMessages: vi.fn(),
        onItemError: vi.fn(),
        onReuseFailed: vi.fn(),
        prepareAttachment: (item) => prepared.push(item.clientMsgId),
      });
      coord.restore("outbox:nh", "order:nh");
      coord.enqueue({
        convId: "dm-pa",
        clientMsgId: "cm-h1",
        content: "",
        stagedLocalPath: "/tmp/a.png",
        aiContext: { batch: { id: "batch-h", index: 0, count: 1 } },
        optimistic: optimistic("cm-h1", "[图片]"),
      });

      let holdTrueResolved = false;
      const holdP = coord.holdBatch("batch-h", true).then(() => { holdTrueResolved = true; });
      await vi.waitFor(() =>
        expect(invokeCalls.some((c) => c.cmd === "native_hold_batch" && c.args.hold === true)).toBe(true),
      );
      expect(holdTrueResolved).toBe(false);
      coord.flush();
      expect(prepared).toEqual([]);

      resolveHoldTrue();
      await holdP;
      expect(holdTrueResolved).toBe(true);

      // Releasing hold deletes heldBatches and calls flush() synchronously before native_hold_batch(false) resolves
      let holdFalseResolved = false;
      const releaseP = coord.holdBatch("batch-h", false).then(() => { holdFalseResolved = true; });
      expect(prepared).toEqual(["cm-h1"]);
      expect(holdFalseResolved).toBe(false);
      await vi.waitFor(() =>
        expect(invokeCalls.some((c) => c.cmd === "native_hold_batch" && c.args.hold === false)).toBe(true),
      );
      resolveHoldFalse();
      await releaseP;
      expect(holdFalseResolved).toBe(true);

      // Sleep/wake stop() clears local heldBatches so restored items are not stranded
      const holdAgainP = coord.holdBatch("batch-h", true);
      await vi.waitFor(() =>
        expect(invokeCalls.filter((c) => c.cmd === "native_hold_batch" && c.args.hold === true)).toHaveLength(2),
      );
      resolveHoldTrue();
      await holdAgainP;
      coord.stop();
      coord.restore("outbox:nh", "order:nh");
      coord.enqueue({
        convId: "dm-pa",
        clientMsgId: "cm-h2",
        content: "",
        stagedLocalPath: "/tmp/b.png",
        aiContext: { batch: { id: "batch-h", index: 0, count: 1 } },
        optimistic: optimistic("cm-h2", "[图片]"),
      });
      coord.flush();
      expect(prepared).toEqual(["cm-h1", "cm-h2"]);
      coord.stop();
    } finally {
      delete (globalThis as Record<string, unknown>).__CHAT_NATIVE__;
      vi.doUnmock("@tauri-apps/api/core");
      vi.resetModules();
    }
  });
});
