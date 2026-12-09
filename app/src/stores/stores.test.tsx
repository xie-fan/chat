// @vitest-environment happy-dom
import { act, Profiler } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  applyLocalHostEventToStores,
  applyRefreshedToStores,
  dismissToast,
  pushToast,
  resetSessionState,
  setDraft,
  updateToast,
} from "../store";
import type { AcpTurn, ConversationView, MessageView, PendingReplyView, SupervisorApprovalView } from "../types";
import Avatar from "../ui/Avatar";
import ConvList from "../ui/chat/ConvList";
import { acpStore } from "./acpStore";
import { activeToastTimerCount, authShellStore } from "./authShellStore";
import {
  chatStore,
  enforceMessageCaps,
  MAX_MESSAGE_CONVS,
  MAX_MESSAGES_PER_CONV,
} from "./chatStore";
import { contactsStore } from "./contactsStore";
import { createStore, shallowEqual } from "./createStore";
import { presenceStore } from "./presenceStore";
import {
  enforceTurnMapCap,
  MAX_DIRECT_TURN_SESSIONS,
  MAX_SUBAGENT_TURN_RUNS,
  MAX_TURNS_PER_DIRECT_SESSION,
  MAX_TURNS_PER_SUBAGENT,
  supervisorStore,
} from "./supervisorStore";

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

beforeEach(() => {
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

describe("createStore primitive", () => {
  it("shallowEqual compares primitives and shallow plain objects accurately", () => {
    expect(shallowEqual(1, 1)).toBe(true);
    expect(shallowEqual(NaN, NaN)).toBe(true);
    expect(shallowEqual({ a: 1, b: "x" }, { a: 1, b: "x" })).toBe(true);
    expect(shallowEqual({ a: 1, b: "x" }, { a: 1, b: "y" })).toBe(false);
    expect(shallowEqual({ a: 1 }, { a: 1, b: undefined })).toBe(false);
    expect(shallowEqual(null, {})).toBe(false);
  });

  it("bails out of no-op patches without notifying listeners", () => {
    const store = createStore(() => ({ count: 0, label: "a" }));
    const listener = vi.fn();
    const unsub = store.subscribe(listener);

    const prev = store.getState();
    store.setState({});
    store.setState({ count: 0 });
    store.setState((s) => ({ count: s.count, label: s.label }));

    expect(listener).not.toHaveBeenCalled();
    expect(store.getState()).toBe(prev);

    store.setState({ count: 1 });
    expect(listener).toHaveBeenCalledTimes(1);
    expect(store.getState().count).toBe(1);
    unsub();
  });

  it("useStore with selector + shallowEqual skips re-renders on unrelated key changes", async () => {
    const store = createStore(() => ({ a: 1, b: 1, c: "hello" }));
    let renders = 0;

    function Reader() {
      renders++;
      const slice = store.useStore((s) => ({ a: s.a, c: s.c }), shallowEqual);
      return <div>{`${slice.a}:${slice.c}`}</div>;
    }

    const { host } = await mount(<Reader />);
    expect(renders).toBe(1);
    expect(host.textContent).toBe("1:hello");

    await act(async () => {
      store.setState({ b: 2 });
      store.setState({ b: 3 });
    });
    expect(renders).toBe(1);

    await act(async () => {
      store.setState({ a: 2 });
    });
    expect(renders).toBe(2);
    expect(host.textContent).toBe("2:hello");
  });
});

describe("cross-domain store isolation", () => {
  it("presenceStore bursts invoke zero listeners in other domain stores", () => {
    const authSpy = vi.fn();
    const chatSpy = vi.fn();
    const contactsSpy = vi.fn();
    const acpSpy = vi.fn();
    const supSpy = vi.fn();

    const unsubs = [
      authShellStore.subscribe(authSpy),
      chatStore.subscribe(chatSpy),
      contactsStore.subscribe(contactsSpy),
      acpStore.subscribe(acpSpy),
      supervisorStore.subscribe(supSpy),
    ];

    presenceStore.setState({
      online: { u1: true, u2: true },
      typing: {
        c1: {
          user: {
            id: "u1",
            username: "alice",
            display_name: "Alice",
            role: "user",
            last_seen_at: null,
          },
          ts: Date.now(),
        },
      },
    });

    expect(authSpy).not.toHaveBeenCalled();
    expect(chatSpy).not.toHaveBeenCalled();
    expect(contactsSpy).not.toHaveBeenCalled();
    expect(acpSpy).not.toHaveBeenCalled();
    expect(supSpy).not.toHaveBeenCalled();

    for (const u of unsubs) u();
  });

  it("acpStore and supervisorStore updates invoke zero listeners in chat/contacts/auth/presence", () => {
    const authSpy = vi.fn();
    const chatSpy = vi.fn();
    const contactsSpy = vi.fn();
    const presenceSpy = vi.fn();

    const unsubs = [
      authShellStore.subscribe(authSpy),
      chatStore.subscribe(chatSpy),
      contactsStore.subscribe(contactsSpy),
      presenceStore.subscribe(presenceSpy),
    ];

    acpStore.setState({ acpLoaded: true, activeAcpHostId: "h1" });
    supervisorStore.setState({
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

    expect(authSpy).not.toHaveBeenCalled();
    expect(chatSpy).not.toHaveBeenCalled();
    expect(contactsSpy).not.toHaveBeenCalled();
    expect(presenceSpy).not.toHaveBeenCalled();

    for (const u of unsubs) u();
  });
});

describe("render isolation for ConvList and Avatar", () => {
  it("typing in activeConv via setDraft does not re-render ConvList or Avatar", async () => {
    const c1 = makeConv("c1", "u1", "Alice");
    const c2 = makeConv("c2", "u2", "Bob");
    chatStore.setState({
      conversations: [c1, c2],
      activeConv: "c1",
    });

    let convListRenders = 0;
    let avatarRenders = 0;

    await mount(
      <div>
        <Profiler
          id="conv-list"
          onRender={() => {
            convListRenders++;
          }}
        >
          <ConvList />
        </Profiler>
        <Profiler
          id="avatar-u1"
          onRender={() => {
            avatarRenders++;
          }}
        >
          <Avatar userId="u1" name="Alice" />
        </Profiler>
      </div>,
    );

    const initialConvListRenders = convListRenders;
    const initialAvatarRenders = avatarRenders;

    // Simulate rapid typing in the active conversation
    await act(async () => {
      setDraft("c1", "h");
      setDraft("c1", "he");
      setDraft("c1", "hel");
      setDraft("c1", "hell");
      setDraft("c1", "hello");
    });

    expect(convListRenders).toBe(initialConvListRenders);
    expect(avatarRenders).toBe(initialAvatarRenders);

    // Updating a draft in an INACTIVE conversation should update ConvList (to show [草稿])
    // while still NOT re-rendering Avatar.
    await act(async () => {
      setDraft("c2", "draft for bob");
    });

    expect(convListRenders).toBe(initialConvListRenders + 1);
    expect(avatarRenders).toBe(initialAvatarRenders);
  });

  it("Avatar only re-renders when its own userId avatar changes, not on other users or other stores", async () => {
    let avatarU1Renders = 0;
    let avatarU2Renders = 0;

    await mount(
      <div>
        <Profiler
          id="avatar-u1"
          onRender={() => {
            avatarU1Renders++;
          }}
        >
          <Avatar userId="u1" name="Alice" />
        </Profiler>
        <Profiler
          id="avatar-u2"
          onRender={() => {
            avatarU2Renders++;
          }}
        >
          <Avatar userId="u2" name="Bob" />
        </Profiler>
      </div>,
    );

    expect(avatarU1Renders).toBe(1);
    expect(avatarU2Renders).toBe(1);

    // Unrelated domain updates should cause 0 re-renders on both avatars.
    await act(async () => {
      presenceStore.setState({ online: { u1: true, u2: true } });
      chatStore.setState({ activeConv: "c1" });
      acpStore.setState({ acpLoaded: true });
      supervisorStore.setState({
        supervisorActivity: {
          c1: {
            conversation_id: "c1",
            run_id: "run-1",
            phase: "running",
            label: "Working",
            ts: 1,
          },
        },
      });
      authShellStore.setState({ wsReady: true });
    });

    expect(avatarU1Renders).toBe(1);
    expect(avatarU2Renders).toBe(1);

    // Updating u2's avatar must only re-render u2's Avatar, NOT u1's Avatar.
    await act(async () => {
      authShellStore.setState((cur) => ({
        avatars: { ...cur.avatars, u2: { version: 2, has: true } },
      }));
    });

    expect(avatarU1Renders).toBe(1);
    expect(avatarU2Renders).toBe(2);

    // Updating u1's avatar must only re-render u1's Avatar, NOT u2's Avatar.
    await act(async () => {
      authShellStore.setState((cur) => ({
        avatars: { ...cur.avatars, u1: { version: 3, has: true } },
      }));
    });

    expect(avatarU1Renders).toBe(2);
    expect(avatarU2Renders).toBe(2);
  });
});

describe("toast timer leak prevention", () => {
  it("clears timers on eviction, updateToast, dismissToast, and resetSessionState", () => {
    vi.useFakeTimers();

    // 1. Push 5 toasts (keeps last 3 existing + new = 4) -> evicted toast (id1) must have its timer cleared.
    const id1 = pushToast({ title: "t1", text: "1" }, { timeoutMs: 4000 });
    const id2 = pushToast({ title: "t2", text: "2" }, { timeoutMs: 4000 });
    const id3 = pushToast({ title: "t3", text: "3" }, { timeoutMs: 4000 });
    const id4 = pushToast({ title: "t4", text: "4" }, { timeoutMs: 4000 });
    const id5 = pushToast({ title: "t5", text: "5" }, { timeoutMs: 4000 });

    expect(authShellStore.getState().toasts.map((t) => t.id)).toEqual([id2, id3, id4, id5]);
    expect(activeToastTimerCount()).toBe(4);

    // 2. Dismissing a toast clears its timer immediately.
    dismissToast(id2);
    dismissToast(id3);
    expect(activeToastTimerCount()).toBe(2);
    // Dismissing already-evicted id1 is a safe no-op.
    dismissToast(id1);
    expect(activeToastTimerCount()).toBe(2);

    // 3. Updating a toast resets its timer cleanly to 5000ms without leaking the old one.
    vi.advanceTimersByTime(3000);
    updateToast(id4, { text: "4-updated" });
    expect(activeToastTimerCount()).toBe(2);

    // Advance 1500ms: id5 expires (at 4000ms), id4 stays alive (reset to 3000+5000=8000ms).
    vi.advanceTimersByTime(1500);
    expect(authShellStore.getState().toasts.map((t) => t.id)).toEqual([id4]);
    expect(activeToastTimerCount()).toBe(1);

    // 4. resetSessionState clears all remaining timers immediately.
    resetSessionState();
    expect(activeToastTimerCount()).toBe(0);
    expect(authShellStore.getState().toasts).toEqual([]);
    expect(vi.getTimerCount()).toBe(0);
  });
});

describe("bounded eviction caps", () => {
  it("caps messages to MAX_MESSAGE_CONVS and MAX_MESSAGES_PER_CONV while preserving activeConv", () => {
    const messages: Record<string, MessageView[]> = {};
    const hasMore: Record<string, boolean> = {};
    const historyLoaded: Record<string, boolean> = {};

    // Create MAX_MESSAGE_CONVS + 10 conversations; c0 is activeConv and has > MAX_MESSAGES_PER_CONV messages.
    const totalConvs = MAX_MESSAGE_CONVS + 10;
    for (let i = 0; i < totalConvs; i++) {
      const id = `c${i}`;
      const count = i === 0 || i === 1 ? MAX_MESSAGES_PER_CONV + 25 : 2;
      messages[id] = Array.from({ length: count }, (_, idx) => makeMessage(id, idx + 1));
      hasMore[id] = true;
      historyLoaded[id] = true;
    }

    const res = enforceMessageCaps(messages, "c0", hasMore, historyLoaded);
    expect(res.changed).toBe(true);
    expect(Object.keys(res.messages).length).toBe(MAX_MESSAGE_CONVS);

    // activeConv ("c0") must be preserved in full (all 525 messages, not evicted despite being oldest).
    expect(res.messages["c0"]?.length).toBe(MAX_MESSAGES_PER_CONV + 25);
    expect(res.hasMore["c0"]).toBe(true);
    expect(res.historyLoaded["c0"]).toBe(true);

    // Non-active oversized conversation kept or evicted: check non-active cap directly on a fresh map.
    const singleOverflow = enforceMessageCaps(
      {
        active: Array.from({ length: MAX_MESSAGES_PER_CONV + 20 }, (_, i) =>
          makeMessage("active", i + 1),
        ),
        inactive: Array.from({ length: MAX_MESSAGES_PER_CONV + 20 }, (_, i) =>
          makeMessage("inactive", i + 1),
        ),
      },
      "active",
      { active: true, inactive: true },
      { active: true, inactive: true },
    );
    expect(singleOverflow.messages["active"].length).toBe(MAX_MESSAGES_PER_CONV + 20);
    expect(singleOverflow.messages["inactive"].length).toBe(MAX_MESSAGES_PER_CONV);
    // Latest messages are retained when trimming.
    expect(singleOverflow.messages["inactive"][0].seq).toBe(21);

    // Evicted conversations also had their hasMore / historyLoaded flags pruned.
    for (const key of Object.keys(res.hasMore)) {
      expect(res.messages[key]).toBeDefined();
    }
    for (const key of Object.keys(res.historyLoaded)) {
      expect(res.messages[key]).toBeDefined();
    }
  });

  it("caps subagentTurns and directTurns deterministically", () => {
    const subMap: Record<string, AcpTurn[]> = {};
    for (let i = 0; i < MAX_SUBAGENT_TURN_RUNS + 10; i++) {
      const runId = `run-${i}`;
      const len = i === MAX_SUBAGENT_TURN_RUNS + 9 ? MAX_TURNS_PER_SUBAGENT + 30 : 3;
      subMap[runId] = Array.from({ length: len }, (_, j) => makeTurn(runId, j + 1));
    }
    const cappedSub = enforceTurnMapCap(subMap, MAX_SUBAGENT_TURN_RUNS, MAX_TURNS_PER_SUBAGENT);
    expect(Object.keys(cappedSub).length).toBe(MAX_SUBAGENT_TURN_RUNS);
    expect(cappedSub[`run-${MAX_SUBAGENT_TURN_RUNS + 9}`].length).toBe(MAX_TURNS_PER_SUBAGENT);
    expect(cappedSub[`run-${MAX_SUBAGENT_TURN_RUNS + 9}`][0].seq).toBe(31);
    expect(cappedSub["run-0"]).toBeUndefined();

    const directMap: Record<string, AcpTurn[]> = {};
    for (let i = 0; i < MAX_DIRECT_TURN_SESSIONS + 5; i++) {
      const sessId = `sess-${i}`;
      const len = i === MAX_DIRECT_TURN_SESSIONS + 4 ? MAX_TURNS_PER_DIRECT_SESSION + 15 : 2;
      directMap[sessId] = Array.from({ length: len }, (_, j) => makeTurn(sessId, j + 1));
    }
    const cappedDirect = enforceTurnMapCap(
      directMap,
      MAX_DIRECT_TURN_SESSIONS,
      MAX_TURNS_PER_DIRECT_SESSION,
    );
    expect(Object.keys(cappedDirect).length).toBe(MAX_DIRECT_TURN_SESSIONS);
    expect(cappedDirect[`sess-${MAX_DIRECT_TURN_SESSIONS + 4}`].length).toBe(
      MAX_TURNS_PER_DIRECT_SESSION,
    );
    expect(cappedDirect["sess-0"]).toBeUndefined();
  });
});

describe("cross-domain coordinator", () => {
  it("applyRefreshedToStores updates chat messages and reconciles supervisor pending replies & approvals", () => {
    const conv = makeConv("c1", "bot1", "Supervisor");
    chatStore.setState({ conversations: [conv] });

    const pendingReply: PendingReplyView = {
      id: "pr1",
      conversation_id: "c1",
      source_client_msg_id: "src-1",
      reply_client_msg_id: "cid-1",
      content: "done",
      subagent_refs: [],
      status: "ready",
      attempts: 0,
      created_at: new Date().toISOString(),
      updated_at: new Date().toISOString(),
    };
    const localApproval: SupervisorApprovalView = {
      id: "ap1",
      conversation_id: "c1",
      identity_name: "Coder",
      project_name: "demo",
      tool_title: "Run bash",
      tool_kind: "shell",
      command_preview: "ls",
      status: "pending",
      created_at: new Date().toISOString(),
    };

    supervisorStore.setState({
      localPendingReplies: { c1: [pendingReply] },
      localApprovals: { c1: [localApproval] },
    });

    const syncedMsg = makeMessage("c1", 1, {
      client_msg_id: "cid-1",
      supervisor_approval: { ...localApproval, status: "allow_once" },
    });

    applyRefreshedToStores("c1", [syncedMsg]);

    expect(chatStore.getState().messages["c1"]).toHaveLength(1);
    // Synced pending reply and approval should be pruned from supervisorStore.
    expect(supervisorStore.getState().localPendingReplies["c1"]).toEqual([]);
    expect(supervisorStore.getState().localApprovals["c1"]).toEqual([]);
  });

  it("applyLocalHostEventToStores routes supervisor approval updates into both supervisorStore and chatStore", () => {
    const approval: SupervisorApprovalView = {
      id: "ap-local-1",
      conversation_id: "c1",
      message_id: "m-c1-1",
      identity_name: "Coder",
      project_name: "demo",
      tool_title: "Write file",
      tool_kind: "fs",
      command_preview: "write a.ts",
      status: "pending",
      created_at: new Date().toISOString(),
    };
    chatStore.setState({
      messages: {
        c1: [makeMessage("c1", 1, { kind: "supervisor_approval", supervisor_approval: approval })],
      },
    });
    supervisorStore.setState({
      localApprovals: { c1: [approval] },
    });

    applyLocalHostEventToStores({
      type: "approval_updated",
      conversation_id: "c1",
      approval: { ...approval, status: "allow_once" },
    });

    expect(chatStore.getState().messages["c1"][0].supervisor_approval?.status).toBe("allow_once");
    expect(supervisorStore.getState().localApprovals["c1"][0].status).toBe("allow_once");
  });
});
