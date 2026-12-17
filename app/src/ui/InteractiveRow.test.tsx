// @vitest-environment happy-dom
import chatStyles from "./chat/ChatView.module.css";
import { StrictMode, act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { acp, convs, hostControlApi, searchApi, setServer, supervisors } from "../api";
import { getState, resetSessionState, setState } from "../store";
import type { AcpHost, AttachmentView, ConversationView, MessageView, RecordItem } from "../types";
import * as ws from "../ws";
import ChatScreen from "./ChatScreen";
import InteractiveRow from "./InteractiveRow";
import ChatRecordView, { ChatRecordCard } from "./chat/ChatRecordView";
import ChatView from "./chat/ChatView";
import ConvList from "./chat/ConvList";
import SearchPanel from "./chat/SearchPanel";
import AgentSettingsSection from "./me/AgentSettingsSection";
import shellStyles from "./ChatScreen.module.css";
import convStyles from "./chat/ConvList.module.css";
import meStyles from "./me/MePanel.module.css";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn().mockResolvedValue(undefined),
}));

const mounted: Array<{ root: Root; host: HTMLDivElement }> = [];

async function mount(node: React.ReactNode): Promise<HTMLDivElement> {
  const host = document.createElement("div");
  document.body.appendChild(host);
  const root = createRoot(host);
  mounted.push({ root, host });
  await act(async () => {
    root.render(node);
  });
  await act(async () => {
    await new Promise((r) => setTimeout(r, 0));
  });
  return host;
}

/**
 * Simulates keyboard activation (Enter or Space) on a native `<button type="button">`.
 * In real browsers, pressing Enter (keydown) or Space (keyup) on a focused native button
 * synthesizes a `click` event unless `preventDefault()` was called.
 */
async function activateWithKey(btn: HTMLButtonElement, key: "Enter" | " ") {
  expect(btn.tagName).toBe("BUTTON");
  expect(btn.type).toBe("button");
  await act(async () => {
    btn.focus();
    const kd = new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true });
    const notCanceled = btn.dispatchEvent(kd);
    if (key === " ") {
      btn.dispatchEvent(new KeyboardEvent("keyup", { key, bubbles: true, cancelable: true }));
    }
    if (notCanceled && !btn.disabled) {
      btn.click();
    }
  });
}

function accessibleName(el: HTMLElement): string {
  return (el.getAttribute("aria-label") ?? el.textContent ?? "").trim();
}

const sampleConv: ConversationView = {
  id: "c1",
  kind: "dm",
  peer: {
    id: "u2",
    username: "alice",
    display_name: "Alice",
    role: "user",
    last_seen_at: null,
  },
  name: null,
  owner_id: null,
  member_count: 2,
  last_seq: 1,
  unread_count: 2,
  has_mention: false,
  last_message: {
    id: "m0",
    conversation_id: "c1",
    seq: 1,
    sender_id: "u2",
    sender_username: "alice",
    sender_name: "Alice",
    content: "最新消息",
    kind: "text",
    attachment: null,
    mentions: [],
    created_at: "2026-12-01T10:00:00Z",
  },
  created_at: "2026-12-01T09:00:00Z",
};

const sampleAtt = (overrides: Partial<AttachmentView> = {}): AttachmentView => ({
  id: "att-1",
  file_name: "report.pdf",
  mime: "application/pdf",
  size: 2048,
  has_thumb: false,
  ...overrides,
});

const sampleMsg = (overrides: Partial<MessageView> = {}): MessageView => ({
  id: "m1",
  conversation_id: "c1",
  seq: 1,
  sender_id: "u2",
  sender_username: "alice",
  sender_name: "Alice",
  content: "hello world",
  kind: "text",
  attachment: null,
  mentions: [],
  created_at: "2026-12-01T10:00:00Z",
  ...overrides,
});

beforeEach(() => {
  localStorage.clear();
  sessionStorage.clear();
  setServer("http://127.0.0.1:18080");
  setState(resetSessionState());
});

afterEach(async () => {
  while (mounted.length) {
    const m = mounted.pop()!;
    await act(async () => m.root.unmount());
    m.host.remove();
  }
  vi.restoreAllMocks();
});

describe("InteractiveRow primitive", () => {
  it("renders a native button trigger with sibling actions and activates on Enter and Space", async () => {
    const onActivate = vi.fn();
    const onSecondary = vi.fn();
    const el = await mount(
      <InteractiveRow
        className="demo-row"
        ariaExpanded={true}
        onActivate={onActivate}
        actions={
          <button type="button" className="demo-action" onClick={onSecondary}>
            更多
          </button>
        }
      >
        <span>主操作项</span>
      </InteractiveRow>,
    );

    const trigger = el.querySelector<HTMLButtonElement>(".interactive-row-trigger")!;
    const secondary = el.querySelector<HTMLButtonElement>(".demo-action")!;
    expect(trigger.tagName).toBe("BUTTON");
    expect(trigger.type).toBe("button");
    expect(trigger.getAttribute("aria-expanded")).toBe("true");
    expect(accessibleName(trigger)).toBe("主操作项");
    expect(trigger.contains(secondary)).toBe(false);
    expect(el.querySelector("button button")).toBeNull();

    await activateWithKey(trigger, "Enter");
    await activateWithKey(trigger, " ");
    expect(onActivate).toHaveBeenCalledTimes(2);

    await activateWithKey(secondary, "Enter");
    expect(onSecondary).toHaveBeenCalledTimes(1);
    expect(onActivate).toHaveBeenCalledTimes(2);
  });
});

describe("ConvList accessibility", () => {
  it("renders native button trigger with sibling conv-menu-btn and activates via Enter/Space", async () => {
    const openSpy = vi.spyOn(ws, "openConversation").mockImplementation(() => {});
    setState({
      me: { id: "u1", username: "me", display_name: "我", role: "user", last_seen_at: null },
      conversations: [sampleConv],
    });

    const el = await mount(<ConvList />);
    const row = el.querySelector<HTMLElement>('[data-testid="conv-item"]')!;
    const trigger = row.querySelector<HTMLButtonElement>('[data-testid="conv-item-trigger"]')!;
    const menuBtn = row.querySelector<HTMLButtonElement>('button[aria-label="会话操作"]')!;

    expect(trigger.tagName).toBe("BUTTON");
    expect(trigger.type).toBe("button");
    expect(accessibleName(trigger)).toContain("Alice");
    expect(menuBtn.getAttribute("aria-label")).toBe("会话操作");
    expect(trigger.contains(menuBtn)).toBe(false);
    expect(row.querySelector("button button")).toBeNull();

    await activateWithKey(trigger, "Enter");
    await activateWithKey(trigger, " ");
    expect(openSpy).toHaveBeenCalledTimes(2);
    expect(openSpy).toHaveBeenCalledWith("c1");

    await activateWithKey(menuBtn, "Enter");
    expect(openSpy).toHaveBeenCalledTimes(2);
    expect(row.classList.contains(convStyles["menu-open"])).toBe(true);
    expect(menuBtn.classList.contains(convStyles["open"])).toBe(true);
    const menu = document.querySelector<HTMLElement>(".ctx-menu")!;
    expect(menu).not.toBeNull();
    expect(menu.contains(document.activeElement)).toBe(true);

    // Closing with Escape restores focus to the trigger button (not document.body)
    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(document.querySelector(".ctx-menu")).toBeNull();
    expect(row.classList.contains(convStyles["menu-open"])).toBe(false);
    expect(menuBtn.classList.contains(convStyles["open"])).toBe(false);
    expect(document.activeElement).toBe(menuBtn);
    expect(document.activeElement).not.toBe(document.body);
  });

  it("keeps CtxMenu open under React StrictMode when opened via keyboard on 会话操作", async () => {
    setState({
      me: { id: "u1", username: "me", display_name: "我", role: "user", last_seen_at: null },
      conversations: [sampleConv],
    });

    const el = await mount(
      <StrictMode>
        <ConvList />
      </StrictMode>,
    );
    const row = el.querySelector<HTMLElement>('[data-testid="conv-item"]')!;
    const menuBtn = row.querySelector<HTMLButtonElement>('button[aria-label="会话操作"]')!;

    await activateWithKey(menuBtn, "Enter");
    const menu = document.querySelector<HTMLElement>(".ctx-menu")!;
    expect(menu).not.toBeNull();
    expect(row.classList.contains(convStyles["menu-open"])).toBe(true);
    expect(menuBtn.classList.contains(convStyles["open"])).toBe(true);
    expect(menu.contains(document.activeElement)).toBe(true);

    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(document.querySelector(".ctx-menu")).toBeNull();
    expect(row.classList.contains(convStyles["menu-open"])).toBe(false);
    expect(document.activeElement).toBe(menuBtn);
  });

  it("disables WebView tap-highlight overlay globally and scopes ConvList hover to hover-capable pointers with active press feedback", async () => {
    const fs = await import("node:fs");
    const path = await import("node:path");
    const criticalCss = fs.readFileSync(path.resolve(__dirname, "../styles/critical.css"), "utf8");
    const convCss = fs.readFileSync(path.resolve(__dirname, "chat/ConvList.module.css"), "utf8");

    expect(criticalCss).toMatch(/html\s*\{[^}]*-webkit-tap-highlight-color:\s*transparent;/s);
    const hoverMediaMatch = convCss.match(/@media\s*\(hover:\s*hover\)\s*\{([\s\S]*?)\n\}/);
    expect(hoverMediaMatch).not.toBeNull();
    const hoverBlock = hoverMediaMatch![1];
    expect(hoverBlock).toContain(".conv-item:hover");
    expect(hoverBlock).toContain(".conv-item:hover .conv-menu-btn");
    expect(hoverBlock).toContain(".conv-item:hover .conv-right");
    expect(hoverBlock).toContain("button.conv-item:hover");
    const outsideHoverMedia = convCss.replace(hoverMediaMatch![0], "");
    expect(outsideHoverMedia).not.toMatch(/\.conv-item:hover/);
    expect(convCss).toMatch(/\.conv-item(?::not\(:global\(\.on\)\))?:active/);
  });
});

describe("SearchPanel accessibility", () => {
  it("renders conversation matches and message results as native buttons", async () => {
    const openSpy = vi.spyOn(ws, "openConversation").mockImplementation(() => {});
    vi.spyOn(searchApi, "messages").mockResolvedValue({
      messages: [sampleMsg({ id: "m-hit", content: "Alice 报告" })],
      has_more: false,
    });
    setState({
      me: { id: "u1", username: "me", display_name: "我", role: "user", last_seen_at: null },
      conversations: [sampleConv],
    });

    const el = await mount(<SearchPanel q="Alice" />);
    await vi.waitFor(() => {
      expect(el.querySelector("button.sr-item")).not.toBeNull();
    });

    const convBtn = el.querySelector<HTMLButtonElement>(`button.${convStyles["conv-item"]}`)!;
    const msgBtn = el.querySelector<HTMLButtonElement>("button.sr-item")!;
    expect(convBtn.type).toBe("button");
    expect(accessibleName(convBtn)).toContain("Alice");
    expect(msgBtn.type).toBe("button");
    expect(accessibleName(msgBtn)).toContain("Alice 报告");

    await activateWithKey(convBtn, "Enter");
    expect(openSpy).toHaveBeenCalledWith("c1");

    await activateWithKey(msgBtn, " ");
    expect(getState().pendingJump).toEqual({ convId: "c1", messageId: "m-hit", seq: 1 });
    expect(openSpy).toHaveBeenCalledTimes(2);
  });
});

describe("ChatView accessibility", () => {
  it("uses native buttons for active file cards and message menu items, and non-interactive div for recalled files", async () => {
    const activeFile = sampleMsg({
      id: "m-file-active",
      kind: "file",
      content: "report.pdf",
      attachment: sampleAtt({ id: "a-active", file_name: "report.pdf", recalled: false }),
    });
    const recalledFile = sampleMsg({
      id: "m-file-recalled",
      seq: 2,
      kind: "file",
      content: "old.pdf",
      attachment: sampleAtt({ id: "a-recalled", file_name: "old.pdf", recalled: true }),
    });
    setState({
      me: { id: "u1", username: "me", display_name: "我", role: "user", last_seen_at: null },
      conversations: [sampleConv],
      activeConv: "c1",
      messages: { c1: [activeFile, recalledFile] },
      hasMore: { c1: false },
      historyLoaded: { c1: true },
    });

    const el = await mount(<ChatView />);
    const fileNodes = Array.from(el.querySelectorAll<HTMLElement>(`.${chatStyles["msg-file"]}`));
    expect(fileNodes).toHaveLength(2);

    const activeNode = fileNodes[0]!;
    const recalledNode = fileNodes[1]!;
    expect(activeNode.tagName).toBe("BUTTON");
    expect((activeNode as HTMLButtonElement).type).toBe("button");
    expect(activeNode.hasAttribute("data-own-action")).toBe(true);
    expect(accessibleName(activeNode)).toContain("report.pdf");

    expect(recalledNode.tagName).toBe("DIV");
    expect(recalledNode.getAttribute("role")).toBeNull();
    expect(recalledNode.getAttribute("tabindex")).toBeNull();

    // Open message context menu via right-click on the first message bubble
    const bubble = el.querySelector<HTMLElement>(`.${chatStyles["bubble"]}`)!;
    await act(async () => {
      bubble.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, clientX: 50, clientY: 50 }));
    });
    const ctxItems = Array.from(document.querySelectorAll<HTMLElement>(".ctx-menu .ctx-item"));
    expect(ctxItems.length).toBeGreaterThan(0);
    for (const item of ctxItems) {
      expect(item.tagName).toBe("BUTTON");
      expect((item as HTMLButtonElement).type).toBe("button");
      expect(item.getAttribute("data-testid")).toMatch(/^msg-menu-/);
      expect(accessibleName(item).length).toBeGreaterThan(0);
    }
  });

  it("renders in-chat search results as native buttons", async () => {
    vi.spyOn(convs, "search").mockResolvedValue([sampleMsg({ id: "m-s1", content: "needle match" })]);
    setState({
      me: { id: "u1", username: "me", display_name: "我", role: "user", last_seen_at: null },
      conversations: [sampleConv],
      activeConv: "c1",
      messages: { c1: [sampleMsg()] },
      hasMore: { c1: false },
      historyLoaded: { c1: true },
    });

    const el = await mount(<ChatView />);
    const searchToggle = el.querySelector<HTMLButtonElement>('button[title="搜索聊天记录"]')!;
    await act(async () => {
      searchToggle.click();
    });
    const input = el.querySelector<HTMLInputElement>(`.${chatStyles["search-panel"]} input`)!;
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
      setter.call(input, "needle");
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await vi.waitFor(() => {
      expect(el.querySelector("button.sr-item")).not.toBeNull();
    });
    const srBtn = el.querySelector<HTMLButtonElement>("button.sr-item")!;
    expect(srBtn.type).toBe("button");
    expect(accessibleName(srBtn)).toContain("needle match");
  });

  it("opens message menu from plain-text message actions via keyboard and moves focus into CtxMenu", async () => {
    setState({
      me: { id: "u1", username: "me", display_name: "我", role: "user", last_seen_at: null },
      conversations: [sampleConv],
      activeConv: "c1",
      messages: { c1: [sampleMsg({ id: "m-text", content: "纯文本消息" })] },
      hasMore: { c1: false },
      historyLoaded: { c1: true },
    });

    const el = await mount(<ChatView />);
    const actions = el.querySelector<HTMLElement>('[data-testid="msg-hover-actions"]')!;
    expect(actions).not.toBeNull();
    const moreBtn = actions.querySelector<HTMLButtonElement>('button[aria-label="更多"]')!;
    expect(moreBtn).not.toBeNull();
    expect(moreBtn.type).toBe("button");

    await activateWithKey(moreBtn, "Enter");

    const menu = document.querySelector<HTMLElement>(".ctx-menu")!;
    expect(menu).not.toBeNull();
    const firstItem = menu.querySelector<HTMLButtonElement>("button.ctx-item")!;
    expect(document.activeElement).toBe(firstItem);

    // Pressing Escape closes the menu and restores focus to the trigger button
    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(document.querySelector(".ctx-menu")).toBeNull();
    expect(document.activeElement).toBe(moreBtn);

    // Re-open menu and press Shift+Tab on the first item: closes menu and restores focus
    await activateWithKey(moreBtn, "Enter");
    const menu2 = document.querySelector<HTMLElement>(".ctx-menu")!;
    expect(menu2).not.toBeNull();
    const firstItem2 = menu2.querySelector<HTMLButtonElement>("button.ctx-item")!;
    expect(document.activeElement).toBe(firstItem2);
    await act(async () => {
      firstItem2.dispatchEvent(
        new KeyboardEvent("keydown", { key: "Tab", shiftKey: true, bubbles: true, cancelable: true }),
      );
    });
    expect(document.querySelector(".ctx-menu")).toBeNull();
    expect(document.activeElement).toBe(moreBtn);
  });

  it("does not render dead 回复 or 更多 buttons for optimistic client: messages until real ID is confirmed", async () => {
    setState({
      me: { id: "u1", username: "me", display_name: "我", role: "user", last_seen_at: null },
      conversations: [sampleConv],
      activeConv: "c1",
      messages: {
        c1: [
          sampleMsg({
            id: "client:pending-1",
            sender_id: "u1",
            sender_username: "me",
            sender_name: "我",
            content: "发送中的消息",
          }),
        ],
      },
      hasMore: { c1: false },
      historyLoaded: { c1: true },
    });

    const el = await mount(<ChatView />);
    const actions = el.querySelector<HTMLElement>('[data-testid="msg-hover-actions"]')!;
    expect(actions).not.toBeNull();
    expect(actions.querySelector('button[aria-label="回复"]')).toBeNull();
    expect(actions.querySelector('button[aria-label="更多"]')).toBeNull();

    // Once confirmed with a real server ID, 回复 and 更多 become available
    await act(async () => {
      setState({
        messages: {
          c1: [
            sampleMsg({
              id: "m-confirmed-1",
              sender_id: "u1",
              sender_username: "me",
              sender_name: "我",
              content: "发送中的消息",
            }),
          ],
        },
      });
    });
    const confirmedActions = el.querySelector<HTMLElement>('[data-testid="msg-hover-actions"]')!;
    expect(confirmedActions.querySelector('button[aria-label="回复"]')).not.toBeNull();
    expect(confirmedActions.querySelector('button[aria-label="更多"]')).not.toBeNull();
  });

  it("renders nested message actions as non-interactive previews in multi-select mode with distinguishable checkbox labels", async () => {
    setState({
      me: { id: "u1", username: "me", display_name: "我", role: "user", last_seen_at: null },
      conversations: [sampleConv],
      activeConv: "c1",
      messages: {
        c1: [
          sampleMsg({
            id: "m-ms-1",
            content: "普通文本消息 https://example.com/docs\n```ts\nconst x = 1;\n```",
            reply_to_id: "m0",
            reply_to_preview: {
              message_id: "m0",
              seq: 0,
              sender_name: "Bob",
              excerpt: "被引用的原文",
              kind: "text",
              deleted: false,
            },
            reactions: [{ emoji: "👍", count: 2, reacted_by_me: true }],
          }),
          sampleMsg({
            id: "m-ms-2",
            seq: 2,
            kind: "file",
            content: "[文件] spec.pdf",
            attachment: {
              id: "att-ms-1",
              file_name: "spec.pdf",
              mime: "application/pdf",
              size: 1024,
            },
          }),
          sampleMsg({
            id: "m-ms-3",
            seq: 3,
            kind: "chat_record",
            content: "项目讨论记录",
            record_preview: {
              title: "项目讨论记录",
              count: 1,
              items: [{ sender_name: "Alice", text: "第一条摘要", kind: "text" }],
            },
          }),
          sampleMsg({
            id: "m-ms-4",
            seq: 4,
            kind: "meeting",
            content: "https://meet.example.com/room-1",
          }),
          sampleMsg({
            id: "m-ms-5",
            seq: 5,
            kind: "audio",
            content: "[语音]",
            attachment: {
              id: "att-voice-1",
              file_name: "voice.ogg",
              mime: "audio/ogg",
              size: 512,
              duration_ms: 5000,
            },
          }),
        ],
      },
      hasMore: { c1: false },
      historyLoaded: { c1: true },
    });

    const el = await mount(<ChatView />);
    expect(el.querySelector("a.rt-link")).not.toBeNull();
    expect(el.querySelector("button.rt-copy")).not.toBeNull();
    expect(el.querySelector(`button.${chatStyles["reply-quote"]}`)).not.toBeNull();
    expect(el.querySelector(`button.${chatStyles["rx-chip"]}`)).not.toBeNull();
    expect(el.querySelector(`button.${chatStyles["msg-file"]}`)).not.toBeNull();
    expect(el.querySelector(`button.${chatStyles["record-card-trigger"]}`)).not.toBeNull();
    expect(el.querySelector(`button.${chatStyles["record-more"]}`)).not.toBeNull();
    expect(el.querySelector('[data-testid="meeting-join"]')).not.toBeNull();
    expect(el.querySelector(`button.${chatStyles["voice-play"]}`)).not.toBeNull();

    const moreBtn = el.querySelector<HTMLButtonElement>(
      '[data-testid="msg-hover-actions"] button[aria-label="更多"]',
    )!;
    await activateWithKey(moreBtn, "Enter");
    const multiItem = document.querySelector<HTMLButtonElement>('[data-testid="msg-menu-multi"]')!;
    expect(multiItem).not.toBeNull();
    await act(async () => {
      multiItem.click();
    });

    // Multi-select mode active: hover actions hidden, msg-row NOT inert (content stays in a11y tree),
    // zero interactive elements remain inside any .msg-row, checkboxes have distinguishable labels + aria-describedby
    const NESTED_INTERACTIVE =
      'a[href], button, input, select, textarea, summary, [role="button"], [role="link"], [tabindex]';
    expect(el.querySelector('[data-testid="msg-hover-actions"]')).toBeNull();
    const wraps = [...el.querySelectorAll<HTMLElement>(`.${chatStyles["ms-wrap"]}.on`)];
    expect(wraps.length).toBe(5);
    for (const [idx, wrap] of wraps.entries()) {
      const cb = wrap.querySelector<HTMLInputElement>('[data-testid="ms-checkbox"]')!;
      expect(cb).not.toBeNull();
      expect(cb.getAttribute("tabindex")).toBeNull();
      // meeting 消息（idx === 3）不可多选转发，其余均可选
      expect(cb.disabled).toBe(idx === 3);
      expect(cb.readOnly).toBe(false);
      const row = wrap.querySelector<HTMLElement>(`.${chatStyles["msg-row"]}`)!;
      expect(row.hasAttribute("inert")).toBe(false);
      expect(row.querySelectorAll(NESTED_INTERACTIVE).length).toBe(0);
      const describedId = cb.getAttribute("aria-describedby")!;
      expect(describedId).toBeTruthy();
      expect(wrap.querySelector(`#${CSS.escape(describedId)}`)).toBe(
        wrap.querySelector(`.${chatStyles["msg-body"]}`),
      );
    }

    // Content previews remain visible in DOM / accessibility tree as non-interactive elements
    expect(el.querySelector("span.rt-link")?.textContent).toContain("https://example.com/docs");
    expect(el.querySelector(`div.${chatStyles["reply-quote"]}`)?.textContent).toContain("被引用的原文");
    expect(el.querySelector(`span.${chatStyles["rx-chip"]}`)?.textContent).toContain("👍");
    const filePreviewDuring = el.querySelector<HTMLElement>(`div.${chatStyles["msg-file"]}`)!;
    expect(filePreviewDuring).not.toBeNull();
    expect(filePreviewDuring.textContent).toContain("spec.pdf");
    expect(el.querySelector('[data-testid="record-card"]')?.textContent).toContain("项目讨论记录");
    expect(el.querySelector('[data-testid="meeting-card"]')?.textContent).toContain(
      "https://meet.example.com/room-1",
    );
    expect(el.querySelector(`span.${chatStyles["voice-play"]}`)?.textContent).toBe("语音");

    const cbs = [...el.querySelectorAll<HTMLInputElement>('[data-testid="ms-checkbox"]')];
    expect(cbs[0].getAttribute("aria-label")).toContain("Alice");
    expect(cbs[0].getAttribute("aria-label")).toContain("普通文本消息");
    expect(cbs[1].getAttribute("aria-label")).toContain("Alice");
    expect(cbs[1].getAttribute("aria-label")).toContain("spec.pdf");
    expect(cbs[0].getAttribute("aria-label")).not.toBe(cbs[1].getAttribute("aria-label"));

    // First message starts checked; native click on second checkbox must NOT be defaultPrevented
    // and must keep checked state and .ms-count in sync on both select and deselect
    const countEl = () => el.querySelector(`.${chatStyles["ms-count"]}`)?.textContent;
    expect(cbs[0].checked).toBe(true);
    expect(cbs[1].checked).toBe(false);
    expect(countEl()).toBe("已选 1 条");

    let clickEvt = new MouseEvent("click", { bubbles: true, cancelable: true });
    await act(async () => {
      cbs[1].focus();
      cbs[1].dispatchEvent(clickEvt);
    });
    expect(clickEvt.defaultPrevented).toBe(false);
    expect(cbs[1].checked).toBe(true);
    expect(countEl()).toBe("已选 2 条");

    // Deselecting via checkbox click keeps checked and count in sync
    clickEvt = new MouseEvent("click", { bubbles: true, cancelable: true });
    await act(async () => {
      cbs[1].dispatchEvent(clickEvt);
    });
    expect(clickEvt.defaultPrevented).toBe(false);
    expect(cbs[1].checked).toBe(false);
    expect(countEl()).toBe("已选 1 条");

    // Clicking the row body (non-interactive file preview) still toggles selection via capture
    await act(async () => {
      filePreviewDuring.click();
    });
    expect(cbs[1].checked).toBe(true);
    expect(countEl()).toBe("已选 2 条");

    // Exiting multi-select restores interactive controls
    const cancelBtn = el.querySelector<HTMLButtonElement>('[data-testid="ms-cancel"]')!;
    await act(async () => {
      cancelBtn.click();
    });
    expect(el.querySelector('[data-testid="ms-bar"]')).toBeNull();
    expect(el.querySelector("a.rt-link")).not.toBeNull();
    expect(el.querySelector(`button.${chatStyles["msg-file"]}`)).not.toBeNull();
    expect(el.querySelector(`button.${chatStyles["record-card-trigger"]}`)).not.toBeNull();
    expect(el.querySelector(`button.${chatStyles["voice-play"]}`)).not.toBeNull();
  });

  it("targets outgoing bubble focus-visible styles to focusable buttons rather than .record-card shell", async () => {
    const fs = await import("node:fs");
    const path = await import("node:path");
    const css = fs.readFileSync(path.resolve(__dirname, "chat/ChatView.module.css"), "utf8");
    expect(css).not.toMatch(/\.record-card:focus-visible/);
    expect(css).toContain(".msg-row.mine .record-card-trigger:focus-visible");
    expect(css).toContain(".msg-row.mine .record-more:focus-visible");
    expect(css).toContain(".msg-row.mine button.msg-file:focus-visible");
  });

  it("keeps CtxMenu open under React StrictMode when opened via keyboard on 更多", async () => {
    setState({
      me: { id: "u1", username: "me", display_name: "我", role: "user", last_seen_at: null },
      conversations: [sampleConv],
      activeConv: "c1",
      messages: { c1: [sampleMsg({ id: "m-strict", content: "StrictMode 菜单测试" })] },
      hasMore: { c1: false },
      historyLoaded: { c1: true },
    });

    const el = await mount(
      <StrictMode>
        <ChatView />
      </StrictMode>,
    );
    const moreBtn = el.querySelector<HTMLButtonElement>(
      '[data-testid="msg-hover-actions"] button[aria-label="更多"]',
    )!;
    expect(moreBtn).not.toBeNull();

    await activateWithKey(moreBtn, "Enter");
    const menu = document.querySelector<HTMLElement>(".ctx-menu")!;
    expect(menu).not.toBeNull();
    const firstItem = menu.querySelector<HTMLButtonElement>("button.ctx-item")!;
    expect(document.activeElement).toBe(firstItem);

    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(document.querySelector(".ctx-menu")).toBeNull();
    expect(document.activeElement).toBe(moreBtn);
  });
});

describe("ChatScreen toast accessibility", () => {
  it("renders toast trigger and sibling toast-act as separate native buttons", async () => {
    const openSpy = vi.spyOn(ws, "openConversation").mockImplementation(() => {});
    const actionRun = vi.fn();
    setState({
      me: { id: "u1", username: "me", display_name: "我", role: "user", last_seen_at: null },
      // The toast works independently of tabs; avoid mounting unrelated network-backed views.
      tab: "admin",
      toasts: [
        {
          id: "t1",
          title: "新消息",
          text: "Alice 发来一条消息",
          convId: "c1",
          ts: Date.now(),
          action: { label: "重试", run: actionRun },
        },
      ],
    });

    const el = await mount(<ChatScreen />);
    const toast = el.querySelector<HTMLElement>(`.${shellStyles["toast"]}`)!;
    const trigger = toast.querySelector<HTMLButtonElement>(`.${shellStyles["toast-trigger"]}`)!;
    const actBtn = toast.querySelector<HTMLButtonElement>(`.${shellStyles["toast-act"]}`)!;

    expect(trigger.tagName).toBe("BUTTON");
    expect(trigger.type).toBe("button");
    expect(accessibleName(trigger)).toContain("新消息");
    expect(trigger.contains(actBtn)).toBe(false);
    expect(toast.querySelector("button button")).toBeNull();

    await activateWithKey(actBtn, "Enter");
    expect(actionRun).toHaveBeenCalledTimes(1);
    expect(openSpy).not.toHaveBeenCalled();

    // Re-add toast and activate primary trigger with Space
    await act(async () => {
      setState({
        toasts: [{ id: "t2", title: "点击打开", text: "跳转会话", convId: "c1", ts: Date.now() }],
      });
    });
    const trigger2 = el.querySelector<HTMLButtonElement>(`.${shellStyles["toast-trigger"]}`)!;
    await activateWithKey(trigger2, " ");
    expect(openSpy).toHaveBeenCalledWith("c1");
  });
});

describe("ChatRecordCard and ChatRecordView accessibility", () => {
  it("activates ChatRecordCard on Enter and Space and keeps record-more as a sibling button", async () => {
    const onOpen = vi.fn();
    const onMore = vi.fn();
    const recordMsg = sampleMsg({
      kind: "chat_record",
      record_preview: {
        title: "周末团建",
        count: 2,
        items: [{ sender_name: "Alice", kind: "text", text: "出发" }],
      },
    });

    const el = await mount(<ChatRecordCard m={recordMsg} onOpen={onOpen} onMore={onMore} />);
    const card = el.querySelector<HTMLElement>('[data-testid="record-card"]')!;
    const trigger = card.querySelector<HTMLButtonElement>(`.${chatStyles["record-card-trigger"]}`)!;
    const footTag = card.querySelector<HTMLElement>(`.${chatStyles["rc-tag"]}`)!;
    const moreBtn = card.querySelector<HTMLButtonElement>('[data-testid="record-more"]')!;

    expect(card.hasAttribute("data-own-action")).toBe(true);
    expect(card.getAttribute("role")).toBeNull();
    expect(trigger.tagName).toBe("BUTTON");
    expect(trigger.type).toBe("button");
    expect(accessibleName(trigger)).toContain("周末团建");
    expect(trigger.contains(footTag)).toBe(true);
    expect(trigger.contains(moreBtn)).toBe(false);
    expect(card.querySelector("button button")).toBeNull();

    // Clicking the footer tag ("聊天记录") triggers onOpen
    await act(async () => {
      footTag.click();
    });
    expect(onOpen).toHaveBeenCalledTimes(1);

    await activateWithKey(trigger, "Enter");
    await activateWithKey(trigger, " ");
    expect(onOpen).toHaveBeenCalledTimes(3);

    await activateWithKey(moreBtn, " ");
    expect(onMore).toHaveBeenCalledTimes(1);
    expect(onOpen).toHaveBeenCalledTimes(3);
  });

  it("renders native buttons for clickable RecordRow items and non-interactive divs for text and audio", async () => {
    const onPreview = vi.fn();
    const onPushLevel = vi.fn();
    const items: RecordItem[] = [
      {
        sender_id: "u1",
        sender_name: "Alice",
        has_avatar: false,
        avatar_version: 0,
        kind: "text",
        content: "纯文本消息",
        attachment: null,
        record: null,
        created_at: "2026-12-01T10:00:00Z",
      },
      {
        sender_id: "u2",
        sender_name: "Bob",
        has_avatar: false,
        avatar_version: 0,
        kind: "audio",
        content: "",
        attachment: sampleAtt({ id: "a-aud", file_name: "voice.ogg", mime: "audio/ogg", duration_ms: 3000 }),
        record: null,
        created_at: "2026-12-01T10:01:00Z",
      },
      {
        sender_id: "u1",
        sender_name: "Alice",
        has_avatar: false,
        avatar_version: 0,
        kind: "file",
        content: "",
        attachment: sampleAtt({ id: "a-doc", file_name: "spec.pdf" }),
        record: null,
        created_at: "2026-12-01T10:02:00Z",
      },
      {
        sender_id: "u2",
        sender_name: "Bob",
        has_avatar: false,
        avatar_version: 0,
        kind: "chat_record",
        content: "",
        attachment: null,
        record: { v: 1, title: "嵌套记录", source_kind: "dm", count: 1, items: [] },
        created_at: "2026-12-01T10:03:00Z",
      },
    ];

    const el = await mount(
      <ChatRecordView
        view={{
          outerId: "m1",
          levels: [{ title: "讨论记录", items }],
          loading: false,
          error: false,
        }}
        onClose={() => {}}
        onPopLevel={() => {}}
        onPushLevel={onPushLevel}
        onPreview={onPreview}
      />,
    );

    const rows = Array.from(el.querySelectorAll<HTMLElement>(`.${chatStyles["rv-item"]}`));
    expect(rows).toHaveLength(4);

    // Text row: non-interactive div
    expect(rows[0]!.tagName).toBe("DIV");
    expect(rows[0]!.querySelector(`button.${chatStyles["rv-item-trigger"]}`)).toBeNull();
    expect(rows[0]!.querySelector(`div.${chatStyles["rv-item-body"]}`)!.textContent).toContain("纯文本消息");

    // Audio row: non-interactive div wrapper (AudioBubble's own button is not nested in another button)
    expect(rows[1]!.tagName).toBe("DIV");
    expect(rows[1]!.querySelector(`button.${chatStyles["rv-item-trigger"]}`)).toBeNull();
    expect(rows[1]!.querySelector("button button")).toBeNull();

    // File row: full-row native button trigger (clicking sender name or avatar also opens preview)
    const fileBtn = rows[2] as HTMLButtonElement;
    expect(fileBtn.tagName).toBe("BUTTON");
    expect(fileBtn.type).toBe("button");
    expect(fileBtn.classList.contains(chatStyles["rv-item-trigger"])).toBe(true);
    expect(fileBtn.hasAttribute("data-own-action")).toBe(true);
    expect(accessibleName(fileBtn)).toContain("spec.pdf");
    await act(async () => {
      fileBtn.querySelector<HTMLElement>(`.${chatStyles["rv-sender"]}`)!.click();
    });
    expect(onPreview).toHaveBeenCalledTimes(1);
    await activateWithKey(fileBtn, "Enter");
    expect(onPreview).toHaveBeenCalledTimes(2);
    expect(onPreview).toHaveBeenCalledWith(expect.objectContaining({ id: "a-doc" }));

    // Nested record row: full-row native button trigger
    const nestedBtn = rows[3] as HTMLButtonElement;
    expect(nestedBtn.tagName).toBe("BUTTON");
    expect(nestedBtn.type).toBe("button");
    expect(nestedBtn.classList.contains(chatStyles["rv-item-trigger"])).toBe(true);
    expect(accessibleName(nestedBtn)).toContain("嵌套记录");
    await activateWithKey(nestedBtn, " ");
    expect(onPushLevel).toHaveBeenCalledWith(expect.objectContaining({ title: "嵌套记录" }));
  });
});

describe("AgentSettingsSection host-group-head accessibility", () => {
  it("exposes aria-expanded on disclosure button and keeps rename input and actions as siblings", async () => {
    const hostItem: AcpHost = {
      id: "h1",
      name: "dev-box",
      os: "linux",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 12,
      last_seen: "2026-12-01T10:00:00Z",
      my_role: "owner",
      is_team: false,
      supervisor: null,
    };
    vi.spyOn(acp, "bootstrap").mockResolvedValue({
      settings: { default_permission: "auto_read" },
      hosts: [hostItem],
      agents: [],
      workspaces: [],
      sessions: [],
    });
    vi.spyOn(supervisors, "list").mockResolvedValue([]);
    vi.spyOn(hostControlApi, "listAgents").mockResolvedValue([]);
    setState({ acpHosts: [hostItem] });

    const el = await mount(<AgentSettingsSection />);
    await vi.waitFor(() => {
      expect(el.querySelector(`.${meStyles["host-group-head"]}`)).not.toBeNull();
    });

    const head = el.querySelector<HTMLElement>(`.${meStyles["host-group-head"]}`)!;
    const disclosure = head.querySelector<HTMLButtonElement>(`.${meStyles["host-group-trigger"]}`)!;
    const actions = head.querySelector<HTMLElement>(`.${meStyles["host-group-actions"]}`)!;

    expect(disclosure.tagName).toBe("BUTTON");
    expect(disclosure.type).toBe("button");
    expect(disclosure.getAttribute("aria-expanded")).toBe("true");
    expect(accessibleName(disclosure)).toContain("@dev-box");
    expect(disclosure.contains(actions)).toBe(false);
    expect(head.querySelector("button button")).toBeNull();

    // Clicking a sibling action ("重命名") opens inline rename input without collapsing
    const renameBtn = Array.from(actions.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "重命名",
    )!;
    await activateWithKey(renameBtn, "Enter");
    expect(disclosure.getAttribute("aria-expanded")).toBe("true");

    const renameInput = head.querySelector<HTMLInputElement>("input")!;
    expect(renameInput).not.toBeNull();
    expect(disclosure.contains(renameInput)).toBe(false);
    expect(head.querySelector("button input")).toBeNull();
    expect(disclosure.getAttribute("aria-label")).toContain("@dev-box");

    // Pressing Space / Enter inside the rename input must not toggle aria-expanded
    await act(async () => {
      renameInput.dispatchEvent(new KeyboardEvent("keydown", { key: " ", bubbles: true }));
      renameInput.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    });
    expect(disclosure.getAttribute("aria-expanded")).toBe("true");

    // Activating disclosure button with Space collapses, and Enter expands
    await activateWithKey(disclosure, " ");
    expect(disclosure.getAttribute("aria-expanded")).toBe("false");
    expect(el.querySelector(`.${meStyles["host-group-body"]}`)).toBeNull();

    await activateWithKey(disclosure, "Enter");
    expect(disclosure.getAttribute("aria-expanded")).toBe("true");
    expect(el.querySelector(`.${meStyles["host-group-body"]}`)).not.toBeNull();
  });
});
