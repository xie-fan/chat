// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createFocusGate } from "../../localMcp";
import { harnessApi } from "../../api";
import { applyHarnessEvent, getState, harnessRailSummary, resetSessionState, setState } from "../../store";
import { sortHarnessMachines } from "../../stores/harnessSlice";
import { refreshHarnessMachines } from "../../ws";
import type { HarnessMessageView, HarnessMachineView } from "../../types";
import HarnessWorkspace from "./HarnessWorkspace";
import * as Modal from "../Modal";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const mounted: Array<{ root: Root; host: HTMLDivElement }> = [];
async function mount(node: React.ReactNode): Promise<HTMLDivElement> {
  await import("../acp/AcpMarkdown");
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

function machine(id: string, patch: Partial<HarnessMachineView> = {}): HarnessMachineView {
  return {
    id, name: id, send_policy: "auto", online: false, is_present: false,
    last_used_at: null, last_message_at: null, last_message_kind: null,
    last_message_preview: "", message_count: 0, unread_count: 0, created_at: "2026-12-17T11:00:00Z",
    ...patch,
  };
}

const office = machine("office", {
  last_message_at: "2026-12-17T10:00:00Z", message_count: 3, unread_count: 2, online: true,
  last_message_kind: "approval", last_message_preview: "需要授权", is_present: true,
});
const home = machine("home", { send_policy: "muted" });
const messages: HarnessMessageView[] = (["done", "question", "approval"] as const).map((kind, i) => ({
  id: String(i), machine_id: "office", seq: i + 1, kind, harness_name: "Codex", project_name: "Chat",
  task_title: "构建" + i, content: "输出" + i, created_at: office.last_message_at!,
  ...(i === 2 && { attachment: { id: "doc", mime: "text/plain", file_name: "build.txt", size: 52 } }),
}));

describe("HarnessWorkspace", () => {
  beforeEach(() => {
    resetSessionState();
    vi.spyOn(harnessApi, "listMachines").mockResolvedValue({
      machines: [home, office], auto_cleanup_days: 7, present_token_id: "office", present_updated_at: null,
    });
    vi.spyOn(harnessApi, "listMessages").mockResolvedValue(messages);
    vi.spyOn(harnessApi, "markRead").mockResolvedValue({ ...office, unread_count: 0 });
  });
  afterEach(async () => {
    for (const { root, host } of mounted.splice(0)) {
      await act(async () => root.unmount());
      host.remove();
    }
    vi.restoreAllMocks();
  });

  it("keeps empty machines searchable, renders ordered read-only cards and switches presence", async () => {
    vi.spyOn(document, "hasFocus").mockReturnValue(true);
    const presence = vi.spyOn(harnessApi, "setPresence").mockResolvedValue({
      present_token_id: "home", present_updated_at: "2026-12-17T12:00:00Z",
    });
    const host = await mount(<HarnessWorkspace />);
    expect(getState().harnessMachines.map((m) => m.id)).toEqual(["office", "home"]);
    expect(harnessApi.markRead).toHaveBeenCalledWith("office");
    expect(host.textContent).toContain("当前在场·已静音");
    expect(host.textContent).toContain("永久静音");
    expect(host.querySelector("textarea")).toBeNull();
    expect(host.querySelectorAll("article")).toHaveLength(3);
    const cards = Array.from(host.querySelectorAll("article"));
    expect(cards.map((el) => el.dataset.kind)).toEqual(["done", "question", "approval"]);
    for (const label of ["已完成", "有疑问", "需审批", "Codex", "Chat", "构建2", "build.txt"]) {
      expect(host.textContent).toContain(label);
    }
    expect(host.textContent).not.toContain("任务标题");
    const homeBtn = host.querySelectorAll<HTMLButtonElement>("[data-presence-switcher] button")[1];
    await act(async () => homeBtn.click());
    expect(presence).toHaveBeenCalledWith("home");
    expect(homeBtn.getAttribute("aria-pressed")).toBe("true");
    await act(async () => setNativeValue(host.querySelector("input")!, "home"));
    expect(host.querySelectorAll("aside button")).toHaveLength(1);
    await act(async () => host.querySelector<HTMLButtonElement>("aside button")!.click());
    expect(host.textContent).toContain("这台机器还没有通知");
  });

  it("updates policy and clears the stream without removing the machine", async () => {
    const update = vi.spyOn(harnessApi, "patchMachine").mockResolvedValue({ ...office, send_policy: "always" });
    const clear = vi.spyOn(harnessApi, "clearMessages").mockResolvedValue(machine("office"));
    vi.spyOn(Modal, "confirmDialog").mockResolvedValue(true);
    const host = await mount(<HarnessWorkspace />);
    const click = (label: string) => Array.from(host.querySelectorAll("button")).find((b) => b.textContent === label)!.click();
    await act(async () => click("永远接收"));
    expect(update).toHaveBeenCalledWith("office", { send_policy: "always" });
    await act(async () => click("清空记录"));
    expect(clear).toHaveBeenCalledWith("office");
    expect(getState().harnessMachines).toHaveLength(2);
    expect(host.querySelector("article")).toBeNull();
  });

  it("preserves WS changes while read, policy and clear responses are in flight", async () => {
    vi.spyOn(document, "hasFocus").mockReturnValue(true);
    let finishRead!: (m: HarnessMachineView) => void;
    vi.mocked(harnessApi.markRead).mockImplementationOnce(() => new Promise((resolve) => { finishRead = resolve; }));
    const host = await mount(<HarnessWorkspace />);
    const current = () => getState().harnessMachines.find((m) => m.id === office.id)!;
    await act(async () => {
      setState((s) => applyHarnessEvent(s, "presence_updated", {
        present_token_id: "home", present_updated_at: "2026-12-17T11:00:00Z",
      }));
      finishRead({ ...office, unread_count: 0 });
    });
    expect(current()).toMatchObject({ unread_count: 0, is_present: false });
    const click = (label: string) => Array.from(host.querySelectorAll("button")).find((b) => b.textContent === label)!.click();
    vi.spyOn(harnessApi, "patchMachine").mockImplementation(async () => {
      setState((s) => applyHarnessEvent(s, "machine_upserted", { machine: { ...current(), online: false } }));
      return { ...office, send_policy: "always" };
    });
    await act(async () => click("永远接收"));
    expect(current()).toMatchObject({ online: false, send_policy: "always", is_present: false });
    vi.spyOn(Modal, "confirmDialog").mockResolvedValue(true);
    vi.spyOn(harnessApi, "clearMessages").mockImplementation(async () => {
      setState((s) => applyHarnessEvent(s, "machine_upserted", { machine: { ...current(), name: "renamed" } }));
      return machine(office.id);
    });
    await act(async () => click("清空记录"));
    expect(current()).toMatchObject({ name: "renamed", message_count: 0, send_policy: "always" });
    expect(getState().harnessMessages.office).toBeUndefined();
  });

  it("does not roll back a newer unread notification with an old read response", async () => {
    const focus = vi.spyOn(document, "hasFocus").mockReturnValue(true);
    let finish!: (m: HarnessMachineView) => void;
    vi.mocked(harnessApi.markRead).mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
    await mount(<HarnessWorkspace />);
    focus.mockReturnValue(false);
    const newer = { ...office, message_count: 4, unread_count: 1,
      last_message_at: "2026-12-17T10:00:00.501Z", last_message_preview: "latest" };
    await act(async () => {
      setState((s) => applyHarnessEvent(s, "message_created", {
        machine: newer, message: { ...messages[0], id: "four", seq: 4 },
      }));
      finish({ ...office, unread_count: 0 });
    });
    expect(getState().harnessMachines[0]).toEqual(newer);
  });

  it("sorts whole and fractional seconds chronologically and preserves newer presence", async () => {
    const whole = "2026-12-18T10:00:00Z";
    const half = "2026-12-18T10:00:00.500000Z";
    const later = "2026-12-18T10:00:00.500001Z";
    const list = sortHarnessMachines([
      machine("missing"), machine("whole", { last_message_at: whole }),
      machine("half", { last_message_at: half }), machine("later", { last_message_at: later }),
      machine("invalid", { created_at: "bad" }),
    ]);
    expect(list.map((m) => m.id)).toEqual(["later", "half", "whole", "missing", "invalid"]);
    setState({ harnessMachines: [home, office] });
    let calls = 0;
    vi.mocked(harnessApi.listMachines).mockImplementation(async () => {
      calls++;
      if (calls > 2) throw new Error("refresh loop");
      setState((s) => applyHarnessEvent(s, "presence_updated", { present_token_id: "home", present_updated_at: half }));
      setState((s) => applyHarnessEvent(s, "machine_upserted", { machine: { ...office, name: "new" } }));
      return { machines: [office, home], auto_cleanup_days: 3, present_token_id: "office", present_updated_at: whole };
    });
    await refreshHarnessMachines();
    expect(calls).toBe(2);
    expect(getState().harnessMachines[0]).toMatchObject({ name: "new", is_present: false });
    expect(getState().harnessMachines[1].is_present).toBe(true);
    setState((s) => applyHarnessEvent(s, "presence_updated", { present_token_id: "office", present_updated_at: whole }));
    expect(getState().harnessPresence.present_token_id).toBe("home");
  });

  it("deduplicates WS delivery and clears selected machine on deletion", () => {
    setState({ harnessMachines: [office], activeHarnessMachineId: office.id });
    const emit = (event: string, data: Record<string, unknown>) => setState((s) => applyHarnessEvent(s, event, data));
    for (const message of [messages[2], messages[1], messages[2]]) emit("message_created", { machine: office, message });
    expect(getState().harnessMessages.office.map((m) => m.seq)).toEqual([2, 3]);
    expect(harnessRailSummary(getState().harnessMachines)).toBe(2);
    emit("machine_cleared", { machine_id: office.id });
    expect(getState().harnessMessages.office).toBeUndefined();
    emit("machine_deleted", { machine_id: office.id });
    expect(getState().activeHarnessMachineId).toBeNull();
    expect(getState().harnessMachines).toHaveLength(0);
  });

  it("arms one interaction per focus and respects a manual selection until blur and refocus", () => {
    const gate = createFocusGate();
    expect(gate.take()).toBe(false);
    gate.focus();
    expect(gate.take()).toBe(true);
    expect(gate.take()).toBe(false);
    gate.manual();
    gate.focus();
    expect(gate.take()).toBe(false);
    expect(gate.take(true)).toBe(false);
    gate.blur();
    expect(gate.take()).toBe(false);
    gate.focus();
    expect(gate.take()).toBe(true);
    gate.blur();
    expect(gate.take(true)).toBe(true);
  });

  it("normalizes raw harness names, omits generic titles and toggles long replies", async () => {
    const longText = "第一行说明\n第二行说明\n第三行说明\n第四行说明\n第五行说明";
    vi.mocked(harnessApi.listMessages).mockResolvedValueOnce([
      {
        id: "m1", machine_id: "office", seq: 1, kind: "done", harness_name: "codex-mcp-client",
        project_name: "chat", task_title: "执行完成", content: longText, created_at: office.last_message_at!,
      },
    ]);
    const host = await mount(<HarnessWorkspace />);
    const card = host.querySelector("article")!;
    expect(card.textContent).toContain("Codex · chat");
    expect(card.textContent).not.toContain("codex-mcp-client");
    expect(card.querySelector("h4")).toBeNull();
    const toggle = Array.from(card.querySelectorAll("button")).find((b) => b.textContent === "展开全文")!;
    await act(async () => toggle.click());
    expect(toggle.textContent).toBe("收起");
  });

  it("keeps current tab intact when embedded inside Settings legacy history", async () => {
    setState({ tab: "me" });
    const host = await mount(<HarnessWorkspace embedded />);
    expect(getState().tab).toBe("me");
    expect(getState().activeHarnessMachineId).toBe("office");
    const buttons = host.querySelectorAll<HTMLButtonElement>("aside button");
    expect(buttons).toHaveLength(2);
    await act(async () => buttons[1].click());
    expect(getState().tab).toBe("me");
    expect(getState().activeHarnessMachineId).toBe("home");
  });
});
