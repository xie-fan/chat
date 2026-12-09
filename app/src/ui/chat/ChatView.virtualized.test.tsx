// @vitest-environment happy-dom
import { act, Profiler } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import App from "../../App";
import { convs } from "../../api";
import { getDraft, getState, resetSessionState, setState } from "../../store";
import type { ConversationView, MessageView } from "../../types";
import ChatScreen from "../ChatScreen";
import ChatView from "./ChatView";
import ConvList from "./ConvList";
import MessageTimeline from "./MessageTimeline";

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
});
