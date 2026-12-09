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
});
