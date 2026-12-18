// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { harnessApi } from "../../api";
import * as api from "../../api";
import { localMcpApi } from "../../localMcp";
import { applyHarnessEvent, getState, resetSessionState, setState } from "../../store";
import type { HarnessMachineView } from "../../types";
import * as Modal from "../Modal";
import HarnessSettings from "./HarnessSettings";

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

function setNativeValue(el: HTMLInputElement, value: string) {
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
  setter?.call(el, value);
  el.dispatchEvent(new Event("input", { bubbles: true }));
}

const machine: HarnessMachineView = {
  id: "one", name: "PC", online: false, is_present: false, send_policy: "auto",
  last_message_at: null, last_message_kind: null, last_message_preview: "", message_count: 0,
  unread_count: 0, created_at: "2026-12-18T12:00:00Z", last_used_at: null,
};
const local = {
  account: { server_url: "https://chat.example", user_id: "owner" },
  hostname: "office", port: 17420, local_secret: "install-secret", error: null, running: true,
  binding: { enabled: true, machine_id: "one", machine_name: "PC", auto_present_on_focus: true, auto_away_on_lock: true },
};

describe("HarnessSettings", () => {
  beforeEach(() => {
    resetSessionState();
    vi.spyOn(harnessApi, "listMachines").mockResolvedValue({
      machines: [machine], auto_cleanup_days: 7, present_token_id: null, present_updated_at: null,
    });
  });

  afterEach(async () => {
    while (mounted.length) {
      const m = mounted.pop()!;
      await act(async () => m.root.unmount());
      m.host.remove();
    }
    vi.restoreAllMocks();
  });

  it("manages machines and retention on web without exposing credentials", async () => {
    vi.spyOn(api, "isDesktopShell").mockReturnValue(false);
    const patch = vi.spyOn(harnessApi, "patchMachine").mockResolvedValue({ ...machine, name: "Home" });
    const remove = vi.spyOn(harnessApi, "deleteMachine").mockResolvedValue(undefined);
    const save = vi.spyOn(harnessApi, "updateSettings").mockResolvedValue({
      auto_cleanup_days: 0, present_token_id: null, present_updated_at: null,
    });
    vi.spyOn(Modal, "confirmDialog").mockResolvedValue(true);
    const host = await mount(<HarnessSettings />);
    expect(host.textContent).toContain("Chat 桌面端");
    expect(host.textContent).not.toContain("Bearer");
    expect(host.querySelector("[role=switch]")).toBeNull();
    const input = host.querySelector<HTMLInputElement>("input")!;
    await act(async () => setNativeValue(input, "Home"));
    await act(async () => host.querySelector<HTMLButtonElement>("button")!.click());
    expect(patch).toHaveBeenCalledWith("one", { name: "Home" });
    const change = (el: HTMLSelectElement, value: string) => {
      el.value = value;
      el.dispatchEvent(new Event("change", { bubbles: true }));
    };
    const [policy, days] = host.querySelectorAll("select");
    await act(async () => change(policy, "muted"));
    expect(patch).toHaveBeenCalledWith("one", { send_policy: "muted" });
    await act(async () => change(days, "0"));
    expect(save).toHaveBeenCalledWith(0);
    await act(async () => host.querySelector<HTMLButtonElement>('button[aria-label^="删除"]')!.click());
    expect(remove).toHaveBeenCalledWith("one");
  });

  it("merges a rename into newer notifications and never restores a deleted machine", async () => {
    vi.spyOn(api, "isDesktopShell").mockReturnValue(false);
    vi.spyOn(harnessApi, "patchMachine").mockImplementationOnce(async () => {
      setState((s) => applyHarnessEvent(s, "machine_upserted", { machine: {
        ...machine, unread_count: 1, message_count: 1, online: true, last_message_preview: "new",
      } }));
      return { ...machine, name: "Home" };
    }).mockImplementationOnce(async () => {
      setState((s) => applyHarnessEvent(s, "machine_deleted", { machine_id: machine.id }));
      return { ...machine, name: "Office" };
    });
    const host = await mount(<HarnessSettings />);
    const rename = async (name: string) => {
      await act(async () => setNativeValue(host.querySelector("input")!, name));
      await act(async () => host.querySelector<HTMLButtonElement>("button")!.click());
    };
    await rename("Home");
    expect(getState().harnessMachines[0]).toMatchObject({
      name: "Home", unread_count: 1, message_count: 1, online: true, last_message_preview: "new",
    });
    await rename("Office");
    expect(getState().harnessMachines).toEqual([]);
  });

  it("configures only the loopback endpoint, both hook variants, and optional presence", async () => {
    vi.spyOn(api, "isDesktopShell").mockReturnValue(true);
    const options = vi.spyOn(localMcpApi, "options").mockResolvedValue();
    setState({ localMcp: local });
    const host = await mount(<HarnessSettings />);
    const snippets = host.querySelectorAll("pre");
    expect(snippets).toHaveLength(3);
    const config = JSON.parse(snippets[0].textContent!);
    expect(config.mcpServers.chat.url).toBe("http://127.0.0.1:17420/mcp");
    expect(config.mcpServers.chat.headers.Authorization).toBe("Bearer install-secret");
    expect(snippets[1].textContent).toContain("PermissionRequest");
    expect(snippets[1].textContent).toContain("17420/hook/notify");
    const event = host.querySelector("select")!;
    await act(async () => {
      event.value = "Notification";
      event.dispatchEvent(new Event("change", { bubbles: true }));
    });
    expect(snippets[1].textContent).toContain("permission_prompt");
    expect(snippets[2].textContent!.split("\n")).toHaveLength(3);
    const [, away, focus] = host.querySelectorAll<HTMLInputElement>('[role="switch"]');
    await act(async () => away.click());
    expect(options).toHaveBeenCalledWith({ auto_away_on_lock: false });
    await act(async () => focus.click());
    expect(options).toHaveBeenCalledWith({ auto_present_on_focus: false });
  });

  it("uses the hostname for registration and shows port conflicts", async () => {
    vi.spyOn(api, "isDesktopShell").mockReturnValue(true);
    const register = vi.spyOn(localMcpApi, "register").mockResolvedValue();
    setState({ localMcp: { ...local, binding: null, running: false, error: "17420 已被占用" } });
    const host = await mount(<HarnessSettings />);
    expect(host.querySelector("[role=alert]")?.textContent).toContain("17420 已被占用");
    expect(host.textContent).not.toContain("install-secret");
    await act(async () => host.querySelector<HTMLInputElement>('[role="switch"]')!.click());
    expect(register).toHaveBeenCalledWith("office");
  });
});
