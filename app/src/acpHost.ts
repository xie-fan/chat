import {
  acp,
  activeCredentials,
  getServer,
  isDesktopShell,
  loadSession,
  normalizeServerUrl,
  serverScope,
  session,
} from "./api";
import { hostBridge, listenHostEvents, type HostBridgeEvent, type LocalPolicyView } from "./hostBridge";
import { nativeAccess, nativeDesktop, waitNativeReady } from "./nativeCore";
import { applyLocalHostEvent, getState, setState } from "./store";
import type {
  AcpHost,
  HostHarnessBindingView,
  HostPairStatus,
  LocalBinding,
  PendingReplyView,
  PersonalAgentLocalSettingsPatch,
  PersonalAgentLocalSettingsUpdateResult,
  PersonalAgentLocalSettingsView,
} from "./types";

export type { LocalPolicyView };

let unlistenHost: (() => void) | null = null;
let startedIdentity: string | null = null;
let memLocalHostId: string | null = null;
let memLocalHostScope: string | null = null;
let hostStopped = false;
let hostLifecycleGen = 0;
let hydrateGen = 0;
let lifecycleQueue: Promise<void> = Promise.resolve();

const LOCAL_HOST_KEY_PREFIX = "chat_acp_local_host_v1:";

function enqueueLifecycle<T>(action: () => Promise<T>): Promise<T> {
  const run = lifecycleQueue.then(action, action);
  lifecycleQueue = run.then(
    () => {},
    () => {},
  );
  return run;
}

function currentUserId(): string | null {
  return getState().me?.id ?? loadSession()?.user.id ?? null;
}

function currentScopeId(userId = currentUserId()): string {
  return `${serverScope()}:${userId ?? ""}`;
}

function localHostStorageKey(userId = currentUserId()): string | null {
  if (!userId) return null;
  return `${LOCAL_HOST_KEY_PREFIX}${serverScope()}:${userId}`;
}

function normalizeServer(url: string | null | undefined): string | null {
  if (!url) return null;
  return normalizeServerUrl(url) ?? (url.trim().replace(/\/+$/, "") || null);
}

function readStoredLocalHostId(userId = currentUserId()): string | null {
  if (typeof localStorage === "undefined") return null;
  const key = localHostStorageKey(userId);
  if (!key) return null;
  try {
    return localStorage.getItem(key) || null;
  } catch {
    return null;
  }
}

export function setLocalAcpHostId(hostId: string | null, userId = currentUserId()) {
  if (!__IS_DESKTOP_TARGET__) return;
  if (hostId) hostStopped = false;
  memLocalHostId = hostId;
  memLocalHostScope = hostId ? currentScopeId(userId) : null;
  if (typeof localStorage === "undefined") return;
  const key = localHostStorageKey(userId);
  if (!key) return;
  try {
    if (hostId) localStorage.setItem(key, hostId);
    else localStorage.removeItem(key);
  } catch {}
}

export function getLocalAcpHostId(userId = currentUserId()): string | null {
  if (!__IS_DESKTOP_TARGET__ || hostStopped) return null;
  if (memLocalHostId && memLocalHostScope === currentScopeId(userId)) return memLocalHostId;
  return readStoredLocalHostId(userId);
}

export function isLocalAcpHost(hostId: string | null | undefined): boolean {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell() || !hostId) return false;
  const known = getLocalAcpHostId();
  return Boolean(known && hostId === known);
}

/** 判断某会话是否是当前桌面端本机宿主的机器主管私聊（支持零服务端往返与离线纯文本） */
export function isLocalSupervisorDm(convId: string | null | undefined): boolean {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell() || !convId) return false;
  const s = getState();
  const conv = s.conversations.find((c) => c.id === convId);
  if (!conv || conv.kind !== "dm" || !conv.peer) return false;
  const sup = s.supervisors.find((x) => x.bot_user_id === conv.peer!.id);
  if (sup) return !sup.disabled_at && isLocalAcpHost(sup.host_id);
  const host = s.acpHosts.find((h) => h.supervisor?.bot_user_id === conv.peer!.id);
  return Boolean(host && !host.supervisor?.disabled && isLocalAcpHost(host.id));
}

async function fetchLocalHostMeta() {
  try {
    const info = await hostBridge.info();
    return {
      host_id: info?.host_id ?? null,
      install_id: info?.install_id || "local-host",
      name: info?.name || "Desktop",
      os: info?.os || "",
      roots: Array.isArray(info?.roots) ? info.roots : [],
    };
  } catch {
    return { host_id: null, install_id: "local-host", name: "Desktop", os: "", roots: [] };
  }
}

async function ensureHostEventBridge(expectedGen: number): Promise<void> {
  if (!isDesktopShell() || unlistenHost) return;
  try {
    const stop = await listenHostEvents((ev) => {
      const uid = getState().me?.id ?? null;
      if (hostStopped || !uid || startedIdentity !== currentScopeId(uid)) return;
      const confirmedHostId = getLocalAcpHostId(uid);
      if (ev.type === "host_status" && ev.host_id && confirmedHostId && ev.host_id !== confirmedHostId) {
        return;
      }
      setState((cur) => applyLocalHostEvent(cur, ev, confirmedHostId));
    });
    if (expectedGen !== hostLifecycleGen || unlistenHost) {
      stop();
      return;
    }
    unlistenHost = stop;
  } catch {}
}

/** 启动/预热桌面端本机宿主，订阅 host:event 并加载本地待补传回复 */
export async function hydrateLocalHostState(): Promise<void> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell() || hostStopped) return;
  const appSession = session();
  const lifecycleGen = hostLifecycleGen;
  const myHydrateGen = ++hydrateGen;
  const scope = currentScopeId();
  const expectedHostId = getLocalAcpHostId();
  try {
    const replies = await hostBridge.listPendingReplies(null).catch(() => []);
    if (
      hostStopped ||
      appSession !== session() ||
      lifecycleGen !== hostLifecycleGen ||
      myHydrateGen !== hydrateGen ||
      scope !== currentScopeId() ||
      expectedHostId !== getLocalAcpHostId()
    ) {
      return;
    }
    const localPendingReplies: Record<string, PendingReplyView[]> = {};
    for (const r of replies) {
      if (r.status === "synced") continue;
      (localPendingReplies[r.conversation_id] ??= []).push(r);
    }
    setState({ localPendingReplies });
  } catch {}
}

export async function startAcpHost(
  serverUrl = getServer(),
  userId = currentUserId(),
): Promise<void> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) return;
  const uid = userId?.trim() || null;
  const gen = ++hostLifecycleGen;
  hydrateGen++;
  const appSession = session();
  const normServer = normalizeServer(serverUrl) ?? serverUrl;

  const isStale = () =>
    gen !== hostLifecycleGen ||
    appSession !== session() ||
    normalizeServer(getServer()) !== normServer ||
    (uid !== null && currentUserId() !== uid);

  // 立即清空内存中的旧账号宿主标识，避免异步同步完成前把旧宿主误判为本机。
  hostStopped = true;
  memLocalHostId = null;
  memLocalHostScope = null;
  startedIdentity = null;

  return enqueueLifecycle(async () => {
    if (isStale()) return;
    if (!uid) {
      await hostBridge
        .setActiveAccount({ serverUrl: null, accountUserId: null, accessToken: null })
        .catch(() => {});
      if (!isStale()) setState({ localPendingReplies: {} });
      return;
    }

    if (nativeDesktop && !nativeAccess()) {
      await waitNativeReady().catch(() => {});
      if (isStale()) return;
    }
    const stored = activeCredentials();
    const accessToken =
      nativeAccess() || (stored?.user.id === uid ? stored.access : "") || null;

    // 无论本地通知(local_mcp)是否成功，都由宿主自身直接同步当前登录身份并校验旧凭据归属；
    // 若同步失败，严禁回退到无账号归属信息的 pairStatus，以免误启同服旧账号连接。
    let status: HostPairStatus;
    try {
      status = await hostBridge.setActiveAccount({
        serverUrl: normServer,
        accountUserId: uid,
        accessToken,
      });
    } catch {
      if (!isStale()) {
        hostStopped = true;
        startedIdentity = null;
        setLocalAcpHostId(null, uid);
        setState({ localPendingReplies: {} });
      }
      return;
    }
    if (isStale()) return;

    const statusServer = status ? normalizeServer(status.server_url) : null;
    const pairedForAccount = Boolean(
      status?.paired && status.host_id && statusServer && statusServer === normServer,
    );

    if (!pairedForAccount || !status.host_id) {
      hostStopped = true;
      startedIdentity = null;
      setLocalAcpHostId(null, uid);
      setState({ localPendingReplies: {} });
      return;
    }

    setLocalAcpHostId(status.host_id, uid);
    startedIdentity = currentScopeId(uid);

    await ensureHostEventBridge(gen);
    if (isStale()) return;

    await hydrateLocalHostState();
    if (isStale()) return;

    if (status.online) return;
    const policy = await getLocalPolicy();
    if (isStale()) return;
    if (policy.cloud_control_enabled) {
      try {
        const next = await hostBridge.startEmbedded();
        if (isStale()) return;
        const nextServer = next ? normalizeServer(next.server_url) : null;
        if (next?.paired && next.host_id && nextServer === normServer) {
          setLocalAcpHostId(next.host_id, uid);
        }
      } catch (e) {
        console.warn("startEmbedded host failed", e);
      }
    }
  });
}

export async function stopAcpHost(opts?: { keepPaired?: boolean }): Promise<void> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) return;
  const keepPaired = opts?.keepPaired ?? true;
  hostLifecycleGen++;
  hydrateGen++;
  hostStopped = true;
  startedIdentity = null;
  setLocalAcpHostId(null);
  if (unlistenHost) {
    unlistenHost();
    unlistenHost = null;
  }
  setState({ localPendingReplies: {} });
  return enqueueLifecycle(async () => {
    if (keepPaired) {
      await hostBridge
        .setActiveAccount({ serverUrl: null, accountUserId: null, accessToken: null })
        .catch(() => {});
    }
    await hostBridge.stop(keepPaired).catch(() => {});
  });
}

export async function getHostPairStatus(): Promise<HostPairStatus> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) {
    return { paired: false, host_id: null, server_url: null, host_name: "", online: false };
  }
  return hostBridge.pairStatus();
}

export async function pairLocalHost(hostName?: string): Promise<HostPairStatus> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) {
    throw new Error("仅桌面客户端支持本机宿主配对");
  }
  const uid = currentUserId();
  const appSession = session();
  const serverUrl = getServer();
  const normServer = normalizeServer(serverUrl) ?? serverUrl;
  const gen = ++hostLifecycleGen;
  hydrateGen++;
  const isStale = () =>
    gen !== hostLifecycleGen ||
    appSession !== session() ||
    normalizeServer(getServer()) !== normServer ||
    (uid !== null && currentUserId() !== uid);

  return enqueueLifecycle(async () => {
    if (isStale()) {
      throw new Error("登录会话已切换");
    }
    const meta = await fetchLocalHostMeta();
    if (isStale()) {
      throw new Error("登录会话已切换");
    }
    const name = hostName?.trim() || meta.name;
    const bundle = await acp.pairLocal({
      install_id: meta.install_id,
      host_name: name,
      os: meta.os,
      roots: meta.roots,
    });
    if (isStale()) {
      throw new Error("登录会话已切换");
    }
    const status = await hostBridge.pairLocal({
      serverUrl,
      hostId: bundle.host_id,
      hostToken: bundle.host_token,
      accessToken: bundle.access_token,
      hostName: name,
      ...(uid ? { accountUserId: uid } : {}),
    });
    if (isStale()) return status;
    const statusServer = status ? normalizeServer(status.server_url) : null;
    if (status?.paired && status.host_id && (!statusServer || statusServer === normServer)) {
      setLocalAcpHostId(status.host_id, uid);
      startedIdentity = currentScopeId(uid);
      await ensureHostEventBridge(gen);
      if (!isStale()) await hydrateLocalHostState();
      if (!isStale() && !status.online) {
        // pair_local 异步建连可能在监听器挂好前已完成 host_ready，立即补读一次最新状态并同步到 store。
        const latest = await hostBridge.pairStatus().catch(() => status);
        if (!isStale() && latest?.paired && latest.host_id === status.host_id) {
          setState((cur) =>
            applyLocalHostEvent(
              cur,
              { type: "host_status", online: latest.online, host_id: latest.host_id },
              latest.host_id,
            ),
          );
          return latest;
        }
      }
    }
    return status;
  });
}

export async function unpairLocalHost(): Promise<HostPairStatus> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) {
    return { paired: false, host_id: null, server_url: null, host_name: "", online: false };
  }
  const uid = currentUserId();
  hostLifecycleGen++;
  hydrateGen++;
  hostStopped = true;
  startedIdentity = null;
  setLocalAcpHostId(null, uid);
  if (unlistenHost) {
    unlistenHost();
    unlistenHost = null;
  }
  setState({ localPendingReplies: {} });
  return enqueueLifecycle(() => hostBridge.unpairLocal());
}

export async function getLocalPolicy(): Promise<LocalPolicyView> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) {
    return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
  }
  try {
    const res = await hostBridge.localPolicy();
    return {
      allow_all_local: Boolean(res?.allow_all_local),
      cloud_control_enabled: res?.cloud_control_enabled ?? true,
      approved_count: res?.approved_count ?? 0,
    };
  } catch {
    return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
  }
}

export async function getLocalAllowAll(): Promise<boolean> {
  return (await getLocalPolicy()).allow_all_local;
}

export async function setLocalAllowAll(enabled: boolean): Promise<LocalPolicyView> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) {
    return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
  }
  return hostBridge.setLocalAllowAll(enabled);
}

export async function setCloudControlEnabled(enabled: boolean): Promise<LocalPolicyView> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) {
    return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
  }
  const appSession = session();
  const lifecycleGen = hostLifecycleGen;
  const uid = currentUserId();
  const normServer = normalizeServer(getServer());
  const isSuperseded = () =>
    lifecycleGen !== hostLifecycleGen ||
    appSession !== session() ||
    normalizeServer(getServer()) !== normServer ||
    (uid !== null && currentUserId() !== uid);
  const canStartEmbedded = () => !isSuperseded() && (uid === null || !hostStopped);

  return enqueueLifecycle(async () => {
    if (isSuperseded()) {
      return getLocalPolicy();
    }
    const policy = await hostBridge.setCloudControl(enabled);
    if (!enabled) {
      if (!isSuperseded()) {
        startedIdentity = null;
      }
      return policy;
    }
    if (!canStartEmbedded()) {
      return policy;
    }
    const status = await hostBridge.pairStatus();
    if (
      canStartEmbedded() &&
      status.paired &&
      status.host_id &&
      normalizeServer(status.server_url) === normServer
    ) {
      setLocalAcpHostId(status.host_id, uid);
      startedIdentity = currentScopeId(uid);
      await ensureHostEventBridge(lifecycleGen);
      if (canStartEmbedded()) {
        await hostBridge.startEmbedded().catch(() => {});
      }
    }
    return policy;
  });
}

export async function renameHostLocalFirst(hostId: string, name: string): Promise<AcpHost> {
  const uh = await acp.renameHost(hostId, name);
  setState((cur) => ({
    acpHosts: cur.acpHosts.map((x) => (x.id === uh.id ? uh : x)),
  }));
  return uh;
}

async function resolveInMemoryAccessToken(uid: string | null): Promise<string | null> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) return null;
  if (nativeDesktop && !nativeAccess()) {
    await waitNativeReady().catch(() => {});
  }
  const stored = activeCredentials();
  return nativeAccess() || (uid && stored?.user.id === uid ? stored.access : "") || null;
}

export async function subscribeLocalHostEvents(
  handler: (event: HostBridgeEvent) => void,
): Promise<() => void> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) return () => {};
  try {
    return await listenHostEvents(handler);
  } catch {
    return () => {};
  }
}

export async function getPersonalAgentLocalSettings(opts?: {
  rediscover?: boolean;
}): Promise<PersonalAgentLocalSettingsView> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) {
    throw new Error("仅桌面客户端支持读取本机个人 Agent 配置");
  }
  return hostBridge.getPersonalAgentSettings({
    serverUrl: getServer(),
    accountUserId: currentUserId(),
    rediscover: opts?.rediscover ?? false,
  });
}

export async function updatePersonalAgentLocalSettings(
  patch: PersonalAgentLocalSettingsPatch,
): Promise<PersonalAgentLocalSettingsUpdateResult> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) {
    throw new Error("仅桌面客户端支持修改本机个人 Agent 配置");
  }
  return hostBridge.updatePersonalAgentSettings({
    patch,
    serverUrl: getServer(),
    accountUserId: currentUserId(),
  });
}

export async function bindPersonalAgentMachine(
  machineId?: string | null,
): Promise<HostHarnessBindingView> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) {
    throw new Error("仅桌面客户端支持绑定本机通知身份");
  }
  const uid = currentUserId();
  const accessToken = await resolveInMemoryAccessToken(uid);
  return hostBridge.bindPersonalAgentMachine({
    accessToken,
    machineId: machineId ?? null,
  });
}

export async function unbindPersonalAgentMachine(): Promise<{
  unbound_host_id: string | null;
  binding: LocalBinding | null;
}> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) {
    throw new Error("仅桌面客户端支持解绑本机通知身份");
  }
  const uid = currentUserId();
  const accessToken = await resolveInMemoryAccessToken(uid);
  return hostBridge.unbindPersonalAgentMachine({ accessToken });
}

const PLACEHOLDER_MODELS = new Set([
  "",
  "default model",
  "default",
  "默认",
  "默认模型",
  "gpt-5 codex",
  "o3-pro",
  "gpt-4.1",
  "claude sonnet 4.5",
  "claude opus 4.1",
  "claude haiku 4.5",
  "gemini 2.5 pro",
  "gemini 2.5 flash",
]);

export function isPlaceholderOrLegacyModel(m: string | null | undefined): boolean {
  return PLACEHOLDER_MODELS.has((m ?? "").trim().toLowerCase());
}
