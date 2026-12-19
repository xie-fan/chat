// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { harnessApi } from "../../api";
import * as api from "../../api";
import { localMcpApi } from "../../localMcp";
import { applyHarnessEvent, getState, resetSessionState, setState } from "../../store";
import type { HarnessHookStatus, HarnessMachineView } from "../../types";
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
  config_path: "C:\\Chat 配置\\local-mcp.json",
  hostname: "office", port: 17420, local_secret: "install-secret", error: null, running: true,
  binding: { enabled: true, machine_id: "one", machine_name: "PC", auto_present_on_focus: true, auto_away_on_lock: true },
};

const hooks: HarnessHookStatus[] = [
  { id: "codex", name: "Codex", status: "not_installed", detected: true, events: ["Stop"], config_path: "codex/hooks.json", note: null },
  { id: "claude", name: "Claude Code", status: "outdated", detected: true, events: ["Stop", "PermissionRequest"], config_path: "claude/settings.json", note: null },
  { id: "antigravity", name: "Antigravity", status: "not_installed", detected: false, events: ["Stop"], config_path: "gemini/config/hooks.json", note: null },
  { id: "pi", name: "Pi", status: "installed", detected: true, events: ["agent_end", "tool_approval_requested"], config_path: "pi/chat-notify.ts", note: "执行 /reload" },
  { id: "deepseek", name: "DeepSeek Harness", status: "installed", detected: true, events: ["turn/end", "approval/request"], config_path: "dsh/cordis.patch.yml", note: "需重启" },
];

describe("HarnessSettings", () => {
  beforeEach(() => {
    resetSessionState();
    vi.spyOn(localMcpApi, "listHooks").mockResolvedValue(hooks);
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
    expect(localMcpApi.listHooks).not.toHaveBeenCalled();
    expect(host.textContent).not.toContain("自动通知 Hook");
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
    const command = JSON.parse(snippets[1].textContent!).hooks.PermissionRequest[0].hooks[0].command;
    expect(command).toContain("local-mcp.json");
    expect(command).toContain("/hook/notify");
    expect(command).not.toContain(local.local_secret);
    expect(command).not.toContain(String(local.port));
    const event = host.querySelector("select")!;
    await act(async () => {
      event.value = "Notification";
      event.dispatchEvent(new Event("change", { bubbles: true }));
    });
    expect(snippets[1].textContent).toContain("permission_prompt");
    expect(snippets[2].textContent!.split("\n")).toHaveLength(3);
    expect(snippets[2].textContent).toContain("避免重复发送 done");
    expect(snippets[2].textContent).toContain("file_path");
    const [, away, focus] = host.querySelectorAll<HTMLInputElement>('[role="switch"]');
    await act(async () => away.click());
    expect(options).toHaveBeenCalledWith({ auto_away_on_lock: false });
    await act(async () => focus.click());
    expect(options).toHaveBeenCalledWith({ auto_present_on_focus: false });
  });

  it("shows the five hooks while offline and configures detected harnesses together", async () => {
    vi.spyOn(api, "isDesktopShell").mockReturnValue(true);
    setState({ localMcp: { ...local, running: false } });
    const install = vi.spyOn(localMcpApi, "installHook").mockResolvedValue(
      hooks.map((hook) => hook.detected ? { ...hook, status: "installed" } : hook),
    );
    const host = await mount(<HarnessSettings />);
    expect(host.querySelector("pre")).toBeNull();
    expect(localMcpApi.listHooks).toHaveBeenCalledOnce();
    for (const hook of hooks) {
      expect(host.textContent).toContain(hook.name);
      expect(host.textContent).toContain(hook.events.join(" · "));
      expect(host.textContent).toContain(hook.config_path);
      if (hook.note) expect(host.textContent).toContain(hook.note);
    }
    for (const label of ["已配置", "需更新", "未配置", "未检测到"]) expect(host.textContent).toContain(label);
    expect(host.querySelector('[aria-label="配置 Antigravity"]')).toBeNull();
    const all = Array.from(host.querySelectorAll("button")).find((button) => button.textContent === "一键配置全部")!;
    expect(all.disabled).toBe(false);
    await act(async () => all.click());
    expect(install).toHaveBeenCalledExactlyOnceWith("all");
    expect(all.disabled).toBe(true);
    expect(host.textContent).not.toContain("需更新");
  });

  it("uses the returned statuses after individual install, update and uninstall", async () => {
    vi.spyOn(api, "isDesktopShell").mockReturnValue(true);
    setState({ localMcp: local });
    let items = hooks;
    const change = (id: string, status: HarnessHookStatus["status"]) => {
      items = items.map((item) => item.id === id ? { ...item, status } : item);
      return items;
    };
    const install = vi.spyOn(localMcpApi, "installHook").mockImplementation(async (id) => change(id, "installed"));
    const remove = vi.spyOn(localMcpApi, "uninstallHook").mockImplementation(async (id) => change(id, "not_installed"));
    const host = await mount(<HarnessSettings />);
    const button = (label: string) => host.querySelector<HTMLButtonElement>(`button[aria-label="${label}"]`);
    expect(button("卸载 Claude Code")).toBeTruthy();
    await act(async () => button("配置 Codex")!.click());
    expect(button("配置 Codex")).toBeNull();
    await act(async () => button("更新 Claude Code")!.click());
    expect(button("更新 Claude Code")).toBeNull();
    expect(install.mock.calls).toEqual([["codex"], ["claude"]]);
    await act(async () => button("卸载 Codex")!.click());
    expect(remove).toHaveBeenCalledExactlyOnceWith("codex");
    expect(button("配置 Codex")).toBeTruthy();
  });

  it("recovers from detection errors and keeps the current list on install failure", async () => {
    vi.spyOn(api, "isDesktopShell").mockReturnValue(true);
    setState({ localMcp: local });
    vi.mocked(localMcpApi.listHooks).mockRejectedValueOnce("读取失败");
    vi.spyOn(localMcpApi, "installHook").mockRejectedValueOnce("hooks.json 无效");
    const host = await mount(<HarnessSettings />);
    expect(host.querySelector("[role=alert]")?.textContent).toContain("读取失败");
    const refresh = Array.from(host.querySelectorAll("button")).find((button) => button.textContent === "重新检测")!;
    await act(async () => refresh.click());
    expect(host.querySelector("[role=alert]")).toBeNull();
    const configure = host.querySelector<HTMLButtonElement>('[aria-label="配置 Codex"]')!;
    await act(async () => configure.click());
    expect(host.querySelector("[role=alert]")?.textContent).toContain("hooks.json 无效");
    expect(configure.isConnected).toBe(true);
    expect(host.querySelector("fieldset")?.disabled).toBe(false);
  });

  it("shows pending detection, then lets users refresh the list after installing a harness", async () => {
    vi.spyOn(api, "isDesktopShell").mockReturnValue(true);
    setState({ localMcp: local });
    let resolve!: (items: HarnessHookStatus[]) => void;
    vi.mocked(localMcpApi.listHooks).mockReturnValueOnce(new Promise((done) => { resolve = done; }));
    const host = await mount(<HarnessSettings />);
    const refresh = Array.from(host.querySelectorAll("button")).find((button) => button.textContent === "重新检测")!;
    expect(host.textContent).toContain("正在检测本机工具…");
    expect(refresh.disabled).toBe(true);
    await act(async () => resolve([{ ...hooks[0], detected: false }]));
    expect(host.textContent).not.toContain("正在检测本机工具…");
    expect(host.querySelector('[aria-label="配置 Codex"]')).toBeNull();
    expect(refresh.disabled).toBe(false);
    await act(async () => refresh.click());
    expect(localMcpApi.listHooks).toHaveBeenCalledTimes(2);
    expect(host.querySelector('[aria-label="配置 Codex"]')).toBeTruthy();
  });

  it("excludes broken configs from install all and supports a targeted retry", async () => {
    vi.spyOn(api, "isDesktopShell").mockReturnValue(true);
    setState({ localMcp: local });
    const broken: HarnessHookStatus = { ...hooks[1], status: "error", note: "settings.json 无效" };
    const installed: HarnessHookStatus = { ...hooks[0], status: "installed" };
    vi.mocked(localMcpApi.listHooks).mockResolvedValueOnce([hooks[0], broken, hooks[2]]);
    const install = vi.spyOn(localMcpApi, "installHook")
      .mockResolvedValueOnce([installed, broken, hooks[2]])
      .mockResolvedValueOnce([installed, { ...hooks[1], status: "installed" }, hooks[2]]);
    const host = await mount(<HarnessSettings />);
    const all = Array.from(host.querySelectorAll("button")).find((button) => button.textContent === "一键配置全部")!;
    expect(all.disabled).toBe(false);
    await act(async () => all.click());
    expect(host.textContent).toContain("配置异常");
    expect(host.querySelector("[role=alert]")?.textContent).toContain("settings.json 无效");
    expect(host.querySelector('[aria-label="配置 Claude Code"]')).toBeNull();
    expect(all.disabled).toBe(true);
    await act(async () => host.querySelector<HTMLButtonElement>('[aria-label="重试 Claude Code"]')!.click());
    expect(install.mock.calls).toEqual([["all"], ["claude"]]);
    expect(host.textContent).not.toContain("配置异常");
    expect(host.querySelector('[aria-label="卸载 Claude Code"]')).toBeTruthy();
  });

  it("ignores a pending operation failure after the hook section unmounts", async () => {
    vi.spyOn(api, "isDesktopShell").mockReturnValue(true);
    setState({ localMcp: local });
    let reject!: (reason: unknown) => void;
    const install = vi.spyOn(localMcpApi, "installHook").mockReturnValueOnce(new Promise((_, fail) => { reject = fail; }));
    const host = await mount(<HarnessSettings />);
    await act(async () => host.querySelector<HTMLButtonElement>('[aria-label="配置 Codex"]')!.click());
    expect(install).toHaveBeenCalledOnce();
    await act(async () => { setState({ localMcp: null }); });
    const lateError = { toString: vi.fn(() => "迟到的错误") };
    await act(async () => reject(lateError));
    expect(lateError.toString).not.toHaveBeenCalled();
    expect(host.querySelector("fieldset")?.disabled).toBe(false);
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
