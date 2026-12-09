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

        // Let initial mount async effects (e.g. /info, /friends, auth check) settle before capturing baseline render counts
        let lastCounts = "";
        for (let attempt = 0; attempt < 10; attempt++) {
          await act(async () => {
            await new Promise((r) => setTimeout(r, 25));
          });
          const curCounts = `${appRenders}:${screenRenders}:${convListRenders}:${timelineRenders}`;
          if (curCounts === lastCounts) break;
          lastCounts = curCounts;
        }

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
        root.render(<AudioBubble att={att} persistOnUnmount />);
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
        root.render(<AudioBubble att={att} persistOnUnmount />);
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

  it("pauses AudioBubble on unmount when persistOnUnmount is false (e.g. closing files panel)", async () => {
    const att: AttachmentView = {
      id: "voice-panel-1",
      file_name: "panel.ogg",
      mime: "audio/ogg",
      size: 8000,
      duration_ms: 8000,
    };

    vi.spyOn(files, "access").mockResolvedValue({
      url: "https://example.test/panel.ogg",
      expiresAt: Date.now() + 300_000,
    });

    class FakeAudio extends EventTarget {
      src = "";
      preload = "";
      paused = true;
      ended = false;
      currentTime = 0;
      duration = 8;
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

      // Closing files panel unmounts AudioBubble (persistOnUnmount defaults to false) -> pauses immediately
      await act(async () => {
        root.render(<div />);
      });
      expect(audio.paused).toBe(true);
      expect(audio.pauseCalls).toBe(1);
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("isolates PollCard vote requests across A -> B -> A switch so stale failures do not clear busy or set error", async () => {
    const convA = makeConv("c1", 1);
    const convB = makeConv("c2", 1);
    const pollMsg = makeMessage("c1", 1, {
      id: "m-poll-visit",
      kind: "poll",
      content: "Dinner?",
      poll: {
        question: "Dinner?",
        allow_multiple: false,
        anonymous: false,
        closed_at: null,
        expired: false,
        expires_at: null,
        version: 1,
        total_voters: 0,
        my_option_ids: [],
        options: [{ id: "opt-1", index: 0, label: "Sushi", count: 0, voters: [] }],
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
        options: [{ id: "opt-1", index: 0, label: "Sushi", count: 1, voters: ["u1"] }],
      },
    };

    const deferreds: Array<{
      resolve: (m: MessageView) => void;
      reject: (e: Error) => void;
    }> = [];
    vi.spyOn(polls, "vote").mockImplementation(
      () =>
        new Promise<MessageView>((resolve, reject) => {
          deferreds.push({ resolve, reject });
        }),
    );

    setState({
      me: { id: "u1", username: "alice", display_name: "Alice", role: "user", last_seen_at: null },
      conversations: [convA, convB],
      activeConv: "c1",
      messages: { c1: [pollMsg], c2: [makeMessage("c2", 1)] },
      hasMore: { c1: false, c2: false },
      historyLoaded: { c1: true, c2: true },
    });

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    try {
      await act(async () => {
        root.render(<ChatView />);
      });

      // Visit 1 in conv A: click vote (Request 1 starts)
      const opt1 = host.querySelector(".poll-opt") as HTMLButtonElement;
      expect(opt1).not.toBeNull();
      await act(async () => {
        opt1.click();
      });
      expect(deferreds.length).toBe(1);
      expect(opt1.disabled).toBe(true);

      // Switch to conv B, then back to conv A (Visit 2 in conv A)
      await act(async () => {
        setState({ activeConv: "c2" });
      });
      await act(async () => {
        setState({ activeConv: "c1" });
      });

      // Visit 2 in conv A: button is enabled; click vote (Request 2 starts)
      const opt2 = host.querySelector(".poll-opt") as HTMLButtonElement;
      expect(opt2).not.toBeNull();
      expect(opt2.disabled).toBe(false);
      await act(async () => {
        opt2.click();
      });
      expect(deferreds.length).toBe(2);
      expect(opt2.disabled).toBe(true);

      // Request 1 from Visit 1 fails -> must NOT re-enable Visit 2's button or show stale error
      await act(async () => {
        deferreds[0].reject(new Error("stale visit 1 error"));
      });
      expect((host.querySelector(".poll-opt") as HTMLButtonElement).disabled).toBe(true);
      expect(host.textContent).not.toContain("stale visit 1 error");

      // Request 2 from Visit 2 succeeds -> updates poll, clears busy, still no stale error
      await act(async () => {
        deferreds[1].resolve(updatedPollMsg);
      });
      expect((host.querySelector(".poll-opt") as HTMLButtonElement).disabled).toBe(false);
      expect(host.textContent).not.toContain("stale visit 1 error");
      expect(getState().messages.c1?.[0]?.poll?.total_voters).toBe(1);
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("cancels delayed secondary jump alignment when the user manually scrolls away", async () => {
    vi.useFakeTimers();
    try {
      const msgs = Array.from({ length: 120 }, (_, i) => makeMessage("c1", i + 1));
      let exposedJump: ((id: string, seq: number) => Promise<void>) | null = null;
      let exposedVirtualizer: ReturnType<typeof useTimelineScroll>["virtualizer"] | null = null;

      function Harness() {
        const { scrollRef, virtualizer, onScroll, jumpToMessage } = useTimelineScroll({
          convId: "c1",
          displayMsgs: msgs,
          hasMore: false,
          loadingMore: false,
          onLoadMore: async () => 0,
          fetchRangeForJump: async () => true,
          bottomStickKey: "",
        });
        exposedJump = jumpToMessage;
        exposedVirtualizer = virtualizer;
        return <div className="msg-scroll" ref={scrollRef} onScroll={onScroll} style={{ height: 600 }} />;
      }

      const host = document.createElement("div");
      document.body.appendChild(host);
      const root = createRoot(host);
      try {
        await act(async () => {
          root.render(<Harness />);
        });
        const scrollEl = host.querySelector(".msg-scroll") as HTMLDivElement;
        Object.defineProperty(scrollEl, "clientHeight", { configurable: true, value: 600 });
        Object.defineProperty(scrollEl, "scrollHeight", { configurable: true, value: 8160 });

        const scrollSpy = vi.spyOn(exposedVirtualizer!, "scrollToIndex");

        await act(async () => {
          await exposedJump!("m-40", 40);
        });
        expect(scrollSpy).toHaveBeenCalledTimes(1);

        // User manually scrolls to a different position before the 60ms/240ms refine timers fire
        scrollEl.scrollTop = 500;
        await act(async () => {
          scrollEl.dispatchEvent(new Event("scroll"));
        });

        // Advance past both 60ms and 240ms refine timers
        await act(async () => {
          vi.advanceTimersByTime(300);
        });

        // Secondary alignment must have been cancelled and viewport must remain at user's scrollTop
        expect(scrollSpy).toHaveBeenCalledTimes(1);
        expect(scrollEl.scrollTop).toBe(500);
      } finally {
        await act(async () => root.unmount());
        host.remove();
      }
    } finally {
      vi.useRealTimers();
    }
  });

  it("includes top header/loading skeleton height as virtualizer scrollMargin", async () => {
    const msgs = Array.from({ length: 40 }, (_, i) => makeMessage("c1", i + 1));
    let exposedMargin = -1;
    let firstItemStart = -1;

    function Harness({ loadingMore }: { loadingMore: boolean }) {
      const { scrollRef, headerRef, listRef, virtualizer, scrollMargin, onScroll } = useTimelineScroll({
        convId: "c1",
        displayMsgs: msgs,
        hasMore: true,
        loadingMore,
        onLoadMore: async () => 0,
        fetchRangeForJump: async () => true,
        bottomStickKey: "",
      });
      exposedMargin = scrollMargin;
      const items = virtualizer.getVirtualItems();
      firstItemStart = items[0]?.start ?? -1;
      return (
        <div className="msg-scroll" ref={scrollRef} onScroll={onScroll} style={{ height: 600 }}>
          <div ref={headerRef} data-testid="hdr">
            {loadingMore ? "加载历史…" : null}
          </div>
          <div ref={listRef} data-testid="lst" style={{ position: "relative" }}>
            {items.map((it) => (
              <div
                key={it.key}
                data-vindex={it.index}
                style={{ transform: `translateY(${it.start - scrollMargin}px)` }}
              />
            ))}
          </div>
        </div>
      );
    }

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    try {
      await act(async () => {
        root.render(<Harness loadingMore={false} />);
      });
      const hdr = host.querySelector('[data-testid="hdr"]') as HTMLDivElement;
      vi.spyOn(hdr, "getBoundingClientRect").mockReturnValue({
        x: 0,
        y: 0,
        top: 0,
        left: 0,
        right: 800,
        bottom: 120,
        width: 800,
        height: 120,
        toJSON: () => ({}),
      });

      await act(async () => {
        root.render(<Harness loadingMore={true} />);
      });

      expect(exposedMargin).toBe(120);
      // Item 0's virtual start includes scrollMargin (120), while its DOM translateY subtracts scrollMargin (0px)
      expect(firstItemStart).toBeGreaterThanOrEqual(120);
      const item0 = host.querySelector('[data-vindex="0"]') as HTMLDivElement | null;
      if (item0) {
        expect(item0.style.transform).toBe("translateY(0px)");
      }
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("automatically hides typing indicator in MessageTimeline after 5 seconds via expiry timer", async () => {
    vi.useFakeTimers();
    try {
      const conv = makeConv("c1", 1);
      const msgs = [makeMessage("c1", 1)];
      setState({
        me: { id: "u1", username: "alice", display_name: "Alice", role: "user", last_seen_at: null },
        conversations: [conv],
        activeConv: "c1",
        messages: { c1: msgs },
        hasMore: { c1: false },
        historyLoaded: { c1: true },
        typing: {
          c1: {
            user: { id: "u2", username: "bob", display_name: "Bob", role: "user", last_seen_at: null },
            ts: Date.now(),
          },
        },
      });

      const host = document.createElement("div");
      document.body.appendChild(host);
      const root = createRoot(host);
      try {
        await act(async () => {
          root.render(<ChatView />);
        });
        expect(host.textContent).toContain("Bob 正在输入…");

        // Advance 5000ms without any external store update -> timer fires and hides indicator
        await act(async () => {
          vi.advanceTimersByTime(5000);
        });
        expect(host.textContent).not.toContain("Bob 正在输入…");
      } finally {
        await act(async () => root.unmount());
        host.remove();
      }
    } finally {
      vi.useRealTimers();
    }
  });

  it("invalidates an in-flight slow history jump when the user manually scrolls away, without hijacking viewport on response", async () => {
    const conv = makeConv("c1", 1000);
    const latestMsgs = Array.from({ length: 50 }, (_, i) => makeMessage("c1", 951 + i));
    const olderPage1 = Array.from({ length: 200 }, (_, i) => makeMessage("c1", 176 + i));
    const loadMoreMsgs = Array.from({ length: 50 }, (_, i) => makeMessage("c1", 901 + i));

    let resolveSlowHistory!: (res: { messages: MessageView[]; has_more: boolean }) => void;
    const afterSeqCalls: number[] = [];
    const messagesSpy = vi.spyOn(convs, "messages").mockImplementation((_id, opts) => {
      if (opts?.after_seq !== undefined) {
        afterSeqCalls.push(opts.after_seq);
        return new Promise((resolve) => {
          resolveSlowHistory = resolve;
        });
      }
      return Promise.resolve({ messages: loadMoreMsgs, has_more: true });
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
      Object.defineProperty(scrollEl, "scrollHeight", { configurable: true, value: 4000 });

      // Trigger jump to an unmounted historical message (starts slow history fetch)
      await act(async () => {
        setState({ pendingJump: { convId: "c1", messageId: "m-200", seq: 200 } });
      });
      await vi.waitFor(() => expect(afterSeqCalls.length).toBe(1));

      // While history request is still pending, user manually scrolls to read another spot
      scrollEl.scrollTop = 1200;
      await act(async () => {
        scrollEl.dispatchEvent(new Event("scroll"));
      });

      // Slow history request finally resolves
      await act(async () => {
        resolveSlowHistory({ messages: olderPage1, has_more: true });
        await new Promise((r) => setTimeout(r, 20));
      });

      // Viewport must NOT be hijacked, no further jump pages fetched, and target must NOT flash
      expect(scrollEl.scrollTop).toBe(1200);
      expect(afterSeqCalls.length).toBe(1);
      expect(host.querySelector(".bubble.flash")).toBeNull();
      expect(getState().messages.c1?.length).toBe(50);

      // Subsequent normal upward loadMore must still preserve scroll anchor offset
      scrollEl.scrollTop = 10;
      await act(async () => {
        scrollEl.dispatchEvent(new Event("scroll"));
      });
      await vi.waitFor(() =>
        expect(messagesSpy).toHaveBeenCalledWith("c1", { before_seq: 951, limit: 50 }),
      );
      await vi.waitFor(() => expect(getState().messages.c1?.length).toBe(100));
      await vi.waitFor(() => expect(scrollEl.scrollTop).toBeGreaterThan(1000));
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("keeps an in-flight slow history jump active when only a programmatic scroll echo fires", async () => {
    const msgs = Array.from({ length: 120 }, (_, i) => makeMessage("c1", i + 1));
    let resolveFetch!: (found: boolean) => void;
    let exposedJump: ((id: string, seq: number) => Promise<void>) | null = null;
    let exposedVirtualizer: ReturnType<typeof useTimelineScroll>["virtualizer"] | null = null;

    function Harness() {
      const { scrollRef, virtualizer, onScroll, jumpToMessage } = useTimelineScroll({
        convId: "c1",
        displayMsgs: msgs,
        hasMore: false,
        loadingMore: false,
        onLoadMore: async () => 0,
        fetchRangeForJump: (_id, _seq, isStillCurrent) =>
          new Promise<boolean>((resolve) => {
            resolveFetch = (found) => resolve(isStillCurrent() ? found : false);
          }),
        bottomStickKey: "",
      });
      exposedJump = jumpToMessage;
      exposedVirtualizer = virtualizer;
      return <div className="msg-scroll" ref={scrollRef} onScroll={onScroll} style={{ height: 600 }} />;
    }

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    try {
      await act(async () => {
        root.render(<Harness />);
      });
      const scrollEl = host.querySelector(".msg-scroll") as HTMLDivElement;
      Object.defineProperty(scrollEl, "clientHeight", { configurable: true, value: 600 });
      Object.defineProperty(scrollEl, "scrollHeight", { configurable: true, value: 8160 });

      // Simulate a programmatic scroll whose async browser echo arrives while jump fetch is pending
      await act(async () => {
        exposedVirtualizer!.scrollToOffset(2400, { align: "start" });
      });
      expect(scrollEl.scrollTop).toBe(2400);

      const scrollSpy = vi.spyOn(exposedVirtualizer!, "scrollToIndex");

      let jumpPromise!: Promise<void>;
      await act(async () => {
        jumpPromise = exposedJump!("m-20", 20);
      });

      // Async programmatic scroll echo at the same scrollTop (2400) must NOT cancel the pending jump
      await act(async () => {
        scrollEl.dispatchEvent(new Event("scroll"));
      });

      // Resolve slow history fetch -> jump should still align to m-20 (index 19)
      await act(async () => {
        resolveFetch(true);
        await jumpPromise;
      });
      expect(scrollSpy).toHaveBeenCalledWith(19, { align: "center" });
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });
});
