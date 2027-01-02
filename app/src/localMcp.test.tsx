// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import * as api from "./api";
import { clearMcpAccount, localMcpApi, useDesktopHarness } from "./localMcp";
import { getState, resetSessionState, setState } from "./store";
import type { HarnessMachineView, LocalMcpState } from "./types";
import * as ws from "./ws";

const invoke = vi.fn();
vi.mock("@tauri-apps/api/event", () => ({ listen: async () => () => {} }));

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const server = "https://chat.example";
const machine: HarnessMachineView = {
  id: "new", name: "PC", online: false, is_present: false, send_policy: "auto",
  last_message_at: null, last_message_kind: null, last_message_preview: "", message_count: 0,
  unread_count: 0, created_at: "2026-12-18T12:00:00Z", last_used_at: null,
};
const local: LocalMcpState = {
  account: { server_url: server, user_id: "B" },
  config_path: "/config/local-mcp.json",
  hostname: "PC", port: 17420, local_secret: "test", error: null, running: true,
  binding: { enabled: true, machine_id: machine.id, machine_name: "PC", auto_present_on_focus: true, auto_away_on_lock: true },
};

function Controller({ boot, meId = "B" }: { boot: number; meId?: string | null }) {
  useDesktopHarness(meId, boot);
  return <button data-presence-switcher>外出</button>;
}

describe("desktop Harness lifecycle", () => {
  let root: Root;
  let host: HTMLDivElement;
  async function mount(boot = 1, meId: string | null = "B") {
    await act(async () => root.render(<Controller boot={boot} meId={meId} />));
    await act(async () => { await vi.dynamicImportSettled(); });
  }

  beforeEach(() => {
    resetSessionState();
    host = document.createElement("div");
    document.body.append(host);
    root = createRoot(host);
    vi.stubGlobal("__TAURI_INTERNALS__", { invoke });
    vi.spyOn(api, "getServer").mockReturnValue(server);
    vi.spyOn(document, "hasFocus").mockReturnValue(true);
    invoke.mockReset().mockImplementation(async (cmd) => cmd === "local_mcp_set_account" ? local : undefined);
    setState({
      me: { id: "B", username: "B", display_name: "B", role: "user", last_seen_at: null },
      harnessLoaded: true, harnessMachines: [machine],
    });
  });

  afterEach(async () => {
    await act(async () => root.unmount());
    await vi.dynamicImportSettled();
    host.remove();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("passes hook selections to the desktop and returns the refreshed list", async () => {
    const hooks = [{ id: "pi", status: "installed" }];
    invoke.mockResolvedValue(hooks);
    expect(await localMcpApi.listHooks()).toEqual(hooks);
    expect(await localMcpApi.installHook("all")).toEqual(hooks);
    expect(await localMcpApi.installHook("pi")).toEqual(hooks);
    expect(await localMcpApi.uninstallHook("deepseek")).toEqual(hooks);
    expect(invoke.mock.calls.map(([cmd, args]) => [cmd, args])).toEqual([
      ["local_mcp_list_hooks", {}],
      ["local_mcp_install_hook", { harness: "all" }],
      ["local_mcp_install_hook", { harness: "pi" }],
      ["local_mcp_uninstall_hook", { harness: "deepseek" }],
    ]);
    invoke.mockRejectedValueOnce("配置文件损坏");
    await expect(localMcpApi.uninstallHook("all")).rejects.toBe("配置文件损坏");
  });

  it("surfaces the original configuration error at login and clears stale state", async () => {
    setState({ localMcp: local });
    invoke.mockImplementation(async (cmd) => {
      if (cmd === "local_mcp_set_account") throw new Error("local-mcp.json 读取失败");
    });
    await mount();
    expect(getState().localMcp).toBeNull();
    expect(getState().localMcpError).toContain("local-mcp.json 读取失败");
  });

  it.each([
    { server_url: server, user_id: "A" },
    { server_url: "https://other.example", user_id: "B" },
    { server_url: server, user_id: "B" },
  ])("never removes or syncs a previous binding while checking $server_url/$user_id", async (account) => {
    const remove = vi.spyOn(localMcpApi, "remove").mockResolvedValue();
    const change = vi.spyOn(localMcpApi, "options").mockResolvedValue();
    const stale = { ...local, account, binding: { ...local.binding!, machine_id: "old" } };
    setState({ localMcp: stale });
    let finish!: (result: LocalMcpState) => void;
    const pending = new Promise<LocalMcpState>((resolve) => { finish = resolve; });
    invoke.mockImplementation(async (cmd) => cmd === "local_mcp_set_account" ? pending : undefined);
    await mount();
    expect(invoke).toHaveBeenCalledWith("local_mcp_set_account", { account: local.account }, undefined);
    expect(getState().localMcp).toBeNull();
    await act(async () => finish(local));
    expect(getState().localMcp).toEqual(local);
    expect(remove).not.toHaveBeenCalled();
    expect(change).not.toHaveBeenCalled();
  });

  it("ignores a late response from the previous login and removes only the exact deleted binding", async () => {
    let previous!: (result: LocalMcpState) => void;
    const pending = new Promise<LocalMcpState>((resolve) => { previous = resolve; });
    const remove = vi.spyOn(localMcpApi, "remove").mockResolvedValue();
    let first = true;
    invoke.mockImplementation(async (cmd) => {
      if (cmd !== "local_mcp_set_account") return;
      if (!first) return local;
      first = false;
      return pending;
    });
    await mount();
    await mount(2);
    await act(async () => previous({ ...local, binding: { ...local.binding!, machine_id: "obsolete" } }));
    expect(getState().localMcp).toEqual(local);
    expect(remove).not.toHaveBeenCalled();
    await act(async () => { setState({ harnessMachines: [] }); });
    expect(remove).toHaveBeenCalledExactlyOnceWith(machine.id);
  });

  it("arms an already focused window on startup and honors the manual switch until refocus", async () => {
    const present = vi.spyOn(api.harnessApi, "setPresence").mockResolvedValue({
      present_token_id: machine.id, present_updated_at: "2026-12-18T10:00:01Z",
    });
    await mount();
    const interact = (target: Element, trusted = true) => {
      const event = new Event("pointerdown", { bubbles: true });
      Object.defineProperty(event, "isTrusted", { value: trusted });
      target.dispatchEvent(event);
    };
    interact(host, false);
    expect(present).not.toHaveBeenCalled();
    await act(async () => interact(host));
    expect(present).toHaveBeenCalledExactlyOnceWith(machine.id);
    await act(async () => {
      setState({ harnessPresence: { present_token_id: null, present_updated_at: null } });
      window.dispatchEvent(new Event("blur"));
      window.dispatchEvent(new Event("focus"));
      interact(host.querySelector("button")!);
      interact(host);
    });
    expect(present).toHaveBeenCalledTimes(1);
    await act(async () => {
      window.dispatchEvent(new Event("blur"));
      window.dispatchEvent(new Event("focus"));
      interact(host);
    });
    expect(present).toHaveBeenCalledTimes(2);
  });

  it("drops slow Account A local_mcp_set_account after clearMcpAccount or Account B switch and skips IPC when logged out", async () => {
    const syncSpy = vi.spyOn(ws, "syncHarnessBinding");

    // 1. Slow set_account(A) resolving after clearMcpAccount() / logout
    let finishA!: (result: LocalMcpState) => void;
    const pendingA = new Promise<LocalMcpState>((resolve) => { finishA = resolve; });
    setState({ me: { id: "A", username: "A", display_name: "A", role: "user", last_seen_at: null } });
    invoke.mockImplementation(async (cmd) => cmd === "local_mcp_set_account" ? pendingA : undefined);
    await mount(1, "A");

    await act(async () => {
      setState({ me: null });
      clearMcpAccount();
    });
    syncSpy.mockClear();

    await act(async () => finishA({ ...local, account: { server_url: server, user_id: "A" } }));
    expect(getState().localMcp).toBeNull();
    expect(syncSpy).not.toHaveBeenCalled();

    // Logged-out refresh does not invoke IPC
    invoke.mockClear();
    await localMcpApi.refresh();
    expect(invoke).not.toHaveBeenCalled();

    // 2. Slow set_account(A) resolving after switching to Account B (before B resolves)
    let finishA2!: (result: LocalMcpState) => void;
    let finishB!: (result: LocalMcpState) => void;
    const pendingA2 = new Promise<LocalMcpState>((resolve) => { finishA2 = resolve; });
    const pendingB = new Promise<LocalMcpState>((resolve) => { finishB = resolve; });
    invoke.mockImplementation(async (cmd, args) => {
      if (cmd !== "local_mcp_set_account") return undefined;
      const uid = (args as { account?: { user_id?: string } })?.account?.user_id;
      return uid === "A" ? pendingA2 : pendingB;
    });

    setState({ me: { id: "A", username: "A", display_name: "A", role: "user", last_seen_at: null } });
    await mount(2, "A");
    setState({ me: { id: "B", username: "B", display_name: "B", role: "user", last_seen_at: null } });
    await mount(2, "B");
    syncSpy.mockClear();

    await act(async () => finishA2({ ...local, account: { server_url: server, user_id: "A" } }));
    expect(getState().localMcp).toBeNull();
    expect(syncSpy).not.toHaveBeenCalled();

    await act(async () => finishB(local));
    expect(getState().localMcp).toEqual(local);
    expect(syncSpy).toHaveBeenCalledTimes(1);
  });

  it("aborts localMcpApi.register before save_binding and skips stale cleanup when clearMcpAccount occurs mid-flight", async () => {
    setState({ harnessMachines: [] });
    let finishCreate!: (v: { machine: HarnessMachineView; token: string }) => void;
    const createSpy = vi.spyOn(api.harnessApi, "createMachine").mockImplementation(
      () => new Promise((resolve) => { finishCreate = resolve; }),
    );
    const deleteSpy = vi.spyOn(api.harnessApi, "deleteMachine").mockResolvedValue(undefined);

    const reg = localMcpApi.register("PC");
    expect(createSpy).toHaveBeenCalledTimes(1);

    setState({ me: null });
    clearMcpAccount();
    finishCreate({ machine, token: "secret-tok" });
    await reg;

    expect(invoke).not.toHaveBeenCalledWith("local_mcp_save_binding", expect.anything());
    expect(getState().harnessMachines).toEqual([]);
    expect(getState().localMcp).toBeNull();
    expect(deleteSpy).not.toHaveBeenCalled();

    // Also if clearMcpAccount happens during save_binding and save_binding rejects, deleteMachine is skipped
    setState({ me: { id: "B", username: "B", display_name: "B", role: "user", last_seen_at: null } });
    createSpy.mockResolvedValueOnce({ machine, token: "secret-tok-2" });
    let rejectSave!: (err: Error) => void;
    let markSaveInvoked!: () => void;
    const saveInvoked = new Promise<void>((resolve) => { markSaveInvoked = resolve; });
    invoke.mockImplementation(async (cmd) => {
      if (cmd === "local_mcp_save_binding") {
        markSaveInvoked();
        return new Promise((_, reject) => { rejectSave = reject; });
      }
      return undefined;
    });
    const reg2 = localMcpApi.register("PC");
    await saveInvoked;
    setState({ me: null });
    clearMcpAccount();
    rejectSave(new Error("save failed"));
    await expect(reg2).rejects.toThrow("save failed");
    expect(deleteSpy).not.toHaveBeenCalled();
  });
});
