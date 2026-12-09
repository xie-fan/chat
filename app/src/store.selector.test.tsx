// @vitest-environment happy-dom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import App from "./App";
import { serverScope } from "./api";
import { draftsKey, failReuseSend, readDrafts } from "./drafts";
import {
  commitDraft,
  flushDrafts,
  getDraft,
  getState,
  resetSessionState,
  setDraftReuse,
  setState,
  shallowEqual,
  stageDraftText,
  updateDrafts,
  useAppSelector,
} from "./store";

describe("useAppSelector and decoupled draft staging", () => {
  beforeEach(() => {
    vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
    localStorage.clear();
    setState(resetSessionState());
  });

  afterEach(() => {
    vi.useRealTimers();
    setState(resetSessionState());
    vi.unstubAllGlobals();
  });

  it("caches derived snapshots with shallowEqual and skips unrelated store updates", async () => {
    let renders = 0;
    let observed: { tab: string; wsReady: boolean } | null = null;

    function Probe() {
      renders++;
      observed = useAppSelector(
        (s) => ({ tab: s.tab, wsReady: s.wsReady }),
        shallowEqual,
      );
      return <div>{observed.tab}</div>;
    }

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    try {
      await act(async () => {
        root.render(<Probe />);
      });
      expect(renders).toBe(1);
      expect(observed).toEqual({ tab: "chats", wsReady: false });

      // Unrelated state update should trigger 0 re-renders
      await act(async () => {
        setState({ online: { u2: true }, activeConv: "c1" });
      });
      expect(renders).toBe(1);

      // Selected slice change should trigger exactly 1 re-render
      await act(async () => {
        setState({ wsReady: true });
      });
      expect(renders).toBe(2);
      expect(observed).toEqual({ tab: "chats", wsReady: true });
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("stages active draft text without store broadcasts and flushes on idle, commitDraft, and pagehide", async () => {
    vi.useFakeTimers();
    let draftRenders = 0;

    function DraftWatcher() {
      draftRenders++;
      const drafts = useAppSelector((s) => s.drafts);
      return <div>{Object.keys(drafts).length}</div>;
    }

    setState({
      me: {
        id: "u1",
        username: "alice",
        display_name: "Alice",
        role: "user",
        last_seen_at: null,
      },
      activeConv: "c1",
    });

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    try {
      await act(async () => {
        root.render(<DraftWatcher />);
      });
      expect(draftRenders).toBe(1);

      // Active typing stages draft text without notifying store subscribers
      await act(async () => {
        stageDraftText("c1", "h");
        stageDraftText("c1", "he");
        stageDraftText("c1", "hello");
      });
      expect(draftRenders).toBe(1);
      expect(getDraft("c1")?.text).toBe("hello");
      expect(getState().drafts.c1).toBeUndefined();

      // Debounced idle (300ms) persists to localStorage still without broadcasting store state
      await act(async () => {
        vi.advanceTimersByTime(350);
      });
      expect(draftRenders).toBe(1);
      expect(readDrafts(localStorage, serverScope(), "u1").c1?.text).toBe("hello");

      // commitDraft (e.g. on blur) syncs into global store
      await act(async () => {
        commitDraft("c1");
      });
      expect(draftRenders).toBe(2);
      expect(getState().drafts.c1?.text).toBe("hello");

      // Further staging + flushDrafts (pagehide) immediately syncs and persists
      await act(async () => {
        stageDraftText("c1", "hello world");
      });
      expect(draftRenders).toBe(2);
      await act(async () => {
        flushDrafts();
      });
      expect(draftRenders).toBe(3);
      expect(getState().drafts.c1?.text).toBe("hello world");
      expect(
        JSON.parse(localStorage.getItem(draftsKey(serverScope(), "u1")) ?? "{}"),
      ).toEqual({ c1: "hello world" });
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("merges staged typing when updateDrafts restores text after failReuseSend", () => {
    setState({
      me: {
        id: "u1",
        username: "alice",
        display_name: "Alice",
        role: "user",
        last_seen_at: null,
      },
      activeConv: "c1",
    });

    setDraftReuse("c1", {
      attachment_id: "att-1",
      file_name: "a.png",
      mime: "image/png",
      size: 123,
      kind: "image",
      conversation_id: "c1",
      pendingClientMsgId: "cm-1",
    });

    // User keeps typing before attachment_expired arrives
    stageDraftText("c1", "新输入");
    expect(getDraft("c1")?.text).toBe("新输入");

    // Server rejects the reused attachment send
    updateDrafts((d) => failReuseSend(d, "c1", "att-1", "原消息文字"));

    expect(getDraft("c1")?.text).toBe("新输入\n原消息文字");
    expect(getDraft("c1")?.reuse?.expired).toBe(true);
    expect(getState().drafts.c1?.text).toBe("新输入\n原消息文字");

    flushDrafts();
    expect(readDrafts(localStorage, serverScope(), "u1").c1?.text).toBe("新输入\n原消息文字");
  });

  it("preserves persisted active staged draft on force_logout without blur", async () => {
    vi.useFakeTimers();
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => Response.json([])),
    );

    setState({
      me: {
        id: "u1",
        username: "alice",
        display_name: "Alice",
        role: "user",
        last_seen_at: null,
      },
      activeConv: "c1",
      conversations: [],
    });

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    try {
      await act(async () => {
        root.render(<App />);
      });
      await act(async () => { await vi.dynamicImportSettled(); });

      // Stage draft without blurring and let the 300ms debounce persist it
      await act(async () => {
        stageDraftText("c1", "未失焦的活跃草稿");
        vi.advanceTimersByTime(350);
      });
      expect(readDrafts(localStorage, serverScope(), "u1").c1?.text).toBe("未失焦的活跃草稿");
      expect(getState().drafts.c1).toBeUndefined();

      // Trigger logout path (same event dispatched by force_logout)
      await act(async () => {
        window.dispatchEvent(new Event("chat:logout"));
      });
      await act(async () => { await vi.dynamicImportSettled(); });

      const stored = localStorage.getItem(draftsKey(serverScope(), "u1"));
      expect(stored).not.toBeNull();
      expect(readDrafts(localStorage, serverScope(), "u1").c1?.text).toBe("未失焦的活跃草稿");
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });
});
