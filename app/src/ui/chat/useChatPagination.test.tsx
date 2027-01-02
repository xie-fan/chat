// @vitest-environment happy-dom
(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
import React, { StrictMode, act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { clearSession, saveSession } from "../../api";
import { resetSessionState, setState, getState } from "../../store";
import type { MessageView, UserPublic } from "../../types";

const mockApi = vi.hoisted(() => ({
  convsMessages: vi.fn(),
  msgsRefresh: vi.fn(),
}));

vi.mock("../../api", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../api")>();
  return {
    ...actual,
    convs: { ...actual.convs, messages: mockApi.convsMessages },
    msgs: { ...actual.msgs, refresh: mockApi.msgsRefresh },
  };
});

import { useChatPagination } from "./useChatPagination";

function makeUser(id: string, username = id): UserPublic {
  return {
    id,
    username,
    display_name: username,
    role: "user",
    last_seen_at: null,
  };
}

function makeMsg(
  convId: string,
  seq: number,
  overrides: Partial<MessageView> = {},
): MessageView {
  return {
    id: `${convId}-m-${seq}`,
    conversation_id: convId,
    seq,
    sender_id: "u-1",
    sender_username: "alice",
    sender_name: "Alice",
    content: `msg-${seq}`,
    kind: "text",
    attachment: null,
    mentions: [],
    edit_version: 0,
    created_at: "2026-01-01T00:00:00Z",
    ...overrides,
  };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

type PaginationHandle = ReturnType<typeof useChatPagination>;

function mountHook(initialConvId: string, initialLastSeq = 100, strict = false) {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root: Root = createRoot(container);
  let latest!: PaginationHandle;

  function Harness({ convId, lastSeq }: { convId: string; lastSeq: number }) {
    latest = useChatPagination(convId, lastSeq);
    return null;
  }

  const render = (convId: string, lastSeq = initialLastSeq) => {
    const node = <Harness convId={convId} lastSeq={lastSeq} />;
    act(() => {
      root.render(strict ? <StrictMode>{node}</StrictMode> : node);
    });
  };

  render(initialConvId, initialLastSeq);

  return {
    get current() {
      return latest;
    },
    rerender: render,
    unmount: () => {
      act(() => {
        root.unmount();
      });
      container.remove();
    },
  };
}

async function flushMicrotasks() {
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
}

describe("useChatPagination (M-41)", () => {
  beforeEach(() => {
    localStorage.clear();
    sessionStorage.clear();
    resetSessionState();
    vi.clearAllMocks();
    vi.spyOn(console, "warn").mockImplementation(() => {});
  });

  afterEach(() => {
    clearSession();
    resetSessionState();
    vi.restoreAllMocks();
    document.body.innerHTML = "";
  });

  it("backfills initial 50 messages when wsReady flips from false to true after offline failure", async () => {
    const batch = Array.from({ length: 50 }, (_, i) => makeMsg("conv-offline", 51 + i));
    mockApi.convsMessages
      .mockRejectedValueOnce(new Error("offline"))
      .mockResolvedValueOnce({ messages: batch, has_more: true });

    setState({ me: makeUser("u-1"), wsReady: false });
    const hook = mountHook("conv-offline", 100);
    await flushMicrotasks();

    expect(mockApi.convsMessages).toHaveBeenCalledTimes(1);
    expect(getState().historyLoaded["conv-offline"]).toBeUndefined();
    expect(getState().messages["conv-offline"]).toBeUndefined();

    act(() => {
      setState({ wsReady: true });
    });
    await flushMicrotasks();

    expect(mockApi.convsMessages).toHaveBeenCalledTimes(2);
    expect(mockApi.convsMessages).toHaveBeenLastCalledWith("conv-offline", { limit: 50 });
    expect(getState().historyLoaded["conv-offline"]).toBe(true);
    expect(getState().hasMore["conv-offline"]).toBe(true);
    expect(getState().messages["conv-offline"]).toHaveLength(50);
    expect(getState().messages["conv-offline"]?.[0]?.seq).toBe(51);

    hook.unmount();
  });

  it("commits initial history when wsReady flips while request is inflight (no per-effect cancelled drop)", async () => {
    const req = deferred<{ messages: MessageView[]; has_more: boolean }>();
    mockApi.convsMessages.mockReturnValueOnce(req.promise);

    setState({ me: makeUser("u-1"), wsReady: false });
    const hook = mountHook("conv-inflight", 5);
    expect(mockApi.convsMessages).toHaveBeenCalledTimes(1);

    // wsReady flips while first fetch is still pending; effect re-runs, skips duplicate via historyInflight
    act(() => {
      setState({ wsReady: true });
    });
    await flushMicrotasks();
    expect(mockApi.convsMessages).toHaveBeenCalledTimes(1);

    // Resolving the first fetch must still commit to the global store
    await act(async () => {
      req.resolve({ messages: [makeMsg("conv-inflight", 1), makeMsg("conv-inflight", 2)], has_more: false });
      await req.promise;
    });

    expect(getState().historyLoaded["conv-inflight"]).toBe(true);
    expect(getState().hasMore["conv-inflight"]).toBe(false);
    expect(getState().messages["conv-inflight"]?.map((m) => m.seq)).toEqual([1, 2]);

    hook.unmount();
  });

  it("commits initial history under React StrictMode double-mount without duplicate requests", async () => {
    const req = deferred<{ messages: MessageView[]; has_more: boolean }>();
    mockApi.convsMessages.mockReturnValueOnce(req.promise);

    setState({ me: makeUser("u-1"), wsReady: true });
    const hook = mountHook("conv-strict", 2, true);
    expect(mockApi.convsMessages).toHaveBeenCalledTimes(1);

    await act(async () => {
      req.resolve({ messages: [makeMsg("conv-strict", 1)], has_more: false });
      await req.promise;
    });

    expect(getState().historyLoaded["conv-strict"]).toBe(true);
    expect(getState().messages["conv-strict"]?.map((m) => m.seq)).toEqual([1]);

    hook.unmount();
  });

  it("re-triggers initial fetch when meId switches on the same convId and wsReady", async () => {
    const userA = makeUser("u-a", "alice");
    const userB = makeUser("u-b", "bob");
    await saveSession({
      access_token: "tok-a",
      refresh_token: "ref-a",
      access_expires_in: 3600,
      user: userA,
    });
    setState({ me: userA, wsReady: true });

    mockApi.convsMessages
      .mockResolvedValueOnce({ messages: [makeMsg("conv-shared", 1, { content: "from-A" })], has_more: false })
      .mockResolvedValueOnce({ messages: [makeMsg("conv-shared", 1, { content: "from-B" })], has_more: false });

    const hook = mountHook("conv-shared", 1);
    await flushMicrotasks();

    expect(mockApi.convsMessages).toHaveBeenCalledTimes(1);
    expect(getState().messages["conv-shared"]?.[0]?.content).toBe("from-A");

    await saveSession({
      access_token: "tok-b",
      refresh_token: "ref-b",
      access_expires_in: 3600,
      user: userB,
    });
    act(() => {
      resetSessionState();
      setState({ me: userB, wsReady: true });
    });
    await flushMicrotasks();

    expect(mockApi.convsMessages).toHaveBeenCalledTimes(2);
    expect(getState().historyLoaded["conv-shared"]).toBe(true);
    expect(getState().messages["conv-shared"]?.[0]?.content).toBe("from-B");

    hook.unmount();
  });

  it("isolates historyInflight and discards stale cross-account initial fetch responses", async () => {
    const userA = makeUser("u-a", "alice");
    const userB = makeUser("u-b", "bob");
    await saveSession({
      access_token: "tok-a",
      refresh_token: "ref-a",
      access_expires_in: 3600,
      user: userA,
    });
    setState({ me: userA, wsReady: true });

    const reqA = deferred<{ messages: MessageView[]; has_more: boolean }>();
    const reqB = deferred<{ messages: MessageView[]; has_more: boolean }>();
    mockApi.convsMessages.mockReturnValueOnce(reqA.promise).mockReturnValueOnce(reqB.promise);

    const hook = mountHook("conv-shared", 10);
    expect(mockApi.convsMessages).toHaveBeenCalledTimes(1);

    // Switch to account B while account A's fetch for "conv-shared" is still inflight
    await saveSession({
      access_token: "tok-b",
      refresh_token: "ref-b",
      access_expires_in: 3600,
      user: userB,
    });
    act(() => {
      resetSessionState();
      setState({ me: userB, wsReady: true });
    });

    // Account B must NOT be blocked by Account A's inflight entry for "conv-shared"
    expect(mockApi.convsMessages).toHaveBeenCalledTimes(2);

    await act(async () => {
      reqB.resolve({
        messages: [makeMsg("conv-shared", 1, { id: "b-1", content: "account-B-only" })],
        has_more: false,
      });
      await reqB.promise;
    });

    expect(getState().messages["conv-shared"]?.map((m) => m.id)).toEqual(["b-1"]);

    // Account A's slow response resolves late: must be discarded, never polluting Account B
    await act(async () => {
      reqA.resolve({
        messages: [makeMsg("conv-shared", 2, { id: "a-secret", content: "account-A-secret" })],
        has_more: false,
      });
      await reqA.promise;
    });

    expect(getState().messages["conv-shared"]?.map((m) => m.id)).toEqual(["b-1"]);
    expect(getState().historyLoaded["conv-shared"]).toBe(true);

    hook.unmount();
  });

  it("loadMore commits via convIdRef even when activeConv is null, and discards stale conv/session responses", async () => {
    const userA = makeUser("u-a", "alice");
    await saveSession({
      access_token: "tok-a",
      refresh_token: "ref-a",
      access_expires_in: 3600,
      user: userA,
    });
    setState({
      me: userA,
      wsReady: true,
      activeConv: null,
      historyLoaded: { "conv-1": true, "conv-2": true },
      messages: {
        "conv-1": [makeMsg("conv-1", 10)],
        "conv-2": [makeMsg("conv-2", 20)],
      },
      hasMore: { "conv-1": true, "conv-2": true },
    });

    mockApi.convsMessages.mockResolvedValueOnce({
      messages: [makeMsg("conv-1", 8), makeMsg("conv-1", 9)],
      has_more: true,
    });

    const hook = mountHook("conv-1", 10);
    let count = 0;
    await act(async () => {
      count = await hook.current.loadMore();
    });

    expect(count).toBe(2);
    expect(getState().messages["conv-1"]?.map((m) => m.seq)).toEqual([8, 9, 10]);

    // Switch convId while loadMore("conv-1") is inflight
    const slowConv1 = deferred<{ messages: MessageView[]; has_more: boolean }>();
    const fastConv2 = deferred<{ messages: MessageView[]; has_more: boolean }>();
    mockApi.convsMessages.mockReturnValueOnce(slowConv1.promise).mockReturnValueOnce(fastConv2.promise);

    let p1!: Promise<number>;
    act(() => {
      p1 = hook.current.loadMore();
    });
    expect(hook.current.loadingMore).toBe(true);

    hook.rerender("conv-2", 20);
    expect(hook.current.loadingMore).toBe(false);

    // New conversation must not be blocked by old conversation's inflight loadMore
    let p2!: Promise<number>;
    act(() => {
      p2 = hook.current.loadMore();
    });
    expect(hook.current.loadingMore).toBe(true);

    await act(async () => {
      fastConv2.resolve({ messages: [makeMsg("conv-2", 19)], has_more: false });
      expect(await p2).toBe(1);
    });
    expect(hook.current.loadingMore).toBe(false);
    expect(getState().messages["conv-2"]?.map((m) => m.seq)).toEqual([19, 20]);

    // Late conv-1 response must be discarded without overwriting conv-1 or toggling conv-2 loadingMore
    await act(async () => {
      slowConv1.resolve({ messages: [makeMsg("conv-1", 1)], has_more: false });
      expect(await p1).toBe(0);
    });
    expect(getState().messages["conv-1"]?.map((m) => m.seq)).toEqual([8, 9, 10]);

    // Session change while loadMore("conv-2") is inflight also discards response
    const staleSessReq = deferred<{ messages: MessageView[]; has_more: boolean }>();
    mockApi.convsMessages.mockReturnValueOnce(staleSessReq.promise);
    let p3!: Promise<number>;
    act(() => {
      p3 = hook.current.loadMore();
    });
    clearSession();
    await act(async () => {
      staleSessReq.resolve({ messages: [makeMsg("conv-2", 18)], has_more: false });
      expect(await p3).toBe(0);
    });
    expect(getState().messages["conv-2"]?.map((m) => m.seq)).toEqual([19, 20]);

    hook.unmount();
  });
});
