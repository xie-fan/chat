import type { Outgoing } from "./outboxCoordinator";
import type { StoredAuth } from "./servers";
import type { MessageView, WsOut } from "./types";
import type { AppTab } from "./stores/authShellSlice";
import { newClientId } from "./clientId";

// 由 Windows 宿主在页面脚本运行前注入。Web、Android 与其他桌面平台继续使用浏览器传输。
export const nativeDesktop = __IS_DESKTOP_TARGET__ && "__CHAT_NATIVE__" in globalThis;

export interface NativeAccount {
  server: string;
  userId: string;
}

interface ResumeState {
  server: string;
  userId?: string;
  generation: number;
  fromTray?: boolean;
  tab: AppTab;
  activeConv: string | null;
  activeHarnessMachineId: string | null;
}

export type CoreEvent =
  | { event: "open" | "close" }
  | { event: "access"; access: string }
  | { event: "outbox"; items: Outgoing[] }
  | { event: "failed"; id: string; message: string; reuse: boolean }
  | { event: "frame"; frame: WsOut }
  | { event: "history"; conversation: string; messages: MessageView[] };

interface Restored {
  revoked?: string;
  snapshot?: string;
}

interface Connection {
  id: string;
  access: string;
  ready: Promise<void>;
}

let current: Connection | null = null;
let pending = Promise.resolve();
let busy = 0;
export let nativeHidden = false;
let resume: ResumeState | null = null;
let trayGeneration: number | undefined;
let restored: { account: NativeAccount; snapshot?: string } | null = null;
let lastSave: Promise<boolean> = Promise.resolve(true);

// 持久化的登录标识只用于选择本机凭据。附件等浏览器请求需要的 access 仅保留在内存中。
export async function saveNativeLogin(account: NativeAccount, credentials: StoredAuth): Promise<StoredAuth> {
  if (!__IS_DESKTOP_TARGET__) throw new Error("原生服务仅在桌面客户端可用");
  const login = await ordered(() => invoke<string>("native_save_login", { account, credentials }));
  return { access: "", refresh: login, user: credentials.user };
}

export function nativeAccess() {
  return __IS_DESKTOP_TARGET__ ? current?.access : undefined;
}

export async function waitNativeReady(): Promise<void> {
  if (!__IS_DESKTOP_TARGET__) return;
  await current?.ready;
}

export function updateNativeAccess(access: string) {
  if (__IS_DESKTOP_TARGET__ && current) current.access = access;
}

async function invoke<T>(command: string, payload?: Record<string, unknown>): Promise<T> {
  if (!__IS_DESKTOP_TARGET__) throw new Error("原生服务仅在桌面客户端可用");
  const ipc = await import("@tauri-apps/api/core");
  try {
    return await ipc.invoke<T>(command, payload);
  } catch (error) {
    throw error instanceof Error ? error : new Error(String(error));
  }
}

// 串行提交会话切换与待发项变化，确保异步 IPC 不会把旧账号的结果写进新会话。
function ordered<T>(action: () => Promise<T>): Promise<T> {
  const result = pending.then(action);
  pending = result.then(() => {}, () => {});
  return result;
}

export async function bootNative() {
  if (!__IS_DESKTOP_TARGET__) return null;
  restored = null;
  trayGeneration = undefined;
  resume = await ordered(() => invoke<ResumeState | null>("native_boot"));
  return resume;
}

export async function restoreNative(account: NativeAccount, login: string) {
  if (!__IS_DESKTOP_TARGET__) return null;
  const result = await ordered(() => invoke<Restored | null>("native_restore", { account, login }));
  restored = { account, snapshot: result?.snapshot };
  return result;
}

export function takeNativeResume(userId: string) {
  if (!__IS_DESKTOP_TARGET__) return null;
  const saved = resume;
  resume = null;
  if (saved?.userId !== userId) return null;
  if (saved.fromTray) trayGeneration = saved.generation;
  return saved;
}

export function takeTrayActivation(generation: number) {
  if (!__IS_DESKTOP_TARGET__) return false;
  const match = generation === trayGeneration;
  trayGeneration = undefined;
  return match;
}

export function takeNativeSnapshot(server: string, userId: string) {
  if (!__IS_DESKTOP_TARGET__) return undefined;
  const saved = restored;
  restored = null;
  if (saved?.account.server === server && saved.account.userId === userId) return saved.snapshot;
}

export function forgetNative(account: NativeAccount, login: string, logout = false) {
  if (!__IS_DESKTOP_TARGET__ || !nativeDesktop) return;
  void ordered(() => invoke("native_forget", { account, login, logout })).catch(console.error);
}

export function attachNative(account: NativeAccount, login: string, generation: number, handle: (e: CoreEvent) => void) {
  if (!__IS_DESKTOP_TARGET__) return Promise.resolve();
  const id = newClientId();
  const ready = ordered(async () => {
    if (!__IS_DESKTOP_TARGET__ || current?.id !== id) return;
    const { Channel } = await import("@tauri-apps/api/core");
    const events = new Channel<CoreEvent>((event) => {
      if (current?.id === id) handle(event);
    });
    await invoke("native_attach", { id, account, login, generation, events });
  });
  current = { id, ready, access: "" };
  return ready;
}

export function stopNative() {
  if (!__IS_DESKTOP_TARGET__ || !current) return;
  const { id } = current;
  current = null;
  void ordered(() => invoke("native_stop", { id })).catch(console.error);
}

export function nativeAttached() {
  return nativeDesktop && current != null;
}

export async function nativeCall<T>(method: string, args: Record<string, unknown> = {}): Promise<T> {
  if (!__IS_DESKTOP_TARGET__) throw new Error("原生服务仅在桌面客户端可用");
  const bound = current;
  if (!bound) throw new Error("未连接本机服务");
  await bound.ready;
  if (current !== bound) throw new Error("登录会话已切换");
  return invoke<T>("native_" + method, { id: bound.id, ...args });
}

export function nativeQueue(clientId: string, item?: Outgoing) {
  if (!__IS_DESKTOP_TARGET__) return Promise.resolve();
  const id = current?.id;
  if (!id) return Promise.reject(new Error("登录会话已切换"));
  // 拷贝本次操作的快照，避免异步提交前被附件上传或手动重试改写。
  const copy = item ? { ...item, sentOn: undefined } : null;
  return ordered(() => invoke<void>("native_queue", { id, clientId, item: copy }));
}

export function nativeHoldBatch(batchId: string, hold: boolean): Promise<void> {
  if (!__IS_DESKTOP_TARGET__) return Promise.resolve();
  const id = current?.id;
  if (!id) return Promise.resolve();
  return ordered(() => invoke<void>("native_hold_batch", { id, batchId, hold }));
}

export function nativeClearSnapshot(): Promise<void> {
  if (!__IS_DESKTOP_TARGET__ || !nativeDesktop) return Promise.resolve();
  const id = current?.id;
  if (!id) return Promise.resolve();
  return ordered(() => invoke<void>("native_clear_snapshot", { id }));
}

export function nativeSaveSnapshot(snapshot: string) {
  if (!__IS_DESKTOP_TARGET__) return;
  const id = current?.id;
  if (!id) return;
  lastSave = ordered(() => invoke("native_snapshot", { id, snapshot })).then(() => true, (error) => {
    console.error(error);
    return false;
  });
}

export async function nativeJson(path: string, init: RequestInit | undefined, timeoutMs: number) {
  if (!__IS_DESKTOP_TARGET__) throw new Error("原生服务仅在桌面客户端可用");
  const result = await nativeCall<{ status: number; body: string; grant_version?: string }>("request", {
    path, method: init?.method ?? "GET", body: init?.body ?? null, timeoutMs,
  });
  const headers = new Headers({ "Content-Type": "application/json" });
  if (result.grant_version) headers.set("x-grant-version", result.grant_version);
  return new Response(result.status === 204 || result.status === 304 ? null : result.body, { status: result.status, headers });
}

export function holdWebview() {
  busy++;
  return () => { busy--; };
}

export async function whileActive<T>(task: Promise<T>) {
  const release = holdWebview();
  try { return await task; } finally { release(); }
}

export async function installNativeSleep(prepare: () => ResumeState | null, settings: () => { notify: boolean; preview: boolean }) {
  if (!__IS_DESKTOP_TARGET__ || !nativeDesktop) return;
  const { listen } = await import("@tauri-apps/api/event");
  await listen<boolean>("native:hidden", ({ payload }) => { nativeHidden = payload; });
  await listen<number>("native:prepare-sleep", async ({ payload: epoch }) => {
    if (busy) return;
    const state = prepare();
    if (!state) return;
    const id = current?.id ?? null;
    await pending;
    if (id && !(await lastSave)) return;
    if (busy || id !== (current?.id ?? null)) return;
    await invoke("native_park", { epoch, id, resume: state, ...settings() }).catch(console.error);
  });
}
