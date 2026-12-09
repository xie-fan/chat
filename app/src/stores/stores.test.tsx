// @vitest-environment happy-dom
import { act, Profiler } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useShallow } from "zustand/react/shallow";
import { saveSession, serverScope, supervisors as supervisorsApi } from "../api";
import { readDrafts } from "../drafts";
import { cacheKey, clearRecent, getRecent, readLocalCache } from "../localCache";
import {
  activeToastTimerCount,
  applyLocalHostEvent,
  applyRefreshed,
  applySubagentStreamEvent,
  dismissToast,
  enforceMessageCaps,
  enforceTurnMapCap,
  flushDrafts,
  getState,
  MAX_BRAIN_EVENT_RUNS,
  MAX_DIRECT_TURN_SESSIONS,
  MAX_EVENTS_PER_BRAIN_RUN,
  MAX_MESSAGE_CONVS,
  MAX_MESSAGES_PER_CONV,
  MAX_SUBAGENT_TURN_RUNS,
  MAX_TURNS_PER_DIRECT_SESSION,
  MAX_TURNS_PER_SUBAGENT,
  mergeSubagentRuns,
  nextBrainDetailRequestGen,
  nextDirectDetailRequestGen,
  nextSubagentDetailRequestGen,
  pushToast,
  resetSessionState,
  setActiveBrainRunIds,
  setActiveDirectSessionId,
  setActiveSubagentRunId,
  setBrainEventsDetail,
  setDirectTurnsDetail,
  setDraft,
  setState,
  setSubagentTurnsDetail,
  updateToast,
  useAppStore,
} from "../store";
import type {
  AcpTurn,
  BrainEventView,
  BrainRunView,
  ConversationView,
  MessageView,
  PendingReplyView,
  SubagentRunView,
  SupervisorApprovalView,
} from "../types";
import Avatar from "../ui/Avatar";
import ChatView from "../ui/chat/ChatView";
import ConvList from "../ui/chat/ConvList";
import * as modalModule from "../ui/Modal";
import SubagentDrawer from "../ui/supervisor/SubagentDrawer";
import { brainStatusMeta, brainTriggerLabel } from "../ui/supervisor/supervisorMeta";
import * as wsModule from "../ws";
import { compareRfc3339 } from "./supervisorSlice";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const mounted: Array<{ root: Root; host: HTMLDivElement }> = [];

async function mount(node: React.ReactNode): Promise<{ root: Root; host: HTMLDivElement }> {
  const host = document.createElement("div");
  document.body.appendChild(host);
  const root = createRoot(host);
  const entry = { root, host };
  mounted.push(entry);
  await act(async () => {
    root.render(node);
  });
  return entry;
}

function makeMessage(convId: string, seq: number, overrides: Partial<MessageView> = {}): MessageView {
  return {
    id: `m-${convId}-${seq}`,
    conversation_id: convId,
    seq,
    sender_id: "u1",
    sender_username: "alice",
    sender_name: "Alice",
    content: `msg ${seq}`,
    kind: "text",
    attachment: null,
    mentions: [],
    reply_to_id: null,
    reply_to_preview: null,
    edited_at: null,
    edit_version: 0,
    deleted_at: null,
    reactions: [],
    created_at: new Date(1_700_000_000_000 + seq * 1000).toISOString(),
    ...overrides,
  };
}

function makeConv(id: string, peerId: string, peerName: string): ConversationView {
  return {
    id,
    kind: "dm",
    name: null,
    owner_id: null,
    peer: {
      id: peerId,
      username: peerId,
      display_name: peerName,
      role: "user",
      last_seen_at: null,
      is_bot: false,
      avatar_version: 0,
      has_avatar: false,
    },
    announcement: null,
    last_message: null,
    last_seq: 0,
    unread_count: 0,
    has_mention: false,
    member_count: 2,
    created_at: new Date().toISOString(),
  };
}

function makeTurn(sessionId: string, seq: number): AcpTurn {
  return {
    id: `t-${sessionId}-${seq}`,
    session_id: sessionId,
    seq,
    role: "agent_text",
    payload: { text: `chunk ${seq}` },
    status: "completed",
    created_at: new Date(1_700_000_000_000 + seq * 1000).toISOString(),
    updated_at: new Date(1_700_000_000_000 + seq * 1000).toISOString(),
  };
}

function makeBrainEvent(runId: string, seq: number): BrainEventView {
  return {
    id: seq,
    run_id: runId,
    conversation_id: "c1",
    seq,
    kind: "step",
    payload: { label: `step ${seq}` },
    created_at: new Date(1_700_000_000_000 + seq * 1000).toISOString(),
  };
}

beforeEach(() => {
  localStorage.clear();
  clearRecent();
  resetSessionState();
});

afterEach(async () => {
  while (mounted.length) {
    const entry = mounted.pop()!;
    await act(async () => entry.root.unmount());
    entry.host.remove();
  }
  resetSessionState();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("Zustand store imperative bridge & selector isolation", () => {
  it("bails out of empty and no-op patches without notifying Zustand subscribers", () => {
    const listener = vi.fn();
    const unsub = useAppStore.subscribe(listener);

    const prev = getState();
    setState({});
    setState(() => ({}));
    setState({ wsReady: prev.wsReady, tab: prev.tab });

    expect(listener).not.toHaveBeenCalled();
    expect(getState()).toBe(prev);

    setState({ wsReady: true });
    expect(listener).toHaveBeenCalledTimes(1);
    expect(getState().wsReady).toBe(true);
    unsub();
  });

  it("useAppStore with useShallow skips re-renders on unrelated slice mutations", async () => {
    let renders = 0;

    function AuthShellReader() {
      renders++;
      const { tab, wsReady } = useAppStore(
        useShallow((s) => ({ tab: s.tab, wsReady: s.wsReady })),
      );
      return <div>{`${tab}:${wsReady}`}</div>;
    }

    const { host } = await mount(<AuthShellReader />);
    expect(renders).toBe(1);
    expect(host.textContent).toBe("chats:false");

    await act(async () => {
      setState({ online: { u1: true } });
      setState({ acpLoaded: true, activeAcpHostId: "h1" });
      setState({
        supervisorActivity: {
          c1: {
            conversation_id: "c1",
            run_id: "run-1",
            phase: "thinking",
            label: "Analyzing",
            ts: Date.now(),
          },
        },
      });
    });
    expect(renders).toBe(1);

    await act(async () => {
      setState({ wsReady: true });
    });
    expect(renders).toBe(2);
    expect(host.textContent).toBe("chats:true");
  });

  it("preserves absorbAvatarUsers, touchRecent, scheduleCachePersist, and flushDrafts", () => {
    vi.useFakeTimers();
    const me = {
      id: "u-me",
      username: "me",
      display_name: "Me",
      role: "user" as const,
      last_seen_at: null,
      avatar_version: 3,
      has_avatar: true,
    };
    saveSession({
      access_token: "tok",
      refresh_token: "rtok",
      access_expires_in: 3600,
      user: me,
    });

    setState({
      me,
      conversations: [makeConv("c1", "u2", "Bob")],
      messages: { c1: [makeMessage("c1", 1)] },
      activeConv: "c1",
    });

    // absorbAvatarUsers ran automatically on `me` update.
    expect(getState().avatars["u-me"]).toEqual({ version: 3, has: true });
    // touchRecent ran automatically on `activeConv` update.
    expect(getRecent()).toContain("c1");

    // scheduleCachePersist writes after 500ms debounce.
    vi.advanceTimersByTime(500);
    const snap = readLocalCache(localStorage, cacheKey(serverScope(), me.id));
    expect(snap?.conversations).toHaveLength(1);
    expect(snap?.messages["c1"]).toHaveLength(1);

    // flushDrafts writes current drafts immediately.
    setDraft("c1", "hello draft");
    flushDrafts();
    expect(readDrafts(localStorage, serverScope(), me.id)["c1"]?.text).toBe("hello draft");
  });
});

describe("React render isolation for ConvList and Avatar", () => {
  it("typing in activeConv does not re-render ConvList, while inactive draft updates do", async () => {
    setState({
      me: {
        id: "me-1",
        username: "me",
        display_name: "Me",
        role: "user",
        last_seen_at: null,
      },
      wsReady: true,
      conversations: [makeConv("c1", "u2", "Bob"), makeConv("c2", "u3", "Carol")],
      activeConv: "c1",
    });

    let renders = 0;
    const onRender = () => {
      renders++;
    };

    await mount(
      <Profiler id="conv-list" onRender={onRender}>
        <ConvList />
      </Profiler>,
    );
    const baseline = renders;
    expect(baseline).toBeGreaterThanOrEqual(1);

    // Typing in activeConv updates drafts["c1"], which ConvList excludes via useShallow.
    await act(async () => {
      setDraft("c1", "h");
      setDraft("c1", "he");
      setDraft("c1", "hello");
    });
    expect(renders).toBe(baseline);

    // Unrelated ACP/supervisor updates also do not re-render ConvList.
    await act(async () => {
      setState({ acpLoaded: true });
      setState({
        supervisorActivity: {
          c1: {
            conversation_id: "c1",
            run_id: "r1",
            phase: "thinking",
            label: "Thinking",
            ts: Date.now(),
          },
        },
      });
    });
    expect(renders).toBe(baseline);

    // Setting a draft on an inactive conversation DOES re-render ConvList to show [草稿].
    await act(async () => {
      setDraft("c2", "draft for carol");
    });
    expect(renders).toBe(baseline + 1);
  });

  it("Avatar is memoized and only re-renders when its own userId avatar changes", async () => {
    let renders = 0;
    const onRender = () => {
      renders++;
    };

    await mount(
      <Profiler id="avatar-u1" onRender={onRender}>
        <Avatar userId="u1" name="Alice" />
      </Profiler>,
    );
    expect(renders).toBe(1);

    // Updating another user's avatar or unrelated store fields must NOT re-render Avatar(u1).
    await act(async () => {
      setState((s) => ({
        avatars: { ...s.avatars, u2: { version: 2, has: true } },
      }));
      setState({ online: { u1: true } });
      setState({ activeConv: "c99" });
    });
    expect(renders).toBe(1);

    // Updating u1's own avatar entry MUST re-render Avatar(u1).
    await act(async () => {
      setState((s) => ({
        avatars: { ...s.avatars, u1: { version: 3, has: true } },
      }));
    });
    expect(renders).toBe(2);
  });

  it("ChatView does not re-render when typing updates arrive for other conversations", async () => {
    setState({
      me: {
        id: "u1",
        username: "alice",
        display_name: "Alice",
        role: "user",
        last_seen_at: null,
        is_bot: false,
        avatar_version: 0,
        has_avatar: false,
      },
      wsReady: true,
      conversations: [makeConv("c1", "u2", "Bob"), makeConv("c2", "u3", "Carol")],
      activeConv: "c1",
      historyLoaded: { c1: true },
      messages: { c1: [makeMessage("c1", 1)] },
    });

    const fetchSpy = vi
      .spyOn(globalThis, "fetch")
      .mockResolvedValue(new Response(JSON.stringify([]), { status: 200 }));
    try {
      let renders = 0;
      const onRender = () => {
        renders++;
      };

      await mount(
        <Profiler id="chat-view" onRender={onRender}>
          <ChatView />
        </Profiler>,
      );
      await act(async () => {
        await Promise.resolve();
      });
      const baseline = renders;
      expect(baseline).toBeGreaterThanOrEqual(1);

      const bob = makeConv("c1", "u2", "Bob").peer!;
      const carol = makeConv("c2", "u3", "Carol").peer!;

      // Typing frames in another conversation must NOT re-render ChatView.
      await act(async () => {
        for (let i = 1; i <= 5; i++) {
          setState((s) => ({
            typing: { ...s.typing, c2: { user: carol, ts: Date.now() + i } },
          }));
        }
      });
      expect(renders).toBe(baseline);

      // Typing in the active conversation MUST re-render ChatView.
      await act(async () => {
        setState((s) => ({
          typing: { ...s.typing, c1: { user: bob, ts: Date.now() + 100 } },
        }));
      });
      expect(renders).toBeGreaterThan(baseline);
    } finally {
      fetchSpy.mockRestore();
    }
  });

  it("ChatView clears active typing indicator automatically after 5s while isolating other conversations", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-01-01T00:00:00.000Z"));
    setState({
      me: {
        id: "u1",
        username: "alice",
        display_name: "Alice",
        role: "user",
        last_seen_at: null,
        is_bot: false,
        avatar_version: 0,
        has_avatar: false,
      },
      wsReady: true,
      conversations: [makeConv("c1", "u2", "Bob"), makeConv("c2", "u3", "Carol")],
      activeConv: "c1",
      historyLoaded: { c1: true },
      messages: { c1: [makeMessage("c1", 1)] },
    });

    const fetchSpy = vi
      .spyOn(globalThis, "fetch")
      .mockResolvedValue(new Response(JSON.stringify([]), { status: 200 }));
    try {
      let renders = 0;
      const onRender = () => {
        renders++;
      };

      const { host } = await mount(
        <Profiler id="chat-view-typing-ttl" onRender={onRender}>
          <ChatView />
        </Profiler>,
      );
      await act(async () => {
        await Promise.resolve();
      });

      const bob = makeConv("c1", "u2", "Bob").peer!;
      const carol = makeConv("c2", "u3", "Carol").peer!;

      // Active conversation receives a typing event -> indicator appears.
      await act(async () => {
        setState((s) => ({
          typing: { ...s.typing, c1: { user: bob, ts: Date.now() } },
        }));
      });
      expect(host.textContent).toContain("Bob 正在输入…");
      const rendersAfterActiveTyping = renders;

      // Typing events in another conversation must NOT re-render ChatView.
      await act(async () => {
        setState((s) => ({
          typing: { ...s.typing, c2: { user: carol, ts: Date.now() + 100 } },
        }));
      });
      expect(renders).toBe(rendersAfterActiveTyping);
      expect(host.textContent).toContain("Bob 正在输入…");

      // Advance 4.9s -> indicator still visible.
      await act(async () => {
        vi.advanceTimersByTime(4900);
      });
      expect(host.textContent).toContain("Bob 正在输入…");

      // Advance remaining 100ms (total 5s) -> indicator clears automatically without other state changes.
      await act(async () => {
        vi.advanceTimersByTime(100);
      });
      expect(host.textContent).not.toContain("Bob 正在输入…");
    } finally {
      fetchSpy.mockRestore();
      vi.useRealTimers();
    }
  });
});

describe("toast timer leak prevention", () => {
  it("clears timers on eviction, updateToast, dismissToast, and resetSessionState", () => {
    vi.useFakeTimers();

    // 1. Push 5 toasts -> list keeps last 4, evicting the oldest and clearing its timer.
    const ids: string[] = [];
    for (let i = 0; i < 5; i++) {
      ids.push(pushToast({ title: `T${i}`, text: `msg ${i}` }, { timeoutMs: 5000 }));
    }
    expect(getState().toasts).toHaveLength(4);
    expect(activeToastTimerCount()).toBe(4);

    // 2. updateToast resets timer for an existing toast without leaking the old one.
    const targetId = ids[4];
    updateToast(targetId, { text: "updated" });
    expect(activeToastTimerCount()).toBe(4);

    // 3. dismissToast removes toast and clears its timer.
    dismissToast(targetId);
    expect(getState().toasts).toHaveLength(3);
    expect(activeToastTimerCount()).toBe(3);

    // 4. resetSessionState clears all remaining timers immediately.
    resetSessionState();
    expect(getState().toasts).toHaveLength(0);
    expect(activeToastTimerCount()).toBe(0);
    expect(vi.getTimerCount()).toBe(0);
  });
});

describe("bounded eviction caps", () => {
  it("enforces MAX_MESSAGES_PER_CONV and MAX_MESSAGE_CONVS while keeping activeConv intact", () => {
    const activeId = "conv-0";
    const bigActiveMsgs = Array.from({ length: MAX_MESSAGES_PER_CONV + 50 }, (_, i) =>
      makeMessage(activeId, i + 1),
    );
    const bigInactiveMsgs = Array.from({ length: MAX_MESSAGES_PER_CONV + 80 }, (_, i) =>
      makeMessage("conv-1", i + 1),
    );

    setState({
      activeConv: activeId,
      messages: {
        [activeId]: bigActiveMsgs,
        "conv-1": bigInactiveMsgs,
      },
      hasMore: { [activeId]: true, "conv-1": true },
      historyLoaded: { [activeId]: true, "conv-1": true },
    });

    // Active conversation is NOT trimmed; inactive conversation IS trimmed to MAX_MESSAGES_PER_CONV.
    expect(getState().messages[activeId]).toHaveLength(MAX_MESSAGES_PER_CONV + 50);
    expect(getState().messages["conv-1"]).toHaveLength(MAX_MESSAGES_PER_CONV);
    expect(getState().messages["conv-1"][0].seq).toBe(81);

    // Insert more than MAX_MESSAGE_CONVS conversations; activeConv must survive eviction
    // and evicted conversations must be pruned from hasMore/historyLoaded.
    const total = MAX_MESSAGE_CONVS + 10;
    const allMsgs: Record<string, MessageView[]> = { ...getState().messages };
    const allHasMore: Record<string, boolean> = { ...getState().hasMore };
    const allLoaded: Record<string, boolean> = { ...getState().historyLoaded };
    for (let i = 2; i < total; i++) {
      const id = `conv-${i}`;
      allMsgs[id] = [makeMessage(id, 1)];
      allHasMore[id] = true;
      allLoaded[id] = true;
    }

    setState({
      messages: allMsgs,
      hasMore: allHasMore,
      historyLoaded: allLoaded,
    });

    const state = getState();
    expect(Object.keys(state.messages)).toHaveLength(MAX_MESSAGE_CONVS);
    expect(state.messages[activeId]).toHaveLength(MAX_MESSAGES_PER_CONV + 50);
    // Evicted convs must also be pruned from hasMore and historyLoaded.
    for (const id of Object.keys(state.hasMore)) {
      expect(id in state.messages).toBe(true);
    }
    for (const id of Object.keys(state.historyLoaded)) {
      expect(id in state.messages).toBe(true);
    }
  });

  it("enforceMessageCaps pure helper preserves activeConv when opts are small", () => {
    const res = enforceMessageCaps(
      {
        a: [makeMessage("a", 1), makeMessage("a", 2), makeMessage("a", 3)],
        b: [makeMessage("b", 1), makeMessage("b", 2), makeMessage("b", 3)],
        c: [makeMessage("c", 1)],
      },
      "a",
      { a: true, b: true, c: true },
      { a: true, b: true, c: true },
      { maxConvs: 2, maxPerConv: 2 },
    );
    expect(res.changed).toBe(true);
    expect(Object.keys(res.messages)).toHaveLength(2);
    expect(res.messages["a"]).toHaveLength(3);
  });

  it("enforces bounded eviction caps on subagentTurns and directTurns", () => {
    const subMap: Record<string, AcpTurn[]> = {};
    for (let i = 0; i < MAX_SUBAGENT_TURN_RUNS + 5; i++) {
      const id = `run-${i}`;
      subMap[id] = Array.from({ length: i === 0 ? MAX_TURNS_PER_SUBAGENT + 20 : 2 }, (_, j) =>
        makeTurn(id, j + 1),
      );
    }
    setState({ subagentTurns: subMap });
    const subState = getState().subagentTurns;
    expect(Object.keys(subState)).toHaveLength(MAX_SUBAGENT_TURN_RUNS);
    for (const list of Object.values(subState)) {
      expect(list.length).toBeLessThanOrEqual(MAX_TURNS_PER_SUBAGENT);
    }

    const dirMap: Record<string, AcpTurn[]> = {};
    for (let i = 0; i < MAX_DIRECT_TURN_SESSIONS + 5; i++) {
      const id = `ds-${i}`;
      dirMap[id] = Array.from(
        { length: i === MAX_DIRECT_TURN_SESSIONS + 4 ? MAX_TURNS_PER_DIRECT_SESSION + 25 : 2 },
        (_, j) => makeTurn(id, j + 1),
      );
    }
    setState({ directTurns: dirMap });
    const dirState = getState().directTurns;
    expect(Object.keys(dirState)).toHaveLength(MAX_DIRECT_TURN_SESSIONS);
    const lastKey = `ds-${MAX_DIRECT_TURN_SESSIONS + 4}`;
    expect(dirState[lastKey]).toHaveLength(MAX_TURNS_PER_DIRECT_SESSION);
    expect(dirState[lastKey][0].seq).toBe(26);

    // Pure helper sanity check
    const capped = enforceTurnMapCap(
      { r1: [makeTurn("r1", 1), makeTurn("r1", 2), makeTurn("r1", 3)], r2: [makeTurn("r2", 1)] },
      1,
      2,
    );
    expect(Object.keys(capped)).toHaveLength(1);
  });

  it("resets hasMore to true when trimming a non-active conversation that had hasMore=false", () => {
    const msgs550 = Array.from({ length: MAX_MESSAGES_PER_CONV + 50 }, (_, i) =>
      makeMessage("conv-a", i + 1),
    );
    setState({
      activeConv: "conv-a",
      messages: { "conv-a": msgs550 },
      hasMore: { "conv-a": false },
      historyLoaded: { "conv-a": true },
    });
    expect(getState().messages["conv-a"]).toHaveLength(MAX_MESSAGES_PER_CONV + 50);
    expect(getState().hasMore["conv-a"]).toBe(false);

    // Switch away and write a message to another conversation, triggering trim on conv-a.
    setState({ activeConv: "conv-b" });
    setState((s) => ({
      messages: { ...s.messages, "conv-b": [makeMessage("conv-b", 1)] },
    }));

    const state = getState();
    expect(state.messages["conv-a"]).toHaveLength(MAX_MESSAGES_PER_CONV);
    expect(state.messages["conv-a"][0].seq).toBe(51);
    expect(state.hasMore["conv-a"]).toBe(true);
    expect(state.historyLoaded["conv-a"]).toBe(true);
  });

  it("preserves failed/pending client: outbox bubbles on cache eviction and trimming", () => {
    const failedBubble = makeMessage("conv-failed", 999, {
      id: "client:failed-1",
      seq: Number.MAX_SAFE_INTEGER - 10,
      content: "unsent message",
    });
    const serverMsgs = Array.from({ length: MAX_MESSAGES_PER_CONV + 20 }, (_, i) =>
      makeMessage("conv-failed", i + 1),
    );

    setState({
      activeConv: "conv-failed",
      messages: { "conv-failed": [...serverMsgs, failedBubble] },
      hasMore: { "conv-failed": false },
      historyLoaded: { "conv-failed": true },
    });

    // Switch away and cache more than MAX_MESSAGE_CONVS other conversations.
    setState({ activeConv: "conv-other-0" });
    const allMsgs: Record<string, MessageView[]> = { ...getState().messages };
    const allHasMore: Record<string, boolean> = { ...getState().hasMore };
    const allLoaded: Record<string, boolean> = { ...getState().historyLoaded };
    for (let i = 0; i < MAX_MESSAGE_CONVS + 10; i++) {
      const id = `conv-other-${i}`;
      allMsgs[id] = [makeMessage(id, 1)];
      allHasMore[id] = false;
      allLoaded[id] = true;
    }
    setState({
      messages: allMsgs,
      hasMore: allHasMore,
      historyLoaded: allLoaded,
    });

    const state = getState();
    // conv-failed must NOT be evicted and must keep its client: bubble intact.
    expect(state.messages["conv-failed"]).toBeDefined();
    expect(state.messages["conv-failed"].some((m) => m.id === "client:failed-1")).toBe(true);
    expect(state.messages["conv-failed"]).toHaveLength(MAX_MESSAGES_PER_CONV);
    expect(state.hasMore["conv-failed"]).toBe(true);
  });

  it("preserves explicitly fetched and actively viewed full turn details in directTurns and subagentTurns", () => {
    // 1. Explicitly fetching 450 direct turns preserves all 450 turns (seq 1..450).
    const direct450 = Array.from({ length: 450 }, (_, i) => makeTurn("ds-detail", i + 1));
    setDirectTurnsDetail("ds-detail", direct450);
    expect(getState().directTurns["ds-detail"]).toHaveLength(450);
    expect(getState().directTurns["ds-detail"][0].seq).toBe(1);

    // 2. Actively viewed direct session survives live turn appends and other sessions' updates.
    setActiveDirectSessionId("ds-detail");
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "direct_turn",
        session_id: "ds-detail",
        turn: makeTurn("ds-detail", 451),
      }),
    );
    expect(getState().directTurns["ds-detail"]).toHaveLength(451);
    expect(getState().directTurns["ds-detail"][0].seq).toBe(1);

    // Background direct sessions beyond MAX_DIRECT_TURN_SESSIONS still get evicted while active survives.
    const bgDirect: Record<string, AcpTurn[]> = { ...getState().directTurns };
    for (let i = 0; i < MAX_DIRECT_TURN_SESSIONS + 5; i++) {
      bgDirect[`ds-bg-${i}`] = [makeTurn(`ds-bg-${i}`, 1)];
    }
    setState({ directTurns: bgDirect });
    expect(getState().directTurns["ds-detail"]).toHaveLength(451);
    expect(Object.keys(getState().directTurns)).toHaveLength(MAX_DIRECT_TURN_SESSIONS);

    // 3. Explicitly fetching 480 subagent turns preserves all 480 turns (seq 1..480).
    const sub480 = Array.from({ length: 480 }, (_, i) => makeTurn("run-detail", i + 1));
    setSubagentTurnsDetail("run-detail", sub480);
    expect(getState().subagentTurns["run-detail"]).toHaveLength(480);
    expect(getState().subagentTurns["run-detail"][0].seq).toBe(1);

    // 4. Actively viewed subagent run survives live stream events without truncation.
    setActiveSubagentRunId("run-detail");
    setState((s) =>
      applySubagentStreamEvent(s, "run-detail", { turn: makeTurn("run-detail", 481) }),
    );
    expect(getState().subagentTurns["run-detail"]).toHaveLength(481);
    expect(getState().subagentTurns["run-detail"][0].seq).toBe(1);

    // 5. Once closed (active ID cleared), subsequent updates cap the inactive run back to MAX_TURNS_PER_SUBAGENT.
    setActiveSubagentRunId(null);
    setState((s) =>
      applySubagentStreamEvent(s, "run-other", { turn: makeTurn("run-other", 1) }),
    );
    expect(getState().subagentTurns["run-detail"]).toHaveLength(MAX_TURNS_PER_SUBAGENT);
    expect(getState().subagentTurns["run-detail"][0].seq).toBe(82);
  });

  it("caps inactive 400-turn runs/sessions on queued multi-turn stream batches while preserving explicit detail loads", () => {
    // 1. Seed an inactive subagent run at the 400-turn cap.
    const sub400 = Array.from({ length: MAX_TURNS_PER_SUBAGENT }, (_, i) =>
      makeTurn("run-queued", i + 1),
    );
    setState({ subagentTurns: { "run-queued": sub400 } });
    expect(getState().subagentTurns["run-queued"]).toHaveLength(MAX_TURNS_PER_SUBAGENT);

    // A queued 2-turn streaming batch arrives after closing the detail view (no active run).
    // Must stay capped at 400 turns (NOT misclassified as a bulk detail fetch).
    setState((s) =>
      applySubagentStreamEvent(s, "run-queued", {
        batch: [
          { turn: makeTurn("run-queued", MAX_TURNS_PER_SUBAGENT + 1) },
          { turn: makeTurn("run-queued", MAX_TURNS_PER_SUBAGENT + 2) },
        ],
      }),
    );
    expect(getState().subagentTurns["run-queued"]).toHaveLength(MAX_TURNS_PER_SUBAGENT);
    expect(getState().subagentTurns["run-queued"][0].seq).toBe(3);
    expect(getState().subagentTurns["run-queued"][MAX_TURNS_PER_SUBAGENT - 1].seq).toBe(
      MAX_TURNS_PER_SUBAGENT + 2,
    );

    // 2. Seed an inactive direct session at the 400-turn cap; a non-detail 2-turn batch stays capped.
    const direct400 = Array.from({ length: MAX_TURNS_PER_DIRECT_SESSION }, (_, i) =>
      makeTurn("ds-queued", i + 1),
    );
    setState({ directTurns: { "ds-queued": direct400 } });
    setState((s) => ({
      directTurns: {
        ...s.directTurns,
        "ds-queued": [
          ...(s.directTurns["ds-queued"] ?? []),
          makeTurn("ds-queued", MAX_TURNS_PER_DIRECT_SESSION + 1),
          makeTurn("ds-queued", MAX_TURNS_PER_DIRECT_SESSION + 2),
        ],
      },
    }));
    expect(getState().directTurns["ds-queued"]).toHaveLength(MAX_TURNS_PER_DIRECT_SESSION);
    expect(getState().directTurns["ds-queued"][0].seq).toBe(3);

    // 3. Explicit detail loads remain untruncated even without an active ID set.
    const fullSub = Array.from({ length: 450 }, (_, i) => makeTurn("run-explicit", i + 1));
    setSubagentTurnsDetail("run-explicit", fullSub);
    expect(getState().subagentTurns["run-explicit"]).toHaveLength(450);
    expect(getState().subagentTurns["run-explicit"][0].seq).toBe(1);

    const fullDirect = Array.from({ length: 450 }, (_, i) => makeTurn("ds-explicit", i + 1));
    setDirectTurnsDetail("ds-explicit", fullDirect);
    expect(getState().directTurns["ds-explicit"]).toHaveLength(450);
    expect(getState().directTurns["ds-explicit"][0].seq).toBe(1);

    const fullBrain = Array.from({ length: 450 }, (_, i) => makeBrainEvent("brain-explicit", i + 1));
    setBrainEventsDetail("brain-explicit", fullBrain);
    expect(getState().brainEvents["brain-explicit"]).toHaveLength(450);
    expect(getState().brainEvents["brain-explicit"][0].seq).toBe(1);
  });

  it("evicts turn maps by access-order LRU without pre-trimming and preserves the currently open run", () => {
    // Seed MAX_SUBAGENT_TURN_RUNS runs in insertion order: run-0 .. run-49.
    const seeded: Record<string, AcpTurn[]> = {};
    for (let i = 0; i < MAX_SUBAGENT_TURN_RUNS; i++) {
      seeded[`run-${i}`] = [makeTurn(`run-${i}`, 1)];
    }
    setState({ subagentTurns: seeded });
    expect(Object.keys(getState().subagentTurns)).toHaveLength(MAX_SUBAGENT_TURN_RUNS);

    // Re-open the oldest run (run-0) — it is now both active and most-recently accessed.
    setActiveSubagentRunId("run-0");

    // 51st run arrives via applyLocalHostEvent("subagent_turn"):
    // run-0 must NOT be evicted (run-1 is the least-recently-used and gets evicted).
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "subagent_turn",
        run_id: "run-50",
        turn: makeTurn("run-50", 1),
      }),
    );
    expect(getState().subagentTurns["run-0"]).toHaveLength(1);
    expect(getState().subagentTurns["run-50"]).toHaveLength(1);
    expect(getState().subagentTurns["run-1"]).toBeUndefined();

    // Even after closing run-0, because it was recently accessed, a 52nd run via
    // applyLocalHostEvent evicts run-2 (next oldest untouched), NOT run-0.
    setActiveSubagentRunId(null);
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "subagent_turn",
        run_id: "run-51",
        turn: makeTurn("run-51", 1),
      }),
    );
    expect(getState().subagentTurns["run-0"]).toHaveLength(1);
    expect(getState().subagentTurns["run-51"]).toHaveLength(1);
    expect(getState().subagentTurns["run-2"]).toBeUndefined();

    // Same for directTurns: seed MAX_DIRECT_TURN_SESSIONS, re-open ds-0, receive 31st via direct_turn.
    const seededDirect: Record<string, AcpTurn[]> = {};
    for (let i = 0; i < MAX_DIRECT_TURN_SESSIONS; i++) {
      seededDirect[`ds-${i}`] = [makeTurn(`ds-${i}`, 1)];
    }
    setState({ directTurns: seededDirect });
    setActiveDirectSessionId("ds-0");
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "direct_turn",
        session_id: "ds-30",
        turn: makeTurn("ds-30", 1),
      }),
    );
    expect(getState().directTurns["ds-0"]).toHaveLength(1);
    expect(getState().directTurns["ds-30"]).toHaveLength(1);
    expect(getState().directTurns["ds-1"]).toBeUndefined();
  });

  it("evicts brainEvents by access-order LRU without pre-trimming and protects active/viewed runs", () => {
    // Seed MAX_BRAIN_EVENT_RUNS runs in insertion order: brain-0 .. brain-49.
    const seeded: Record<string, BrainEventView[]> = {};
    for (let i = 0; i < MAX_BRAIN_EVENT_RUNS; i++) {
      seeded[`brain-${i}`] = [makeBrainEvent(`brain-${i}`, 1)];
    }
    setState({ brainEvents: seeded });
    expect(Object.keys(getState().brainEvents)).toHaveLength(MAX_BRAIN_EVENT_RUNS);

    // Open the oldest run (brain-0) in the detail view — now active and most-recently accessed.
    setActiveBrainRunIds(["brain-0"]);

    // 51st brain run arrives via applyLocalHostEvent("brain_event"):
    // brain-0 must NOT be evicted (brain-1 is the least-recently-used and gets evicted).
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "brain_event",
        run_id: "brain-50",
        conversation_id: "c1",
        event: makeBrainEvent("brain-50", 1),
      }),
    );
    expect(getState().brainEvents["brain-0"]).toHaveLength(1);
    expect(getState().brainEvents["brain-50"]).toHaveLength(1);
    expect(getState().brainEvents["brain-1"]).toBeUndefined();

    // Open brain-0 with >400 events (e.g. explicitly fetched 450 events) + live brain_event #451:
    // event handling must NOT pre-trim to 400 while brain-0 is open.
    const events450 = Array.from({ length: 450 }, (_, i) => makeBrainEvent("brain-0", i + 1));
    setState((s) => ({
      brainEvents: { ...s.brainEvents, "brain-0": events450 },
    }));
    expect(getState().brainEvents["brain-0"]).toHaveLength(450);

    setState((s) =>
      applyLocalHostEvent(s, {
        type: "brain_event",
        run_id: "brain-0",
        conversation_id: "c1",
        event: makeBrainEvent("brain-0", 451),
      }),
    );
    expect(getState().brainEvents["brain-0"]).toHaveLength(451);
    expect(getState().brainEvents["brain-0"][0].seq).toBe(1);

    // After closing brain-0, a 52nd run via applyLocalHostEvent evicts brain-2 (next oldest
    // untouched), preserves brain-0 (recently accessed), and caps inactive brain-0 to 400 events.
    setActiveBrainRunIds([]);
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "brain_event",
        run_id: "brain-51",
        conversation_id: "c1",
        event: makeBrainEvent("brain-51", 1),
      }),
    );
    expect(getState().brainEvents["brain-0"]).toHaveLength(MAX_EVENTS_PER_BRAIN_RUN);
    expect(getState().brainEvents["brain-0"][0].seq).toBe(52);
    expect(getState().brainEvents["brain-51"]).toHaveLength(1);
    expect(getState().brainEvents["brain-2"]).toBeUndefined();
  });

  it("prunes brainRuns in tandem when brainEvents evicts inactive runs on the 51st brain run", () => {
    const makeBrainRun = (id: string, idx: number): BrainRunView => ({
      id,
      conversation_id: "c1",
      trigger_kind: "user_message",
      status: "completed",
      resumed: false,
      model: "claude-sonnet",
      thinking_requested: "default",
      thinking_actual: "default",
      started_at: new Date(1_700_000_000_000 + idx * 1000).toISOString(),
      finished_at: new Date(1_700_000_000_500 + idx * 1000).toISOString(),
    });

    // Seed MAX_BRAIN_EVENT_RUNS (50) runs in both brainRuns (newest-first) and brainEvents.
    const runs: BrainRunView[] = [];
    const events: Record<string, BrainEventView[]> = {};
    for (let i = 0; i < MAX_BRAIN_EVENT_RUNS; i++) {
      runs.unshift(makeBrainRun(`brain-${i}`, i));
      events[`brain-${i}`] = [makeBrainEvent(`brain-${i}`, 1)];
    }
    setState({ brainRuns: runs, brainEvents: events });
    expect(getState().brainRuns).toHaveLength(MAX_BRAIN_EVENT_RUNS);
    expect(Object.keys(getState().brainEvents)).toHaveLength(MAX_BRAIN_EVENT_RUNS);

    // 51st brain run arrives via brain_run_upserted + brain_event with no expanded runs:
    // oldest inactive run (brain-0) must be evicted from BOTH brainRuns and brainEvents.
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "brain_run_upserted",
        run: makeBrainRun("brain-50", 50),
      }),
    );
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "brain_event",
        run_id: "brain-50",
        conversation_id: "c1",
        event: makeBrainEvent("brain-50", 1),
      }),
    );
    expect(getState().brainRuns).toHaveLength(MAX_BRAIN_EVENT_RUNS);
    expect(Object.keys(getState().brainEvents)).toHaveLength(MAX_BRAIN_EVENT_RUNS);
    expect(getState().brainRuns.some((r) => r.id === "brain-0")).toBe(false);
    expect(getState().brainEvents["brain-0"]).toBeUndefined();
    expect(getState().brainRuns.some((r) => r.id === "brain-50")).toBe(true);
    expect(getState().brainEvents["brain-50"]).toHaveLength(1);
    // Every remaining brainRuns entry still has its brainEvents intact (no stale rows).
    for (const r of getState().brainRuns) {
      expect(getState().brainEvents[r.id]?.length).toBeGreaterThan(0);
    }

    // Expand an older run (brain-1) so it is protected, then deliver the 52nd run:
    // brain-1 stays in BOTH brainRuns and brainEvents; brain-2 is evicted from both.
    setActiveBrainRunIds(["brain-1"]);
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "brain_run_upserted",
        run: makeBrainRun("brain-51", 51),
      }),
    );
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "brain_event",
        run_id: "brain-51",
        conversation_id: "c1",
        event: makeBrainEvent("brain-51", 1),
      }),
    );
    expect(getState().brainRuns).toHaveLength(MAX_BRAIN_EVENT_RUNS);
    expect(getState().brainRuns.some((r) => r.id === "brain-1")).toBe(true);
    expect(getState().brainEvents["brain-1"]).toHaveLength(1);
    expect(getState().brainRuns.some((r) => r.id === "brain-2")).toBe(false);
    expect(getState().brainEvents["brain-2"]).toBeUndefined();

    // Deliver a 53rd run via brain_event alone (without brain_run_upserted):
    // brain-3 is evicted from brainEvents AND pruned from brainRuns in tandem.
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "brain_event",
        run_id: "brain-52",
        conversation_id: "c1",
        event: makeBrainEvent("brain-52", 1),
      }),
    );
    expect(getState().brainEvents["brain-3"]).toBeUndefined();
    expect(getState().brainRuns.some((r) => r.id === "brain-3")).toBe(false);
    expect(getState().brainRuns.some((r) => r.id === "brain-1")).toBe(true);
    expect(getState().brainEvents["brain-1"]).toHaveLength(1);
  });

  it("protects parent brainRuns with active subagentRuns and restores evicted brainRuns on late brain_event", () => {
    const makeBrainRun = (id: string, idx: number): BrainRunView => ({
      id,
      conversation_id: "c1",
      trigger_kind: "chat_message",
      status: "completed",
      resumed: false,
      model: `model-${idx}`,
      thinking_requested: "medium",
      thinking_actual: "medium",
      started_at: new Date(1_700_000_000_000 + idx * 1000).toISOString(),
      finished_at: new Date(1_700_000_000_500 + idx * 1000).toISOString(),
    });

    const makeSubagentRun = (
      id: string,
      brainRunId: string,
      status: SubagentRunView["status"],
    ): SubagentRunView => ({
      id,
      conversation_id: "c1",
      brain_run_id: brainRunId,
      identity_name: "coder",
      agent_name: "claude",
      preset: "default",
      project_name: "chat",
      cwd: "/tmp/chat",
      mode: "write",
      use_worktree: false,
      title: "background task",
      prompt: "do work",
      model: "claude-sonnet",
      thinking_requested: "medium",
      thinking_actual: "medium",
      status,
      started_at: new Date(1_700_000_000_000).toISOString(),
      updated_at: new Date(1_700_000_000_000).toISOString(),
    });

    // Seed 50 completed brainRuns + brainEvents, with brain-0 owning an active child subagentRun.
    const runs: BrainRunView[] = [];
    const events: Record<string, BrainEventView[]> = {};
    for (let i = 0; i < MAX_BRAIN_EVENT_RUNS; i++) {
      runs.unshift(makeBrainRun(`brain-${i}`, i));
      events[`brain-${i}`] = [makeBrainEvent(`brain-${i}`, 1)];
    }
    setState({
      brainRuns: runs,
      brainEvents: events,
      subagentRuns: [makeSubagentRun("sub-1", "brain-0", "running")],
    });

    // 51st run arrives: brain-0 is protected by its active child subagent, so brain-1 is evicted instead.
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "brain_run_upserted",
        run: makeBrainRun("brain-50", 50),
      }),
    );
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "brain_event",
        run_id: "brain-50",
        conversation_id: "c1",
        event: makeBrainEvent("brain-50", 1),
      }),
    );
    expect(getState().brainRuns).toHaveLength(MAX_BRAIN_EVENT_RUNS);
    expect(getState().brainRuns.some((r) => r.id === "brain-0")).toBe(true);
    expect(getState().brainEvents["brain-0"]).toHaveLength(1);
    expect(getState().brainRuns.some((r) => r.id === "brain-1")).toBe(false);
    expect(getState().brainEvents["brain-1"]).toBeUndefined();

    // Late subagent progress brain_event arrives for already-evicted brain-1 (no brain_run_upserted):
    // brain-1's original metadata must be restored into brainRuns alongside its new event,
    // while keeping brainRuns and brainEvents strictly bounded at MAX_BRAIN_EVENT_RUNS.
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "brain_event",
        run_id: "brain-1",
        conversation_id: "c1",
        event: makeBrainEvent("brain-1", 2),
      }),
    );
    const restored = getState().brainRuns.find((r) => r.id === "brain-1");
    expect(restored).toBeDefined();
    expect(restored?.model).toBe("model-1");
    expect(restored?.trigger_kind).toBe("chat_message");
    expect(getState().brainEvents["brain-1"]).toHaveLength(1);
    expect(getState().brainEvents["brain-1"][0].seq).toBe(2);
    expect(getState().brainRuns).toHaveLength(MAX_BRAIN_EVENT_RUNS);
    expect(Object.keys(getState().brainEvents)).toHaveLength(MAX_BRAIN_EVENT_RUNS);
    // brain-0 is still protected by its active child subagent.
    expect(getState().brainRuns.some((r) => r.id === "brain-0")).toBe(true);
    expect(getState().brainRuns.some((r) => r.id === "brain-2")).toBe(false);

    // Late brain_event for a run never seen in brainRuns (e.g. older than fetched 40-run window):
    // synthesizes a fallback BrainRunView so the event is not orphaned, still bounded at 50.
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "brain_event",
        run_id: "brain-ancient",
        conversation_id: "c1",
        event: makeBrainEvent("brain-ancient", 9),
      }),
    );
    const fallback = getState().brainRuns.find((r) => r.id === "brain-ancient");
    expect(fallback).toBeDefined();
    expect(fallback?.conversation_id).toBe("c1");
    expect(fallback?.status).toBe("unknown");
    expect(fallback?.trigger_kind).toBe("unknown");
    expect(fallback?.status).not.toBe("completed");
    expect(fallback?.trigger_kind).not.toBe("subagent_done");
    expect(brainStatusMeta(fallback?.status)).toEqual({ label: "状态未知", tone: "muted" });
    expect(brainTriggerLabel(fallback?.trigger_kind)).toBe("未知触发");
    expect(getState().brainEvents["brain-ancient"]).toHaveLength(1);
    expect(getState().brainRuns).toHaveLength(MAX_BRAIN_EVENT_RUNS);
    expect(Object.keys(getState().brainEvents)).toHaveLength(MAX_BRAIN_EVENT_RUNS);

    // When real metadata later arrives via brain_run_upserted, it replaces the fallback cleanly.
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "brain_run_upserted",
        run: {
          ...makeBrainRun("brain-ancient", 0),
          status: "failed",
          trigger_kind: "chat_message",
        },
      }),
    );
    const upgraded = getState().brainRuns.find((r) => r.id === "brain-ancient");
    expect(upgraded?.status).toBe("failed");
    expect(upgraded?.trigger_kind).toBe("chat_message");

    // Once sub-1 finishes (terminal status), brain-0 is no longer protected and can be evicted
    // when newer runs arrive, preventing unbounded retention.
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "subagent_upserted",
        run: makeSubagentRun("sub-1", "brain-0", "completed"),
      }),
    );
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "brain_run_upserted",
        run: makeBrainRun("brain-51", 51),
      }),
    );
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "brain_event",
        run_id: "brain-51",
        conversation_id: "c1",
        event: makeBrainEvent("brain-51", 1),
      }),
    );
    expect(getState().brainRuns.some((r) => r.id === "brain-0")).toBe(false);
    expect(getState().brainEvents["brain-0"]).toBeUndefined();
    expect(getState().brainRuns).toHaveLength(MAX_BRAIN_EVENT_RUNS);
  });

  it("keeps unexpanded parent brainRun with active subagent from eviction across >50 runs while still capping its brainEvents at 400", () => {
    const makeBrainRun = (id: string, idx: number): BrainRunView => ({
      id,
      conversation_id: "c1",
      trigger_kind: "chat_message",
      status: "completed",
      resumed: false,
      model: `model-${idx}`,
      thinking_requested: "medium",
      thinking_actual: "medium",
      started_at: new Date(1_700_000_000_000 + idx * 1000).toISOString(),
      finished_at: new Date(1_700_000_000_500 + idx * 1000).toISOString(),
    });

    const makeSubagentRun = (id: string, brainRunId: string): SubagentRunView => ({
      id,
      conversation_id: "c1",
      brain_run_id: brainRunId,
      identity_name: "coder",
      agent_name: "claude",
      preset: "default",
      project_name: "chat",
      cwd: "/tmp/chat",
      mode: "write",
      use_worktree: false,
      title: "background task",
      prompt: "do work",
      model: "claude-sonnet",
      thinking_requested: "medium",
      thinking_actual: "medium",
      status: "running",
      started_at: new Date(1_700_000_000_000).toISOString(),
      updated_at: new Date(1_700_000_000_000).toISOString(),
    });

    // Seed 50 brainRuns + brainEvents where brain-0 is unexpanded but owns an active child subagent.
    const runs: BrainRunView[] = [];
    const events: Record<string, BrainEventView[]> = {};
    for (let i = 0; i < MAX_BRAIN_EVENT_RUNS; i++) {
      runs.unshift(makeBrainRun(`brain-${i}`, i));
      events[`brain-${i}`] = [makeBrainEvent(`brain-${i}`, 1)];
    }
    setActiveBrainRunIds([]);
    setState({
      brainRuns: runs,
      brainEvents: events,
      subagentRuns: [makeSubagentRun("sub-active", "brain-0")],
    });

    // Deliver 600 events to the unexpanded parent run brain-0:
    // it must be capped at MAX_EVENTS_PER_BRAIN_RUN (400), keeping the latest 400 (seq 201..600).
    for (let seq = 2; seq <= 600; seq++) {
      setState((s) =>
        applyLocalHostEvent(s, {
          type: "brain_event",
          run_id: "brain-0",
          conversation_id: "c1",
          event: makeBrainEvent("brain-0", seq),
        }),
      );
    }
    expect(getState().brainEvents["brain-0"]).toHaveLength(MAX_EVENTS_PER_BRAIN_RUN);
    expect(getState().brainEvents["brain-0"][0].seq).toBe(201);
    expect(getState().brainEvents["brain-0"][MAX_EVENTS_PER_BRAIN_RUN - 1].seq).toBe(600);

    // Push 55 more runs (> MAX_BRAIN_EVENT_RUNS): brain-0 must STILL NOT be evicted
    // because its child subagent is active, and its events stay capped at 400.
    for (let i = MAX_BRAIN_EVENT_RUNS; i < MAX_BRAIN_EVENT_RUNS + 55; i++) {
      setState((s) =>
        applyLocalHostEvent(s, {
          type: "brain_run_upserted",
          run: makeBrainRun(`brain-${i}`, i),
        }),
      );
      setState((s) =>
        applyLocalHostEvent(s, {
          type: "brain_event",
          run_id: `brain-${i}`,
          conversation_id: "c1",
          event: makeBrainEvent(`brain-${i}`, 1),
        }),
      );
    }
    expect(getState().brainRuns).toHaveLength(MAX_BRAIN_EVENT_RUNS);
    expect(getState().brainRuns.some((r) => r.id === "brain-0")).toBe(true);
    expect(getState().brainEvents["brain-0"]).toHaveLength(MAX_EVENTS_PER_BRAIN_RUN);
    expect(getState().brainEvents["brain-0"][0].seq).toBe(201);
  });

  it("merges detail snapshots with live turns/events by ID/seq and drops stale request-generation write-backs", () => {
    // --- 1. Subagent detail snapshot merges with live turns received while request was in flight ---
    setActiveSubagentRunId("run-live");
    const subGen1 = nextSubagentDetailRequestGen();

    // Live turn seq 3 updates an existing streaming turn id (newer updated_at + settled status),
    // and live turn seq 4 arrives while getSubagentDetail is still in flight.
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "subagent_turn",
        run_id: "run-live",
        turn: {
          ...makeTurn("run-live", 3),
          status: "completed",
          payload: { text: "final live answer" },
          updated_at: "2026-01-01T00:00:10.000Z",
        },
      }),
    );
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "subagent_turn",
        run_id: "run-live",
        turn: {
          ...makeTurn("run-live", 4),
          payload: { text: "brand new live turn" },
          updated_at: "2026-01-01T00:00:11.000Z",
        },
      }),
    );

    // Snapshot returns older turns 1..3 (where turn 3 was still streaming in snapshot).
    const appliedSub = setSubagentTurnsDetail(
      "run-live",
      [
        makeTurn("run-live", 1),
        makeTurn("run-live", 2),
        {
          ...makeTurn("run-live", 3),
          status: "streaming",
          payload: { text: "partial" },
          updated_at: "2026-01-01T00:00:05.000Z",
        },
      ],
      { requestGen: subGen1 },
    );
    expect(appliedSub).toBe(true);
    const mergedSub = getState().subagentTurns["run-live"];
    expect(mergedSub.map((t) => t.seq)).toEqual([1, 2, 3, 4]);
    expect(mergedSub[2].status).toBe("completed");
    expect(mergedSub[2].payload.text).toBe("final live answer");
    expect(mergedSub[3].payload.text).toBe("brand new live turn");

    // Switching away to run-other invalidates subGen1; a late response for run-live must be ignored.
    setActiveSubagentRunId("run-other");
    const staleSub = setSubagentTurnsDetail(
      "run-live",
      [makeTurn("run-live", 99)],
      { requestGen: subGen1 },
    );
    expect(staleSub).toBe(false);
    expect(getState().subagentTurns["run-live"].map((t) => t.seq)).toEqual([1, 2, 3, 4]);

    // --- 2. Direct-session detail snapshot merges with live turns and rejects switched-away / superseded requests ---
    setActiveDirectSessionId("ds-a");
    const dsGen1 = nextDirectDetailRequestGen();

    // Live turn seq 2 arrives while getDirectTurns("ds-a") is in flight.
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "direct_turn",
        session_id: "ds-a",
        turn: {
          ...makeTurn("ds-a", 2),
          payload: { text: "live direct turn" },
          updated_at: "2026-01-01T00:00:12.000Z",
        },
      }),
    );

    const appliedDs = setDirectTurnsDetail("ds-a", [makeTurn("ds-a", 1)], { requestGen: dsGen1 });
    expect(appliedDs).toBe(true);
    expect(getState().directTurns["ds-a"].map((t) => t.seq)).toEqual([1, 2]);

    // Start a newer request for ds-a, then switch away to ds-b and delete ds-a's cache:
    const dsGen2 = nextDirectDetailRequestGen();
    setActiveDirectSessionId("ds-b");
    setState((cur) => {
      const next = { ...cur.directTurns };
      delete next["ds-a"];
      return { directTurns: next };
    });

    // Late response for ds-a (dsGen2) must NOT resurrect ds-a in directTurns.
    const staleDs = setDirectTurnsDetail("ds-a", [makeTurn("ds-a", 1)], { requestGen: dsGen2 });
    expect(staleDs).toBe(false);
    expect(getState().directTurns["ds-a"]).toBeUndefined();

    // Even when still on ds-b, an older generation for ds-b is rejected once a newer generation starts.
    const dsBGenOld = nextDirectDetailRequestGen();
    const dsBGenNew = nextDirectDetailRequestGen();
    expect(setDirectTurnsDetail("ds-b", [makeTurn("ds-b", 1)], { requestGen: dsBGenOld })).toBe(
      false,
    );
    expect(getState().directTurns["ds-b"]).toBeUndefined();
    expect(setDirectTurnsDetail("ds-b", [makeTurn("ds-b", 1)], { requestGen: dsBGenNew })).toBe(
      true,
    );
    expect(getState().directTurns["ds-b"].map((t) => t.seq)).toEqual([1]);

    // --- 3. Brain-events detail snapshot merges with live events and respects requestGen ---
    const makeBrainEv = (runId: string, seq: number): BrainEventView => ({
      id: seq,
      run_id: runId,
      conversation_id: "c1",
      seq,
      kind: "thought",
      payload: { text: `step-${seq}` },
      created_at: new Date(1_700_000_000_000 + seq * 1000).toISOString(),
    });
    setActiveBrainRunIds(["brain-live"]);
    const brainGen = nextBrainDetailRequestGen();
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "brain_event",
        run_id: "brain-live",
        conversation_id: "c1",
        event: makeBrainEv("brain-live", 3),
      }),
    );
    expect(
      setBrainEventsDetail(
        "brain-live",
        [makeBrainEv("brain-live", 1), makeBrainEv("brain-live", 2)],
        { requestGen: brainGen },
      ),
    ).toBe(true);
    expect(getState().brainEvents["brain-live"].map((e) => e.seq)).toEqual([1, 2, 3]);

    // Collapsing brain-live rejects stale brain detail write-back.
    setActiveBrainRunIds([]);
    expect(
      setBrainEventsDetail("brain-live", [makeBrainEv("brain-live", 99)], {
        requestGen: brainGen,
      }),
    ).toBe(false);
    expect(getState().brainEvents["brain-live"].map((e) => e.seq)).toEqual([1, 2, 3]);
  });

  it("compares updated_at with full sub-millisecond precision without using text length", () => {
    // Direct helper checks: sub-millisecond ordering and timezone offset equivalence.
    expect(
      compareRfc3339("2026-01-01T00:00:00.100900Z", "2026-01-01T00:00:00.100100Z"),
    ).toBe(1);
    expect(
      compareRfc3339("2026-01-01T00:00:00.100100Z", "2026-01-01T00:00:00.100900Z"),
    ).toBe(-1);
    expect(
      compareRfc3339("2026-01-01T08:00:00.100900+08:00", "2026-01-01T00:00:00.100100Z"),
    ).toBe(1);
    expect(
      compareRfc3339("2026-01-01T00:00:00.100Z", "2026-01-01T00:00:00.100000000Z"),
    ).toBe(0);
    expect(compareRfc3339("not-a-date", "2026-01-01T00:00:00.100Z")).toBeNull();

    // 1. Cached streaming turn at .100100Z with longer stale text vs detail snapshot
    //    streaming turn at .100900Z with shorter complete text -> snapshot wins.
    setActiveDirectSessionId("ds-subms");
    const gen1 = nextDirectDetailRequestGen();
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "direct_turn",
        session_id: "ds-subms",
        turn: {
          ...makeTurn("ds-subms", 1),
          status: "streaming",
          payload: { text: "stale longer streaming text before text_end replacement" },
          updated_at: "2026-01-01T00:00:00.100100Z",
        },
      }),
    );

    const applied1 = setDirectTurnsDetail(
      "ds-subms",
      [
        {
          ...makeTurn("ds-subms", 1),
          status: "streaming",
          payload: { text: "short final text" },
          updated_at: "2026-01-01T00:00:00.100900Z",
        },
      ],
      { requestGen: gen1 },
    );
    expect(applied1).toBe(true);
    expect(getState().directTurns["ds-subms"][0].payload.text).toBe("short final text");
    expect(getState().directTurns["ds-subms"][0].updated_at).toBe("2026-01-01T00:00:00.100900Z");

    // 2. Newer live streaming turn at .100900Z (with shorter text) beats an older
    //    snapshot at .100100Z (with longer text).
    setActiveSubagentRunId("run-subms");
    const subGen = nextSubagentDetailRequestGen();
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "subagent_turn",
        run_id: "run-subms",
        turn: {
          ...makeTurn("run-subms", 1),
          status: "streaming",
          payload: { text: "newer shorter live text" },
          updated_at: "2026-01-01T00:00:00.100900Z",
        },
      }),
    );

    const applied2 = setSubagentTurnsDetail(
      "run-subms",
      [
        {
          ...makeTurn("run-subms", 1),
          status: "streaming",
          payload: { text: "older snapshot turn with much longer stale streaming text" },
          updated_at: "2026-01-01T00:00:00.100100Z",
        },
      ],
      { requestGen: subGen },
    );
    expect(applied2).toBe(true);
    expect(getState().subagentTurns["run-subms"][0].payload.text).toBe("newer shorter live text");
    expect(getState().subagentTurns["run-subms"][0].updated_at).toBe("2026-01-01T00:00:00.100900Z");

    // 3. Identical full-precision timestamps + identical status: prefers incoming snapshot
    //    deterministically without comparing text length.
    const gen2 = nextDirectDetailRequestGen();
    const applied3 = setDirectTurnsDetail(
      "ds-subms",
      [
        {
          ...makeTurn("ds-subms", 1),
          status: "streaming",
          payload: { text: "tie" },
          updated_at: "2026-01-01T00:00:00.100900Z",
        },
      ],
      { requestGen: gen2 },
    );
    expect(applied3).toBe(true);
    expect(getState().directTurns["ds-subms"][0].payload.text).toBe("tie");
  });

  it("merges subagent run metadata by updated_at so late stale detail never regresses a completed run", async () => {
    const makeRun = (
      id: string,
      status: SubagentRunView["status"],
      updatedAt: string,
      extra?: Partial<SubagentRunView>,
    ): SubagentRunView => ({
      id,
      conversation_id: "conv-race",
      brain_run_id: "brain-race",
      identity_name: "coder",
      agent_name: "Codex",
      preset: "codex",
      project_name: "chat",
      cwd: "/tmp/chat",
      mode: "read",
      use_worktree: false,
      title: `task-${id}`,
      prompt: "run checks",
      model: "gpt-5",
      thinking_requested: "medium",
      thinking_actual: "medium",
      status,
      started_at: "2026-01-01T00:00:00.000000Z",
      updated_at: updatedAt,
      ...extra,
    });

    // 1. Direct helper checks: newer updated_at wins (including sub-ms), equal-timestamp
    //    tie prefers terminal status, and no-op merge preserves reference identity.
    const runningOld = makeRun("run-1", "running", "2026-01-01T00:00:01.100100Z");
    const completedNew = makeRun("run-1", "completed", "2026-01-01T00:00:01.100900Z", {
      finished_at: "2026-01-01T00:00:01.100900Z",
      summary: "all checks passed",
    });
    const mergedNewer = mergeSubagentRuns([completedNew], [runningOld]);
    expect(mergedNewer).toEqual([completedNew]);
    // Unchanged reference when incoming is strictly stale
    const prevArr = [completedNew];
    expect(mergeSubagentRuns(prevArr, [runningOld])).toBe(prevArr);

    // Equal timestamp tie: terminal beats active
    const runningTie = makeRun("run-tie", "running", "2026-01-01T00:00:02.000000Z");
    const completedTie = makeRun("run-tie", "completed", "2026-01-01T00:00:02.000000Z", {
      finished_at: "2026-01-01T00:00:02.000000Z",
    });
    expect(mergeSubagentRuns([completedTie], [runningTie])[0].status).toBe("completed");
    expect(mergeSubagentRuns([runningTie], [completedTie])[0].status).toBe("completed");

    // 2. Live host push events (subagent_upserted & applySubagentStreamEvent) enforce monotonic
    //    `status_rev`:
    //    - Sequential approval transitions advance cleanly (rev 1 -> 2 -> 3 -> 4), even if clocks skew.
    //    - Out-of-order late `running` (rev 4) arriving after `completed` (rev 5) is rejected.
    //    - Follow-up restart (rev 6, status="running") after `completed` (rev 5) is accepted,
    //      while a delayed `completed` (rev 5) cannot regress the follow-up.
    const step1Running = makeRun("run-seq-appr", "running", "2026-01-01T00:00:01.000000Z", {
      status_rev: 1,
    });
    const step2Waiting1 = makeRun(
      "run-seq-appr",
      "waiting_approval",
      "2026-01-01T00:00:02.000000Z",
      { status_rev: 2 },
    );
    const step3ResumedRunning = makeRun(
      "run-seq-appr",
      "running",
      "2026-01-01T00:00:03.000000Z",
      { status_rev: 3 },
    );
    // Even if updated_at were skewed backward, higher status_rev still applies cleanly
    const step4Waiting2 = makeRun(
      "run-seq-appr",
      "waiting_approval",
      "2026-01-01T00:00:01.500000Z",
      { status_rev: 4 },
    );
    const step5ResumedRunningLate = makeRun(
      "run-seq-appr",
      "running",
      "2026-01-01T00:00:04.000000Z",
      { status_rev: 5 },
    );
    const step6Completed = makeRun("run-seq-appr", "completed", "2026-01-01T00:00:05.000000Z", {
      status_rev: 6,
      finished_at: "2026-01-01T00:00:05.000000Z",
      summary: "done",
    });
    const step7FollowupRunning = makeRun(
      "run-seq-appr",
      "running",
      "2026-01-01T00:00:06.000000Z",
      { status_rev: 7, finished_at: null },
    );

    setState((s) =>
      applyLocalHostEvent(s, { type: "subagent_upserted", run: step1Running }),
    );
    expect(getState().subagentRuns.find((r) => r.id === "run-seq-appr")?.status).toBe("running");

    setState((s) =>
      applyLocalHostEvent(s, { type: "subagent_upserted", run: step2Waiting1 }),
    );
    expect(getState().subagentRuns.find((r) => r.id === "run-seq-appr")?.status).toBe(
      "waiting_approval",
    );

    setState((s) =>
      applyLocalHostEvent(s, { type: "subagent_upserted", run: step3ResumedRunning }),
    );
    expect(getState().subagentRuns.find((r) => r.id === "run-seq-appr")?.status).toBe("running");

    setState((s) =>
      applyLocalHostEvent(s, { type: "subagent_upserted", run: step4Waiting2 }),
    );
    expect(getState().subagentRuns.find((r) => r.id === "run-seq-appr")?.status).toBe(
      "waiting_approval",
    );

    // Completion (rev 6) arrives before the preempted approval waiter's running (rev 5)
    setState((s) =>
      applyLocalHostEvent(s, { type: "subagent_upserted", run: step6Completed }),
    );
    expect(getState().subagentRuns.find((r) => r.id === "run-seq-appr")?.status).toBe("completed");

    // Late approval-waiter running (rev 5) must NOT regress completed (rev 6)
    const beforeLateRunning = getState().subagentRuns;
    setState((s) =>
      applyLocalHostEvent(s, { type: "subagent_upserted", run: step5ResumedRunningLate }),
    );
    expect(getState().subagentRuns).toBe(beforeLateRunning);
    expect(getState().subagentRuns.find((r) => r.id === "run-seq-appr")?.status).toBe("completed");

    // Follow-up restart (rev 7) must transition completed -> running cleanly
    setState((s) =>
      applyLocalHostEvent(s, { type: "subagent_upserted", run: step7FollowupRunning }),
    );
    expect(getState().subagentRuns.find((r) => r.id === "run-seq-appr")?.status).toBe("running");
    expect(getState().subagentRuns.find((r) => r.id === "run-seq-appr")?.status_rev).toBe(7);

    // Stale completed (rev 6) from the prior execution must NOT overwrite follow-up (rev 7)
    setState((s) =>
      applyLocalHostEvent(s, { type: "subagent_upserted", run: step6Completed }),
    );
    expect(getState().subagentRuns.find((r) => r.id === "run-seq-appr")?.status).toBe("running");

    // Same sequential approvals, out-of-order completed -> late running rejection, and follow-up
    // over remote WS subagent_stream
    const streamRunId = "run-seq-stream";
    setState((s) =>
      applySubagentStreamEvent(s, streamRunId, {
        run: makeRun(streamRunId, "running", "2026-01-01T00:00:01.000000Z", { status_rev: 1 }),
      }),
    );
    setState((s) =>
      applySubagentStreamEvent(s, streamRunId, {
        run: makeRun(streamRunId, "waiting_approval", "2026-01-01T00:00:02.000000Z", {
          status_rev: 2,
        }),
      }),
    );
    setState((s) =>
      applySubagentStreamEvent(s, streamRunId, {
        run: makeRun(streamRunId, "running", "2026-01-01T00:00:03.000000Z", { status_rev: 3 }),
      }),
    );
    setState((s) =>
      applySubagentStreamEvent(s, streamRunId, {
        run: makeRun(streamRunId, "waiting_approval", "2026-01-01T00:00:01.500000Z", {
          status_rev: 4,
        }),
      }),
    );
    expect(getState().subagentRuns.find((r) => r.id === streamRunId)?.status).toBe(
      "waiting_approval",
    );

    // Remote done (rev 6) arrives before late run_status=running (rev 5)
    setState((s) =>
      applySubagentStreamEvent(s, streamRunId, {
        kind: "done",
        run: makeRun(streamRunId, "completed", "2026-01-01T00:00:05.000000Z", {
          status_rev: 6,
          finished_at: "2026-01-01T00:00:05.000000Z",
        }),
      }),
    );
    setState((s) =>
      applySubagentStreamEvent(s, streamRunId, {
        kind: "run_status",
        run: makeRun(streamRunId, "running", "2026-01-01T00:00:04.000000Z", { status_rev: 5 }),
      }),
    );
    expect(getState().subagentRuns.find((r) => r.id === streamRunId)?.status).toBe("completed");

    // Remote follow-up (rev 7) starts cleanly
    setState((s) =>
      applySubagentStreamEvent(s, streamRunId, {
        kind: "run_status",
        run: makeRun(streamRunId, "running", "2026-01-01T00:00:06.000000Z", {
          status_rev: 7,
          finished_at: null,
        }),
      }),
    );
    expect(getState().subagentRuns.find((r) => r.id === streamRunId)?.status).toBe("running");

    // 3. Component-level SubagentDrawer race:
    //    Drawer opens on run-drawer and starts a slow getSubagentDetail; before it resolves,
    //    WS delivers subagent_upserted marking run-drawer as completed; then the stale detail
    //    response arrives with status="running" and older updated_at.
    const staleDetailRun = makeRun("run-drawer", "running", "2026-01-01T00:00:05.000000Z");
    const completedLiveRun = makeRun("run-drawer", "completed", "2026-01-01T00:00:10.000000Z", {
      finished_at: "2026-01-01T00:00:10.000000Z",
      summary: "completed via ws",
    });
    setState({ subagentRuns: [staleDetailRun] });

    let resolveDetail!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
    const detailPromise = new Promise<{ run: SubagentRunView; turns: AcpTurn[] }>((resolve) => {
      resolveDetail = resolve;
    });
    const listSpy = vi
      .spyOn(supervisorsApi, "listSubagents")
      .mockResolvedValue({ host_online: true, runs: [staleDetailRun] });
    const detailSpy = vi
      .spyOn(supervisorsApi, "getSubagentDetail")
      .mockReturnValue(detailPromise);

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root: Root = createRoot(host);
    try {
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={{
              bot_user_id: "bot-sup-1",
              username: "sup_bot",
              display_name: "Supervisor",
              host_id: "host-remote-1",
              host_name: "Remote Host",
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
              created_at: "2026-01-01T00:00:00Z",
              updated_at: "2026-01-01T00:00:00Z",
            }}
            conversationId="conv-race"
            hostId="host-remote-1"
            initialRunId="run-drawer"
            onClose={() => {}}
          />,
        );
      });

      // WS completion event arrives while getSubagentDetail is still in flight
      await act(async () => {
        setState((s) =>
          applyLocalHostEvent(s, {
            type: "subagent_upserted",
            run: completedLiveRun,
          }),
        );
      });
      expect(getState().subagentRuns.find((r) => r.id === "run-drawer")?.status).toBe("completed");

      // Slow detail response arrives with older "running" metadata
      await act(async () => {
        resolveDetail({
          run: staleDetailRun,
          turns: [makeTurn("run-drawer", 1)],
        });
        await Promise.resolve();
      });

      const finalRun = getState().subagentRuns.find((r) => r.id === "run-drawer");
      expect(finalRun?.status).toBe("completed");
      expect(finalRun?.updated_at).toBe("2026-01-01T00:00:10.000000Z");
      expect(finalRun?.summary).toBe("completed via ws");
      // Turns from the detail response were still merged cleanly
      expect(getState().subagentTurns["run-drawer"]?.map((t) => t.seq)).toEqual([1]);

      // 4. Reverse race on the same mounted SubagentDrawer:
      //    HTTP detail snapshot returns `completed` (t4) first, followed by older queued WS
      //    `waiting_approval` (t2) and `running` (t3) frames -> must stay `completed`;
      //    then a subsequent follow-up with newer `updated_at` (t5 > t4) transitions cleanly
      //    back to `running`.
      const detailCompletedT4 = makeRun("run-drawer-rev", "completed", "2026-01-01T00:00:04.000000Z", {
        finished_at: "2026-01-01T00:00:04.000000Z",
        summary: "completed via http detail",
      });
      const queuedWaitingT2 = makeRun(
        "run-drawer-rev",
        "waiting_approval",
        "2026-01-01T00:00:02.000000Z",
      );
      const queuedRunningT3 = makeRun("run-drawer-rev", "running", "2026-01-01T00:00:03.000000Z");
      const followupRunningT5 = makeRun("run-drawer-rev", "running", "2026-01-01T00:00:05.000000Z", {
        finished_at: null,
      });

      listSpy.mockResolvedValue({ host_online: true, runs: [detailCompletedT4] });
      detailSpy.mockResolvedValue({
        run: detailCompletedT4,
        turns: [makeTurn("run-drawer-rev", 1)],
      });

      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={{
              bot_user_id: "bot-sup-1",
              username: "sup_bot",
              display_name: "Supervisor",
              host_id: "host-remote-1",
              host_name: "Remote Host",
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
              created_at: "2026-01-01T00:00:00Z",
              updated_at: "2026-01-01T00:00:00Z",
            }}
            conversationId="conv-race"
            hostId="host-remote-1"
            initialRunId="run-drawer-rev"
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === "run-drawer-rev")?.status).toBe(
        "completed",
      );

      // Older queued WS frames arrive after HTTP completed snapshot via both local & stream paths
      await act(async () => {
        setState((s) =>
          applyLocalHostEvent(s, { type: "subagent_upserted", run: queuedWaitingT2 }),
        );
        setState((s) =>
          applySubagentStreamEvent(s, "run-drawer-rev", {
            kind: "run_status",
            run: queuedRunningT3,
          }),
        );
      });
      const afterStaleWs = getState().subagentRuns.find((r) => r.id === "run-drawer-rev");
      expect(afterStaleWs?.status).toBe("completed");
      expect(afterStaleWs?.updated_at).toBe("2026-01-01T00:00:04.000000Z");

      // Subsequent follow-up with newer updated_at (t5 > t4) transitions cleanly back to running
      await act(async () => {
        setState((s) =>
          applyLocalHostEvent(s, { type: "subagent_upserted", run: followupRunningT5 }),
        );
      });
      const afterFollowup = getState().subagentRuns.find((r) => r.id === "run-drawer-rev");
      expect(afterFollowup?.status).toBe("running");
      expect(afterFollowup?.updated_at).toBe("2026-01-01T00:00:05.000000Z");
    } finally {
      await act(async () => {
        root.unmount();
      });
      host.remove();
      listSpy.mockRestore();
      detailSpy.mockRestore();
    }
  });

  it("handles legacy-host subagent frames without status_rev across sequential approvals while keeping completed runs sticky", async () => {
    const makeLegacyRun = (
      id: string,
      status: SubagentRunView["status"],
      updatedAt: string,
      extra: Partial<SubagentRunView> = {},
    ): SubagentRunView => ({
      id,
      conversation_id: "conv-legacy",
      identity_id: "id-1",
      identity_name: "coder",
      agent_name: "Codex",
      preset: "codex",
      project_name: "chat",
      cwd: "/tmp/chat",
      mode: "read",
      use_worktree: false,
      title: `task-${id}`,
      prompt: "run sequential tools",
      model: "gpt-5",
      thinking_requested: "medium",
      thinking_actual: "medium",
      status,
      started_at: "2026-01-01T00:00:01.000000Z",
      updated_at: updatedAt,
      ...extra,
    });

    const t1 = "2026-01-01T00:00:01.000000Z";
    const t2 = "2026-01-01T00:00:02.000000Z";
    const t3 = "2026-01-01T00:00:03.000000Z";

    // 1. Non-live async HTTP merge still rejects older waiting_approval (t1) against running (t2).
    const httpRunningT2 = makeLegacyRun("run-legacy-http", "running", t2);
    const httpStaleWaitingT1 = makeLegacyRun("run-legacy-http", "waiting_approval", t1);
    expect(mergeSubagentRuns([httpRunningT2], [httpStaleWaitingT1])[0].status).toBe("running");

    // 2. Upgraded host with status_rev keeps strict status_rev ordering even on live events.
    const revRunning = makeLegacyRun("run-upgraded", "running", t2, { status_rev: 3 });
    const revStaleWaiting = makeLegacyRun("run-upgraded", "waiting_approval", t1, {
      status_rev: 2,
    });
    expect(
      mergeSubagentRuns([revRunning], [revStaleWaiting], { live: true })[0].status,
    ).toBe("running");

    // 3. Mounted SubagentDrawer + live WS (applySubagentStreamEvent) + local host event
    //    (applyLocalHostEvent): sequential approvals on a legacy host without status_rev
    //    (running t1 -> waiting_approval t1 -> running t2 -> waiting_approval t1)
    //    must display waiting_approval ("待审批") on the second approval.
    const runId = "run-legacy-drawer";
    const runningT1 = makeLegacyRun(runId, "running", t1);
    const waiting1T1 = makeLegacyRun(runId, "waiting_approval", t1);
    const runningT2 = makeLegacyRun(runId, "running", t2);
    const waiting2T1 = makeLegacyRun(runId, "waiting_approval", t1);

    setState({ subagentRuns: [runningT1] });

    const listSpy = vi
      .spyOn(supervisorsApi, "listSubagents")
      .mockResolvedValue({ host_online: true, runs: [runningT1] });
    const detailSpy = vi
      .spyOn(supervisorsApi, "getSubagentDetail")
      .mockResolvedValue({ run: runningT1, turns: [makeTurn(runId, 1)] });

    const supervisorProp = {
      bot_user_id: "bot-sup-legacy",
      username: "sup_legacy",
      display_name: "Legacy Supervisor",
      host_id: "host-legacy-1",
      host_name: "Legacy Host",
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
      created_at: "2026-01-01T00:00:00Z",
      updated_at: "2026-01-01T00:00:00Z",
    };

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root: Root = createRoot(host);
    try {
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={runId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });

      // 1st approval via live WS stream
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, runId, { kind: "run_status", run: waiting1T1 }),
        );
      });
      expect(getState().subagentRuns.find((r) => r.id === runId)?.status).toBe("waiting_approval");
      expect(host.textContent).toContain("待审批");

      // Resume running after 1st approval with newer updated_at (t2)
      detailSpy.mockResolvedValueOnce({ run: runningT2, turns: [makeTurn(runId, 1)] });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, runId, { kind: "run_status", run: runningT2 }),
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === runId)?.status).toBe("running");
      expect(getState().subagentRuns.find((r) => r.id === runId)?.updated_at).toBe(t2);
      expect(host.textContent).toContain("运行中");

      // 2nd approval from legacy host carries stale updated_at (t1 < t2) via WS stream
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, runId, { kind: "run_status", run: waiting2T1 }),
        );
      });
      expect(getState().subagentRuns.find((r) => r.id === runId)?.status).toBe("waiting_approval");
      expect(host.textContent).toContain("待审批");

      // Also verify the same legacy transition via applyLocalHostEvent (subagent_upserted)
      const localRunId = "run-legacy-local";
      await act(async () => {
        setState((s) =>
          applyLocalHostEvent(s, {
            type: "subagent_upserted",
            run: makeLegacyRun(localRunId, "running", t2),
          }),
        );
        setState((s) =>
          applyLocalHostEvent(s, {
            type: "subagent_upserted",
            run: makeLegacyRun(localRunId, "waiting_approval", t1),
          }),
        );
      });
      expect(getState().subagentRuns.find((r) => r.id === localRunId)?.status).toBe(
        "waiting_approval",
      );

      // 4. HTTP completed (t3) followed by stale queued legacy WS waiting_approval (t1) or
      //    running (t2) must remain completed ("已完成").
      const completedRunId = "run-legacy-completed";
      const completedT3 = makeLegacyRun(completedRunId, "completed", t3, {
        finished_at: t3,
        summary: "done on legacy host",
      });
      listSpy.mockResolvedValue({ host_online: true, runs: [completedT3] });
      detailSpy.mockResolvedValue({
        run: completedT3,
        turns: [makeTurn(completedRunId, 1)],
      });

      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={completedRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === completedRunId)?.status).toBe(
        "completed",
      );
      expect(host.textContent).toContain("已完成");

      // Stale queued legacy WS waiting_approval (t1) & running (t2) arrive after HTTP completed (t3)
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, completedRunId, {
            kind: "run_status",
            run: makeLegacyRun(completedRunId, "waiting_approval", t1),
          }),
        );
        setState((s) =>
          applyLocalHostEvent(s, {
            type: "subagent_upserted",
            run: makeLegacyRun(completedRunId, "waiting_approval", t1),
          }),
        );
        setState((s) =>
          applySubagentStreamEvent(s, completedRunId, {
            kind: "run_status",
            run: makeLegacyRun(completedRunId, "running", t2),
          }),
        );
      });
      const afterStaleLegacyWs = getState().subagentRuns.find((r) => r.id === completedRunId);
      expect(afterStaleLegacyWs?.status).toBe("completed");
      expect(afterStaleLegacyWs?.updated_at).toBe(t3);
      expect(host.textContent).toContain("已完成");

      // 5. Scenario (a) — Mid-run open on legacy host AFTER approval 1 already resumed:
      //    HTTP detail returns running(t2) before WS subscribes; WS only replays turns
      //    (no historical running(t2) status frame); then a genuine 2nd approval emits
      //    WS waiting_approval(t1) -> UI transitions to "待审批".
      const midRunId = "run-legacy-midrun-open";
      const midRunningT2 = makeLegacyRun(midRunId, "running", t2);
      listSpy.mockResolvedValue({ host_online: true, runs: [midRunningT2] });
      detailSpy.mockResolvedValue({
        run: midRunningT2,
        turns: [{ ...makeTurn(midRunId, 1), updated_at: t1 }],
      });

      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={midRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === midRunId)?.status).toBe("running");
      expect(host.textContent).toContain("运行中");

      // WS subscription replays historical turns (updated_at = t1) without emitting running(t2)
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, midRunId, {
            kind: "turn",
            turn: { ...makeTurn(midRunId, 2), updated_at: t1 },
          }),
        );
      });
      expect(getState().subagentRuns.find((r) => r.id === midRunId)?.status).toBe("running");

      // Genuine 2nd approval arrives on WS with stale legacy updated_at (t1 < t2);
      // host SQLite is now waiting_approval(t1), so silent detail reconciliation confirms it.
      detailSpy.mockResolvedValue({
        run: makeLegacyRun(midRunId, "waiting_approval", t1),
        turns: [{ ...makeTurn(midRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, midRunId, {
            kind: "run_status",
            run: makeLegacyRun(midRunId, "waiting_approval", t1),
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === midRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");

      // 6. Scenario (b) — Stale queued approval frame on an already-subscribed legacy run:
      //    Drawer opened & subscribed at running(t1); approval 1 happens (waiting_approval(t1)
      //    queued on WS) and resumes (running(t2)); HTTP refresh returns running(t2) BEFORE
      //    queued WS waiting_approval(t1) arrives -> queued waiting_approval(t1) is rejected
      //    (drawer stays "运行中") until WS catches up with running(t2), after which a real
      //    2nd approval WS waiting_approval(t1) transitions UI to "待审批".
      const raceRunId = "run-legacy-http-before-ws";
      const raceRunningT1 = makeLegacyRun(raceRunId, "running", t1);
      const raceRunningT2 = makeLegacyRun(raceRunId, "running", t2);
      listSpy.mockResolvedValue({ host_online: true, runs: [raceRunningT1] });
      detailSpy.mockResolvedValue({
        run: raceRunningT1,
        turns: [{ ...makeTurn(raceRunId, 1), updated_at: t1 }],
      });

      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={raceRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === raceRunId)?.status).toBe("running");

      // While already subscribed at t1, HTTP refresh returns running(t2) ahead of queued WS frames
      detailSpy.mockResolvedValue({
        run: raceRunningT2,
        turns: [{ ...makeTurn(raceRunId, 1), updated_at: t1 }],
      });
      const refreshBtn = host.querySelector('button[aria-label="刷新"]') as HTMLButtonElement | null;
      expect(refreshBtn).not.toBeNull();
      await act(async () => {
        refreshBtn!.click();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === raceRunId)?.status).toBe("running");
      expect(getState().subagentRuns.find((r) => r.id === raceRunId)?.updated_at).toBe(t2);
      expect(host.textContent).toContain("运行中");

      // Stale queued WS waiting_approval(t1) from the already-handled 1st approval arrives
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, raceRunId, {
            kind: "run_status",
            run: makeLegacyRun(raceRunId, "waiting_approval", t1),
          }),
        );
      });
      expect(getState().subagentRuns.find((r) => r.id === raceRunId)?.status).toBe("running");
      expect(host.textContent).toContain("运行中");

      // WS catches up with running(t2), then emits a genuine 2nd waiting_approval(t1)
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, raceRunId, {
            kind: "run_status",
            run: makeLegacyRun(raceRunId, "running", t2),
          }),
        );
        setState((s) =>
          applySubagentStreamEvent(s, raceRunId, {
            kind: "run_status",
            run: makeLegacyRun(raceRunId, "waiting_approval", t1),
          }),
        );
      });
      expect(getState().subagentRuns.find((r) => r.id === raceRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");

      // 7. Devin #4852404717 — Immediate WS subscription before HTTP detail resolves:
      //    When HTTP detail is still in flight reading running(rev 1) and the host transitions
      //    to waiting_approval(rev 2) before HTTP returns, SubagentDrawer must already be
      //    subscribed so it receives waiting_approval(rev 2) and does not get stuck on "运行中".
      const gapRunId = "run-immediate-sub-gap";
      const gapRunningRev1 = makeLegacyRun(gapRunId, "running", t1, { status_rev: 1 });
      const gapWaitingRev2 = makeLegacyRun(gapRunId, "waiting_approval", t2, { status_rev: 2 });
      let resolveGapDetail!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      const gapDetailPromise = new Promise<{ run: SubagentRunView; turns: AcpTurn[] }>((resolve) => {
        resolveGapDetail = resolve;
      });
      listSpy.mockResolvedValue({ host_online: true, runs: [gapRunningRev1] });
      detailSpy.mockReturnValue(gapDetailPromise);
      const subSpy = vi.spyOn(wsModule, "subscribeSubagentRun");

      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={gapRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
      });
      // Must have subscribed immediately BEFORE getSubagentDetail resolved
      expect(subSpy).toHaveBeenCalledWith("host-legacy-1", gapRunId, undefined);
      subSpy.mockRestore();

      // While HTTP detail is still in flight, WS delivers waiting_approval (rev 2)
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, gapRunId, {
            kind: "run_status",
            run: gapWaitingRev2,
          }),
        );
      });
      expect(getState().subagentRuns.find((r) => r.id === gapRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");

      // Stale HTTP detail running (rev 1) now resolves -> must NOT regress back to running
      await act(async () => {
        resolveGapDetail({
          run: gapRunningRev1,
          turns: [{ ...makeTurn(gapRunId, 1), updated_at: t1 }],
        });
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === gapRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");

      // 8. Devin #4852515710 — First-ever open on a fresh WS connection:
      //    SubagentDrawer subscribes immediately before HTTP returns running(t2); a stale queued
      //    waiting_approval(t1) arriving after HTTP detail must NOT regress UI back to "待审批".
      const firstOpenRunId = "run-legacy-first-open-stale";
      const firstOpenRunningT2 = makeLegacyRun(firstOpenRunId, "running", t2);
      listSpy.mockResolvedValue({ host_online: true, runs: [firstOpenRunningT2] });
      detailSpy.mockResolvedValue({
        run: firstOpenRunningT2,
        turns: [{ ...makeTurn(firstOpenRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={firstOpenRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === firstOpenRunId)?.status).toBe("running");
      expect(host.textContent).toContain("运行中");

      // Stale queued waiting_approval(t1) arrives on WS while host is actually running(t2)
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, firstOpenRunId, {
            kind: "run_status",
            run: makeLegacyRun(firstOpenRunId, "waiting_approval", t1),
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === firstOpenRunId)?.status).toBe("running");
      expect(host.textContent).toContain("运行中");

      // 9. Devin #4852404726 & #4852515706 — Close & reopen drawer on the SAME WS connection:
      //    (a) Stale queued waiting_approval(t1) from prior subscription while host is running(t2)
      //        must stay "运行中".
      //    (b) Genuine 2nd approval waiting_approval(t1) after host resumed to running(t2) while
      //        drawer was closed (legacy host only replays turns, no running(t2) WS frame) reconciles
      //        via authoritative detail and transitions UI to "待审批".
      const reopenRunId = "run-legacy-reopen-same-ws";
      const reopenRunningT1 = makeLegacyRun(reopenRunId, "running", t1);
      const reopenRunningT2 = makeLegacyRun(reopenRunId, "running", t2);
      const reopenWaitingT1 = makeLegacyRun(reopenRunId, "waiting_approval", t1);
      listSpy.mockResolvedValue({ host_online: true, runs: [reopenRunningT1] });
      detailSpy.mockResolvedValue({
        run: reopenRunningT1,
        turns: [{ ...makeTurn(reopenRunId, 1), updated_at: t1 }],
      });

      // Open drawer first time on this WS connection
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={reopenRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === reopenRunId)?.status).toBe("running");

      // Close drawer (unmount -> unsubscribeSubagentRun on the same WS connection)
      await act(async () => {
        root.render(null);
        await Promise.resolve();
      });

      // Reopen drawer on the SAME WS connection after approval 1 resumed to running(t2) while closed.
      listSpy.mockResolvedValue({ host_online: true, runs: [reopenRunningT2] });
      detailSpy.mockResolvedValue({
        run: reopenRunningT2,
        turns: [{ ...makeTurn(reopenRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={reopenRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === reopenRunId)?.status).toBe("running");
      expect(host.textContent).toContain("运行中");

      // (a) Stale queued waiting_approval(t1) arrives while host is still running(t2) -> MUST stay running
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, reopenRunId, {
            kind: "run_status",
            run: reopenWaitingT1,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === reopenRunId)?.status).toBe("running");
      expect(host.textContent).toContain("运行中");

      // (b) Genuine 2nd approval waiting_approval(t1) arrives after host actually entered waiting_approval(t1)
      //     (legacy host did NOT re-send running(t2) on resubscribe) -> silent reconcile confirms waiting_approval
      detailSpy.mockResolvedValue({
        run: reopenWaitingT1,
        turns: [{ ...makeTurn(reopenRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, reopenRunId, {
            kind: "run_status",
            run: reopenWaitingT1,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === reopenRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");

      // 9. Codex P2 — Terminal status (completed / cancelled) occurring between detail read
      //    and host subscription: initial HTTP detail sees running(rev 1), then host pushes
      //    authoritative run_status snapshot on subagent_subscribe with completed/cancelled(rev 2),
      //    so the drawer does not remain stuck on "运行中".
      for (const [termRunId, termStatus, expectedLabel] of [
        ["run-terminal-completed-window", "completed", "已完成"],
        ["run-terminal-cancelled-window", "cancelled", "已取消"],
      ] as const) {
        const termRunningRev1 = makeLegacyRun(termRunId, "running", t1, { status_rev: 1 });
        const termFinalRev2 = makeLegacyRun(termRunId, termStatus, t2, {
          status_rev: 2,
          finished_at: t2,
        });
        listSpy.mockResolvedValue({ host_online: true, runs: [termRunningRev1] });
        detailSpy.mockResolvedValue({
          run: termRunningRev1,
          turns: [{ ...makeTurn(termRunId, 1), updated_at: t1 }],
        });
        await act(async () => {
          root.render(
            <SubagentDrawer
              supervisor={supervisorProp}
              conversationId="conv-legacy"
              hostId="host-legacy-1"
              initialRunId={termRunId}
              onClose={() => {}}
            />,
          );
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(getState().subagentRuns.find((r) => r.id === termRunId)?.status).toBe("running");
        expect(host.textContent).toContain("运行中");

        // Host responds to subagent_subscribe with the authoritative terminal run_status snapshot
        await act(async () => {
          setState((s) =>
            applySubagentStreamEvent(s, termRunId, {
              kind: "run_status",
              status: termStatus,
              run: termFinalRev2,
            }),
          );
        });
        expect(getState().subagentRuns.find((r) => r.id === termRunId)?.status).toBe(termStatus);
        expect(host.textContent).toContain(expectedLabel);
      }

      // 10. Devin #4852652375 — Manual refresh (loadRunDetail) in-flight when a legacy
      //     waiting_approval triggers reconcileLegacyApproval must still clear loading and
      //     re-enable the Refresh ("刷新") button once both HTTP responses resolve.
      const fgRaceRunId = "run-legacy-fg-loading-race";
      const fgRunningT2 = makeLegacyRun(fgRaceRunId, "running", t2);
      const fgWaitingT1 = makeLegacyRun(fgRaceRunId, "waiting_approval", t1);
      listSpy.mockResolvedValue({ host_online: true, runs: [fgRunningT2] });
      detailSpy.mockResolvedValue({
        run: fgRunningT2,
        turns: [{ ...makeTurn(fgRaceRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={fgRaceRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      const fgRefreshBtn = host.querySelector(
        'button[aria-label="刷新"]',
      ) as HTMLButtonElement | null;
      expect(fgRefreshBtn).not.toBeNull();
      expect(fgRefreshBtn!.disabled).toBe(false);

      // Start manual refresh whose HTTP detail stays in-flight
      let resolveManualDetail!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      let resolveReconcileDetail!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      const manualDetailPromise = new Promise<{ run: SubagentRunView; turns: AcpTurn[] }>(
        (resolve) => {
          resolveManualDetail = resolve;
        },
      );
      const reconcileDetailPromise = new Promise<{ run: SubagentRunView; turns: AcpTurn[] }>(
        (resolve) => {
          resolveReconcileDetail = resolve;
        },
      );
      detailSpy
        .mockReturnValueOnce(manualDetailPromise)
        .mockReturnValueOnce(reconcileDetailPromise);

      await act(async () => {
        fgRefreshBtn!.click();
        await Promise.resolve();
      });
      expect(fgRefreshBtn!.disabled).toBe(true);

      // While manual refresh is in-flight, legacy waiting_approval(t1) triggers silent reconcile
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, fgRaceRunId, {
            kind: "run_status",
            run: fgWaitingT1,
          }),
        );
        await Promise.resolve();
      });

      // Both HTTP responses resolve (manual refresh + silent reconcile)
      await act(async () => {
        resolveManualDetail({
          run: fgRunningT2,
          turns: [{ ...makeTurn(fgRaceRunId, 1), updated_at: t1 }],
        });
        resolveReconcileDetail({
          run: fgRunningT2,
          turns: [{ ...makeTurn(fgRaceRunId, 1), updated_at: t1 }],
        });
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(fgRefreshBtn!.disabled).toBe(false);

      // 11. Devin #4852652380 — A 2nd legacy waiting_approval(t1) arriving while the first
      //     reconcileLegacyApproval (returning running(t2)) is still in-flight must queue one
      //     follow-up reconcile that fetches waiting_approval(t1) and updates UI to "待审批".
      const queueRunId = "run-legacy-reconcile-queued";
      const queueRunningT2 = makeLegacyRun(queueRunId, "running", t2);
      const queueWaitingT1 = makeLegacyRun(queueRunId, "waiting_approval", t1);
      listSpy.mockResolvedValue({ host_online: true, runs: [queueRunningT2] });
      detailSpy.mockResolvedValue({
        run: queueRunningT2,
        turns: [{ ...makeTurn(queueRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={queueRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === queueRunId)?.status).toBe("running");
      expect(host.textContent).toContain("运行中");

      // 1st stale queued waiting_approval(t1) triggers reconcile #1 (in-flight, will return running(t2))
      let resolveFirstReconcile!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      const firstReconcilePromise = new Promise<{ run: SubagentRunView; turns: AcpTurn[] }>(
        (resolve) => {
          resolveFirstReconcile = resolve;
        },
      );
      detailSpy
        .mockReturnValueOnce(firstReconcilePromise)
        .mockResolvedValueOnce({
          run: queueWaitingT1,
          turns: [{ ...makeTurn(queueRunId, 1), updated_at: t1 }],
        });

      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, queueRunId, {
            kind: "run_status",
            run: queueWaitingT1,
          }),
        );
        await Promise.resolve();
      });

      // While reconcile #1 is still in-flight, genuine 2nd waiting_approval(t1) arrives on WS
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, queueRunId, {
            kind: "run_status",
            run: queueWaitingT1,
          }),
        );
        await Promise.resolve();
      });

      // Reconcile #1 now resolves with running(t2) -> must automatically trigger follow-up
      // reconcile #2 which fetches waiting_approval(t1) and updates UI to "待审批"
      await act(async () => {
        resolveFirstReconcile({
          run: queueRunningT2,
          turns: [{ ...makeTurn(queueRunId, 1), updated_at: t1 }],
        });
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === queueRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");

      // 12. Devin #4852708957 — Queued follow-up reconcileLegacyApproval rejecting with 503
      //     while a foreground manual refresh (loadRunDetail) is in-flight must NOT invalidate
      //     the foreground refresh's shared detail request generation; when the manual refresh
      //     resolves with completed + a new turn, UI must show "已完成", display the new turn,
      //     and re-enable "刷新".
      const race503RunId = "run-legacy-queued-reconcile-503";
      const race503RunningT2 = makeLegacyRun(race503RunId, "running", t2);
      const race503WaitingT1 = makeLegacyRun(race503RunId, "waiting_approval", t1);
      const race503CompletedT3 = makeLegacyRun(race503RunId, "completed", t3, {
        finished_at: t3,
      });
      const race503NewTurn: AcpTurn = {
        ...makeTurn(race503RunId, 2),
        payload: { text: "manual refresh final output" },
        updated_at: t3,
      };
      listSpy.mockResolvedValue({ host_online: true, runs: [race503RunningT2] });
      detailSpy.mockResolvedValue({
        run: race503RunningT2,
        turns: [{ ...makeTurn(race503RunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={race503RunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === race503RunId)?.status).toBe("running");
      expect(host.textContent).toContain("运行中");

      const race503RefreshBtn = host.querySelector(
        'button[aria-label="刷新"]',
      ) as HTMLButtonElement | null;
      expect(race503RefreshBtn).not.toBeNull();
      expect(race503RefreshBtn!.disabled).toBe(false);

      // Prepare controlled HTTP responses in call order:
      // 1) First reconcileLegacyApproval (in-flight)
      // 2) Foreground manual refresh loadRunDetail (in-flight)
      // 3) Queued second reconcileLegacyApproval (rejects with 503)
      let resolveReconcile1!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      let resolveManualRefresh!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      let rejectReconcile2!: (err: Error) => void;
      const reconcile1Promise = new Promise<{ run: SubagentRunView; turns: AcpTurn[] }>(
        (resolve) => {
          resolveReconcile1 = resolve;
        },
      );
      const manualRefreshPromise = new Promise<{ run: SubagentRunView; turns: AcpTurn[] }>(
        (resolve) => {
          resolveManualRefresh = resolve;
        },
      );
      const reconcile2Promise = new Promise<{ run: SubagentRunView; turns: AcpTurn[] }>(
        (_resolve, reject) => {
          rejectReconcile2 = reject;
        },
      );
      detailSpy
        .mockReturnValueOnce(reconcile1Promise)
        .mockReturnValueOnce(manualRefreshPromise)
        .mockReturnValueOnce(reconcile2Promise);

      // Step 1: First legacy waiting_approval starts reconcile #1 (in-flight)
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, race503RunId, {
            kind: "run_status",
            run: race503WaitingT1,
          }),
        );
        await Promise.resolve();
      });

      // Step 1b: Second legacy waiting_approval arrives while reconcile #1 is in-flight -> queues reconcilePendingRef
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, race503RunId, {
            kind: "run_status",
            run: race503WaitingT1,
          }),
        );
        await Promise.resolve();
      });

      // Step 2: User clicks "刷新" (starts foreground loadRunDetail)
      await act(async () => {
        race503RefreshBtn!.click();
        await Promise.resolve();
      });
      expect(race503RefreshBtn!.disabled).toBe(true);

      // Step 3: First reconcile finishes -> triggers queued second silent reconcile, which rejects with 503
      await act(async () => {
        resolveReconcile1({
          run: race503RunningT2,
          turns: [{ ...makeTurn(race503RunId, 1), updated_at: t1 }],
        });
        await Promise.resolve();
        await Promise.resolve();
        rejectReconcile2(new Error("HTTP 503: host send queue busy"));
        await Promise.resolve();
        await Promise.resolve();
      });

      // Step 4: Foreground manual refresh resolves with completed + new turn
      await act(async () => {
        resolveManualRefresh({
          run: race503CompletedT3,
          turns: [{ ...makeTurn(race503RunId, 1), updated_at: t1 }, race503NewTurn],
        });
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });

      // Step 5: Verify UI updates to "已完成", displays the new turn, and re-enables "刷新"
      expect(getState().subagentRuns.find((r) => r.id === race503RunId)?.status).toBe("completed");
      expect(getState().subagentTurns[race503RunId]?.some((t) => t.id === race503NewTurn.id)).toBe(
        true,
      );
      expect(host.textContent).toContain("已完成");
      expect(host.textContent).toContain("manual refresh final output");
      expect(race503RefreshBtn!.disabled).toBe(false);

      // 13. Devin #4852792548 — Manual refresh (loadRunDetail) is in-flight with a stale
      //     running(t2) snapshot from a legacy host (no status_rev). A genuine second
      //     waiting_approval(t1) (t1 < t2) arrives over WS and triggers reconcileLegacyApproval,
      //     which finishes FIRST and confirms waiting_approval(t1). The delayed manual refresh
      //     resolving with running(t2) must NOT overwrite waiting_approval(t1) back to running(t2),
      //     while still re-enabling the "刷新" button via foregroundLoadGenRef.
      const raceStaleRefreshRunId = "run-legacy-confirmed-approval-beats-stale-refresh";
      const staleRefreshRunningT2 = makeLegacyRun(raceStaleRefreshRunId, "running", t2);
      const staleRefreshWaitingT1 = makeLegacyRun(raceStaleRefreshRunId, "waiting_approval", t1);
      const staleRefreshTurn1: AcpTurn = {
        ...makeTurn(raceStaleRefreshRunId, 1),
        updated_at: t1,
      };
      const staleRefreshApprovalTurn: AcpTurn = {
        ...makeTurn(raceStaleRefreshRunId, 2),
        role: "permission",
        status: "pending",
        payload: { text: "awaiting second approval" },
        updated_at: t1,
      };
      listSpy.mockResolvedValue({ host_online: true, runs: [staleRefreshRunningT2] });
      detailSpy.mockResolvedValue({
        run: staleRefreshRunningT2,
        turns: [staleRefreshTurn1],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={raceStaleRefreshRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === raceStaleRefreshRunId)?.status).toBe(
        "running",
      );
      expect(host.textContent).toContain("运行中");

      const staleRefreshBtn = host.querySelector(
        'button[aria-label="刷新"]',
      ) as HTMLButtonElement | null;
      expect(staleRefreshBtn).not.toBeNull();
      expect(staleRefreshBtn!.disabled).toBe(false);

      // Prepare controlled HTTP responses in call order:
      // 1) Foreground manual refresh loadRunDetail (in-flight, will resolve LATE with stale running(t2))
      // 2) Background reconcileLegacyApproval (resolves FIRST with confirmed waiting_approval(t1))
      let resolveDelayedManualRefresh!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      let resolveConfirmedReconcile!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      const delayedManualRefreshPromise = new Promise<{
        run: SubagentRunView;
        turns: AcpTurn[];
      }>((resolve) => {
        resolveDelayedManualRefresh = resolve;
      });
      const confirmedReconcilePromise = new Promise<{
        run: SubagentRunView;
        turns: AcpTurn[];
      }>((resolve) => {
        resolveConfirmedReconcile = resolve;
      });
      detailSpy
        .mockReturnValueOnce(delayedManualRefreshPromise)
        .mockReturnValueOnce(confirmedReconcilePromise);

      // Step 1: User clicks "刷新" -> starts foreground loadRunDetail (in-flight)
      await act(async () => {
        staleRefreshBtn!.click();
        await Promise.resolve();
      });
      expect(staleRefreshBtn!.disabled).toBe(true);

      // Step 2: Legacy WS delivers genuine second waiting_approval(t1) -> triggers reconcileLegacyApproval
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, raceStaleRefreshRunId, {
            kind: "run_status",
            run: staleRefreshWaitingT1,
          }),
        );
        await Promise.resolve();
      });

      // Step 3: reconcileLegacyApproval resolves FIRST and confirms waiting_approval(t1)
      await act(async () => {
        resolveConfirmedReconcile({
          run: staleRefreshWaitingT1,
          turns: [staleRefreshTurn1, staleRefreshApprovalTurn],
        });
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === raceStaleRefreshRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");

      // Step 4: Delayed foreground manual refresh resolves with stale running(t2)
      await act(async () => {
        resolveDelayedManualRefresh({
          run: staleRefreshRunningT2,
          turns: [staleRefreshTurn1],
        });
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });

      // Step 5: Drawer must stay "待审批" (not rolled back to "运行中") and "刷新" must be re-enabled
      expect(getState().subagentRuns.find((r) => r.id === raceStaleRefreshRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");
      expect(host.textContent).not.toContain("运行中");
      expect(staleRefreshBtn!.disabled).toBe(false);

      // Step 5b: Once 2nd approval is granted and run resumes with running(t3) (t3 > floor t2),
      // incoming running(t3) must advance status back to "running".
      const staleRefreshResumedT3 = makeLegacyRun(raceStaleRefreshRunId, "running", t3);
      await act(async () => {
        setState((s) => ({
          subagentRuns: mergeSubagentRuns(s.subagentRuns, [staleRefreshResumedT3]),
        }));
      });
      expect(getState().subagentRuns.find((r) => r.id === raceStaleRefreshRunId)?.status).toBe(
        "running",
      );
      expect(host.textContent).toContain("运行中");

      // 14. Devin #4852866647 — Manual refresh (loadRunDetail) starts FIRST while run is running(t2).
      //     Legacy WS waiting_approval(t1) triggers reconcileLegacyApproval which resolves FIRST
      //     with waiting_approval(t1) (drawer shows "待审批"). Then approval succeeds and the
      //     already-in-flight manual refresh resolves with a newer completed(t3) + final turn ->
      //     drawer MUST apply the newer snapshot (show "已完成", display the final turn, and
      //     re-enable "刷新") instead of discarding it due to request-order invalidation.
      const raceNewerRefreshRunId = "run-legacy-newer-refresh-after-reconcile";
      const newerRefreshRunningT2 = makeLegacyRun(raceNewerRefreshRunId, "running", t2);
      const newerRefreshWaitingT1 = makeLegacyRun(raceNewerRefreshRunId, "waiting_approval", t1);
      const newerRefreshCompletedT3 = makeLegacyRun(raceNewerRefreshRunId, "completed", t3, {
        finished_at: t3,
      });
      const newerRefreshTurn1: AcpTurn = {
        ...makeTurn(raceNewerRefreshRunId, 1),
        updated_at: t1,
      };
      const newerRefreshApprovalTurn: AcpTurn = {
        ...makeTurn(raceNewerRefreshRunId, 2),
        role: "permission",
        status: "pending",
        payload: { text: "second approval requested" },
        updated_at: t1,
      };
      const newerRefreshFinalTurn: AcpTurn = {
        ...makeTurn(raceNewerRefreshRunId, 3),
        payload: { text: "manual refresh completed after approval" },
        updated_at: t3,
      };
      listSpy.mockResolvedValue({ host_online: true, runs: [newerRefreshRunningT2] });
      detailSpy.mockResolvedValue({
        run: newerRefreshRunningT2,
        turns: [newerRefreshTurn1],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={raceNewerRefreshRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === raceNewerRefreshRunId)?.status).toBe(
        "running",
      );
      expect(host.textContent).toContain("运行中");

      const newerRefreshBtn = host.querySelector(
        'button[aria-label="刷新"]',
      ) as HTMLButtonElement | null;
      expect(newerRefreshBtn).not.toBeNull();
      expect(newerRefreshBtn!.disabled).toBe(false);

      // Prepare controlled HTTP responses in call order:
      // 1) Foreground manual refresh loadRunDetail (in-flight, resolves SECOND with completed(t3) + final turn)
      // 2) Background reconcileLegacyApproval (resolves FIRST with confirmed waiting_approval(t1))
      let resolveNewerManualRefresh!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      let resolveNewerReconcile!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      const newerManualRefreshPromise = new Promise<{
        run: SubagentRunView;
        turns: AcpTurn[];
      }>((resolve) => {
        resolveNewerManualRefresh = resolve;
      });
      const newerReconcilePromise = new Promise<{
        run: SubagentRunView;
        turns: AcpTurn[];
      }>((resolve) => {
        resolveNewerReconcile = resolve;
      });
      detailSpy
        .mockReturnValueOnce(newerManualRefreshPromise)
        .mockReturnValueOnce(newerReconcilePromise);

      // Step 1: User clicks "刷新" -> starts foreground loadRunDetail (in-flight)
      await act(async () => {
        newerRefreshBtn!.click();
        await Promise.resolve();
      });
      expect(newerRefreshBtn!.disabled).toBe(true);

      // Step 2: Legacy WS delivers genuine second waiting_approval(t1) -> triggers reconcileLegacyApproval
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, raceNewerRefreshRunId, {
            kind: "run_status",
            run: newerRefreshWaitingT1,
          }),
        );
        await Promise.resolve();
      });

      // Step 3: reconcileLegacyApproval resolves FIRST and confirms waiting_approval(t1)
      await act(async () => {
        resolveNewerReconcile({
          run: newerRefreshWaitingT1,
          turns: [newerRefreshTurn1, newerRefreshApprovalTurn],
        });
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === raceNewerRefreshRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");

      // Step 4: In-flight manual refresh resolves SECOND with newer completed(t3) + final turn
      await act(async () => {
        resolveNewerManualRefresh({
          run: newerRefreshCompletedT3,
          turns: [newerRefreshTurn1, newerRefreshApprovalTurn, newerRefreshFinalTurn],
        });
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });

      // Step 5: Drawer MUST update to "已完成", display the final turn, and re-enable "刷新"
      expect(getState().subagentRuns.find((r) => r.id === raceNewerRefreshRunId)?.status).toBe(
        "completed",
      );
      expect(
        getState().subagentTurns[raceNewerRefreshRunId]?.some(
          (t) => t.id === newerRefreshFinalTurn.id,
        ),
      ).toBe(true);
      expect(host.textContent).toContain("已完成");
      expect(host.textContent).toContain("manual refresh completed after approval");
      expect(newerRefreshBtn!.disabled).toBe(false);

      // 15. Devin #4852941302 (live WS) — Legacy host clock rollback (t1 < tRollback < t2)
      //     after 2nd waiting_approval(t1) is confirmed with pre-approval floor t2:
      //     exact replay of pre-approval floor running(t2) is still rejected, while a live WS
      //     running(tRollback) (t1 < tRollback < t2) transitions the drawer from "待审批" to "运行中".
      const tRollback = "2026-01-01T00:00:01.500000Z";
      const wsRollbackRunId = "run-legacy-ntp-rollback-ws";
      const wsRollbackRunningT2 = makeLegacyRun(wsRollbackRunId, "running", t2);
      const wsRollbackWaitingT1 = makeLegacyRun(wsRollbackRunId, "waiting_approval", t1);
      const wsRollbackRunningT3 = makeLegacyRun(wsRollbackRunId, "running", tRollback);
      listSpy.mockResolvedValue({ host_online: true, runs: [wsRollbackRunningT2] });
      detailSpy.mockResolvedValue({
        run: wsRollbackRunningT2,
        turns: [{ ...makeTurn(wsRollbackRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={wsRollbackRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === wsRollbackRunId)?.status).toBe("running");
      expect(host.textContent).toContain("运行中");

      // Confirm 2nd waiting_approval(t1) via reconcileLegacyApproval (records floor t2 + epoch)
      detailSpy.mockResolvedValueOnce({
        run: wsRollbackWaitingT1,
        turns: [{ ...makeTurn(wsRollbackRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, wsRollbackRunId, {
            kind: "run_status",
            run: wsRollbackWaitingT1,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === wsRollbackRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");

      // Exact live WS replay of pre-approval floor running(t2) must still be rejected
      // WITHOUT triggering an extra reconcile HTTP fetch
      const callsBeforeExactReplay = detailSpy.mock.calls.length;
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, wsRollbackRunId, {
            kind: "run_status",
            run: wsRollbackRunningT2,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(detailSpy.mock.calls.length).toBe(callsBeforeExactReplay);
      expect(getState().subagentRuns.find((r) => r.id === wsRollbackRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");

      // Live WS running(tRollback) with t1 < tRollback < t2 (NTP rollback) triggers silent
      // reconcileLegacyApproval -> host returns authoritative running(tRollback) -> "运行中"
      detailSpy.mockResolvedValueOnce({
        run: wsRollbackRunningT3,
        turns: [{ ...makeTurn(wsRollbackRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, wsRollbackRunId, {
            kind: "run_status",
            run: wsRollbackRunningT3,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(detailSpy.mock.calls.length).toBe(callsBeforeExactReplay + 1);
      expect(getState().subagentRuns.find((r) => r.id === wsRollbackRunId)?.status).toBe("running");
      expect(host.textContent).toContain("运行中");
      expect(host.textContent).not.toContain("待审批");

      // 16. Devin #4852941302 (manual Refresh) — Under the same t1 < tRollback < t2 NTP clock
      //     rollback, clicking "刷新" (initiated AFTER waiting_approval(t1) was confirmed) and
      //     receiving running(tRollback) must transition the drawer from "待审批" to "运行中".
      const refreshRollbackRunId = "run-legacy-ntp-rollback-refresh";
      const refreshRollbackRunningT2 = makeLegacyRun(refreshRollbackRunId, "running", t2);
      const refreshRollbackWaitingT1 = makeLegacyRun(refreshRollbackRunId, "waiting_approval", t1);
      const refreshRollbackRunningT3 = makeLegacyRun(refreshRollbackRunId, "running", tRollback);
      listSpy.mockResolvedValue({ host_online: true, runs: [refreshRollbackRunningT2] });
      detailSpy.mockResolvedValue({
        run: refreshRollbackRunningT2,
        turns: [{ ...makeTurn(refreshRollbackRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={refreshRollbackRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === refreshRollbackRunId)?.status).toBe(
        "running",
      );
      expect(host.textContent).toContain("运行中");

      // Confirm 2nd waiting_approval(t1) via reconcileLegacyApproval (records floor t2 + epoch)
      detailSpy.mockResolvedValueOnce({
        run: refreshRollbackWaitingT1,
        turns: [{ ...makeTurn(refreshRollbackRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, refreshRollbackRunId, {
            kind: "run_status",
            run: refreshRollbackWaitingT1,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === refreshRollbackRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");

      // Click "刷新" after waiting_approval(t1) was confirmed -> returns running(tRollback)
      const rollbackRefreshBtn = host.querySelector(
        'button[aria-label="刷新"]',
      ) as HTMLButtonElement | null;
      expect(rollbackRefreshBtn).not.toBeNull();
      expect(rollbackRefreshBtn!.disabled).toBe(false);
      detailSpy.mockResolvedValueOnce({
        run: refreshRollbackRunningT3,
        turns: [{ ...makeTurn(refreshRollbackRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        rollbackRefreshBtn!.click();
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === refreshRollbackRunId)?.status).toBe(
        "running",
      );
      expect(host.textContent).toContain("运行中");
      expect(host.textContent).not.toContain("待审批");
      expect(rollbackRefreshBtn!.disabled).toBe(false);

      // 17. Devin #4853078985 — Delayed earlier WS running(t2) arriving AFTER running(t3) ->
      //     3rd waiting_approval(t1) (t1 < t2 < t3, no clock rollback needed):
      //     delayed WS running(t2) is NOT blindly accepted; it triggers silent reconcile,
      //     host returns waiting_approval(t1) -> drawer MUST stay "待审批".
      const delayedWsRunId = "run-legacy-delayed-ws-running-t2";
      const delayedWsRunningT2 = makeLegacyRun(delayedWsRunId, "running", t2);
      const delayedWsRunningT3 = makeLegacyRun(delayedWsRunId, "running", t3);
      const delayedWsWaitingT1 = makeLegacyRun(delayedWsRunId, "waiting_approval", t1);
      listSpy.mockResolvedValue({ host_online: true, runs: [delayedWsRunningT3] });
      detailSpy.mockResolvedValue({
        run: delayedWsRunningT3,
        turns: [{ ...makeTurn(delayedWsRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={delayedWsRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === delayedWsRunId)?.status).toBe("running");
      expect(host.textContent).toContain("运行中");

      // 3rd waiting_approval(t1) confirmed via reconcileLegacyApproval (records floor t3 + epoch)
      detailSpy.mockResolvedValueOnce({
        run: delayedWsWaitingT1,
        turns: [{ ...makeTurn(delayedWsRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, delayedWsRunId, {
            kind: "run_status",
            run: delayedWsWaitingT1,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === delayedWsRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");

      // Delayed earlier WS running(t2) (t1 < t2 < t3) triggers silent reconcile; host confirms
      // 3rd approval is still pending (waiting_approval(t1)) -> drawer MUST stay "待审批"
      const callsBeforeDelayedWs = detailSpy.mock.calls.length;
      detailSpy.mockResolvedValueOnce({
        run: delayedWsWaitingT1,
        turns: [{ ...makeTurn(delayedWsRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, delayedWsRunId, {
            kind: "run_status",
            run: delayedWsRunningT2,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(detailSpy.mock.calls.length).toBe(callsBeforeDelayedWs + 1);
      expect(getState().subagentRuns.find((r) => r.id === delayedWsRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");
      expect(host.textContent).not.toContain("运行中");

      // 18. Devin #4853078691 — Pre-approval manual Refresh started BEFORE waiting_approval(t1)
      //     is confirmed; host executes it AFTER 2nd approval under NTP rollback returning
      //     running(tRollback) (t1 < tRollback < t2):
      //     pre-approval Refresh response triggers silent reconcile -> host returns authoritative
      //     running(tRollback) -> drawer transitions from "待审批" to "运行中".
      const preApprovalRollbackRunId = "run-legacy-pre-approval-refresh-ntp-rollback";
      const preAppRunningT2 = makeLegacyRun(preApprovalRollbackRunId, "running", t2);
      const preAppWaitingT1 = makeLegacyRun(preApprovalRollbackRunId, "waiting_approval", t1);
      const preAppRunningT3 = makeLegacyRun(preApprovalRollbackRunId, "running", tRollback);
      listSpy.mockResolvedValue({ host_online: true, runs: [preAppRunningT2] });
      detailSpy.mockResolvedValue({
        run: preAppRunningT2,
        turns: [{ ...makeTurn(preApprovalRollbackRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={preApprovalRollbackRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === preApprovalRollbackRunId)?.status).toBe(
        "running",
      );
      expect(host.textContent).toContain("运行中");

      const preAppRefreshBtn = host.querySelector(
        'button[aria-label="刷新"]',
      ) as HTMLButtonElement | null;
      expect(preAppRefreshBtn).not.toBeNull();
      expect(preAppRefreshBtn!.disabled).toBe(false);

      // Prepare controlled HTTP responses in call order:
      // 1) Pre-approval manual Refresh (starts first with old epoch 0, resolves SECOND with running(tRollback))
      // 2) Case A reconcileLegacyApproval (resolves FIRST confirming waiting_approval(t1), setting floor t2 + epoch)
      // 3) Case B reconcileLegacyApproval (triggered when pre-approval Refresh's running(tRollback) is rejected;
      //    returns authoritative running(tRollback) with post-approval epoch)
      let resolvePreAppRefresh!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      let resolvePreAppReconcileA!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      const preAppRefreshPromise = new Promise<{
        run: SubagentRunView;
        turns: AcpTurn[];
      }>((resolve) => {
        resolvePreAppRefresh = resolve;
      });
      const preAppReconcileAPromise = new Promise<{
        run: SubagentRunView;
        turns: AcpTurn[];
      }>((resolve) => {
        resolvePreAppReconcileA = resolve;
      });
      detailSpy
        .mockReturnValueOnce(preAppRefreshPromise)
        .mockReturnValueOnce(preAppReconcileAPromise)
        .mockResolvedValueOnce({
          run: preAppRunningT3,
          turns: [{ ...makeTurn(preApprovalRollbackRunId, 1), updated_at: t1 }],
        });

      // Step 1: User clicks "刷新" BEFORE waiting_approval(t1) is confirmed (captures old epoch 0)
      await act(async () => {
        preAppRefreshBtn!.click();
        await Promise.resolve();
      });
      expect(preAppRefreshBtn!.disabled).toBe(true);

      // Step 2: Legacy WS delivers waiting_approval(t1) -> triggers Case A reconcileLegacyApproval
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, preApprovalRollbackRunId, {
            kind: "run_status",
            run: preAppWaitingT1,
          }),
        );
        await Promise.resolve();
      });

      // Step 3: Case A reconcile resolves FIRST confirming waiting_approval(t1) (floor t2, epoch bumped)
      await act(async () => {
        resolvePreAppReconcileA({
          run: preAppWaitingT1,
          turns: [{ ...makeTurn(preApprovalRollbackRunId, 1), updated_at: t1 }],
        });
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === preApprovalRollbackRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");

      // Step 4: Pre-approval manual Refresh resolves SECOND with NTP-rolled-back running(tRollback) ->
      // triggers Case B reconcileLegacyApproval -> host confirms running(tRollback) -> drawer shows "运行中"
      const callsBeforePreAppResolve = detailSpy.mock.calls.length;
      await act(async () => {
        resolvePreAppRefresh({
          run: preAppRunningT3,
          turns: [{ ...makeTurn(preApprovalRollbackRunId, 1), updated_at: t1 }],
        });
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(detailSpy.mock.calls.length).toBe(callsBeforePreAppResolve + 1);
      expect(getState().subagentRuns.find((r) => r.id === preApprovalRollbackRunId)?.status).toBe(
        "running",
      );
      expect(host.textContent).toContain("运行中");
      expect(host.textContent).not.toContain("待审批");
      expect(preAppRefreshBtn!.disabled).toBe(false);

      // 19. Devin #4853171362 — 3rd live WS waiting_approval(t1) arriving BEFORE an in-flight
      //     reconcileLegacyApproval returns delayed running(tRollback) (t1 < tRollback < t2):
      //     the 3rd live waiting_approval advances legacyApprovalEpoch so the delayed HTTP
      //     running(tRollback) is rejected (keeping "待审批") and triggers one follow-up reconcile
      //     that confirms "待审批".
      const thirdApprovalRaceRunId = "run-legacy-3rd-approval-before-http-running";
      const thirdRaceRunningT2 = makeLegacyRun(thirdApprovalRaceRunId, "running", t2);
      const thirdRaceWaitingT1 = makeLegacyRun(thirdApprovalRaceRunId, "waiting_approval", t1);
      const thirdRaceRunningT3 = makeLegacyRun(thirdApprovalRaceRunId, "running", tRollback);
      listSpy.mockResolvedValue({ host_online: true, runs: [thirdRaceRunningT2] });
      detailSpy.mockResolvedValue({
        run: thirdRaceRunningT2,
        turns: [{ ...makeTurn(thirdApprovalRaceRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={thirdApprovalRaceRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === thirdApprovalRaceRunId)?.status).toBe(
        "running",
      );

      // 2nd approval confirmed via Case A reconcile (floor = t2, epoch = E1)
      detailSpy.mockResolvedValueOnce({
        run: thirdRaceWaitingT1,
        turns: [{ ...makeTurn(thirdApprovalRaceRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, thirdApprovalRaceRunId, {
            kind: "run_status",
            run: thirdRaceWaitingT1,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === thirdApprovalRaceRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");

      // Controlled HTTP responses:
      // 1) In-flight Case B reconcile triggered by live WS running(tRollback) (captures E1)
      // 2) Follow-up Case B reconcile triggered after delayed running(tRollback) is rejected (uses E2)
      let resolveDelayedRunningHttp!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      const delayedRunningHttpPromise = new Promise<{ run: SubagentRunView; turns: AcpTurn[] }>(
        (resolve) => {
          resolveDelayedRunningHttp = resolve;
        },
      );
      detailSpy.mockReturnValueOnce(delayedRunningHttpPromise).mockResolvedValueOnce({
        run: thirdRaceWaitingT1,
        turns: [{ ...makeTurn(thirdApprovalRaceRunId, 1), updated_at: t1 }],
      });

      // Live WS running(tRollback) triggers Case B reconcile (stays in-flight with epoch E1)
      const callsBeforeThirdRace = detailSpy.mock.calls.length;
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, thirdApprovalRaceRunId, {
            kind: "run_status",
            run: thirdRaceRunningT3,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(detailSpy.mock.calls.length).toBe(callsBeforeThirdRace + 1);

      // Before HTTP resolves, 3rd live WS waiting_approval(t1) arrives -> bumps epoch to E2
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, thirdApprovalRaceRunId, {
            kind: "run_status",
            run: thirdRaceWaitingT1,
          }),
        );
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === thirdApprovalRaceRunId)?.status).toBe(
        "waiting_approval",
      );

      // Delayed HTTP running(tRollback) resolves with stale epoch E1 -> rejected, queues follow-up reconcile
      await act(async () => {
        resolveDelayedRunningHttp({
          run: thirdRaceRunningT3,
          turns: [{ ...makeTurn(thirdApprovalRaceRunId, 1), updated_at: t1 }],
        });
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(detailSpy.mock.calls.length).toBe(callsBeforeThirdRace + 2);
      expect(getState().subagentRuns.find((r) => r.id === thirdApprovalRaceRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");
      expect(host.textContent).not.toContain("运行中");

      // 20. Devin #4853171373 — Transient 503 failure on silent reconcileLegacyApproval under NTP
      //     clock rollback must recover via bounded automatic retry without manual refresh.
      const retry503RunId = "run-legacy-reconcile-503-retry";
      const retryRunningT2 = makeLegacyRun(retry503RunId, "running", t2);
      const retryWaitingT1 = makeLegacyRun(retry503RunId, "waiting_approval", t1);
      const retryRunningT3 = makeLegacyRun(retry503RunId, "running", tRollback);
      listSpy.mockResolvedValue({ host_online: true, runs: [retryRunningT2] });
      detailSpy.mockResolvedValue({
        run: retryRunningT2,
        turns: [{ ...makeTurn(retry503RunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={retry503RunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === retry503RunId)?.status).toBe("running");

      // Confirm waiting_approval(t1) with floor t2
      detailSpy.mockResolvedValueOnce({
        run: retryWaitingT1,
        turns: [{ ...makeTurn(retry503RunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, retry503RunId, {
            kind: "run_status",
            run: retryWaitingT1,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === retry503RunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");

      vi.useFakeTimers();
      try {
        const callsBefore503 = detailSpy.mock.calls.length;
        detailSpy
          .mockRejectedValueOnce(new Error("503 Service Unavailable"))
          .mockResolvedValueOnce({
            run: retryRunningT3,
            turns: [{ ...makeTurn(retry503RunId, 1), updated_at: t1 }],
          });

        // Live WS running(tRollback) triggers silent reconcile -> 1st attempt rejects with 503
        await act(async () => {
          setState((s) =>
            applySubagentStreamEvent(s, retry503RunId, {
              kind: "run_status",
              run: retryRunningT3,
            }),
          );
          await Promise.resolve();
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(detailSpy.mock.calls.length).toBe(callsBefore503 + 1);
        expect(getState().subagentRuns.find((r) => r.id === retry503RunId)?.status).toBe(
          "waiting_approval",
        );
        expect(host.textContent).toContain("待审批");

        // After 500ms backoff, automatic retry succeeds with running(tRollback) -> drawer shows "运行中"
        await act(async () => {
          await vi.advanceTimersByTimeAsync(500);
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(detailSpy.mock.calls.length).toBe(callsBefore503 + 2);
        expect(getState().subagentRuns.find((r) => r.id === retry503RunId)?.status).toBe("running");
        expect(host.textContent).toContain("运行中");
        expect(host.textContent).not.toContain("待审批");
      } finally {
        vi.useRealTimers();
      }

      // 21. Devin #4853270754 — Manual refresh failing with 503 during the 500ms reconcile retry
      //     backoff must NOT cancel the scheduled automatic retry; once the 500ms backoff elapses,
      //     the automatic retry succeeds with running(tRollback) and recovers the drawer to "运行中".
      const retryManual503RunId = "run-legacy-reconcile-503-manual-refresh-also-503";
      const retryManualRunningT2 = makeLegacyRun(retryManual503RunId, "running", t2);
      const retryManualWaitingT1 = makeLegacyRun(retryManual503RunId, "waiting_approval", t1);
      const retryManualRunningT3 = makeLegacyRun(retryManual503RunId, "running", tRollback);
      listSpy.mockResolvedValue({ host_online: true, runs: [retryManualRunningT2] });
      detailSpy.mockResolvedValue({
        run: retryManualRunningT2,
        turns: [{ ...makeTurn(retryManual503RunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={retryManual503RunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === retryManual503RunId)?.status).toBe(
        "running",
      );

      // Confirm waiting_approval(t1) with floor t2
      detailSpy.mockResolvedValueOnce({
        run: retryManualWaitingT1,
        turns: [{ ...makeTurn(retryManual503RunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, retryManual503RunId, {
            kind: "run_status",
            run: retryManualWaitingT1,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === retryManual503RunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");

      const retryManualRefreshBtn = host.querySelector(
        'button[aria-label="刷新"]',
      ) as HTMLButtonElement | null;
      expect(retryManualRefreshBtn).not.toBeNull();
      expect(retryManualRefreshBtn!.disabled).toBe(false);

      vi.useFakeTimers();
      try {
        const callsBeforeManual503 = detailSpy.mock.calls.length;
        // 1) Initial silent reconcile rejects with 503 -> schedules 500ms retry
        // 2) Manual "刷新" during backoff also rejects with 503
        // 3) Scheduled 500ms automatic retry succeeds with running(tRollback)
        detailSpy
          .mockRejectedValueOnce(new Error("503 Service Unavailable"))
          .mockRejectedValueOnce(new Error("503 Service Unavailable"))
          .mockResolvedValueOnce({
            run: retryManualRunningT3,
            turns: [{ ...makeTurn(retryManual503RunId, 1), updated_at: t1 }],
          });

        // Step 1: Live WS running(tRollback) triggers silent reconcile -> 503, schedules 500ms retry
        await act(async () => {
          setState((s) =>
            applySubagentStreamEvent(s, retryManual503RunId, {
              kind: "run_status",
              run: retryManualRunningT3,
            }),
          );
          await Promise.resolve();
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(detailSpy.mock.calls.length).toBe(callsBeforeManual503 + 1);
        expect(getState().subagentRuns.find((r) => r.id === retryManual503RunId)?.status).toBe(
          "waiting_approval",
        );

        // Step 2: During backoff (at 100ms), user clicks "刷新" -> manual refresh also fails with 503
        await act(async () => {
          await vi.advanceTimersByTimeAsync(100);
          retryManualRefreshBtn!.click();
          await Promise.resolve();
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(detailSpy.mock.calls.length).toBe(callsBeforeManual503 + 2);
        expect(retryManualRefreshBtn!.disabled).toBe(false);
        expect(getState().subagentRuns.find((r) => r.id === retryManual503RunId)?.status).toBe(
          "waiting_approval",
        );

        // Step 3: Remaining 400ms elapses -> scheduled automatic retry still fires and recovers to "运行中"
        await act(async () => {
          await vi.advanceTimersByTimeAsync(400);
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(detailSpy.mock.calls.length).toBe(callsBeforeManual503 + 3);
        expect(getState().subagentRuns.find((r) => r.id === retryManual503RunId)?.status).toBe(
          "running",
        );
        expect(host.textContent).toContain("运行中");
        expect(host.textContent).not.toContain("待审批");
      } finally {
        vi.useRealTimers();
      }

      // 22. Devin #4853270577 — Under NTP rollback, running(tRollback) triggers reconcileLegacyApproval
      //     with old epoch E1 -> 4th live WS waiting_approval(t1) arrives (bumping epoch to E2) ->
      //     delayed reconcile resolves with running(t4) where t4 > floor t2:
      //     because E1 < E2, running(t4) MUST be rejected even though t4 > floor t2, and follow-up
      //     reconcile with E2 confirms waiting_approval(t1) -> drawer stays "待审批".
      const t4 = "2026-01-01T00:00:04.000000Z";
      const fourthApprovalRaceRunId = "run-legacy-4th-approval-before-higher-ts-http-running";
      const fourthRaceRunningT2 = makeLegacyRun(fourthApprovalRaceRunId, "running", t2);
      const fourthRaceWaitingT1 = makeLegacyRun(fourthApprovalRaceRunId, "waiting_approval", t1);
      const fourthRaceRunningRollback = makeLegacyRun(
        fourthApprovalRaceRunId,
        "running",
        tRollback,
      );
      const fourthRaceRunningT4 = makeLegacyRun(fourthApprovalRaceRunId, "running", t4);
      listSpy.mockResolvedValue({ host_online: true, runs: [fourthRaceRunningT2] });
      detailSpy.mockResolvedValue({
        run: fourthRaceRunningT2,
        turns: [{ ...makeTurn(fourthApprovalRaceRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={fourthApprovalRaceRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === fourthApprovalRaceRunId)?.status).toBe(
        "running",
      );

      // Confirm waiting_approval(t1) with floor t2, epoch E1
      detailSpy.mockResolvedValueOnce({
        run: fourthRaceWaitingT1,
        turns: [{ ...makeTurn(fourthApprovalRaceRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, fourthApprovalRaceRunId, {
            kind: "run_status",
            run: fourthRaceWaitingT1,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === fourthApprovalRaceRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");

      // Controlled HTTP responses:
      // 1) In-flight Case B reconcile triggered by running(tRollback) (captures E1, resolves LATE with running(t4 > t2))
      // 2) Follow-up Case B reconcile with E2 confirming 4th waiting_approval(t1)
      let resolveDelayedHigherTsHttp!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      const delayedHigherTsHttpPromise = new Promise<{
        run: SubagentRunView;
        turns: AcpTurn[];
      }>((resolve) => {
        resolveDelayedHigherTsHttp = resolve;
      });
      detailSpy.mockReturnValueOnce(delayedHigherTsHttpPromise).mockResolvedValueOnce({
        run: fourthRaceWaitingT1,
        turns: [{ ...makeTurn(fourthApprovalRaceRunId, 1), updated_at: t1 }],
      });

      const callsBeforeFourthRace = detailSpy.mock.calls.length;
      // Step 1: Live WS running(tRollback) triggers Case B reconcile (captures E1, stays in-flight)
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, fourthApprovalRaceRunId, {
            kind: "run_status",
            run: fourthRaceRunningRollback,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(detailSpy.mock.calls.length).toBe(callsBeforeFourthRace + 1);

      // Step 2: 4th live WS waiting_approval(t1) arrives BEFORE HTTP resolves -> bumps epoch to E2
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, fourthApprovalRaceRunId, {
            kind: "run_status",
            run: fourthRaceWaitingT1,
          }),
        );
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === fourthApprovalRaceRunId)?.status).toBe(
        "waiting_approval",
      );

      // Step 3: Delayed HTTP resolves with running(t4) (t4 > floor t2!) carrying old epoch E1 ->
      // rejected, triggers follow-up reconcile with E2 confirming waiting_approval(t1) -> stays "待审批"
      await act(async () => {
        resolveDelayedHigherTsHttp({
          run: fourthRaceRunningT4,
          turns: [{ ...makeTurn(fourthApprovalRaceRunId, 1), updated_at: t1 }],
        });
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(detailSpy.mock.calls.length).toBe(callsBeforeFourthRace + 2);
      expect(getState().subagentRuns.find((r) => r.id === fourthApprovalRaceRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");
      expect(host.textContent).not.toContain("运行中");

      // 23. Devin #4853370438 — When host send queue is temporarily full, server 503 body is
      //     "机器节点连接繁忙或已断开", which manual refresh (loadRunDetail) writes into err.
      //     Verify both orderings:
      //     (a) Manual 503 arrives BEFORE reconcileLegacyApproval retry succeeds -> reconcile clears err.
      //     (b) In-flight manual 503 rejects AFTER reconcileLegacyApproval retry succeeds -> stale err
      //         is suppressed without bumping nextSubagentDetailRequestGen(), and "刷新" is re-enabled.
      const busyMsg = "机器节点连接繁忙或已断开";

      // 23a: Manual 503 before reconcile success
      const errBeforeRunId = "run-legacy-503-err-before-reconcile";
      const errBeforeRunningT2 = makeLegacyRun(errBeforeRunId, "running", t2);
      const errBeforeWaitingT1 = makeLegacyRun(errBeforeRunId, "waiting_approval", t1);
      const errBeforeRunningT3 = makeLegacyRun(errBeforeRunId, "running", tRollback);
      const errBeforeNewTurn: AcpTurn = {
        ...makeTurn(errBeforeRunId, 2),
        payload: { text: "recovered output after 503 before" },
        updated_at: tRollback,
      };
      listSpy.mockResolvedValue({ host_online: true, runs: [errBeforeRunningT2] });
      detailSpy.mockResolvedValue({
        run: errBeforeRunningT2,
        turns: [{ ...makeTurn(errBeforeRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={errBeforeRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      detailSpy.mockResolvedValueOnce({
        run: errBeforeWaitingT1,
        turns: [{ ...makeTurn(errBeforeRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, errBeforeRunId, {
            kind: "run_status",
            run: errBeforeWaitingT1,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === errBeforeRunId)?.status).toBe(
        "waiting_approval",
      );

      const errBeforeRefreshBtn = host.querySelector(
        'button[aria-label="刷新"]',
      ) as HTMLButtonElement | null;
      expect(errBeforeRefreshBtn).not.toBeNull();

      vi.useFakeTimers();
      try {
        detailSpy
          .mockRejectedValueOnce(new Error(busyMsg))
          .mockRejectedValueOnce(new Error(busyMsg))
          .mockResolvedValueOnce({
            run: errBeforeRunningT3,
            turns: [{ ...makeTurn(errBeforeRunId, 1), updated_at: t1 }, errBeforeNewTurn],
          });

        // Live WS running(tRollback) triggers silent reconcile -> 503 busyMsg -> schedules 500ms retry
        await act(async () => {
          setState((s) =>
            applySubagentStreamEvent(s, errBeforeRunId, {
              kind: "run_status",
              run: errBeforeRunningT3,
            }),
          );
          await Promise.resolve();
          await Promise.resolve();
          await Promise.resolve();
        });

        // Manual refresh at 100ms rejects immediately with busyMsg -> sets err in drawer
        await act(async () => {
          await vi.advanceTimersByTimeAsync(100);
          errBeforeRefreshBtn!.click();
          await Promise.resolve();
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(host.textContent).toContain(busyMsg);
        expect(errBeforeRefreshBtn!.disabled).toBe(false);

        // Remaining 400ms elapses -> automatic reconcile retry succeeds -> clears err & shows "运行中"
        await act(async () => {
          await vi.advanceTimersByTimeAsync(400);
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(getState().subagentRuns.find((r) => r.id === errBeforeRunId)?.status).toBe("running");
        expect(host.textContent).toContain("运行中");
        expect(host.textContent).toContain("recovered output after 503 before");
        expect(host.textContent).not.toContain(busyMsg);
      } finally {
        vi.useRealTimers();
      }

      // 23b: In-flight manual 503 rejects AFTER reconcileLegacyApproval succeeds
      const errAfterRunId = "run-legacy-503-err-after-reconcile";
      const errAfterRunningT2 = makeLegacyRun(errAfterRunId, "running", t2);
      const errAfterWaitingT1 = makeLegacyRun(errAfterRunId, "waiting_approval", t1);
      const errAfterRunningT3 = makeLegacyRun(errAfterRunId, "running", tRollback);
      const errAfterNewTurn: AcpTurn = {
        ...makeTurn(errAfterRunId, 2),
        payload: { text: "recovered output before late 503" },
        updated_at: tRollback,
      };
      listSpy.mockResolvedValue({ host_online: true, runs: [errAfterRunningT2] });
      detailSpy.mockResolvedValue({
        run: errAfterRunningT2,
        turns: [{ ...makeTurn(errAfterRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={errAfterRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      detailSpy.mockResolvedValueOnce({
        run: errAfterWaitingT1,
        turns: [{ ...makeTurn(errAfterRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, errAfterRunId, {
            kind: "run_status",
            run: errAfterWaitingT1,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === errAfterRunId)?.status).toBe(
        "waiting_approval",
      );

      const errAfterRefreshBtn = host.querySelector(
        'button[aria-label="刷新"]',
      ) as HTMLButtonElement | null;
      expect(errAfterRefreshBtn).not.toBeNull();

      vi.useFakeTimers();
      try {
        let rejectLateManual503!: (err: Error) => void;
        const lateManual503Promise = new Promise<{ run: SubagentRunView; turns: AcpTurn[] }>(
          (_resolve, reject) => {
            rejectLateManual503 = reject;
          },
        );
        detailSpy
          .mockRejectedValueOnce(new Error(busyMsg))
          .mockReturnValueOnce(lateManual503Promise)
          .mockResolvedValueOnce({
            run: errAfterRunningT3,
            turns: [{ ...makeTurn(errAfterRunId, 1), updated_at: t1 }, errAfterNewTurn],
          });

        // Step 1: Live WS running(tRollback) triggers silent reconcile -> 503 -> schedules 500ms retry
        await act(async () => {
          setState((s) =>
            applySubagentStreamEvent(s, errAfterRunId, {
              kind: "run_status",
              run: errAfterRunningT3,
            }),
          );
          await Promise.resolve();
          await Promise.resolve();
          await Promise.resolve();
        });

        // Step 2: At 100ms, user clicks "刷新" -> stays in-flight
        await act(async () => {
          await vi.advanceTimersByTimeAsync(100);
          errAfterRefreshBtn!.click();
          await Promise.resolve();
        });
        expect(errAfterRefreshBtn!.disabled).toBe(true);

        // Step 3: Remaining 400ms elapses -> scheduled reconcile retry succeeds FIRST
        await act(async () => {
          await vi.advanceTimersByTimeAsync(400);
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(getState().subagentRuns.find((r) => r.id === errAfterRunId)?.status).toBe("running");
        expect(host.textContent).toContain("运行中");
        expect(host.textContent).toContain("recovered output before late 503");

        // Step 4: In-flight manual refresh now rejects LATE with busyMsg -> stale err suppressed
        await act(async () => {
          rejectLateManual503(new Error(busyMsg));
          await Promise.resolve();
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(host.textContent).not.toContain(busyMsg);
        expect(host.textContent).toContain("运行中");
        expect(errAfterRefreshBtn!.disabled).toBe(false);
      } finally {
        vi.useRealTimers();
      }

      // 24. Devin #4853370203 — Delayed WS running(t4) with t4 > floorTs arriving AFTER a 4th
      //     waiting_approval frame has bumped floorEntry.epoch must NOT directly overwrite
      //     waiting_approval via t4 > floorTs; it must trigger authoritative reconcile so the
      //     drawer stays "待审批" while the 4th approval is pending, while exact floorTs replays
      //     stay rejected without extra HTTP fetches and terminal statuses still win immediately.
      const t5 = "2026-01-01T00:00:05.000000Z";
      const delayedWsHigherTsRunId = "run-legacy-delayed-ws-running-gt-floor";
      const dwsRunningT2 = makeLegacyRun(delayedWsHigherTsRunId, "running", t2);
      const dwsWaitingT1 = makeLegacyRun(delayedWsHigherTsRunId, "waiting_approval", t1);
      const dwsRunningT4 = makeLegacyRun(delayedWsHigherTsRunId, "running", t4);
      const dwsRunningT5 = makeLegacyRun(delayedWsHigherTsRunId, "running", t5);
      listSpy.mockResolvedValue({ host_online: true, runs: [dwsRunningT2] });
      detailSpy.mockResolvedValue({
        run: dwsRunningT2,
        turns: [{ ...makeTurn(delayedWsHigherTsRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={delayedWsHigherTsRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });

      // Confirm waiting_approval(t1) with floor t2, epoch E1
      detailSpy.mockResolvedValueOnce({
        run: dwsWaitingT1,
        turns: [{ ...makeTurn(delayedWsHigherTsRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, delayedWsHigherTsRunId, {
            kind: "run_status",
            run: dwsWaitingT1,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === delayedWsHigherTsRunId)?.status).toBe(
        "waiting_approval",
      );

      // 4th live WS waiting_approval(t1) advances floorEntry.epoch to E2 (floorTs remains t2)
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, delayedWsHigherTsRunId, {
            kind: "run_status",
            run: dwsWaitingT1,
          }),
        );
        await Promise.resolve();
      });

      // Delayed WS running(t4) where t4 > floorTs t2 arrives -> must NOT overwrite waiting_approval;
      // triggers authoritative reconcile confirming waiting_approval(t1) -> stays "待审批"
      const callsBeforeDelayedHigherWs = detailSpy.mock.calls.length;
      detailSpy.mockResolvedValueOnce({
        run: dwsWaitingT1,
        turns: [{ ...makeTurn(delayedWsHigherTsRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, delayedWsHigherTsRunId, {
            kind: "run_status",
            run: dwsRunningT4,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(detailSpy.mock.calls.length).toBe(callsBeforeDelayedHigherWs + 1);
      expect(getState().subagentRuns.find((r) => r.id === delayedWsHigherTsRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");
      expect(host.textContent).not.toContain("运行中");

      // Exact floorTs replay running(t2) stays rejected WITHOUT triggering an extra HTTP fetch
      const callsBeforeExactFloorReplay = detailSpy.mock.calls.length;
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, delayedWsHigherTsRunId, {
            kind: "run_status",
            run: dwsRunningT2,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(detailSpy.mock.calls.length).toBe(callsBeforeExactFloorReplay);
      expect(getState().subagentRuns.find((r) => r.id === delayedWsHigherTsRunId)?.status).toBe(
        "waiting_approval",
      );

      // Once 4th approval actually resumes on host DB (running(t5)), live WS running(t5) triggers
      // reconcile which confirms running(t5) -> transitions cleanly to "运行中"
      detailSpy.mockResolvedValueOnce({
        run: dwsRunningT5,
        turns: [{ ...makeTurn(delayedWsHigherTsRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, delayedWsHigherTsRunId, {
            kind: "run_status",
            run: dwsRunningT5,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(detailSpy.mock.calls.length).toBe(callsBeforeExactFloorReplay + 1);
      expect(getState().subagentRuns.find((r) => r.id === delayedWsHigherTsRunId)?.status).toBe(
        "running",
      );
      expect(host.textContent).toContain("运行中");

      // 25. Devin #4853492043 — Silent reconcileLegacyApproval succeeding must NOT wipe out an
      //     unrelated action error (e.g., user confirms cancel while reconcile is in-flight,
      //     cancel fails with 503, then reconcile resolves -> cancel error must stay visible).
      const cancelErrRunId = "run-legacy-reconcile-preserves-cancel-err";
      const cancelErrRunningT2 = makeLegacyRun(cancelErrRunId, "running", t2);
      const cancelErrWaitingT1 = makeLegacyRun(cancelErrRunId, "waiting_approval", t1);
      const cancelErrRunningT4 = makeLegacyRun(cancelErrRunId, "running", t4);
      const cancelErrMsg = "HTTP 503: 取消执行失败";
      listSpy.mockResolvedValue({ host_online: true, runs: [cancelErrRunningT2] });
      detailSpy.mockResolvedValue({
        run: cancelErrRunningT2,
        turns: [{ ...makeTurn(cancelErrRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={cancelErrRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });

      // Confirm waiting_approval(t1) with floor t2
      detailSpy.mockResolvedValueOnce({
        run: cancelErrWaitingT1,
        turns: [{ ...makeTurn(cancelErrRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, cancelErrRunId, {
            kind: "run_status",
            run: cancelErrWaitingT1,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === cancelErrRunId)?.status).toBe(
        "waiting_approval",
      );

      let resolveCancelRaceReconcile!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      const cancelRaceReconcilePromise = new Promise<{
        run: SubagentRunView;
        turns: AcpTurn[];
      }>((resolve) => {
        resolveCancelRaceReconcile = resolve;
      });
      detailSpy.mockReturnValueOnce(cancelRaceReconcilePromise);

      const confirmSpy = vi.spyOn(modalModule, "confirmDialog").mockResolvedValue(true);
      const cancelSpy = vi
        .spyOn(supervisorsApi, "cancelSubagent")
        .mockRejectedValueOnce(new Error(cancelErrMsg));
      try {
        // Trigger silent reconcile via live WS running(t4) (stays in-flight)
        await act(async () => {
          setState((s) =>
            applySubagentStreamEvent(s, cancelErrRunId, {
              kind: "run_status",
              run: cancelErrRunningT4,
            }),
          );
          await Promise.resolve();
        });

        // While silent reconcile is in-flight, user clicks "取消" and confirms -> cancel fails 503
        const cancelBtn = host.querySelector(
          "button.danger.sup-mini-btn",
        ) as HTMLButtonElement | null;
        expect(cancelBtn).not.toBeNull();
        await act(async () => {
          cancelBtn!.click();
          await Promise.resolve();
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(cancelSpy).toHaveBeenCalledTimes(1);
        expect(host.textContent).toContain(cancelErrMsg);

        // Silent reconcile now succeeds with running(t4) -> status updates, cancel error stays!
        await act(async () => {
          resolveCancelRaceReconcile({
            run: cancelErrRunningT4,
            turns: [{ ...makeTurn(cancelErrRunId, 1), updated_at: t1 }],
          });
          await Promise.resolve();
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(getState().subagentRuns.find((r) => r.id === cancelErrRunId)?.status).toBe(
          "running",
        );
        expect(host.textContent).toContain("运行中");
        expect(host.textContent).toContain(cancelErrMsg);
      } finally {
        confirmSpy.mockRestore();
        cancelSpy.mockRestore();
      }

      // 26. Devin #4853492032 — Failed manual refresh (503) while reconcileLegacyApproval is
      //     in-flight must NOT invalidate the in-flight reconcile (or its turn commit):
      //     live WS running(t4 > floorTs) triggers reconcile -> user clicks "刷新" -> manual
      //     refresh fails with 503 -> reconcile resolves with running(t4) -> drawer updates
      //     to "运行中" and clears the stale detail error.
      const manualFailRunId = "run-legacy-failed-manual-refresh-keeps-inflight-reconcile";
      const mfRunningT2 = makeLegacyRun(manualFailRunId, "running", t2);
      const mfWaitingT1 = makeLegacyRun(manualFailRunId, "waiting_approval", t1);
      const mfRunningT4 = makeLegacyRun(manualFailRunId, "running", t4);
      const mfNewTurn: AcpTurn = {
        ...makeTurn(manualFailRunId, 2),
        payload: { text: "reconcile output after failed manual refresh" },
        updated_at: t4,
      };
      listSpy.mockResolvedValue({ host_online: true, runs: [mfRunningT2] });
      detailSpy.mockResolvedValue({
        run: mfRunningT2,
        turns: [{ ...makeTurn(manualFailRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={manualFailRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });

      // Confirm waiting_approval(t1) with floor t2
      detailSpy.mockResolvedValueOnce({
        run: mfWaitingT1,
        turns: [{ ...makeTurn(manualFailRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, manualFailRunId, {
            kind: "run_status",
            run: mfWaitingT1,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === manualFailRunId)?.status).toBe(
        "waiting_approval",
      );

      let resolveInflightReconcile!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      const inflightReconcilePromise = new Promise<{
        run: SubagentRunView;
        turns: AcpTurn[];
      }>((resolve) => {
        resolveInflightReconcile = resolve;
      });
      detailSpy
        .mockReturnValueOnce(inflightReconcilePromise)
        .mockRejectedValueOnce(new Error(busyMsg));

      // Step 1: Live WS running(t4 > floorTs) triggers reconcileLegacyApproval (in-flight)
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, manualFailRunId, {
            kind: "run_status",
            run: mfRunningT4,
          }),
        );
        await Promise.resolve();
      });

      // Step 2: While reconcile is in-flight, user clicks "刷新" -> bumps detailGen and fails 503
      const mfRefreshBtn = host.querySelector(
        'button[aria-label="刷新"]',
      ) as HTMLButtonElement | null;
      expect(mfRefreshBtn).not.toBeNull();
      await act(async () => {
        mfRefreshBtn!.click();
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(host.textContent).toContain(busyMsg);
      expect(mfRefreshBtn!.disabled).toBe(false);

      // Step 3: In-flight reconcile resolves with running(t4) + new turn -> drawer updates to
      // "运行中", shows new turn, and clears stale detail error
      await act(async () => {
        resolveInflightReconcile({
          run: mfRunningT4,
          turns: [{ ...makeTurn(manualFailRunId, 1), updated_at: t1 }, mfNewTurn],
        });
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === manualFailRunId)?.status).toBe("running");
      expect(host.textContent).toContain("运行中");
      expect(host.textContent).toContain("reconcile output after failed manual refresh");
      expect(host.textContent).not.toContain(busyMsg);

      // 27. Devin #4853492248 — List view runs with an active floorEntry must stay protected
      //     from delayed queued WS running(ts > floorTs) frames:
      //     reconcile confirms 4th waiting_approval -> user navigates back to list -> delayed
      //     queued WS running(t4 > floorTs) arrives -> list stays "待审批" (reconcile confirms
      //     waiting_approval) -> user reopens detail -> shows "待审批".
      const listProtectRunId = "run-legacy-list-view-protects-floor";
      const lpRunningT2 = makeLegacyRun(listProtectRunId, "running", t2);
      const lpWaitingT1 = makeLegacyRun(listProtectRunId, "waiting_approval", t1);
      const lpRunningT4 = makeLegacyRun(listProtectRunId, "running", t4);
      listSpy.mockResolvedValue({ host_online: true, runs: [lpRunningT2] });
      detailSpy.mockResolvedValue({
        run: lpRunningT2,
        turns: [{ ...makeTurn(listProtectRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={listProtectRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });

      // Confirm waiting_approval(t1) with floor t2, epoch E1
      detailSpy.mockResolvedValueOnce({
        run: lpWaitingT1,
        turns: [{ ...makeTurn(listProtectRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, listProtectRunId, {
            kind: "run_status",
            run: lpWaitingT1,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === listProtectRunId)?.status).toBe(
        "waiting_approval",
      );

      // 4th live WS waiting_approval(t1) advances floorEntry.epoch to E2
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, listProtectRunId, {
            kind: "run_status",
            run: lpWaitingT1,
          }),
        );
        await Promise.resolve();
      });

      // User navigates back to list view (selectedRunId -> null, activeSubagentRunId -> null)
      const backBtn = host.querySelector(
        'button[aria-label="返回子代理列表"]',
      ) as HTMLButtonElement | null;
      expect(backBtn).not.toBeNull();
      await act(async () => {
        backBtn!.click();
        await Promise.resolve();
        await Promise.resolve();
      });
      const listRow = host.querySelector(
        `button[data-testid="subagent-row-${listProtectRunId}"]`,
      ) as HTMLButtonElement | null;
      expect(listRow).not.toBeNull();
      expect(listRow!.textContent).toContain("待审批");

      // Delayed queued WS running(t4 > floorTs) arrives while on list view -> protected & reconciled
      const callsBeforeListWs = detailSpy.mock.calls.length;
      detailSpy.mockResolvedValueOnce({
        run: lpWaitingT1,
        turns: [{ ...makeTurn(listProtectRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, listProtectRunId, {
            kind: "run_status",
            run: lpRunningT4,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(detailSpy.mock.calls.length).toBe(callsBeforeListWs + 1);
      expect(getState().subagentRuns.find((r) => r.id === listProtectRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(listRow!.textContent).toContain("待审批");
      expect(listRow!.textContent).not.toContain("运行中");

      // User reopens detail view -> shows "待审批" (not "运行中")
      detailSpy.mockResolvedValueOnce({
        run: lpWaitingT1,
        turns: [{ ...makeTurn(listProtectRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        listRow!.click();
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === listProtectRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");
      expect(host.textContent).not.toContain("运行中");

      // 28. Devin #4853606910 (forward direction) — An older in-flight manual refresh resolving
      //     first with waiting_approval must NOT discard a newer reconcileLegacyApproval that
      //     started after it and returns running + new turn.
      const fwdRunId = "run-legacy-older-refresh-does-not-drop-newer-reconcile-forward";
      const fwdRunningT2 = makeLegacyRun(fwdRunId, "running", t2);
      const fwdWaitingT1 = makeLegacyRun(fwdRunId, "waiting_approval", t1);
      const fwdRunningT4 = makeLegacyRun(fwdRunId, "running", t4);
      const fwdNewTurn: AcpTurn = {
        ...makeTurn(fwdRunId, 2),
        payload: { text: "forward reconcile output after older manual refresh" },
        updated_at: t4,
      };
      listSpy.mockResolvedValue({ host_online: true, runs: [fwdRunningT2] });
      detailSpy.mockResolvedValue({
        run: fwdRunningT2,
        turns: [{ ...makeTurn(fwdRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={fwdRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });

      // Confirm waiting_approval(t1) with floor t2
      detailSpy.mockResolvedValueOnce({
        run: fwdWaitingT1,
        turns: [{ ...makeTurn(fwdRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, fwdRunId, {
            kind: "run_status",
            run: fwdWaitingT1,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === fwdRunId)?.status).toBe(
        "waiting_approval",
      );

      let resolveOlderFwdRefresh!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      const olderFwdRefreshPromise = new Promise<{ run: SubagentRunView; turns: AcpTurn[] }>(
        (resolve) => {
          resolveOlderFwdRefresh = resolve;
        },
      );
      let resolveNewerFwdReconcile!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      const newerFwdReconcilePromise = new Promise<{ run: SubagentRunView; turns: AcpTurn[] }>(
        (resolve) => {
          resolveNewerFwdReconcile = resolve;
        },
      );
      detailSpy
        .mockReturnValueOnce(olderFwdRefreshPromise)
        .mockReturnValueOnce(newerFwdReconcilePromise);

      // Step 1: User clicks "刷新" -> older manual refresh starts (reads waiting_approval)
      const fwdRefreshBtn = host.querySelector(
        'button[aria-label="刷新"]',
      ) as HTMLButtonElement | null;
      expect(fwdRefreshBtn).not.toBeNull();
      await act(async () => {
        fwdRefreshBtn!.click();
        await Promise.resolve();
      });

      // Step 2: Task resumes on host -> live WS running(t4) triggers newer reconcileLegacyApproval
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, fwdRunId, {
            kind: "run_status",
            run: fwdRunningT4,
          }),
        );
        await Promise.resolve();
      });

      // Step 3: Older manual refresh resolves FIRST with waiting_approval(t1)
      await act(async () => {
        resolveOlderFwdRefresh({
          run: fwdWaitingT1,
          turns: [{ ...makeTurn(fwdRunId, 1), updated_at: t1 }],
        });
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === fwdRunId)?.status).toBe(
        "waiting_approval",
      );

      // Step 4: Newer reconcile resolves SECOND with running(t4) + new turn -> must NOT be dropped
      await act(async () => {
        resolveNewerFwdReconcile({
          run: fwdRunningT4,
          turns: [{ ...makeTurn(fwdRunId, 1), updated_at: t1 }, fwdNewTurn],
        });
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === fwdRunId)?.status).toBe("running");
      expect(host.textContent).toContain("运行中");
      expect(host.textContent).toContain("forward reconcile output after older manual refresh");
      expect(host.textContent).not.toContain("待审批");

      // 29. Devin #4853606910 (reverse direction) — An older in-flight manual refresh resolving
      //     first with older running(t2) must NOT discard a newer reconcileLegacyApproval that
      //     started after it and confirms real waiting_approval(t1).
      const revRunId = "run-legacy-older-refresh-does-not-drop-newer-reconcile-reverse";
      const revRunningT2 = makeLegacyRun(revRunId, "running", t2);
      const revWaitingT1 = makeLegacyRun(revRunId, "waiting_approval", t1);
      listSpy.mockResolvedValue({ host_online: true, runs: [revRunningT2] });
      detailSpy.mockResolvedValue({
        run: revRunningT2,
        turns: [{ ...makeTurn(revRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={revRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === revRunId)?.status).toBe("running");

      let resolveOlderRevRefresh!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      const olderRevRefreshPromise = new Promise<{ run: SubagentRunView; turns: AcpTurn[] }>(
        (resolve) => {
          resolveOlderRevRefresh = resolve;
        },
      );
      let resolveNewerRevReconcile!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      const newerRevReconcilePromise = new Promise<{ run: SubagentRunView; turns: AcpTurn[] }>(
        (resolve) => {
          resolveNewerRevReconcile = resolve;
        },
      );
      detailSpy
        .mockReturnValueOnce(olderRevRefreshPromise)
        .mockReturnValueOnce(newerRevReconcilePromise);

      // Step 1: User clicks "刷新" -> older manual refresh starts (reads older running(t2))
      const revRefreshBtn = host.querySelector(
        'button[aria-label="刷新"]',
      ) as HTMLButtonElement | null;
      expect(revRefreshBtn).not.toBeNull();
      await act(async () => {
        revRefreshBtn!.click();
        await Promise.resolve();
      });

      // Step 2: Real waiting_approval(t1) arrives over live WS -> triggers newer reconcileLegacyApproval
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, revRunId, {
            kind: "run_status",
            run: revWaitingT1,
          }),
        );
        await Promise.resolve();
      });

      // Step 3: Older manual refresh resolves FIRST with older running(t2)
      await act(async () => {
        resolveOlderRevRefresh({
          run: revRunningT2,
          turns: [{ ...makeTurn(revRunId, 1), updated_at: t1 }],
        });
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === revRunId)?.status).toBe("running");

      // Step 4: Newer reconcile resolves SECOND confirming waiting_approval(t1) -> must NOT be dropped
      await act(async () => {
        resolveNewerRevReconcile({
          run: revWaitingT1,
          turns: [{ ...makeTurn(revRunId, 1), updated_at: t1 }],
        });
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === revRunId)?.status).toBe(
        "waiting_approval",
      );
      expect(host.textContent).toContain("待审批");
      expect(host.textContent).not.toContain("运行中");

      // 30. Devin #4853684410 — Earlier reconcileLegacyApproval starting BEFORE a manual
      //     loadRunDetail must NOT be discarded when the later manual refresh resolves first
      //     with waiting_approval(t1) and the earlier reconcile executes later on the legacy
      //     host reading running(t4) + new turn (with no further WS frame).
      const execOrderRunId = "run-legacy-reconcile-first-refresh-second-fresher-reconcile";
      const execRunningT2 = makeLegacyRun(execOrderRunId, "running", t2);
      const execWaitingT1 = makeLegacyRun(execOrderRunId, "waiting_approval", t1);
      const execOldResumeT3 = makeLegacyRun(execOrderRunId, "running", t3);
      const execRunningT4 = makeLegacyRun(execOrderRunId, "running", t4);
      const execNewTurn: AcpTurn = {
        ...makeTurn(execOrderRunId, 2),
        payload: {
          text: "fresher reconcile output after later manual refresh returned waiting_approval",
        },
        updated_at: t4,
      };
      listSpy.mockResolvedValue({ host_online: true, runs: [execRunningT2] });
      detailSpy.mockResolvedValue({
        run: execRunningT2,
        turns: [{ ...makeTurn(execOrderRunId, 1), updated_at: t1 }],
      });
      await act(async () => {
        root.render(
          <SubagentDrawer
            supervisor={supervisorProp}
            conversationId="conv-legacy"
            hostId="host-legacy-1"
            initialRunId={execOrderRunId}
            onClose={() => {}}
          />,
        );
        await Promise.resolve();
        await Promise.resolve();
      });

      // Establish legacyApprovalFloor on waiting_approval(t1) after live running(t2)
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, execOrderRunId, {
            kind: "run_status",
            run: execRunningT2,
          }),
        );
        setState((s) =>
          applySubagentStreamEvent(s, execOrderRunId, {
            kind: "run_status",
            run: execWaitingT1,
          }),
        );
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === execOrderRunId)?.status).toBe(
        "waiting_approval",
      );

      let resolveEarlierReconcile!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      const earlierReconcilePromise = new Promise<{ run: SubagentRunView; turns: AcpTurn[] }>(
        (resolve) => {
          resolveEarlierReconcile = resolve;
        },
      );
      let resolveLaterRefresh!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
      const laterRefreshPromise = new Promise<{ run: SubagentRunView; turns: AcpTurn[] }>(
        (resolve) => {
          resolveLaterRefresh = resolve;
        },
      );
      detailSpy
        .mockReturnValueOnce(earlierReconcilePromise)
        .mockReturnValueOnce(laterRefreshPromise);

      // Step 1: An old recovery frame triggers reconcileLegacyApproval FIRST
      await act(async () => {
        setState((s) =>
          applySubagentStreamEvent(s, execOrderRunId, {
            kind: "run_status",
            run: execOldResumeT3,
          }),
        );
        await Promise.resolve();
      });

      // Step 2: User clicks "刷新" -> manual loadRunDetail starts SECOND
      const execRefreshBtn = host.querySelector(
        'button[aria-label="刷新"]',
      ) as HTMLButtonElement | null;
      expect(execRefreshBtn).not.toBeNull();
      await act(async () => {
        execRefreshBtn!.click();
        await Promise.resolve();
      });

      // Step 3: Later manual refresh reads waiting_approval(t1) on host and resolves FIRST
      await act(async () => {
        resolveLaterRefresh({
          run: execWaitingT1,
          turns: [{ ...makeTurn(execOrderRunId, 1), updated_at: t1 }],
        });
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === execOrderRunId)?.status).toBe(
        "waiting_approval",
      );

      // Step 4: Approval passes -> earlier reconcile reads running(t4) + new turn and resolves SECOND
      //         (no further WS frame arrives). Drawer must update to "运行中" and show the new turn.
      await act(async () => {
        resolveEarlierReconcile({
          run: execRunningT4,
          turns: [{ ...makeTurn(execOrderRunId, 1), updated_at: t1 }, execNewTurn],
        });
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(getState().subagentRuns.find((r) => r.id === execOrderRunId)?.status).toBe("running");
      expect(host.textContent).toContain("运行中");
      expect(host.textContent).toContain(
        "fresher reconcile output after later manual refresh returned waiting_approval",
      );
      expect(host.textContent).not.toContain("待审批");

      // 31. Devin #4853801122 — Silent reconcileLegacyApproval Case A starts while
      //     running(t2) and reads waiting_approval(t1) (delayed). Meanwhile approval
      //     resumes under NTP clock rollback (t_rollback < t2, tested for both
      //     t1 < t_rollback < t2 and severe rollback t_rollback < t1 < t2), manual
      //     refresh + live WS deliver running(t_rollback) + new output. When the
      //     delayed reconcile returns waiting_approval(t1), drawer MUST stay "运行中"
      //     with the new output intact instead of regressing to "待审批".
      const tRollbackMid = "2026-01-01T00:00:01.500000Z"; // t1 < tRollbackMid < t2
      const tRollbackSevere = "2026-01-01T00:00:00.500000Z"; // tRollbackSevere < t1 < t2
      for (const [caseTag, tRollback] of [
        ["mid", tRollbackMid],
        ["severe", tRollbackSevere],
      ] as const) {
        const ntpCaseARunId = `run-legacy-case-a-ntp-rollback-${caseTag}`;
        const ntpRunningT2 = makeLegacyRun(ntpCaseARunId, "running", t2);
        const ntpWaitingT1 = makeLegacyRun(ntpCaseARunId, "waiting_approval", t1);
        const ntpRunningRollback = makeLegacyRun(ntpCaseARunId, "running", tRollback);
        const ntpTurn1: AcpTurn = {
          ...makeTurn(ntpCaseARunId, 1),
          updated_at: t1,
        };
        const ntpResumedTurn: AcpTurn = {
          ...makeTurn(ntpCaseARunId, 2),
          payload: { text: `ntp rollback resumed output (${caseTag})` },
          updated_at: tRollback,
        };

        // Initial HTTP load delivers running(t2) (no live watermark yet)
        listSpy.mockResolvedValue({ host_online: true, runs: [ntpRunningT2] });
        detailSpy.mockResolvedValue({
          run: ntpRunningT2,
          turns: [ntpTurn1],
        });
        await act(async () => {
          root.render(
            <SubagentDrawer
              supervisor={supervisorProp}
              conversationId="conv-legacy"
              hostId="host-legacy-1"
              initialRunId={ntpCaseARunId}
              onClose={() => {}}
            />,
          );
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(getState().subagentRuns.find((r) => r.id === ntpCaseARunId)?.status).toBe("running");

        let resolveDelayedReconcile!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
        const delayedReconcilePromise = new Promise<{
          run: SubagentRunView;
          turns: AcpTurn[];
        }>((resolve) => {
          resolveDelayedReconcile = resolve;
        });
        detailSpy
          .mockReturnValueOnce(delayedReconcilePromise)
          .mockResolvedValueOnce({
            run: ntpRunningRollback,
            turns: [ntpTurn1, ntpResumedTurn],
          })
          .mockResolvedValueOnce({
            run: ntpRunningRollback,
            turns: [ntpTurn1, ntpResumedTurn],
          });

        // Step 1: Legacy WS waiting_approval(t1) while running(t2) (without live watermark)
        //         triggers silent reconcileLegacyApproval Case A (delayed on waiting_approval(t1))
        await act(async () => {
          setState((s) =>
            applySubagentStreamEvent(s, ntpCaseARunId, {
              kind: "run_status",
              run: ntpWaitingT1,
            }),
          );
          await Promise.resolve();
        });

        // Step 2: Live WS establishes waiting_approval(t1) with legacyApprovalFloor at t2,
        //         then approval resumes on host under NTP rollback with running(tRollback).
        //         Manual refresh + live WS deliver running(tRollback) + new output.
        await act(async () => {
          setState((s) =>
            applySubagentStreamEvent(s, ntpCaseARunId, {
              kind: "run_status",
              run: ntpRunningT2,
            }),
          );
          setState((s) =>
            applySubagentStreamEvent(s, ntpCaseARunId, {
              kind: "run_status",
              run: ntpWaitingT1,
            }),
          );
          await Promise.resolve();
        });
        expect(getState().subagentRuns.find((r) => r.id === ntpCaseARunId)?.status).toBe(
          "waiting_approval",
        );

        const ntpRefreshBtn = host.querySelector(
          'button[aria-label="刷新"]',
        ) as HTMLButtonElement | null;
        expect(ntpRefreshBtn).not.toBeNull();
        await act(async () => {
          ntpRefreshBtn!.click();
          await Promise.resolve();
          await Promise.resolve();
          await Promise.resolve();
        });
        await act(async () => {
          setState((s) =>
            applySubagentStreamEvent(s, ntpCaseARunId, {
              kind: "run_status",
              run: ntpRunningRollback,
            }),
          );
          await Promise.resolve();
        });
        expect(getState().subagentRuns.find((r) => r.id === ntpCaseARunId)?.status).toBe("running");
        expect(getState().subagentRuns.find((r) => r.id === ntpCaseARunId)?.updated_at).toBe(
          tRollback,
        );
        expect(host.textContent).toContain("运行中");
        expect(host.textContent).toContain(`ntp rollback resumed output (${caseTag})`);

        // Step 3: Delayed silent reconcile from Step 1 finally returns waiting_approval(t1).
        //         Because currentRun is running(tRollback) with tRollback !== t2, Case A must
        //         NOT overwrite currentRun directly; it schedules one settling follow-up reconcile
        //         which confirms running(tRollback), so drawer stays "运行中" with new output intact.
        const callsBeforeDelayedResolve = detailSpy.mock.calls.length;
        await act(async () => {
          resolveDelayedReconcile({
            run: ntpWaitingT1,
            turns: [ntpTurn1],
          });
          await Promise.resolve();
          await Promise.resolve();
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(detailSpy.mock.calls.length).toBe(callsBeforeDelayedResolve + 1);
        expect(getState().subagentRuns.find((r) => r.id === ntpCaseARunId)?.status).toBe("running");
        expect(getState().subagentRuns.find((r) => r.id === ntpCaseARunId)?.updated_at).toBe(
          tRollback,
        );
        expect(host.textContent).toContain("运行中");
        expect(host.textContent).toContain(`ntp rollback resumed output (${caseTag})`);
        expect(host.textContent).not.toContain("待审批");
      }

      // 31b. Devin #4853904875 — Silent reconcileLegacyApproval Case A starts while
      //      running(t2). Under NTP clock rollback (t_rollback < t2, tested for both
      //      moderate and severe rollback), approval 1 resumes to running(t_rollback)
      //      via manual refresh + WS. Then the same attempt enters a NEW waiting_approval
      //      whose WS frame is dropped, and the earlier reconcile finally executes on the
      //      host now and returns waiting_approval(t1).
      //      - Regardless of turns, Case A never arbitrates status by turns: it keeps
      //        currentRun, merges any new turns, and schedules ONE sequential follow-up
      //        reconcile (with observedUpdatedAt = t_rollback), which confirms
      //        waiting_approval(t1) and transitions the drawer to "待审批".
      for (const [caseTag, tRollback, withNewerPermTurn] of [
        ["mid-same-turns", tRollbackMid, false],
        ["severe-same-turns", tRollbackSevere, false],
        ["severe-newer-turn", tRollbackSevere, true],
      ] as const) {
        const droppedWsRunId = `run-legacy-case-a-dropped-ws-${caseTag}`;
        const dwRunningT2 = makeLegacyRun(droppedWsRunId, "running", t2);
        const dwWaitingT1 = makeLegacyRun(droppedWsRunId, "waiting_approval", t1);
        const dwRunningRollback = makeLegacyRun(droppedWsRunId, "running", tRollback);
        const dwTurn1: AcpTurn = {
          ...makeTurn(droppedWsRunId, 1),
          updated_at: t1,
        };
        const dwResumedTurn: AcpTurn = {
          ...makeTurn(droppedWsRunId, 2),
          payload: { text: `resumed before next approval (${caseTag})` },
          updated_at: tRollback,
        };
        const dwPermTurn: AcpTurn = {
          ...makeTurn(droppedWsRunId, 3),
          role: "permission",
          status: "pending",
          payload: { reason: `dropped ws approval prompt (${caseTag})` },
          updated_at: tRollback,
        };

        listSpy.mockResolvedValue({ host_online: true, runs: [dwRunningT2] });
        detailSpy.mockResolvedValue({
          run: dwRunningT2,
          turns: [dwTurn1],
        });
        await act(async () => {
          root.render(
            <SubagentDrawer
              supervisor={supervisorProp}
              conversationId="conv-legacy"
              hostId="host-legacy-1"
              initialRunId={droppedWsRunId}
              onClose={() => {}}
            />,
          );
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(getState().subagentRuns.find((r) => r.id === droppedWsRunId)?.status).toBe(
          "running",
        );

        let resolveEarlierReconcile!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
        const earlierReconcilePromise = new Promise<{
          run: SubagentRunView;
          turns: AcpTurn[];
        }>((resolve) => {
          resolveEarlierReconcile = resolve;
        });
        const followupTurns = withNewerPermTurn
          ? [dwTurn1, dwResumedTurn, dwPermTurn]
          : [dwTurn1, dwResumedTurn];
        detailSpy
          .mockReturnValueOnce(earlierReconcilePromise)
          .mockResolvedValueOnce({
            run: dwRunningRollback,
            turns: [dwTurn1, dwResumedTurn],
          })
          .mockResolvedValueOnce({
            run: dwWaitingT1,
            turns: followupTurns,
          });

        // Step 1: Legacy WS waiting_approval(t1) while running(t2) (no live watermark)
        //         starts silent reconcileLegacyApproval Case A with observedUpdatedAt = t2.
        await act(async () => {
          setState((s) =>
            applySubagentStreamEvent(s, droppedWsRunId, {
              kind: "run_status",
              run: dwWaitingT1,
            }),
          );
          await Promise.resolve();
        });

        // Step 2: Approval 1 enters waiting_approval(t1), then resumes under NTP rollback
        //         to running(tRollback) via manual refresh + live WS.
        await act(async () => {
          setState((s) =>
            applySubagentStreamEvent(s, droppedWsRunId, {
              kind: "run_status",
              run: dwRunningT2,
            }),
          );
          setState((s) =>
            applySubagentStreamEvent(s, droppedWsRunId, {
              kind: "run_status",
              run: dwWaitingT1,
            }),
          );
          await Promise.resolve();
        });
        const dwRefreshBtn = host.querySelector(
          'button[aria-label="刷新"]',
        ) as HTMLButtonElement | null;
        expect(dwRefreshBtn).not.toBeNull();
        await act(async () => {
          dwRefreshBtn!.click();
          await Promise.resolve();
          await Promise.resolve();
          await Promise.resolve();
        });
        await act(async () => {
          setState((s) =>
            applySubagentStreamEvent(s, droppedWsRunId, {
              kind: "run_status",
              run: dwRunningRollback,
            }),
          );
          await Promise.resolve();
        });
        expect(getState().subagentRuns.find((r) => r.id === droppedWsRunId)?.status).toBe(
          "running",
        );
        expect(getState().subagentRuns.find((r) => r.id === droppedWsRunId)?.updated_at).toBe(
          tRollback,
        );

        // Step 3: Same attempt enters a NEW waiting_approval on the host, whose WS frame
        //         is dropped. The earlier reconcile from Step 1 finally reads SQLite now
        //         and returns waiting_approval(t1).
        const callsBeforeEarlierResolve = detailSpy.mock.calls.length;
        await act(async () => {
          resolveEarlierReconcile({
            run: dwWaitingT1,
            turns: followupTurns,
          });
          await Promise.resolve();
          await Promise.resolve();
          await Promise.resolve();
          await Promise.resolve();
        });

        expect(detailSpy.mock.calls.length).toBe(callsBeforeEarlierResolve + 1);
        expect(getState().subagentRuns.find((r) => r.id === droppedWsRunId)?.status).toBe(
          "waiting_approval",
        );
        expect(host.textContent).toContain("待审批");
        expect(host.textContent).not.toContain("运行中");
        if (withNewerPermTurn) {
          expect(host.textContent).toContain(`dropped ws approval prompt (${caseTag})`);
        }
      }

      // 32. PR #48 issue comment #7539698091 (Codex P2) — Overlapping legacy HTTP detail
      //     contradiction on the SAME approval epoch (no new WS push yet):
      //     Because legacy host subagent_detail reads run and turns in separate SQLite
      //     queries, status is never arbitrated by turns; every overlapping contradiction
      //     preserves the current status, merges turns, and schedules ONE sequential
      //     follow-up reconcile to settle on authoritative SQLite state:
      //     (a) Order 1 (manual refresh waiting_approval resolves FIRST, stale reconcile running
      //         resolves SECOND, equivalent turns): must NOT regress to "运行中"; triggers one
      //         follow-up reconcile confirming "待审批".
      //     (b) Order 1 with newer permission turn on manual refresh: stays "待审批" with the
      //         permission turn intact after one settling follow-up reconcile.
      //     (c) Order 2 (stale reconcile running resolves FIRST, manual refresh waiting_approval
      //         resolves SECOND, equivalent turns): triggers one follow-up reconcile and
      //         converges to "待审批" instead of staying stuck on "运行中".
      //     (d) Order 2 with newer permission turn on manual refresh: merges the permission turn,
      //         triggers one follow-up reconcile, and settles on "待审批".
      //     (e) Order 1 where host truly resumed running(t4) with equivalent turns: follow-up
      //         reconcile confirms "运行中".
      for (const variant of [
        "order1-same-turns-confirm-waiting",
        "order1-newer-turn-waiting",
        "order2-same-turns-confirm-waiting",
        "order2-newer-turn-waiting",
        "order1-same-turns-confirm-running",
      ] as const) {
        const conflictRunId = `run-legacy-overlap-conflict-${variant}`;
        const conflictRunningT2 = makeLegacyRun(conflictRunId, "running", t2);
        const conflictWaitingT1 = makeLegacyRun(conflictRunId, "waiting_approval", t1);
        const conflictRunningT3 = makeLegacyRun(conflictRunId, "running", t3);
        const conflictRunningT4 = makeLegacyRun(conflictRunId, "running", t4);
        const conflictTurn1: AcpTurn = {
          ...makeTurn(conflictRunId, 1),
          updated_at: t1,
        };
        const conflictApproval2Turn: AcpTurn = {
          ...makeTurn(conflictRunId, 2),
          role: "permission",
          status: "pending",
          payload: { reason: `second approval prompt (${variant})` },
          updated_at: t3,
        };

        listSpy.mockResolvedValue({ host_online: true, runs: [conflictRunningT2] });
        detailSpy.mockResolvedValue({
          run: conflictRunningT2,
          turns: [conflictTurn1],
        });
        await act(async () => {
          root.render(
            <SubagentDrawer
              supervisor={supervisorProp}
              conversationId="conv-legacy"
              hostId="host-legacy-1"
              initialRunId={conflictRunId}
              onClose={() => {}}
            />,
          );
          await Promise.resolve();
          await Promise.resolve();
        });

        // Establish legacyApprovalFloor(t2, epoch=E) on waiting_approval(t1)
        await act(async () => {
          setState((s) =>
            applySubagentStreamEvent(s, conflictRunId, {
              kind: "run_status",
              run: conflictRunningT2,
            }),
          );
          setState((s) =>
            applySubagentStreamEvent(s, conflictRunId, {
              kind: "run_status",
              run: conflictWaitingT1,
            }),
          );
          await Promise.resolve();
        });
        expect(getState().subagentRuns.find((r) => r.id === conflictRunId)?.status).toBe(
          "waiting_approval",
        );

        let resolveConflictReconcile!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
        const conflictReconcilePromise = new Promise<{
          run: SubagentRunView;
          turns: AcpTurn[];
        }>((resolve) => {
          resolveConflictReconcile = resolve;
        });
        let resolveConflictRefresh!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
        const conflictRefreshPromise = new Promise<{
          run: SubagentRunView;
          turns: AcpTurn[];
        }>((resolve) => {
          resolveConflictRefresh = resolve;
        });

        const followUpRun =
          variant === "order1-same-turns-confirm-running" ? conflictRunningT4 : conflictWaitingT1;
        detailSpy
          .mockReturnValueOnce(conflictReconcilePromise)
          .mockReturnValueOnce(conflictRefreshPromise)
          .mockResolvedValueOnce({
            run: followUpRun,
            turns: [conflictTurn1],
          });

        // Step 1: Approval #1 resumes -> live running(t3) triggers background reconcileLegacyApproval
        await act(async () => {
          setState((s) =>
            applySubagentStreamEvent(s, conflictRunId, {
              kind: "run_status",
              run: conflictRunningT3,
            }),
          );
          await Promise.resolve();
        });

        // Step 2: User clicks "刷新" -> manual loadRunDetail starts on the SAME approval epoch
        const conflictRefreshBtn = host.querySelector(
          'button[aria-label="刷新"]',
        ) as HTMLButtonElement | null;
        expect(conflictRefreshBtn).not.toBeNull();
        await act(async () => {
          conflictRefreshBtn!.click();
          await Promise.resolve();
        });

        const callsBeforeResolutions = detailSpy.mock.calls.length;
        const refreshTurns = variant.includes("newer-turn")
          ? [conflictTurn1, conflictApproval2Turn]
          : [conflictTurn1];
        const reconcileRun =
          variant === "order1-same-turns-confirm-running" ? conflictRunningT4 : conflictRunningT3;

        if (variant.startsWith("order1")) {
          // Manual refresh resolves FIRST with waiting_approval(t1)
          await act(async () => {
            resolveConflictRefresh({
              run: conflictWaitingT1,
              turns: refreshTurns,
            });
            await Promise.resolve();
            await Promise.resolve();
          });
          expect(getState().subagentRuns.find((r) => r.id === conflictRunId)?.status).toBe(
            "waiting_approval",
          );

          // Delayed background reconcile resolves SECOND with running
          await act(async () => {
            resolveConflictReconcile({
              run: reconcileRun,
              turns: [conflictTurn1],
            });
            await Promise.resolve();
            await Promise.resolve();
            await Promise.resolve();
            await Promise.resolve();
          });
        } else {
          // Background reconcile resolves FIRST with stale running(t3)
          await act(async () => {
            resolveConflictReconcile({
              run: reconcileRun,
              turns: [conflictTurn1],
            });
            await Promise.resolve();
            await Promise.resolve();
          });
          expect(getState().subagentRuns.find((r) => r.id === conflictRunId)?.status).toBe(
            "running",
          );

          // Manual refresh resolves SECOND with Approval #2 waiting_approval(t1)
          await act(async () => {
            resolveConflictRefresh({
              run: conflictWaitingT1,
              turns: refreshTurns,
            });
            await Promise.resolve();
            await Promise.resolve();
            await Promise.resolve();
            await Promise.resolve();
          });
        }

        if (variant === "order1-same-turns-confirm-running") {
          expect(detailSpy.mock.calls.length).toBe(callsBeforeResolutions + 1);
          expect(getState().subagentRuns.find((r) => r.id === conflictRunId)?.status).toBe(
            "running",
          );
          expect(host.textContent).toContain("运行中");
          expect(host.textContent).not.toContain("待审批");
        } else {
          expect(detailSpy.mock.calls.length).toBe(callsBeforeResolutions + 1);
          expect(getState().subagentRuns.find((r) => r.id === conflictRunId)?.status).toBe(
            "waiting_approval",
          );
          expect(host.textContent).toContain("待审批");
          expect(host.textContent).not.toContain("运行中");
          if (variant.includes("newer-turn")) {
            expect(
              getState().subagentTurns[conflictRunId]?.some(
                (t) => t.id === conflictApproval2Turn.id,
              ),
            ).toBe(true);
            expect(host.textContent).toContain(`second approval prompt (${variant})`);
          }
        }
      }

      // 33. Devin #4854058774 — Legacy host subagent_detail reads run and turns in two
      //     separate SQLite queries (not a single transaction). Manual refresh starts
      //     while waiting_approval and reads run.status = "waiting_approval" (t1) before
      //     approval succeeds. Approval then succeeds: WS resume frame running(t3) triggers
      //     reconcileLegacyApproval, which returns FIRST with running(t3) and earlier turns
      //     ([turn1]). Afterward, the manual refresh completes its second query and returns
      //     the stale run.status = "waiting_approval" (t1) alongside newer post-resume turns
      //     ([turn1, resumedTurn]). Drawer MUST NOT trust the newer turns to revert status
      //     back to "待审批": it stays "运行中", preserves the post-resume turn, triggers one
      //     sequential follow-up reconcile confirming "运行中", and never reverts to "待审批".
      {
        const splitReadRunId = "run-legacy-split-read-4854058774";
        const srRunningT2 = makeLegacyRun(splitReadRunId, "running", t2);
        const srWaitingT1 = makeLegacyRun(splitReadRunId, "waiting_approval", t1);
        const srRunningT3 = makeLegacyRun(splitReadRunId, "running", t3);
        const srTurn1: AcpTurn = {
          ...makeTurn(splitReadRunId, 1),
          updated_at: t1,
        };
        const srPostResumeTurn: AcpTurn = {
          ...makeTurn(splitReadRunId, 2),
          payload: { text: "post-resume output read by manual refresh (#4854058774)" },
          updated_at: t3,
        };

        listSpy.mockResolvedValue({ host_online: true, runs: [srRunningT2] });
        detailSpy.mockResolvedValue({
          run: srRunningT2,
          turns: [srTurn1],
        });
        await act(async () => {
          root.render(
            <SubagentDrawer
              supervisor={supervisorProp}
              conversationId="conv-legacy"
              hostId="host-legacy-1"
              initialRunId={splitReadRunId}
              onClose={() => {}}
            />,
          );
          await Promise.resolve();
          await Promise.resolve();
        });

        // Establish legacyApprovalFloor(t2, epoch=E) on waiting_approval(t1)
        await act(async () => {
          setState((s) =>
            applySubagentStreamEvent(s, splitReadRunId, {
              kind: "run_status",
              run: srRunningT2,
            }),
          );
          setState((s) =>
            applySubagentStreamEvent(s, splitReadRunId, {
              kind: "run_status",
              run: srWaitingT1,
            }),
          );
          await Promise.resolve();
        });
        expect(getState().subagentRuns.find((r) => r.id === splitReadRunId)?.status).toBe(
          "waiting_approval",
        );

        let resolveManualRefresh!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
        const manualRefreshPromise = new Promise<{
          run: SubagentRunView;
          turns: AcpTurn[];
        }>((resolve) => {
          resolveManualRefresh = resolve;
        });
        let resolveResumeReconcile!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
        const resumeReconcilePromise = new Promise<{
          run: SubagentRunView;
          turns: AcpTurn[];
        }>((resolve) => {
          resolveResumeReconcile = resolve;
        });
        let resolveSettlingReconcile!: (val: { run: SubagentRunView; turns: AcpTurn[] }) => void;
        const settlingReconcilePromise = new Promise<{
          run: SubagentRunView;
          turns: AcpTurn[];
        }>((resolve) => {
          resolveSettlingReconcile = resolve;
        });

        detailSpy
          .mockReturnValueOnce(manualRefreshPromise)
          .mockReturnValueOnce(resumeReconcilePromise)
          .mockReturnValueOnce(settlingReconcilePromise);

        // Step 1: User clicks manual refresh while waiting_approval (host query 1 reads waiting_approval)
        const srRefreshBtn = host.querySelector(
          'button[aria-label="刷新"]',
        ) as HTMLButtonElement | null;
        expect(srRefreshBtn).not.toBeNull();
        await act(async () => {
          srRefreshBtn!.click();
          await Promise.resolve();
        });

        // Step 2: Approval succeeds -> WS resume frame running(t3) triggers reconcileLegacyApproval
        await act(async () => {
          setState((s) =>
            applySubagentStreamEvent(s, splitReadRunId, {
              kind: "run_status",
              run: srRunningT3,
            }),
          );
          await Promise.resolve();
        });

        // Step 3: Resume reconcile returns FIRST with running(t3) + earlier turns ([srTurn1])
        await act(async () => {
          resolveResumeReconcile({
            run: srRunningT3,
            turns: [srTurn1],
          });
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(getState().subagentRuns.find((r) => r.id === splitReadRunId)?.status).toBe(
          "running",
        );
        expect(host.textContent).toContain("运行中");
        expect(host.textContent).not.toContain("待审批");

        // Step 4: Post-resume output arrives on host (and via WS turn frame); manual refresh
        //         finishes query 2 and returns stale waiting_approval(t1) + newer post-resume turn.
        await act(async () => {
          setState((s) =>
            applySubagentStreamEvent(s, splitReadRunId, {
              kind: "turn",
              turn: srPostResumeTurn,
            }),
          );
          await Promise.resolve();
        });
        const callsBeforeManualResolve = detailSpy.mock.calls.length;
        await act(async () => {
          resolveManualRefresh({
            run: srWaitingT1,
            turns: [srTurn1, srPostResumeTurn],
          });
          await Promise.resolve();
          await Promise.resolve();
        });

        // Immediately after manual refresh resolves (even before settling reconcile returns),
        // drawer MUST stay "运行中" (never revert to "待审批") and trigger one settling reconcile.
        expect(detailSpy.mock.calls.length).toBe(callsBeforeManualResolve + 1);
        expect(getState().subagentRuns.find((r) => r.id === splitReadRunId)?.status).toBe(
          "running",
        );
        expect(host.textContent).toContain("运行中");
        expect(host.textContent).not.toContain("待审批");
        expect(host.textContent).toContain(
          "post-resume output read by manual refresh (#4854058774)",
        );

        // Step 5: Sequential settling reconcile resolves with authoritative running(t3)
        await act(async () => {
          resolveSettlingReconcile({
            run: srRunningT3,
            turns: [srTurn1, srPostResumeTurn],
          });
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(detailSpy.mock.calls.length).toBe(callsBeforeManualResolve + 1);
        expect(getState().subagentRuns.find((r) => r.id === splitReadRunId)?.status).toBe(
          "running",
        );
        expect(host.textContent).toContain("运行中");
        expect(host.textContent).not.toContain("待审批");
        expect(host.textContent).toContain(
          "post-resume output read by manual refresh (#4854058774)",
        );
      }
    } finally {
      await act(async () => {
        root.unmount();
      });
      host.remove();
      listSpy.mockRestore();
      detailSpy.mockRestore();
    }
  });
});

describe("cross-domain reducers and session reset", () => {
  it("applyRefreshed reconciles localPendingReplies and localApprovals", () => {
    const pending: PendingReplyView = {
      id: "pr-1",
      conversation_id: "c1",
      reply_client_msg_id: "cmsg-1",
      source_client_msg_id: "src-1",
      content: "reply",
      subagent_refs: [],
      status: "ready",
      attempts: 1,
      created_at: new Date().toISOString(),
      updated_at: new Date().toISOString(),
    };
    const appr: SupervisorApprovalView = {
      id: "ap-1",
      host_id: "h1",
      conversation_id: "c1",
      identity_name: "coder",
      project_name: "chat",
      tool_kind: "bash",
      tool_title: "run ls",
      command_preview: "ls -la",
      status: "pending",
      created_at: new Date().toISOString(),
    };
    setState({
      conversations: [makeConv("c1", "u2", "Bob")],
      localPendingReplies: { c1: [pending] },
      localApprovals: { c1: [appr] },
    });

    setState((s) =>
      applyRefreshed(s, "c1", [
        makeMessage("c1", 1, {
          client_msg_id: "cmsg-1",
          supervisor_approval: { ...appr, status: "allow_once" },
        }),
      ]),
    );

    expect(getState().messages["c1"]).toHaveLength(1);
    expect(getState().localPendingReplies["c1"]).toEqual([]);
    expect(getState().localApprovals["c1"]).toEqual([]);
  });

  it("applyLocalHostEvent updates supervisor and ACP slices cleanly", () => {
    setState({
      acpHosts: [
        {
          id: "h1",
          name: "Local",
          online: false,
          ip: "127.0.0.1",
          os: "linux",
          roots: [],
          latency_ms: 1,
          last_seen: new Date().toISOString(),
        },
      ],
    });

    setState((s) =>
      applyLocalHostEvent(s, {
        type: "host_status",
        host_id: "h1",
        online: true,
      }),
    );

    expect(getState().acpHosts[0].online).toBe(true);
  });
});
