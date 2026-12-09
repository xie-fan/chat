import { acp, getServer, isDesktopShell, serverScope } from "./api";
import {
  hostBridge,
  listenHostEvents,
  type ExecConfirmPayload,
  type LocalPolicyView,
} from "./hostBridge";
import { applyLocalHostEvent, getState, mergeSubagentRunHosts, setState } from "./store";
import type {
  AcpDirListing,
  AcpHost,
  AcpHostFileContent,
  HostPairStatus,
  PendingReplyView,
  SupervisorApprovalView,
} from "./types";
import { confirmDialog } from "./ui/Modal";

export type { LocalPolicyView };

let unlistenHost: (() => void) | null = null;
let startedServer: string | null = null;
let memLocalHostId: string | null = null;
let memLocalMeta: { install_id: string; name: string; os: string; roots: string[] } | null = null;

const LOCAL_HOST_KEY_PREFIX = "chat_acp_local_host_v1:";

function readStoredLocalHostId(): string | null {
  if (typeof localStorage === "undefined") return null;
  try {
    return localStorage.getItem(LOCAL_HOST_KEY_PREFIX + serverScope()) || null;
  } catch {
    return null;
  }
}

export function setLocalAcpHostId(hostId: string | null) {
  if (!__IS_DESKTOP_TARGET__) return;
  memLocalHostId = hostId;
  if (typeof localStorage === "undefined") return;
  try {
    const key = LOCAL_HOST_KEY_PREFIX + serverScope();
    if (hostId) localStorage.setItem(key, hostId);
    else localStorage.removeItem(key);
  } catch {}
}

export function getLocalAcpHostId(): string | null {
  if (!__IS_DESKTOP_TARGET__) return null;
  return memLocalHostId ?? readStoredLocalHostId();
}

export function isLocalAcpHost(hostId: string | null | undefined): boolean {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell() || !hostId) return false;
  const known = getLocalAcpHostId();
  if (known && hostId === known) return true;
  if (!known && memLocalMeta) {
    const h = getState().acpHosts.find((x) => x.id === hostId);
    if (
      h &&
      (h.ip === "Client-Daemon" || h.ip === "Local-Only") &&
      h.os === memLocalMeta.os &&
      h.name === memLocalMeta.name
    ) {
      setLocalAcpHostId(h.id);
      return true;
    }
  }
  return false;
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
    const meta = {
      host_id: info?.host_id ?? null,
      install_id: info?.install_id || "local-host",
      name: info?.name || "Desktop",
      os: info?.os || "",
      roots: Array.isArray(info?.roots) ? info.roots : [],
    };
    memLocalMeta = {
      install_id: meta.install_id,
      name: meta.name,
      os: meta.os,
      roots: meta.roots,
    };
    return meta;
  } catch {
    return { host_id: null, install_id: "local-host", name: "Desktop", os: "", roots: [] };
  }
}

async function promptExecConfirm(p: ExecConfirmPayload) {
  const envKeys = Object.keys(p.env ?? {});
  const envHint = envKeys.length > 0 ? `\n环境变量键：${envKeys.join(", ")}` : "";
  const ok = await confirmDialog(
    `宿主请求执行或信任以下命令：\n目录：${p.cwd || "(默认)"}\n命令：${p.command}${envHint}\n\n确认后将记录指纹并放行。`,
    { title: "确认执行本机命令", okText: "允许并记住" },
  );
  await hostBridge.confirmExec(p.req_id, ok).catch(() => {});
}

async function ensureHostEventBridge(): Promise<void> {
  if (!isDesktopShell() || unlistenHost) return;
  try {
    unlistenHost = await listenHostEvents((ev) => {
      if (ev.type === "exec_confirm_request") {
        void promptExecConfirm(ev);
        return;
      }
      if (ev.type === "host_status" && ev.host_id) {
        setLocalAcpHostId(ev.host_id);
      }
      setState((cur) => applyLocalHostEvent(cur, ev, getLocalAcpHostId()));
    });
  } catch {}
}

/** 启动/预热桌面端本机宿主，订阅 host:event 并加载本地 SQLite 配置与待补传回复 */
export async function hydrateLocalHostState(): Promise<void> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) return;
  try {
    const [
      agents,
      modelProfiles,
      identities,
      projects,
      scanRoots,
      subagents,
      replies,
      approvals,
      directSessions,
    ] = await Promise.all([
      hostBridge.listAgents().catch(() => []),
      hostBridge.listModelProfiles().catch(() => []),
      hostBridge.listIdentities().catch(() => []),
      hostBridge.listProjects().catch(() => []),
      hostBridge.listScanRoots().catch(() => []),
      hostBridge.listSubagents(null, 80).catch(() => []),
      hostBridge.listPendingReplies(null).catch(() => []),
      hostBridge.listPendingApprovals(null).catch(() => []),
      hostBridge.listDirectSessions().catch(() => []),
    ]);
    const localPendingReplies: Record<string, PendingReplyView[]> = {};
    for (const r of replies) {
      if (r.status === "synced") continue;
      (localPendingReplies[r.conversation_id] ??= []).push(r);
    }
    const localApprovals: Record<string, SupervisorApprovalView[]> = {};
    for (const a of approvals) {
      (localApprovals[a.conversation_id] ??= []).push(a);
    }
    const localHostId = getLocalAcpHostId();
    setState((cur) => {
      const subagentRunHosts = mergeSubagentRunHosts(cur.subagentRunHosts, subagents, localHostId);
      return {
        localAgents: agents,
        modelProfiles,
        subagentIdentities: identities,
        localProjects: projects,
        scanRoots,
        subagentRuns: subagents,
        ...(subagentRunHosts !== cur.subagentRunHosts ? { subagentRunHosts } : {}),
        localPendingReplies,
        localApprovals,
        directSessions,
      };
    });
  } catch {}
}

export async function startAcpHost(serverUrl = getServer()): Promise<void> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) return;
  await ensureHostEventBridge();
  const meta = await fetchLocalHostMeta();
  const status = await hostBridge.pairStatus();
  if (status.host_id && (!status.server_url || status.server_url === serverUrl)) {
    setLocalAcpHostId(status.host_id);
  } else if (meta.host_id) {
    setLocalAcpHostId(meta.host_id);
  }
  await hydrateLocalHostState();
  if (startedServer === serverUrl && status.online) return;
  const policy = await getLocalPolicy();
  if (status.paired && status.server_url === serverUrl && policy.cloud_control_enabled) {
    try {
      const next = await hostBridge.startEmbedded();
      if (next.host_id) setLocalAcpHostId(next.host_id);
      startedServer = serverUrl;
    } catch (e) {
      console.warn("startEmbedded host failed", e);
    }
  }
}

export async function stopAcpHost(opts?: { keepPaired?: boolean }): Promise<void> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) return;
  const keepPaired = opts?.keepPaired ?? true;
  startedServer = null;
  if (unlistenHost) {
    unlistenHost();
    unlistenHost = null;
  }
  if (!keepPaired) {
    setLocalAcpHostId(null);
  }
  await hostBridge.stop(keepPaired).catch(() => {});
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
  await ensureHostEventBridge();
  const serverUrl = getServer();
  const meta = await fetchLocalHostMeta();
  const name = hostName?.trim() || meta.name;
  const bundle = await acp.pairLocal({
    install_id: meta.install_id,
    host_name: name,
    os: meta.os,
    roots: meta.roots,
  });
  const status = await hostBridge.pairLocal({
    serverUrl,
    hostId: bundle.host_id,
    hostToken: bundle.host_token,
    accessToken: bundle.access_token,
    hostName: name,
  });
  setLocalAcpHostId(bundle.host_id);
  startedServer = serverUrl;
  await hydrateLocalHostState();
  return status;
}

export async function unpairLocalHost(): Promise<HostPairStatus> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) {
    return { paired: false, host_id: null, server_url: null, host_name: "", online: false };
  }
  startedServer = null;
  setLocalAcpHostId(null);
  return hostBridge.unpairLocal();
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

/** 开关云端控制：Host-First 下数据永驻本机 SQLite，无需搬迁快照；关闭后立即断开内嵌 WS */
export async function setCloudControlEnabled(enabled: boolean): Promise<LocalPolicyView> {
  if (!__IS_DESKTOP_TARGET__ || !isDesktopShell()) {
    return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
  }
  const policy = await hostBridge.setCloudControl(enabled);
  if (!enabled) {
    startedServer = null;
  } else {
    const status = await hostBridge.pairStatus();
    if (status.paired && status.server_url === getServer()) {
      await hostBridge.startEmbedded().catch(() => {});
      startedServer = getServer();
    }
  }
  return policy;
}

export async function renameHostLocalFirst(hostId: string, name: string): Promise<AcpHost> {
  const uh = await acp.renameHost(hostId, name);
  setState((cur) => ({
    acpHosts: cur.acpHosts.map((x) => (x.id === uh.id ? uh : x)),
  }));
  return uh;
}

export async function listDirsLocalFirst(hostId: string, path = ""): Promise<AcpDirListing> {
  if (__IS_DESKTOP_TARGET__ && isLocalAcpHost(hostId)) {
    return hostBridge.listDir(path);
  }
  return acp.listDirs(hostId, path);
}

export async function readHostFileLocalFirst(
  hostId: string,
  path: string,
  cwd?: string,
): Promise<AcpHostFileContent> {
  if (__IS_DESKTOP_TARGET__ && isLocalAcpHost(hostId)) {
    return hostBridge.readFile(path, cwd);
  }
  return acp.readHostFile(hostId, path, cwd);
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
