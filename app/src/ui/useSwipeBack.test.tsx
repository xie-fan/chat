// @vitest-environment happy-dom
import { act, useRef } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { getState, resetSessionState, setState } from "../store";
import type { ConversationView } from "../types";
import {
  BACK_PRIORITY,
  backLayerDepth,
  bindBackHistory,
  consumeBack,
  pushBackLayer,
  resetBackLayers,
} from "./chat/backStack";
import ChatRecordView, { type RecordViewState } from "./chat/ChatRecordView";
import ChatScreen from "./ChatScreen";
import { confirmDialog, DialogHost, dismissAllDialogs } from "./Modal";
import SettingsShell from "./SettingsShell";
import {
  canScrollLeftInside,
  isSwipeBackExcludedTarget,
  shouldCommitSwipeBack,
  useSwipeBack,
} from "./useSwipeBack";

vi.mock("../api", async (orig) => {
  const actual = await orig<typeof import("../api")>();
  return {
    ...actual,
    convs: {
      ...actual.convs,
      detail: vi.fn(async () => ({
        id: "c1",
        kind: "group",
        name: "测试群",
        owner_id: "me",
        member_count: 1,
        last_seq: 0,
        unread_count: 0,
        has_mention: false,
        last_message: null,
        created_at: "2026-01-01T00:00:00Z",
        members: [],
      })),
      list: vi.fn(async () => []),
      pins: vi.fn(async () => []),
      messages: vi.fn(async () => ({ messages: [], has_more: false })),
    },
    serverInfo: vi.fn(async () => ({
      version: "1.0.0",
      features: ["recall"],
      meeting_base_url: "",
    })),
  };
});

function setViewport(width: number, height = 844) {
  Object.defineProperty(window, "innerWidth", {
    configurable: true,
    writable: true,
    value: width,
  });
  Object.defineProperty(window, "innerHeight", {
    configurable: true,
    writable: true,
    value: height,
  });
  window.dispatchEvent(new Event("resize"));
}

function swipeRightPointer(
  el: HTMLElement,
  opts: {
    startX?: number;
    endX?: number;
    startY?: number;
    endY?: number;
    pointerType?: string;
    pointerId?: number;
    cancel?: boolean;
  } = {},
) {
  const {
    startX = 40,
    endX = 220,
    startY = 240,
    endY = 246,
    pointerType = "touch",
    pointerId = 1,
    cancel = false,
  } = opts;
  const midX = startX + Math.round((endX - startX) * 0.5);
  const midY = startY + Math.round((endY - startY) * 0.5);
  el.dispatchEvent(
    new PointerEvent("pointerdown", {
      bubbles: true,
      pointerType,
      pointerId,
      clientX: startX,
      clientY: startY,
    }),
  );
  el.dispatchEvent(
    new PointerEvent("pointermove", {
      bubbles: true,
      pointerType,
      pointerId,
      clientX: midX,
      clientY: midY,
    }),
  );
  el.dispatchEvent(
    new PointerEvent("pointermove", {
      bubbles: true,
      pointerType,
      pointerId,
      clientX: endX,
      clientY: endY,
    }),
  );
  el.dispatchEvent(
    new PointerEvent(cancel ? "pointercancel" : "pointerup", {
      bubbles: true,
      pointerType,
      pointerId,
      clientX: endX,
      clientY: endY,
    }),
  );
}

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  resetBackLayers();
  dismissAllDialogs();
  setState(resetSessionState());
  setViewport(390, 844);
});

afterEach(() => {
  resetBackLayers();
  dismissAllDialogs();
  setViewport(1024, 768);
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("useSwipeBack pure helpers", () => {
  it("evaluates swipe commit threshold, flick velocity, and reverse-flick cancellation", () => {
    expect(shouldCommitSwipeBack(0, 0, 390)).toBe(false);
    expect(shouldCommitSwipeBack(-80, -0.8, 390)).toBe(false);
    // 390 * 0.28 = 109.2px
    expect(shouldCommitSwipeBack(90, 0.1, 390)).toBe(false);
    expect(shouldCommitSwipeBack(115, 0.1, 390)).toBe(true);
    // Fast rightward flick
    expect(shouldCommitSwipeBack(40, 0.55, 390)).toBe(true);
    // Reversing left cancels commit even past distance threshold
    expect(shouldCommitSwipeBack(150, -0.4, 390)).toBe(false);
  });

  it("detects horizontally scrolled inner containers and excluded targets", () => {
    const outer = document.createElement("div");
    const scroller = document.createElement("pre");
    const inner = document.createElement("code");
    scroller.appendChild(inner);
    outer.appendChild(scroller);
    document.body.appendChild(outer);

    Object.defineProperty(scroller, "scrollWidth", { configurable: true, value: 800 });
    Object.defineProperty(scroller, "clientWidth", { configurable: true, value: 300 });
    scroller.scrollLeft = 0;
    expect(canScrollLeftInside(inner, outer)).toBe(false);

    scroller.scrollLeft = 24;
    expect(canScrollLeftInside(inner, outer)).toBe(true);
    outer.remove();

    const input = document.createElement("input");
    const textarea = document.createElement("textarea");
    const guarded = document.createElement("div");
    guarded.setAttribute("data-no-swipe-back", "");
    const guardedChild = document.createElement("span");
    guarded.appendChild(guardedChild);
    const plain = document.createElement("div");

    expect(isSwipeBackExcludedTarget(input)).toBe(true);
    expect(isSwipeBackExcludedTarget(textarea)).toBe(true);
    expect(isSwipeBackExcludedTarget(guardedChild)).toBe(true);
    expect(isSwipeBackExcludedTarget(plain)).toBe(false);
  });
});

describe("useSwipeBack hook behavior", () => {
  function Harness({
    enabled = true,
    canStart,
    onBack,
  }: {
    enabled?: boolean;
    canStart?: () => boolean;
    onBack: () => void;
  }) {
    const ref = useRef<HTMLDivElement>(null);
    const scrimRef = useRef<HTMLDivElement>(null);
    useSwipeBack({ ref, scrimRef, enabled, canStart, onBack });
    return (
      <div>
        <div ref={scrimRef} data-testid="scrim" />
        <div ref={ref} data-testid="panel">
          <div data-testid="body">content</div>
          <textarea data-testid="ta" />
          <div data-no-swipe-back="" data-testid="guarded">
            voice
          </div>
        </div>
      </div>
    );
  }

  it("commits on touch swipe-right, ignores mouse/vertical/left/excluded/canceled gestures", async () => {
    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    const onBack = vi.fn();

    try {
      await act(async () => {
        root.render(<Harness onBack={onBack} />);
      });
      const panel = host.querySelector<HTMLElement>('[data-testid="panel"]')!;
      const body = host.querySelector<HTMLElement>('[data-testid="body"]')!;
      const ta = host.querySelector<HTMLElement>('[data-testid="ta"]')!;
      const guarded = host.querySelector<HTMLElement>('[data-testid="guarded"]')!;

      // Mouse drag must be ignored
      act(() => swipeRightPointer(body, { pointerType: "mouse" }));
      expect(onBack).not.toHaveBeenCalled();

      // Vertical scroll must be ignored
      act(() => swipeRightPointer(body, { startX: 80, endX: 110, startY: 200, endY: 420 }));
      expect(onBack).not.toHaveBeenCalled();

      // Leftward swipe must be ignored
      act(() => swipeRightPointer(body, { startX: 240, endX: 40 }));
      expect(onBack).not.toHaveBeenCalled();

      // Excluded targets (textarea & data-no-swipe-back) must be ignored
      act(() => swipeRightPointer(ta));
      act(() => swipeRightPointer(guarded));
      expect(onBack).not.toHaveBeenCalled();

      // OS cancel (e.g. Android edge gesture taking over) must reset without calling onBack
      act(() => swipeRightPointer(body, { cancel: true }));
      expect(onBack).not.toHaveBeenCalled();
      expect(panel.dataset.swipeBack).toBeUndefined();
      expect(panel.style.transform).toBe("");

      // Short drag below threshold settles without calling onBack
      act(() => swipeRightPointer(body, { startX: 40, endX: 70 }));
      expect(onBack).not.toHaveBeenCalled();

      // Full rightward swipe commits and calls onBack
      act(() => swipeRightPointer(body, { startX: 30, endX: 230 }));
      expect(onBack).toHaveBeenCalledTimes(1);
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("upgrades pointerdown -> touchstart -> touchmove (Android WebView order) and prevents scroll on horizontal lock", async () => {
    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    const onBack = vi.fn();

    const makeTouchEvent = (type: string, x: number, y: number, cancelable = true) => {
      const ev = new Event(type, { bubbles: true, cancelable }) as TouchEvent;
      const touch = { clientX: x, clientY: y } as Touch;
      Object.defineProperty(ev, "touches", {
        value: type === "touchend" ? [] : [touch],
      });
      Object.defineProperty(ev, "changedTouches", {
        value: [touch],
      });
      return ev;
    };

    try {
      await act(async () => {
        root.render(<Harness onBack={onBack} />);
      });
      const body = host.querySelector<HTMLElement>('[data-testid="body"]')!;

      let movePrevented = false;
      act(() => {
        // Android WebView fires pointerdown before touchstart
        body.dispatchEvent(
          new PointerEvent("pointerdown", {
            bubbles: true,
            pointerType: "touch",
            pointerId: 7,
            clientX: 30,
            clientY: 220,
          }),
        );
        body.dispatchEvent(makeTouchEvent("touchstart", 30, 220));
        const moveEv = makeTouchEvent("touchmove", 180, 224, true);
        body.dispatchEvent(moveEv);
        movePrevented = moveEv.defaultPrevented;
        // Duplicate pointermove/pointerup should be ignored once upgraded to touch
        body.dispatchEvent(
          new PointerEvent("pointermove", {
            bubbles: true,
            pointerType: "touch",
            pointerId: 7,
            clientX: 180,
            clientY: 224,
          }),
        );
        body.dispatchEvent(makeTouchEvent("touchend", 220, 226));
        body.dispatchEvent(
          new PointerEvent("pointerup", {
            bubbles: true,
            pointerType: "touch",
            pointerId: 7,
            clientX: 220,
            clientY: 226,
          }),
        );
      });

      expect(movePrevented).toBe(true);
      expect(onBack).toHaveBeenCalledTimes(1);
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("respects canStart guard", async () => {
    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    const onBack = vi.fn();
    let allowed = false;

    try {
      await act(async () => {
        root.render(<Harness onBack={onBack} canStart={() => allowed} />);
      });
      const body = host.querySelector<HTMLElement>('[data-testid="body"]')!;

      act(() => swipeRightPointer(body));
      expect(onBack).not.toHaveBeenCalled();

      allowed = true;
      act(() => swipeRightPointer(body));
      expect(onBack).toHaveBeenCalledTimes(1);
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });
});

describe("backStack priority & bindBackHistory sentinel sync", () => {
  it("consumes higher priority layers first and LIFO within the same priority", () => {
    resetBackLayers();
    const order: string[] = [];
    pushBackLayer(() => order.push("page"), { priority: BACK_PRIORITY.page });
    pushBackLayer(() => order.push("overlay-1"));
    pushBackLayer(() => order.push("dialog"), { priority: BACK_PRIORITY.dialog });
    pushBackLayer(() => order.push("overlay-2"));

    expect(consumeBack()).toBe(true);
    expect(consumeBack()).toBe(true);
    expect(consumeBack()).toBe(true);
    expect(consumeBack()).toBe(true);
    expect(consumeBack()).toBe(false);
    expect(order).toEqual(["dialog", "overlay-2", "overlay-1", "page"]);
  });

  it("syncs single sentinel with window.history and avoids race on close-then-reopen", async () => {
    resetBackLayers();
    let curState: unknown = null;
    const pushed: unknown[] = [];
    const backCalls: number[] = [];
    const listeners = new Set<() => void>();

    const fakeWin = {
      history: {
        get state() {
          return curState;
        },
        pushState(state: unknown) {
          curState = state;
          pushed.push(state);
        },
        back() {
          backCalls.push(1);
        },
      },
      addEventListener(type: string, fn: () => void) {
        if (type === "popstate") listeners.add(fn);
      },
      removeEventListener(type: string, fn: () => void) {
        if (type === "popstate") listeners.delete(fn);
      },
      setTimeout: window.setTimeout.bind(window),
      clearTimeout: window.clearTimeout.bind(window),
    } as unknown as Window;

    const firePop = (nextState: unknown) => {
      curState = nextState;
      for (const fn of listeners) fn();
    };

    const unbind = bindBackHistory(fakeWin);
    try {
      // Root screen: no sentinel pushed
      expect(pushed).toHaveLength(0);

      // Push two layers -> only ONE sentinel pushed
      const closed: string[] = [];
      const u1 = pushBackLayer(() => closed.push("chat"), { priority: BACK_PRIORITY.page });
      const u2 = pushBackLayer(() => closed.push("info"));
      expect(pushed).toHaveLength(1);

      // Back #1: consumes info, re-pushes sentinel because chat is still open
      firePop(null);
      expect(closed).toEqual(["info"]);
      expect(pushed).toHaveLength(2);
      expect(backLayerDepth()).toBe(1);

      // Back #2: consumes chat, stack now empty -> does NOT re-push sentinel!
      firePop(null);
      expect(closed).toEqual(["info", "chat"]);
      expect(pushed).toHaveLength(2);
      expect(backLayerDepth()).toBe(0);
      u1();
      u2();

      // Open new chat -> pushes sentinel (#3), then close via UI button -> schedules history.back()
      const u3 = pushBackLayer(() => closed.push("chat2"), { priority: BACK_PRIORITY.page });
      expect(pushed).toHaveLength(3);
      u3();
      await Promise.resolve(); // flush microtask
      expect(backCalls).toHaveLength(1);

      // Race: user immediately opens chat3 BEFORE the async popstate from history.back() arrives
      const u4 = pushBackLayer(() => closed.push("chat3"), { priority: BACK_PRIORITY.page });
      // Now the delayed popstate from our own history.back() arrives:
      firePop(null);
      // Must NOT have closed chat3, and must re-push sentinel (#4) for chat3!
      expect(closed).toEqual(["info", "chat"]);
      expect(backLayerDepth()).toBe(1);
      expect(pushed).toHaveLength(4);
      u4();
    } finally {
      unbind();
    }
  });
});

describe("mobile integration: SettingsShell, ChatScreen/ChatView, and ChatRecordView", () => {
  it("SettingsShell closes opened section on swipe-right and popstate on mobile, and toggles inert", async () => {
    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);

    try {
      setViewport(390, 844);
      await act(async () => {
        root.render(
          <SettingsShell
            sections={[
              { id: "general", label: "通用设置", render: () => <div>通用内容</div> },
              { id: "account", label: "账号与安全", render: () => <div>账号内容</div> },
            ]}
          />,
        );
      });

      const nav = host.querySelector("nav") as HTMLElement;
      const body = host.querySelector("main > div:last-child") as HTMLElement;
      const firstItem = host.querySelector("nav button") as HTMLButtonElement;

      expect(nav.inert).toBe(false);
      expect(backLayerDepth()).toBe(0);

      // Tap into first section
      await act(async () => {
        firstItem.click();
      });
      expect(nav.inert).toBe(true);
      expect(backLayerDepth()).toBe(1);

      // System back consumes the opened settings page
      await act(async () => {
        expect(consumeBack()).toBe(true);
      });
      expect(nav.inert).toBe(false);
      expect(backLayerDepth()).toBe(0);

      // Re-open and swipe right on detail body to return
      await act(async () => {
        firstItem.click();
      });
      expect(nav.inert).toBe(true);
      await act(async () => {
        swipeRightPointer(body, { startX: 30, endX: 240 });
      });
      expect(nav.inert).toBe(false);
      expect(backLayerDepth()).toBe(0);

      // Desktop (>720px): opening section does NOT register back layer or set inert
      await act(async () => {
        setViewport(1024, 768);
      });
      await act(async () => {
        firstItem.click();
      });
      expect(nav.inert).toBe(false);
      expect(backLayerDepth()).toBe(0);
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("ChatScreen + ChatView layers back stack properly: DialogHost -> GroupInfo -> ChatView, plus swipe-right", async () => {
    const me = {
      id: "me",
      username: "me",
      display_name: "Me",
      role: "user" as const,
      last_seen_at: null,
    };
    const peer = {
      id: "peer-1",
      username: "alice",
      display_name: "Alice",
      role: "user" as const,
      last_seen_at: null,
    };
    const conv: ConversationView = {
      id: "c1",
      kind: "dm",
      peer,
      name: null,
      owner_id: null,
      member_count: 2,
      last_seq: 0,
      unread_count: 0,
      has_mention: false,
      last_message: null,
      created_at: "2026-01-01T00:00:00Z",
    };
    setState({
      me,
      tab: "chats",
      conversations: [conv],
      activeConv: "c1",
      messages: { c1: [] },
      friends: [{ user: peer, since: "2026-01-01T00:00:00Z" }],
    });

    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);

    try {
      setViewport(390, 844);
      await act(async () => {
        root.render(
          <>
            <ChatScreen />
            <DialogHost />
          </>,
        );
      });

      const rail = host.querySelector('nav[aria-label="主导航"]') as HTMLElement;
      const convList = host.querySelector('[data-testid="conv-list"]') as HTMLElement;
      expect(rail.inert).toBe(true);
      expect(convList.inert).toBe(true);

      // Open GroupInfo slide-over via header "⋯" button
      const infoBtn = host.querySelector('button[aria-label="会话详情与文件"]') as HTMLButtonElement;
      await act(async () => {
        infoBtn.click();
      });
      expect(host.querySelector('[data-testid="slide-over"]')).not.toBeNull();

      // Open a global confirm dialog on top of GroupInfo
      let confirmRes: boolean | undefined;
      let confirmPromise: Promise<boolean>;
      await act(async () => {
        confirmPromise = confirmDialog("测试确认");
        void confirmPromise.then((v) => {
          confirmRes = v;
        });
      });
      expect(host.querySelector('[data-testid="modal"]')).not.toBeNull();

      // Back #1: closes confirmDialog first (resolves false), keeps GroupInfo & ChatView open
      await act(async () => {
        expect(consumeBack()).toBe(true);
        await confirmPromise!;
      });
      expect(confirmRes).toBe(false);
      expect(host.querySelector('[data-testid="modal"]')).toBeNull();
      expect(host.querySelector('[data-testid="slide-over"]')).not.toBeNull();
      expect(getState().activeConv).toBe("c1");

      // Swipe right on GroupInfo closes GroupInfo without closing ChatView
      const slideOver = host.querySelector('[data-testid="slide-over"]') as HTMLElement;
      await act(async () => {
        swipeRightPointer(slideOver, { startX: 80, endX: 280 });
      });
      expect(host.querySelector('[data-testid="slide-over"]')).toBeNull();
      expect(getState().activeConv).toBe("c1");

      // Swipe right on ChatView closes conversation back to ConvList
      const chatMain = host.querySelector('main[data-drawer-host=""]') as HTMLElement;
      await act(async () => {
        swipeRightPointer(chatMain, { startX: 30, endX: 250 });
      });
      expect(getState().activeConv).toBeNull();
      expect(rail.inert).toBe(false);
      expect(convList.inert).toBe(false);
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });

  it("ChatRecordView swipes right to pop nested level first, then close", async () => {
    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    const onPop = vi.fn();
    const onClose = vi.fn();
    const nestedView: RecordViewState = {
      outerId: "m1",
      loading: false,
      error: false,
      levels: [
        { title: "外层记录", items: [] },
        { title: "内层记录", items: [] },
      ],
    };

    try {
      setViewport(390, 844);
      await act(async () => {
        root.render(
          <ChatRecordView
            view={nestedView}
            onClose={onClose}
            onPopLevel={onPop}
            onPushLevel={() => {}}
            onPreview={() => {}}
          />,
        );
      });

      const recordEl = host.querySelector('[data-testid="record-view"]') as HTMLElement;
      await act(async () => {
        swipeRightPointer(recordEl, { startX: 30, endX: 230 });
      });
      expect(onPop).toHaveBeenCalledTimes(1);
      expect(onClose).not.toHaveBeenCalled();

      // Single level -> swipe right closes the whole ChatRecordView
      await act(async () => {
        root.render(
          <ChatRecordView
            view={{ ...nestedView, levels: [{ title: "外层记录", items: [] }] }}
            onClose={onClose}
            onPopLevel={onPop}
            onPushLevel={() => {}}
            onPreview={() => {}}
          />,
        );
      });
      await act(async () => {
        swipeRightPointer(recordEl, { startX: 30, endX: 230 });
      });
      expect(onClose).toHaveBeenCalledTimes(1);
    } finally {
      await act(async () => root.unmount());
      host.remove();
    }
  });
});
