// @vitest-environment happy-dom
import { act, Profiler } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import App from "../../App";
import { convs, files, polls } from "../../api";
import { failReuseSend } from "../../drafts";
import { getDraft, getState, resetSessionState, setDraftReuse, setState, updateDrafts } from "../../store";
import type { AttachmentView, ConversationView, MessageView } from "../../types";
import ChatScreen from "../ChatScreen";
import AudioBubble, { stopActiveAudio } from "./AudioBubble";
import ChatView from "./ChatView";
import ConvList from "./ConvList";
import MessageTimeline from "./MessageTimeline";
import PollCard from "./PollCard";
import { useTimelineScroll } from "./useTimelineScroll";

function makeMessage(convId: string, seq: number, overrides: Partial<MessageView> = {}): MessageView {
  return {
    id: `m-${seq}`,
    conversation_id: convId,
    seq,
    sender_id: seq % 2 === 0 ? "u1" : "u2",
    sender_username: seq % 2 === 0 ? "alice" : "bob",
    sender_name: seq % 2 === 0 ? "Alice" : "Bob",
    content: `Message #${seq}`,
    kind: "text",
    attachment: null,
    mentions: [],
    reply_to_id: null,
    reply_to_preview: null,
    edited_at: null,
    edit_version: 0,
    deleted_at: null,
    reactions: [],
    created_at: new Date(Date.UTC(2026, 0, 1, 0, Math.floor(seq / 60), seq % 60)).toISOString(),
    ...overrides,
  };
}

function makeConv(id = "c1", lastSeq = 1000): ConversationView {
  return {
    id,
    kind: "dm",
    name: null,
    owner_id: null,
    peer: {
      id: "u2",
      username: "bob",
      display_name: "Bob",
      role: "user",
      last_seen_at: null,
    },
    member_count: 2,
    last_seq: lastSeq,
    unread_count: 0,
    has_mention: false,
    last_message: null,
    created_at: "2026-01-01T00:00:00Z",
  };
}

function setNativeTextareaValue(ta: HTMLTextAreaElement, value: string) {
  const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set;
  setter?.call(ta, value);
  ta.dispatchEvent(new Event("input", { bubbles: true }));
}

describe("ChatView virtualized timeline & isolated typing", () => {
  beforeEach(() => {
    vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: RequestInfo | URL) => {
        const s = String(url);
        if (s.endsWith("/pins")) return Response.json([]);
        if (s.endsWith("/info")) return Response.json({ meeting_base_url: "" });
        if (s.endsWith("/conversations")) return Response.json([]);
        if (s.endsWith("/friends")) {
          return Response.json([
            {
              user: {
                id: "u2",
                username: "bob",
                display_name: "Bob",
                role: "user",
                last_seen_at: null,
              },
              since: "2026-01-01T00:00:00Z",
            },
          ]);
        }
        if (s.endsWith("/friends/requests")) return Response.json({ incoming: [], outgoing: [] });
        return Response.json({});
      }),
    );
    localStorage.clear();
    setState(resetSessionState());
  });

  afterEach(() => {
    vi.useRealTimers();
    stopActiveAudio();
    setState(resetSessionState());
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("mounts fewer than 60 message DOM nodes when 1,000 messages are loaded", async () => {
    const conv = makeConv("c1", 1000);
    const messages = Array.from({ length: 1000 }, (_, i) => makeMessage("c1", i + 1));

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    try {
      await act(async () => {
        setState({
          me: { id: "u1", username: "alice", display_name: "Alice", role: "user", last_seen_at: null },
          conversations: [conv],
          activeConv: "c1",
          messages: { c1: messages },
          hasMore: { c1: false },
          historyLoaded: { c1: true },
        });
        root.render(<ChatView />);
      });

      const renderedRows = host.querySelectorAll("[data-mid]");
      expect(renderedRows.length).toBeGreaterThan(0);
      expect(renderedRows.length).toBeLessThan(60);
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("preserves scroll anchor offset when loadMore prepends 50 older messages", async () => {
    const conv = makeConv("c1", 100);
    const initialMsgs = Array.from({ length: 50 }, (_, i) => makeMessage("c1", 51 + i));
    const olderMsgs = Array.from({ length: 50 }, (_, i) => makeMessage("c1", 1 + i));

    const messagesSpy = vi.spyOn(convs, "messages").mockResolvedValue({
      messages: olderMsgs,
      has_more: false,
    });

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    try {
      await act(async () => {
        setState({
          me: { id: "u1", username: "alice", display_name: "Alice", role: "user", last_seen_at: null },
          conversations: [conv],
          activeConv: "c1",
          messages: { c1: initialMsgs },
          hasMore: { c1: true },
          historyLoaded: { c1: true },
        });
        root.render(<ChatView />);
      });

      const scrollEl = host.querySelector(".msg-scroll") as HTMLDivElement;
      expect(scrollEl).not.toBeNull();
      Object.defineProperty(scrollEl, "clientHeight", { configurable: true, value: 600 });
      Object.defineProperty(scrollEl, "scrollHeight", { configurable: true, value: 4000 });

      // Simulate scrolling up near the top to trigger loadMore
      scrollEl.scrollTop = 10;
      await act(async () => {
        scrollEl.dispatchEvent(new Event("scroll"));
      });

      await vi.waitFor(() => expect(messagesSpy).toHaveBeenCalledWith("c1", { before_seq: 51, limit: 50 }));
      await vi.waitFor(() => expect(getState().messages.c1?.length).toBe(100));

      // scrollTop should be shifted downward by the 50 prepended rows' height (not stuck at 10)
      await vi.waitFor(() => expect(scrollEl.scrollTop).toBeGreaterThan(1000));
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("jumps by virtual index to an unmounted historical message and flashes its bubble", async () => {
    const conv = makeConv("c1", 1000);
    // Only the latest 50 messages are initially loaded; seq 200 is unmounted and not yet fetched
    const latestMsgs = Array.from({ length: 50 }, (_, i) => makeMessage("c1", 951 + i));
    const fetchedMsgs = Array.from({ length: 775 }, (_, i) => makeMessage("c1", 176 + i));

    const messagesSpy = vi.spyOn(convs, "messages").mockImplementation(async (_id, opts) => {
      const after = opts?.after_seq ?? 0;
      const chunk = fetchedMsgs.filter((m) => m.seq > after).slice(0, 200);
      return {
        messages: chunk,
        has_more: chunk.length === 200,
      };
    });

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    try {
      await act(async () => {
        setState({
          me: { id: "u1", username: "alice", display_name: "Alice", role: "user", last_seen_at: null },
          conversations: [conv],
          activeConv: "c1",
          messages: { c1: latestMsgs },
          hasMore: { c1: true },
          historyLoaded: { c1: true },
        });
        root.render(<ChatView />);
      });

      const scrollEl = host.querySelector(".msg-scroll") as HTMLDivElement;
      expect(scrollEl).not.toBeNull();
      Object.defineProperty(scrollEl, "clientHeight", { configurable: true, value: 600 });
      Object.defineProperty(scrollEl, "scrollHeight", { configurable: true, value: 60000 });

      // Trigger jump via pendingJump (global search / reply jump flow)
      await act(async () => {
        setState({ pendingJump: { convId: "c1", messageId: "m-200", seq: 200 } });
      });

      await vi.waitFor(() => expect(messagesSpy).toHaveBeenCalled());
      await vi.waitFor(() => {
        const target = host.querySelector('[data-mid="m-200"]');
        expect(target).not.toBeNull();
        expect(target?.querySelector(".bubble.flash")).not.toBeNull();
      });
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("triggers zero re-renders in App, ChatScreen, ConvList, and MessageTimeline while typing in ChatComposer", async () => {
    const conv1 = makeConv("c1", 10);
    const conv2 = makeConv("c2", 5);
    const msgs = Array.from({ length: 10 }, (_, i) => makeMessage("c1", i + 1));

    // Keep ChatScreen's refreshCatalogs() from wiping the seeded conversations
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: RequestInfo | URL) => {
        const s = String(url);
        if (s.endsWith("/conversations")) return Response.json([conv1, conv2]);
        if (s.endsWith("/pins")) return Response.json([]);
        if (s.endsWith("/info")) return Response.json({ meeting_base_url: "" });
        if (s.endsWith("/friends")) {
          return Response.json([
            {
              user: {
                id: "u2",
                username: "bob",
                display_name: "Bob",
                role: "user",
                last_seen_at: null,
              },
              since: "2026-01-01T00:00:00Z",
            },
          ]);
        }
        if (s.endsWith("/friends/requests")) return Response.json({ incoming: [], outgoing: [] });
        return Response.json({});
      }),
    );

    let appRenders = 0;
    let screenRenders = 0;
    let convListRenders = 0;
    let timelineRenders = 0;

    // Mount ChatView in host (where typing happens) and profiled App, ChatScreen, ConvList, MessageTimeline
    // in host2 subscribed to the same global store so Profiler doesn't count ChatComposer's own local renders.
    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    try {
      await act(async () => {
        setState({
          me: { id: "u1", username: "alice", display_name: "Alice", role: "user", last_seen_at: null },
          conversations: [conv1, conv2],
          activeConv: "c1",
          tab: "chats",
          wsReady: true,
          messages: { c1: msgs },
          hasMore: { c1: false },
          historyLoaded: { c1: true },
        });
        root.render(<ChatView />);
      });

      const host2 = document.createElement("div");
      document.body.appendChild(host2);
      const root2 = createRoot(host2);
      try {
        await act(async () => {
          root2.render(
            <>
              <Profiler id="App" onRender={() => { appRenders++; }}>
                <App />
              </Profiler>
              <Profiler id="ChatScreen" onRender={() => { screenRenders++; }}>
                <ChatScreen />
              </Profiler>
              <Profiler id="ConvList" onRender={() => { convListRenders++; }}>
                <ConvList />
              </Profiler>
              <Profiler id="MessageTimeline" onRender={() => { timelineRenders++; }}>
                <MessageTimeline
                  conv={conv1}
                  readonly={false}
                  members={[]}
                  activeSupervisor={null}
                  activeSupervisorHost={null}
                  ms={null}
                  msMode={false}
                  emojiPick={null}
                  pinnedIds={new Set()}
                  reedits={[]}
                  reuseUrls={{}}
                  cancellingBrain={false}
                  getMenuCtx={() => ({
                    meId: "u1",
                    convType: "dm",
                    now: Date.now(),
                    readOnly: false,
                    serverSupportsRecall: true,
                  })}
                  onToggleMs={() => {}}
                  onBubblePointerDown={() => {}}
                  onBubblePointerUp={() => {}}
                  onBubbleClick={() => {}}
                  onMsgContextMenu={() => {}}
                  onStartReply={() => {}}
                  onCopy={() => {}}
                  onForward={() => {}}
                  onOpenMenu={() => {}}
                  onOpenSheet={() => {}}
                  onSetEmojiPick={() => {}}
                  onToggleReaction={() => {}}
                  onStartEdit={() => {}}
                  onRecall={() => {}}
                  onPin={() => {}}
                  onFavorite={() => {}}
                  onReedit={() => {}}
                  onOpenPreview={() => {}}
                  onOpenRecord={() => {}}
                  onResolveApproval={async () => {}}
                  onCancelBrainRun={() => {}}
                  onOpenSupDrawer={() => {}}
                  onApplyStarterPrompt={() => {}}
                  onSetMutErr={() => {}}
                />
              </Profiler>
            </>,
          );
        });

        // Let initial mount async effects (e.g. /info, /friends) settle before capturing baseline render counts
        await act(async () => {
          await new Promise((r) => setTimeout(r, 20));
        });

        const baseApp = appRenders;
        const baseScreen = screenRenders;
        const baseConvList = convListRenders;
        const baseTimeline = timelineRenders;

        const ta = host.querySelector(".composer textarea") as HTMLTextAreaElement;
        expect(ta).not.toBeNull();

        await act(async () => {
          setNativeTextareaValue(ta, "h");
          setNativeTextareaValue(ta, "he");
          setNativeTextareaValue(ta, "hel");
          setNativeTextareaValue(ta, "hell");
          setNativeTextareaValue(ta, "hello world");
        });

        expect(ta.value).toBe("hello world");
        expect(getDraft("c1")?.text).toBe("hello world");

        // Zero re-renders in App, ChatScreen, ConvList, and MessageTimeline!
        expect(appRenders).toBe(baseApp);
        expect(screenRenders).toBe(baseScreen);
        expect(convListRenders).toBe(baseConvList);
        expect(timelineRenders).toBe(baseTimeline);

        // Blur commits draft to global store, while ConvList still ignores active conv draft
        await act(async () => {
          ta.dispatchEvent(new FocusEvent("focusout", { bubbles: true }));
        });
        expect(getState().drafts.c1?.text).toBe("hello world");
        expect(convListRenders).toBe(baseConvList);
      } finally {
        await act(async () => root2.unmount());
        host2.remove();
      }
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("binds document capture keydown listener once and preserves Escape ordering", async () => {
    const conv = makeConv("c1", 2);
    const msgs = [makeMessage("c1", 1), makeMessage("c1", 2)];
    const addSpy = vi.spyOn(document, "addEventListener");

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    try {
      await act(async () => {
        setState({
          me: { id: "u1", username: "alice", display_name: "Alice", role: "user", last_seen_at: null },
          conversations: [conv],
          activeConv: "c1",
          messages: { c1: msgs },
          hasMore: { c1: false },
          historyLoaded: { c1: true },
        });
        root.render(<ChatView />);
      });

      const keydownAddsAfterMount = addSpy.mock.calls.filter(
        ([type, , capture]) => type === "keydown" && capture === true,
      ).length;

      // Typing in composer must not re-bind the document keydown listener
      const ta = host.querySelector(".composer textarea") as HTMLTextAreaElement;
      await act(async () => {
        setNativeTextareaValue(ta, "abc");
        setNativeTextareaValue(ta, "abcdef");
      });

      const keydownAddsAfterTyping = addSpy.mock.calls.filter(
        ([type, , capture]) => type === "keydown" && capture === true,
      ).length;
      expect(keydownAddsAfterTyping).toBe(keydownAddsAfterMount);

      // Enter multi-select via context menu -> Escape exits multi-select
      const firstBody = host.querySelector('[data-mid="m-1"] .msg-body') as HTMLElement;
      expect(firstBody).not.toBeNull();
      await act(async () => {
        firstBody.dispatchEvent(
          new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 20, clientY: 20 }),
        );
      });
      const multiBtn = host.querySelector('[data-testid="msg-menu-multi"]') as HTMLElement;
      expect(multiBtn).not.toBeNull();
      await act(async () => {
        multiBtn.click();
      });
      expect(host.querySelector('[data-testid="ms-bar"]')).not.toBeNull();

      await act(async () => {
        document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
      });
      expect(host.querySelector('[data-testid="ms-bar"]')).toBeNull();
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("applies TanStack scrollToFn adjustments when an item above viewport grows", async () => {
    let exposedVirtualizer: ReturnType<typeof useTimelineScroll>["virtualizer"] | null = null;
    const msgs = Array.from({ length: 100 }, (_, i) => makeMessage("c1", i + 1));

    function Harness() {
      const api = useTimelineScroll({
        convId: "c1",
        displayMsgs: msgs,
        hasMore: false,
        loadingMore: false,
        onLoadMore: async () => 0,
        fetchRangeForJump: async () => true,
        bottomStickKey: "",
      });
      exposedVirtualizer = api.virtualizer;
      return <div ref={api.scrollRef} className="msg-scroll" />;
    }

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    try {
      await act(async () => {
        root.render(<Harness />);
      });
      const el = host.querySelector(".msg-scroll") as HTMLDivElement;
      expect(exposedVirtualizer).not.toBeNull();

      // Call scrollToFn directly with adjustments as TanStack does on above-viewport size growth
      await act(async () => {
        exposedVirtualizer!.options.scrollToFn(
          4000,
          { adjustments: 294, behavior: "auto" },
          exposedVirtualizer!,
        );
      });
      expect(el.scrollTop).toBe(4294);
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("re-aligns by fixed message ID when older messages are prepended before secondary alignment fires", async () => {
    vi.useFakeTimers();
    let apiRef: ReturnType<typeof useTimelineScroll> | null = null;

    function Harness({ list }: { list: MessageView[] }) {
      const api = useTimelineScroll({
        convId: "c1",
        displayMsgs: list,
        hasMore: true,
        loadingMore: false,
        onLoadMore: async () => 0,
        fetchRangeForJump: async () => true,
        bottomStickKey: "",
      });
      apiRef = api;
      return <div ref={api.scrollRef} className="msg-scroll" />;
    }

    const initial = Array.from({ length: 50 }, (_, i) => makeMessage("c1", 51 + i));
    const prepended = [
      ...Array.from({ length: 20 }, (_, i) => makeMessage("c1", 31 + i)),
      ...initial,
    ];

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    try {
      await act(async () => {
        root.render(<Harness list={initial} />);
      });

      const scrollSpy = vi.spyOn(apiRef!.virtualizer, "scrollToIndex");

      // Jump to m-60, which is initially at index 9
      await act(async () => {
        await apiRef!.jumpToMessage("m-60", 60);
      });
      expect(scrollSpy).toHaveBeenCalledWith(9, { align: "center" });

      // Before the 60ms refinement fires, 20 older messages are prepended -> m-60 is now at index 29
      await act(async () => {
        root.render(<Harness list={prepended} />);
      });

      scrollSpy.mockClear();
      await act(async () => {
        vi.advanceTimersByTime(65);
      });

      // Refinement must re-locate m-60 at its new index (29), not stale index 9
      expect(scrollSpy).toHaveBeenCalledWith(29, { align: "center" });
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("clears pending jump state on failed fetch or missing target so subsequent loadMore preserves scroll anchor", async () => {
    const conv = makeConv("c1", 100);
    const initialMsgs = Array.from({ length: 50 }, (_, i) => makeMessage("c1", 51 + i));
    const olderMsgs = Array.from({ length: 50 }, (_, i) => makeMessage("c1", 1 + i));

    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    const messagesSpy = vi.spyOn(convs, "messages").mockImplementation(async (_id, opts) => {
      if (opts?.after_seq !== undefined) {
        throw new Error("network error");
      }
      return { messages: olderMsgs, has_more: false };
    });

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    try {
      await act(async () => {
        setState({
          me: { id: "u1", username: "alice", display_name: "Alice", role: "user", last_seen_at: null },
          conversations: [conv],
          activeConv: "c1",
          messages: { c1: initialMsgs },
          hasMore: { c1: true },
          historyLoaded: { c1: true },
        });
        root.render(<ChatView />);
      });

      const scrollEl = host.querySelector(".msg-scroll") as HTMLDivElement;
      Object.defineProperty(scrollEl, "clientHeight", { configurable: true, value: 600 });
      Object.defineProperty(scrollEl, "scrollHeight", { configurable: true, value: 4000 });

      // Trigger jump to a message whose history fetch fails
      await act(async () => {
        setState({ pendingJump: { convId: "c1", messageId: "m-missing", seq: 10 } });
      });
      await vi.waitFor(() =>
        expect(messagesSpy).toHaveBeenCalledWith("c1", expect.objectContaining({ after_seq: 0 })),
      );
      expect(warnSpy).toHaveBeenCalled();

      // Subsequent normal upward loadMore must still preserve scroll anchor offset
      scrollEl.scrollTop = 10;
      await act(async () => {
        scrollEl.dispatchEvent(new Event("scroll"));
      });

      await vi.waitFor(() =>
        expect(messagesSpy).toHaveBeenCalledWith("c1", { before_seq: 51, limit: 50 }),
      );
      await vi.waitFor(() => expect(getState().messages.c1?.length).toBe(100));
      await vi.waitFor(() => expect(scrollEl.scrollTop).toBeGreaterThan(1000));
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("completes poll vote and clears busy state even when PollCard unmounts out of virtual range", async () => {
    const conv = makeConv("c1", 1);
    const pollMsg = makeMessage("c1", 1, {
      id: "m-poll",
      kind: "poll",
      content: "Lunch?",
      poll: {
        question: "Lunch?",
        allow_multiple: false,
        anonymous: false,
        closed_at: null,
        expired: false,
        expires_at: null,
        version: 1,
        total_voters: 0,
        my_option_ids: [],
        options: [{ id: "opt-1", index: 0, label: "Ramen", count: 0, voters: [] }],
      },
    });
    const updatedPollMsg: MessageView = {
      ...pollMsg,
      edit_version: 1,
      poll: {
        ...pollMsg.poll!,
        version: 2,
        total_voters: 1,
        my_option_ids: ["opt-1"],
        options: [{ id: "opt-1", index: 0, label: "Ramen", count: 1, voters: ["u1"] }],
      },
    };

    let resolveVote!: (m: MessageView) => void;
    vi.spyOn(polls, "vote").mockImplementation(
      () => new Promise<MessageView>((resolve) => { resolveVote = resolve; }),
    );

    setState({
      me: { id: "u1", username: "alice", display_name: "Alice", role: "user", last_seen_at: null },
      conversations: [conv],
      activeConv: "c1",
      messages: { c1: [pollMsg] },
    });

    let busy = false;
    const setBusy = vi.fn((v: boolean) => { busy = v; });

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    try {
      await act(async () => {
        root.render(
          <PollCard m={pollMsg} conv={conv} members={[]} busy={busy} setBusy={setBusy} onErr={() => {}} />,
        );
      });

      // Click option -> vote request in flight, busy becomes true
      const optBtn = host.querySelector(".poll-opt") as HTMLButtonElement;
      await act(async () => {
        optBtn.click();
      });
      expect(busy).toBe(true);

      // Simulate virtualized row unmounting while vote request is still in flight
      await act(async () => {
        root.render(<div />);
      });

      // Vote resolves while row is unmounted
      await act(async () => {
        resolveVote(updatedPollMsg);
      });

      // Message state updated and busy cleared
      expect(busy).toBe(false);
      expect(getState().messages.c1?.[0]?.poll?.total_voters).toBe(1);
      expect(getState().messages.c1?.[0]?.poll?.my_option_ids).toEqual(["opt-1"]);

      // Remount when scrolled back -> button is enabled and reflects vote
      await act(async () => {
        root.render(
          <PollCard
            m={getState().messages.c1![0]}
            conv={conv}
            members={[]}
            busy={busy}
            setBusy={setBusy}
            onErr={() => {}}
          />,
        );
      });
      const remountedBtn = host.querySelector(".poll-opt") as HTMLButtonElement;
      expect(remountedBtn.disabled).toBe(false);
      expect(remountedBtn.className).toContain("mine");
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("keeps AudioBubble playing and preserves progress across virtualized unmount and remount", async () => {
    const att: AttachmentView = {
      id: "voice-1",
      file_name: "voice.ogg",
      mime: "audio/ogg",
      size: 12000,
      duration_ms: 10000,
    };

    vi.spyOn(files, "access").mockResolvedValue({
      url: "https://example.test/voice-1.ogg",
      expiresAt: Date.now() + 300_000,
    });

    // Stub Audio so we can observe pause/play/currentTime deterministically in happy-dom
    class FakeAudio extends EventTarget {
      src = "";
      preload = "";
      paused = true;
      ended = false;
      currentTime = 0;
      duration = 10;
      pauseCalls = 0;
      play = vi.fn(async () => {
        this.paused = false;
        this.dispatchEvent(new Event("play"));
      });
      pause = vi.fn(() => {
        this.pauseCalls++;
        this.paused = true;
        this.dispatchEvent(new Event("pause"));
      });
    }

    const instances: FakeAudio[] = [];
    vi.stubGlobal(
      "Audio",
      class extends FakeAudio {
        constructor() {
          super();
          instances.push(this);
        }
      },
    );

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    try {
      await act(async () => {
        root.render(<AudioBubble att={att} />);
      });

      const playBtn = host.querySelector(".voice-play") as HTMLButtonElement;
      await act(async () => {
        playBtn.click();
      });

      await vi.waitFor(() => expect(instances.length).toBe(1));
      const audio = instances[0];
      expect(audio.paused).toBe(false);
      expect(playBtn.textContent).toBe("暂停");

      // Advance playback to 4s (40%)
      await act(async () => {
        audio.currentTime = 4;
        audio.dispatchEvent(new Event("timeupdate"));
      });

      // Unmount row (scrolled out of virtual range) -> audio must NOT pause
      await act(async () => {
        root.render(<div />);
      });
      expect(audio.paused).toBe(false);
      expect(audio.pauseCalls).toBe(0);

      // Progress advances while unmounted to 6s (60%)
      audio.currentTime = 6;
      audio.dispatchEvent(new Event("timeupdate"));

      // Remount when scrolled back -> still playing at 60% without creating a second Audio
      await act(async () => {
        root.render(<AudioBubble att={att} />);
      });
      expect(instances.length).toBe(1);
      const remountedBtn = host.querySelector(".voice-play") as HTMLButtonElement;
      const trackBar = host.querySelector(".voice-track i") as HTMLElement;
      expect(remountedBtn.textContent).toBe("暂停");
      expect(trackBar.style.width).toBe("60%");

      // Stopping active audio (conv switch / logout) pauses playback
      await act(async () => {
        stopActiveAudio();
      });
      expect(audio.paused).toBe(true);
      expect(remountedBtn.textContent).toBe("播放");
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("restores merged text into ChatComposer on chat:composer-restore after failReuseSend during active typing", async () => {
    const conv = makeConv("c1", 1);
    const msgs = [makeMessage("c1", 1)];

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    try {
      await act(async () => {
        setState({
          me: { id: "u1", username: "alice", display_name: "Alice", role: "user", last_seen_at: null },
          conversations: [conv],
          activeConv: "c1",
          messages: { c1: msgs },
          hasMore: { c1: false },
          historyLoaded: { c1: true },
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
        root.render(<ChatView />);
      });

      const ta = host.querySelector(".composer textarea") as HTMLTextAreaElement;
      expect(ta).not.toBeNull();

      // User types new text (staged in pendingDraftText) before server rejects reused attachment
      await act(async () => {
        setNativeTextareaValue(ta, "新输入");
      });
      expect(ta.value).toBe("新输入");
      expect(getDraft("c1")?.text).toBe("新输入");

      // Server rejects reused attachment send and dispatches chat:composer-restore
      await act(async () => {
        updateDrafts((d) => failReuseSend(d, "c1", "att-1", "原消息文字"));
        window.dispatchEvent(new CustomEvent("chat:composer-restore", { detail: { convId: "c1" } }));
      });

      expect(ta.value).toBe("新输入\n原消息文字");
      expect(getDraft("c1")?.text).toBe("新输入\n原消息文字");
      expect(getDraft("c1")?.reuse?.expired).toBe(true);
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });
});
