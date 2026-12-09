import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { SyncCoordinator, contiguousSeq } from "./syncCoordinator";
import type { MessageView } from "./types";

const msg = (conv: string, seq: number, id = `m${seq}`): MessageView => ({
  id,
  conversation_id: conv,
  seq,
  sender_id: "u1",
  sender_username: "u1",
  sender_name: "U1",
  content: `msg-${seq}`,
  kind: "text",
  attachment: null,
  mentions: [],
  created_at: "2026-01-01T00:00:00Z",
});

describe("SyncCoordinator", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
  });

  it("contiguousSeq ignores client:* optimistic messages and stops at gaps", () => {
    expect(contiguousSeq([])).toBe(0);
    expect(contiguousSeq([msg("c", 0, "client:1"), msg("c", 999, "client:2")])).toBe(0);
    expect(contiguousSeq([msg("c", 3), msg("c", 4), msg("c", 6), msg("c", 0, "client:1")])).toBe(4);
  });

  it("skips last_seq: 0 syncs on optimistic-only caches in syncOnOpen", () => {
    const sent: unknown[] = [];
    const coord = new SyncCoordinator({
      isOpen: () => true,
      send: (f) => sent.push(f),
      fetchMessages: vi.fn(),
      onMessages: vi.fn(),
    });

    const synced = coord.syncOnOpen(["opt-only", "confirmed"], (id) =>
      id === "opt-only" ? [msg("opt-only", 0, "client:a")] : [msg("confirmed", 5)],
    );

    expect(synced).toEqual(["confirmed"]);
    expect(sent).toHaveLength(1);
    expect(sent[0]).toMatchObject({
      type: "sync",
      conversation_id: "confirmed",
      last_seq: 5,
    });
    expect(coord.getState("opt-only")).toBeUndefined();
    expect(coord.getState("confirmed")?.phase).toBe("inflight");
  });

  it("recovers only the affected conversation via bounded HTTP fallback on correlated error", async () => {
    const sent: { conversation_id: string; last_seq: number; request_id: string }[] = [];
    const applied: Record<string, number[]> = {};
    let seqId = 0;

    const fetchMessages = vi.fn(async (convId: string, opts: { after_seq: number; limit: number }) => {
      expect(convId).toBe("c1");
      if (opts.after_seq === 1) {
        return { messages: [msg("c1", 2), msg("c1", 3)], has_more: true };
      }
      if (opts.after_seq === 3) {
        return { messages: [msg("c1", 4)], has_more: true };
      }
      return { messages: [msg("c1", 5)], has_more: true };
    });

    const coord = new SyncCoordinator({
      isOpen: () => true,
      send: (f) => sent.push(f),
      fetchMessages,
      onMessages: (convId, ms) => {
        applied[convId] = [...(applied[convId] ?? []), ...ms.map((m) => m.seq)];
      },
      newRequestId: () => `req-${++seqId}`,
      httpMaxPages: 2,
      httpPageLimit: 2,
    });

    coord.requestSync("c1", 1);
    coord.requestSync("c2", 10);
    expect(coord.getState("c1")?.phase).toBe("inflight");
    expect(coord.getState("c2")?.phase).toBe("inflight");

    const handled = coord.handleError({
      code: "internal",
      message: "db error",
      request_id: "req-1",
      conversation_id: "c1",
    });
    expect(handled).toBe(true);
    // c2 remains unaffected
    expect(coord.getState("c2")?.phase).toBe("inflight");

    await vi.waitFor(() => expect(coord.getState("c1")?.phase).toBe("idle"));
    // Bounded to httpMaxPages=2 even though has_more stayed true
    expect(fetchMessages).toHaveBeenCalledTimes(2);
    expect(applied.c1).toEqual([2, 3, 4]);
    expect(coord.getWatermark("c1")).toBe(4);

    // c2 completes normally over WS
    coord.handleSyncMessages({
      conversation_id: "c2",
      request_id: "req-2",
      messages: [msg("c2", 11)],
      has_more: false,
    });
    expect(coord.getState("c2")?.phase).toBe("idle");
    expect(coord.getWatermark("c2")).toBe(11);
  });

  it("falls back to HTTP when inflight sync deadline expires and backs off on HTTP failure", async () => {
    let calls = 0;
    const fetchMessages = vi.fn(async () => {
      calls++;
      if (calls === 1) throw new Error("network down");
      return { messages: [msg("c1", 6)], has_more: false };
    });
    const sent: unknown[] = [];
    const coord = new SyncCoordinator({
      isOpen: () => false, // keep WS closed during backoff retry so HTTP fallback retries
      send: (f) => sent.push(f),
      fetchMessages,
      onMessages: vi.fn(),
      syncTimeoutMs: 5_000,
      baseBackoffMs: 1_000,
    });

    // Open only for the initial requestSync
    let wsOpen = true;
    const coord2 = new SyncCoordinator({
      isOpen: () => wsOpen,
      send: (f) => sent.push(f),
      fetchMessages,
      onMessages: vi.fn(),
      syncTimeoutMs: 5_000,
      baseBackoffMs: 1_000,
    });

    coord2.requestSync("c1", 5);
    expect(coord2.getState("c1")?.phase).toBe("inflight");

    wsOpen = false;
    await vi.advanceTimersByTimeAsync(5_000);
    await vi.waitFor(() => expect(coord2.getState("c1")?.phase).toBe("backoff"));
    expect(fetchMessages).toHaveBeenCalledTimes(1);

    await vi.advanceTimersByTimeAsync(1_000);
    await vi.waitFor(() => expect(coord2.getState("c1")?.phase).toBe("idle"));
    expect(fetchMessages).toHaveBeenCalledTimes(2);
    expect(coord2.getWatermark("c1")).toBe(6);

    coord.reset();
    coord2.reset();
  });
});
