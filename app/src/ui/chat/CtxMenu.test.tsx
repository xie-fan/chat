// @vitest-environment happy-dom
import { act, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { resetSessionState, setState } from "../../store";
import type { ConversationView, MessageView, UserPublic } from "../../types";
import ChatView from "./ChatView";
import ConvList from "./ConvList";
import CtxMenu from "./CtxMenu";
import styles from "./ChatView.module.css";

(globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;

let host: HTMLDivElement;
let root: Root;

beforeEach(() => {
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});

afterEach(() => {
  act(() => root.unmount());
  host.remove();
  setState(resetSessionState());
  vi.restoreAllMocks();
});

const keyDown = (el: EventTarget, key: string) =>
  act(() => {
    el.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true }));
  });

describe("CtxMenu keyboard accessibility", () => {
  it("exposes role=menu, focuses first enabled menuitem, supports ArrowDown/ArrowUp/Home/End roving tabIndex, activates items, and restores focus on Escape", () => {
    const actions: string[] = [];
    const bgEscSpy = vi.fn();
    window.addEventListener("keydown", bgEscSpy);

    function Harness() {
      const [open, setOpen] = useState(false);
      return (
        <div>
          <button
            type="button"
            data-testid="menu-trigger"
            onClick={() => setOpen(true)}
          >
            更多操作
          </button>
          {open && (
            <CtxMenu x={120} y={120} label="消息操作" onClose={() => setOpen(false)}>
              <button type="button" role="menuitem" disabled onClick={() => actions.push("disabled")}>
                禁用项
              </button>
              <button
                type="button"
                role="menuitem"
                data-testid="item-reply"
                onClick={() => {
                  actions.push("reply");
                  setOpen(false);
                }}
              >
                回复
              </button>
              <button
                type="button"
                role="menuitem"
                data-testid="item-forward"
                onClick={() => {
                  actions.push("forward");
                  setOpen(false);
                }}
              >
                转发
              </button>
              <button
                type="button"
                role="menuitem"
                data-testid="item-delete"
                onClick={() => {
                  actions.push("delete");
                  setOpen(false);
                }}
              >
                删除
              </button>
            </CtxMenu>
          )}
        </div>
      );
    }

    try {
      act(() => root.render(<Harness />));
      const trigger = host.querySelector<HTMLButtonElement>('[data-testid="menu-trigger"]')!;
      act(() => {
        trigger.focus();
        trigger.click();
      });

      const menu = host.querySelector<HTMLElement>('[role="menu"]')!;
      expect(menu).toBeTruthy();
      expect(menu.getAttribute("aria-label")).toBe("消息操作");

      const reply = host.querySelector<HTMLButtonElement>('[data-testid="item-reply"]')!;
      const forward = host.querySelector<HTMLButtonElement>('[data-testid="item-forward"]')!;
      const del = host.querySelector<HTMLButtonElement>('[data-testid="item-delete"]')!;

      // Initial focus skips disabled item and lands on first enabled item with roving tabIndex
      expect(document.activeElement).toBe(reply);
      expect(reply.tabIndex).toBe(0);
      expect(forward.tabIndex).toBe(-1);
      expect(del.tabIndex).toBe(-1);

      // ArrowDown moves to forward
      keyDown(reply, "ArrowDown");
      expect(document.activeElement).toBe(forward);
      expect(forward.tabIndex).toBe(0);
      expect(reply.tabIndex).toBe(-1);

      // End jumps to last item
      keyDown(forward, "End");
      expect(document.activeElement).toBe(del);
      expect(del.tabIndex).toBe(0);

      // ArrowDown wraps around to first enabled item
      keyDown(del, "ArrowDown");
      expect(document.activeElement).toBe(reply);

      // ArrowUp wraps around to last enabled item
      keyDown(reply, "ArrowUp");
      expect(document.activeElement).toBe(del);

      // Home jumps to first enabled item
      keyDown(del, "Home");
      expect(document.activeElement).toBe(reply);

      // Escape closes menu in capture phase (preventing background handler) and restores trigger focus
      keyDown(reply, "Escape");
      expect(host.querySelector('[role="menu"]')).toBeNull();
      expect(document.activeElement).toBe(trigger);
      expect(bgEscSpy).not.toHaveBeenCalled();

      // Re-open, navigate to forward, and activate via click (Enter/Space on native button)
      act(() => {
        trigger.focus();
        trigger.click();
      });
      const reply2 = host.querySelector<HTMLButtonElement>('[data-testid="item-reply"]')!;
      keyDown(reply2, "ArrowDown");
      const forward2 = host.querySelector<HTMLButtonElement>('[data-testid="item-forward"]')!;
      expect(document.activeElement).toBe(forward2);
      expect(forward2.tagName).toBe("BUTTON");
      act(() => forward2.click());
      expect(actions).toEqual(["forward"]);
      expect(host.querySelector('[role="menu"]')).toBeNull();
      expect(document.activeElement).toBe(trigger);
    } finally {
      window.removeEventListener("keydown", bgEscSpy);
    }
  });

  it("ConvList context menu exposes role=menu with button role=menuitem items", () => {
    const me: UserPublic = {
      id: "u1",
      username: "alice",
      display_name: "Alice",
      role: "user",
      last_seen_at: null,
    };
    const conv: ConversationView = {
      id: "c1",
      kind: "dm",
      name: "",
      owner_id: "u1",
      peer: {
        id: "u2",
        username: "bob",
        display_name: "Bob",
        role: "user",
        last_seen_at: null,
      },
      member_count: 2,
      last_message: null,
      unread_count: 0,
      has_mention: false,
      last_seq: 0,
      created_at: "2026-01-01T00:00:00Z",
    };

    setState({ me, conversations: [conv] });
    act(() => root.render(<ConvList />));

    const moreBtn = host.querySelector<HTMLButtonElement>('button[aria-label="会话操作"]')!;
    expect(moreBtn).toBeTruthy();
    act(() => {
      moreBtn.focus();
      moreBtn.click();
    });

    const menu = host.querySelector<HTMLElement>('[role="menu"]');
    expect(menu).toBeTruthy();
    expect(menu!.getAttribute("aria-label")).toBe("会话操作");
    const items = Array.from(menu!.querySelectorAll<HTMLButtonElement>('[role="menuitem"]'));
    expect(items.length).toBeGreaterThanOrEqual(4);
    for (const item of items) {
      expect(item.tagName).toBe("BUTTON");
      expect(item.type).toBe("button");
    }
    expect(document.activeElement).toBe(items[0]);

    keyDown(items[0], "ArrowDown");
    expect(document.activeElement).toBe(items[1]);

    keyDown(items[1], "Escape");
    expect(host.querySelector('[role="menu"]')).toBeNull();
    expect(document.activeElement).toBe(moreBtn);
  });

  it("preserves action-driven focus (e.g. reply focusing composer) instead of pulling focus back to trigger", () => {
    function Harness() {
      const [open, setOpen] = useState(false);
      return (
        <div>
          <button type="button" data-testid="menu-trigger" onClick={() => setOpen(true)}>
            更多
          </button>
          <textarea data-testid="composer-input" />
          {open && (
            <CtxMenu x={80} y={80} label="消息操作" onClose={() => setOpen(false)}>
              <button
                type="button"
                role="menuitem"
                data-testid="item-reply"
                onClick={() => {
                  const ta = host.querySelector<HTMLTextAreaElement>('[data-testid="composer-input"]')!;
                  ta.focus();
                  setOpen(false);
                }}
              >
                回复
              </button>
            </CtxMenu>
          )}
        </div>
      );
    }

    act(() => root.render(<Harness />));
    const trigger = host.querySelector<HTMLButtonElement>('[data-testid="menu-trigger"]')!;
    const composer = host.querySelector<HTMLTextAreaElement>('[data-testid="composer-input"]')!;

    act(() => {
      trigger.focus();
      trigger.click();
    });
    const replyItem = host.querySelector<HTMLButtonElement>('[data-testid="item-reply"]')!;
    expect(document.activeElement).toBe(replyItem);

    act(() => replyItem.click());
    expect(host.querySelector('[role="menu"]')).toBeNull();
    expect(document.activeElement).toBe(composer);
  });

  it("dismisses on Tab and Shift+Tab by anchoring focus back on trigger first without preventing default", () => {
    function Harness() {
      const [open, setOpen] = useState(false);
      return (
        <div>
          <button type="button" data-testid="prev-btn">
            转发
          </button>
          <button type="button" data-testid="menu-trigger" onClick={() => setOpen(true)}>
            更多
          </button>
          <button type="button" data-testid="next-btn">
            下一个
          </button>
          {open && (
            <CtxMenu x={80} y={80} label="会话操作" onClose={() => setOpen(false)}>
              <button type="button" role="menuitem" data-testid="item-pin">
                置顶会话
              </button>
            </CtxMenu>
          )}
        </div>
      );
    }

    act(() => root.render(<Harness />));
    const trigger = host.querySelector<HTMLButtonElement>('[data-testid="menu-trigger"]')!;

    for (const shiftKey of [false, true]) {
      act(() => {
        trigger.focus();
        trigger.click();
      });
      const pinItem = host.querySelector<HTMLButtonElement>('[data-testid="item-pin"]')!;
      expect(document.activeElement).toBe(pinItem);

      const ev = new KeyboardEvent("keydown", {
        key: "Tab",
        shiftKey,
        bubbles: true,
        cancelable: true,
      });
      act(() => {
        pinItem.dispatchEvent(ev);
      });
      expect(ev.defaultPrevented).toBe(false);
      expect(host.querySelector('[role="menu"]')).toBeNull();
      // In happy-dom (which doesn't run native browser Tab focus stepping after keydown),
      // focus is synchronously anchored on trigger so real browsers step Tab/Shift+Tab from trigger
      expect(document.activeElement).toBe(trigger);
    }
  });

  it("closes on blur when focus moves outside menu, but stays open when moving focus between menu items", () => {
    function Harness() {
      const [open, setOpen] = useState(false);
      return (
        <div>
          <button type="button" data-testid="menu-trigger" onClick={() => setOpen(true)}>
            更多
          </button>
          <button type="button" data-testid="outside-btn">
            外部控件
          </button>
          {open && (
            <CtxMenu x={80} y={80} label="消息操作" onClose={() => setOpen(false)}>
              <button type="button" role="menuitem" data-testid="item-1">
                复制
              </button>
              <button type="button" role="menuitem" data-testid="item-2">
                转发
              </button>
            </CtxMenu>
          )}
        </div>
      );
    }

    act(() => root.render(<Harness />));
    const trigger = host.querySelector<HTMLButtonElement>('[data-testid="menu-trigger"]')!;
    const outside = host.querySelector<HTMLButtonElement>('[data-testid="outside-btn"]')!;

    act(() => {
      trigger.focus();
      trigger.click();
    });
    const item1 = host.querySelector<HTMLButtonElement>('[data-testid="item-1"]')!;
    const item2 = host.querySelector<HTMLButtonElement>('[data-testid="item-2"]')!;
    expect(document.activeElement).toBe(item1);

    // Moving focus to another menu item keeps menu open
    act(() => {
      item2.focus();
    });
    expect(host.querySelector('[role="menu"]')).toBeTruthy();

    // Moving focus to an element outside the menu closes it and keeps focus on the outside element
    act(() => {
      outside.focus();
    });
    expect(host.querySelector('[role="menu"]')).toBeNull();
    expect(document.activeElement).toBe(outside);
  });

  it("ChatView message context menu exposes aria-label='消息操作' and reply keeps focus in composer", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: RequestInfo | URL) =>
        Response.json(String(url).endsWith("/pins") ? [] : {}),
      ),
    );
    const me: UserPublic = {
      id: "u1",
      username: "alice",
      display_name: "Alice",
      role: "user",
      last_seen_at: null,
    };
    const conv: ConversationView = {
      id: "c1",
      kind: "self",
      name: "文件传输助手",
      owner_id: "u1",
      peer: null,
      member_count: 1,
      last_message: null,
      unread_count: 0,
      has_mention: false,
      last_seq: 1,
      created_at: "2026-01-01T00:00:00Z",
    };
    const msg: MessageView = {
      id: "m1",
      conversation_id: "c1",
      seq: 1,
      sender_id: "u1",
      sender_username: "alice",
      sender_name: "Alice",
      kind: "text",
      content: "hello world",
      attachment: null,
      mentions: [],
      created_at: "2026-01-01T00:00:01Z",
    };

    try {
      await act(async () => {
        setState({
          me,
          activeConv: conv.id,
          conversations: [conv],
          messages: { [conv.id]: [msg] },
          historyLoaded: { [conv.id]: true },
        });
        root.render(<ChatView />);
      });

      const moreBtn = host.querySelector<HTMLButtonElement>('button[aria-label="更多"]')!;
      expect(moreBtn).toBeTruthy();
      act(() => {
        moreBtn.focus();
        moreBtn.click();
      });

      const menu = host.querySelector<HTMLElement>('[role="menu"]');
      expect(menu).toBeTruthy();
      expect(menu!.getAttribute("aria-label")).toBe("消息操作");

      const replyBtn = host.querySelector<HTMLButtonElement>('[data-testid="msg-menu-reply"]')!;
      expect(replyBtn).toBeTruthy();
      act(() => replyBtn.click());

      expect(host.querySelector('[role="menu"]')).toBeNull();
      const composer = host.querySelector<HTMLTextAreaElement>(`.${styles["composer"]} textarea`)!;
      expect(document.activeElement).toBe(composer);
    } finally {
      vi.unstubAllGlobals();
    }
  });
});
