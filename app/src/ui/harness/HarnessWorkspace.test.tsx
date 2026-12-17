// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { harnessApi } from "../../api";
import { resetSessionState, setState } from "../../store";
import type { HarnessMessageView, HarnessSessionView } from "../../types";
import HarnessWorkspace from "./HarnessWorkspace";
import * as Modal from "../Modal";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const mounted: Array<{ root: Root; host: HTMLDivElement }> = [];
async function mount(node: React.ReactNode): Promise<HTMLDivElement> {
  const host = document.createElement("div");
  document.body.appendChild(host);
  const root = createRoot(host);
  mounted.push({ root, host });
  await act(async () => {
    root.render(node);
  });
  return host;
}

function setNativeValue(el: HTMLInputElement | HTMLTextAreaElement, value: string) {
  const proto =
    el instanceof HTMLTextAreaElement
      ? HTMLTextAreaElement.prototype
      : HTMLInputElement.prototype;
  const setter = Object.getOwnPropertyDescriptor(proto, "value")?.set;
  setter?.call(el, value);
  el.dispatchEvent(new Event("input", { bubbles: true }));
}

function makeSession(overrides: Partial<HarnessSessionView>): HarnessSessionView {
  return {
    id: "sess-1",
    machine_name: "gpu-box",
    harness_name: "Codex",
    project_name: "chat",
    session_name: "重构支付状态机",
    session_key: null,
    status: "waiting",
    last_seq: 1,
    user_read_seq: 0,
    unread_count: 1,
    last_message_preview: "请确认是否走方案 A",
    last_message_at: "2026-12-16T10:30:00Z",
    completed_at: null,
    created_at: "2026-12-16T10:00:00Z",
    updated_at: "2026-12-16T10:30:00Z",
    ...overrides,
  };
}

describe("HarnessWorkspace", () => {
  beforeEach(() => {
    setState(resetSessionState());
    vi.restoreAllMocks();
  });

  afterEach(async () => {
    while (mounted.length) {
      const m = mounted.pop()!;
      await act(async () => m.root.unmount());
      m.host.remove();
    }
    vi.restoreAllMocks();
  });

  it("renders flat reverse-chronological sessions with machine, harness, project, and session name and sends replies", async () => {
    const older = makeSession({
      id: "sess-old",
      machine_name: "mac-mini",
      harness_name: "Claude Code",
      project_name: "billing",
      session_name: "修复发票导出",
      status: "done",
      unread_count: 0,
      last_message_at: "2026-12-16T08:00:00Z",
      last_message_preview: "已完成修复",
    });
    const newer = makeSession({
      id: "sess-new",
      machine_name: "gpu-box",
      harness_name: "Codex",
      project_name: "chat",
      session_name: "重构支付状态机",
      status: "waiting",
      unread_count: 2,
      last_message_at: "2026-12-16T10:30:00Z",
    });

    vi.spyOn(harnessApi, "listSessions").mockResolvedValue([older, newer]);
    vi.spyOn(harnessApi, "markRead").mockResolvedValue({ ...newer, unread_count: 0 });
    const msg1: HarnessMessageView = {
      id: "m1",
      session_id: "sess-new",
      seq: 1,
      sender: "harness",
      content: "选方案 A 还是方案 B？",
      created_at: "2026-12-16T10:30:00Z",
    };
    vi.spyOn(harnessApi, "listMessages").mockResolvedValue([msg1]);

    const replyMsg: HarnessMessageView = {
      id: "m2",
      session_id: "sess-new",
      seq: 2,
      sender: "user",
      content: "选方案 A",
      created_at: "2026-12-16T10:31:00Z",
    };
    const sendSpy = vi.spyOn(harnessApi, "sendMessage").mockResolvedValue({
      session: { ...newer, status: "running", last_seq: 2, unread_count: 0 },
      message: replyMsg,
    });

    const el = await mount(<HarnessWorkspace />);

    await vi.waitFor(() => {
      const items = el.querySelectorAll("[data-testid^='harness-session-item-']");
      expect(items.length).toBe(2);
      expect(items[0].getAttribute("data-testid")).toBe("harness-session-item-sess-new");
      expect(items[1].getAttribute("data-testid")).toBe("harness-session-item-sess-old");
    });

    await vi.waitFor(() => {
      const head = el.querySelector('[data-testid="harness-chat-head"]');
      expect(head).not.toBeNull();
      expect(head!.textContent).toContain("重构支付状态机");
      expect(head!.textContent).toContain("gpu-box");
      expect(head!.textContent).toContain("Codex");
      expect(head!.textContent).toContain("chat");
    });
    expect(el.querySelector('[data-testid="harness-waiting-cue"]')).not.toBeNull();

    const input = el.querySelector<HTMLTextAreaElement>('[data-testid="harness-reply-input"]')!;
    await act(async () => {
      setNativeValue(input, "选方案 A");
    });
    await act(async () => {
      el.querySelector<HTMLButtonElement>('[data-testid="harness-send-btn"]')!.click();
    });

    await vi.waitFor(() => {
      expect(sendSpy).toHaveBeenCalledWith("sess-new", {
        content: "选方案 A",
        attachment_id: null,
      });
      expect(el.textContent).toContain("选方案 A");
    });
  });

  it("supports one-click cleanup of done sessions", async () => {
    const doneSess = makeSession({
      id: "sess-done",
      status: "done",
      unread_count: 0,
      session_name: "旧任务",
    });
    setState({ harnessSessions: [doneSess], harnessLoaded: true });
    vi.spyOn(harnessApi, "listSessions").mockResolvedValue([doneSess]);
    vi.spyOn(harnessApi, "listMessages").mockResolvedValue([]);
    vi.spyOn(Modal, "confirmDialog").mockResolvedValue(true);
    const cleanupSpy = vi.spyOn(harnessApi, "cleanupSessions").mockResolvedValue({
      deleted_count: 1,
      deleted_ids: ["sess-done"],
    });

    const el = await mount(<HarnessWorkspace />);

    await vi.waitFor(() => {
      const btn = el.querySelector<HTMLButtonElement>('[data-testid="harness-cleanup-done-btn"]')!;
      expect(btn.disabled).toBe(false);
    });
    await act(async () => {
      el.querySelector<HTMLButtonElement>('[data-testid="harness-cleanup-done-btn"]')!.click();
    });

    await vi.waitFor(() => {
      expect(cleanupSpy).toHaveBeenCalledWith({ scope: "done" });
    });
  });
});
