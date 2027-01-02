import { useEffect, useLayoutEffect } from "react";
import { getServer, harnessApi, isDesktopShell, session } from "./api";
import { applyHarnessEvent, getState, pushToast, setState, useAppSelector } from "./store";
import { accountBinding } from "./stores/harnessSlice";
import type { AntigravitySidecarStatus, HarnessHookStatus, LocalBinding, LocalMcpState } from "./types";
import { takeTrayActivation } from "./nativeCore";
import { syncHarnessBinding } from "./ws";

async function invoke<T>(command: string, args?: Record<string, unknown>) {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) throw new Error("请使用 Chat 桌面端");
  const core = await import("@tauri-apps/api/core");
  return core.invoke<T>(`local_mcp_${command}`, args);
}

function account() {
  return { server_url: getServer(), user_id: getState().me?.id };
}

function currentBinding() {
  const state = getState();
  return accountBinding(state.localMcp, getServer(), state.me?.id);
}

let accountGeneration = 0;

async function change(command: string, args: Record<string, unknown> = {}) {
  const gen = session();
  const generation = accountGeneration;
  const acc = account();
  if (!acc.user_id || gen !== session() || generation !== accountGeneration) return;
  const localMcp = await invoke<LocalMcpState>(command, { account: acc, ...args });
  if (gen !== session() || generation !== accountGeneration) return;
  if (
    localMcp?.account?.user_id !== acc.user_id ||
    localMcp?.account?.server_url !== acc.server_url ||
    localMcp?.account?.user_id !== getState().me?.id ||
    localMcp?.account?.server_url !== getServer()
  ) {
    return;
  }
  setState({ localMcp, localMcpError: "" });
  syncHarnessBinding();
}

export const localMcpApi = {
  refresh: () => change("get_state"),
  listHooks: () => invoke<HarnessHookStatus[]>("list_hooks"),
  installHook: (harness: HarnessHookStatus["id"] | "all") => invoke<HarnessHookStatus[]>("install_hook", { harness }),
  uninstallHook: (harness: HarnessHookStatus["id"] | "all") => invoke<HarnessHookStatus[]>("uninstall_hook", { harness }),
  antigravitySidecarStatus: () => invoke<AntigravitySidecarStatus>("antigravity_sidecar_status"),
  installAntigravitySidecar: () => invoke<AntigravitySidecarStatus>("install_antigravity_sidecar"),
  uninstallAntigravitySidecar: () => invoke<AntigravitySidecarStatus>("uninstall_antigravity_sidecar"),
  port: (port: number) => change("set_port", { port }),
  options: (options: Partial<Omit<LocalBinding, "machine_id">>, machineId = currentBinding()?.machine_id) =>
    change("set_options", { machineId, options }),
  remove: (machineId: string) => change("remove_binding", { machineId }),
  async register(name: string) {
    const gen = session();
    const generation = accountGeneration;
    const { machine, token } = await harnessApi.createMachine(name);
    if (gen !== session() || generation !== accountGeneration) return;
    setState((s) => applyHarnessEvent(s, "machine_upserted", { machine }));
    try {
      await change("save_binding", { binding: {
        machine_id: machine.id, machine_name: machine.name, machine_token: token,
        enabled: true, auto_present_on_focus: true, auto_away_on_lock: true,
      } });
    } catch (e) {
      // 创建时只返回一次凭据，本地保存失败则撤销这次注册。
      if (gen === session() && generation === accountGeneration) {
        await harnessApi.deleteMachine(machine.id);
      }
      throw e;
    }
  },
};

export function createFocusGate() {
  let focused = false;
  let armed = false;
  let locked = false;
  let blurred = false;
  return {
    manual() {
      locked = true;
      armed = false;
      blurred = false;
    },
    blur() {
      focused = false;
      armed = false;
      blurred = true;
    },
    focus() {
      if (focused) return;
      focused = true;
      if (blurred) locked = false;
      blurred = false;
      armed = !locked;
    },
    take(tray = false) {
      if (tray) this.focus();
      if (locked || (!armed && !tray)) return false;
      armed = false;
      return true;
    },
  };
}

const focusGate = __IS_DESKTOP_TARGET__ ? createFocusGate() : (null as unknown as ReturnType<typeof createFocusGate>);

export async function setHarnessPresence(id: string | null, manual = true) {
  if (__IS_DESKTOP_TARGET__ && manual) focusGate.manual();
  const gen = session();
  const presence = await harnessApi.setPresence(id);
  if (gen === session()) setState((s) => applyHarnessEvent(s, "presence_updated", { ...presence }));
}

function failure(error: unknown) {
  pushToast({ title: "切换位置失败", text: String(error) });
}

function autoPresent(tray = false) {
  const { harnessPresence, harnessLoaded } = getState();
  const binding = currentBinding();
  if (!binding?.enabled || !binding.auto_present_on_focus || !harnessLoaded) return;
  if (focusGate.take(tray) && harnessPresence.present_token_id !== binding.machine_id) {
    void setHarnessPresence(binding.machine_id, false).catch(failure);
  }
}

function watchWindow() {
  const control = new AbortController();
  const capture = { capture: true, signal: control.signal };
  const interact = (event: Event) => {
    if (!event.isTrusted || document.hidden) return;
    if (event.target instanceof Element && event.target.closest("[data-presence-switcher]")) {
      if (event.type !== "wheel") focusGate.manual();
      return;
    }
    autoPresent();
  };
  const focus = () => { if (!document.hidden) focusGate.focus(); };
  if (document.hasFocus()) focus();
  window.addEventListener("blur", focusGate.blur, { signal: control.signal });
  window.addEventListener("focus", focus, { signal: control.signal });
  document.addEventListener("visibilitychange", () => {
    if (document.hidden) focusGate.blur();
    else if (document.hasFocus()) focus();
  }, capture);
  for (const event of ["pointerdown", "keydown", "wheel"]) {
    document.addEventListener(event, interact, capture);
  }
  const stops: Array<() => void> = [];
  const add = (stop: () => void) => control.signal.aborted ? stop() : stops.push(stop);
  void import("@tauri-apps/api/event").then(async ({ listen }) => {
    add(await listen<string>("harness:window", ({ payload }) => {
      if (payload === "blur") focusGate.blur();
      if (payload === "focus") focus();
      if (payload === "tray") autoPresent(true);
    }));
    add(await listen<string>("harness:presence", ({ payload }) => {
      const binding = currentBinding();
      if (binding?.enabled) {
        void setHarnessPresence(payload === "here" ? binding.machine_id : null).catch(failure);
      }
    }));
  }).catch(failure);
  return () => {
    control.abort();
    for (const stop of stops) stop();
    focusGate.blur();
  };
}

export function clearMcpAccount() {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) return;
  accountGeneration++;
  setState({ localMcp: null, localMcpError: "" });
  syncHarnessBinding();
  void invoke("clear_account").catch(console.error);
}

export function useDesktopHarness(meId: string | null, bootSeq: number) {
  if (!__IS_DESKTOP_TARGET__) return;
  const server = getServer();
  const binding = useAppSelector((s) => accountBinding(s.localMcp, server, meId));
  const present = useAppSelector((s) => s.harnessPresence.present_token_id);
  const loaded = useAppSelector((s) => s.harnessLoaded);
  const machine = useAppSelector((s) => s.harnessMachines.find((m) => m.id === binding?.machine_id));
  useLayoutEffect(() => {
    if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) return;
    if (!meId) {
      clearMcpAccount();
      return;
    }
    const gen = ++accountGeneration;
    setState({ localMcp: null, localMcpError: "" });
    syncHarnessBinding();
    void change("set_account").catch((error) => {
      if (gen === accountGeneration) setState({ localMcpError: String(error) });
    });
    return watchWindow();
  }, [meId, bootSeq, server]);
  useEffect(() => {
    if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) return;
    void invoke("set_tray_presence", {
      enabled: Boolean(binding?.enabled),
      present: binding?.machine_id === present,
      away: present === null,
    }).catch(console.error);
  }, [binding, present]);
  useEffect(() => {
    if (!__IS_DESKTOP_TARGET__ || !binding || !loaded || currentBinding()?.machine_id !== binding.machine_id) return;
    if (machine && takeTrayActivation(session())) autoPresent(true);
    if (!machine) void localMcpApi.remove(binding.machine_id).catch(console.error);
    else if (binding.machine_name !== machine.name) {
      void localMcpApi.options({ machine_name: machine.name }, binding.machine_id).catch(console.error);
    }
  }, [binding, machine, loaded]);
}
