import { newClientId } from "./clientId";
import {
  acp,
  ApiError,
  auth,
  bootstrap,
  clearSession,
  convs,
  friends as friendsApi,
  isDesktopShell,
  msgs,
  serverScope,
  session,
  supervisors,
  wsBase,
} from "./api";
import { isLocalSupervisorDm } from "./acpHost";
import { hostBridge } from "./hostBridge";
import { messageLine, notifyIncoming } from "./notify";
import { clearReuseOnAck, failReuseSend } from "./drafts";
import { kickReasonKey } from "./servers";
import {
  type AppState,
  absorbAvatarUsers,
  applyAcpBootstrap,
  applyAcpEvent,
  applyApprovalUpdated,
  applyGroupLeft,
  applyLiveMessage,
  applyPrefUpdate,
  applyRefreshed,
  applySubagentStreamEvent,
  applySupervisorActivity,
  applySyncMessages,
  applyUpdatedMessage,
  clearSupervisorActivity,
  convTitle,
  deriveHostGrantFields,
  dropConversationCache,
  dropOptimistic,
  getState,
  isOwnMessage,
  isViewing,
  mergeConversationLists,
  pushToast,
  replyPreview,
  resolveAck,
  setState,
  shouldNotify,
  updateDrafts,
  upsertMessage,
} from "./store";
import type { AcpBootstrap, AcpHost, AttachmentView, BootstrapOptionalSection, BootstrapResult, ConversationView, HostGrantView, MessageView, SupervisorView, WsOut } from "./types";

let ws: WebSocket | null = null;
let reconnectTimer: number | null = null;
let attempts = 0;
let stopped = false;
type BootstrapDomain = "me" | "conversations" | "friends" | "requests" | "supervisors" | "acp";
let domainGen = 0;
const appliedGen: Record<BootstrapDomain, number> = {
  me: 0,
  conversations: 0,
  friends: 0,
  requests: 0,
  supervisors: 0,
  acp: 0,
};
let supervisorEventGen = 0;
let supervisorGlobalEventGen = 0;
const supervisorEventGenById = new Map<string, number>();
let acpHostEventGen = 0;
let acpHostGlobalEventGen = 0;
const acpHostEventGenById = new Map<string, number>();
let acpHostGrantEventGen = 0;
const acpHostGrantEventGenById = new Map<string, number>();
// 分别追踪授权摘要版本（HTTP 快照 / host_upserted / supervisor_upserted / host_grants_updated / 本地写回执）、
// 非本地补丁的外部摘要版本（用于判断单成员写回执是否可能被外部更高版本覆盖）
// 与完整成员列表版本（仅由 host_grants_updated 或带版本的 GET /grants 推进），避免同版本摘要挡掉尚未应用的完整成员列表
const acpHostGrantSummaryVersionById = new Map<string, number>();
const acpHostGrantExternalSummaryVersionById = new Map<string, number>();
const acpHostKnownRoleById = new Map<string, { role: AcpHost["my_role"]; version: number }>();
// null 表示旧服务端无版本撤权通知：恢复显示须以新拉取的权威 HTTP 快照为准
const acpHostDeletedVersionById = new Map<string, number | null>();
const acpHostGrantListVersionById = new Map<string, number>();
const hostGrantMemberVersionByHostId = new Map<string, Map<string, number>>();
const hostGrantLocalPatchVersionsByHostId = new Map<string, Set<number>>();
const hostGrantBaseListVersionByHostId = new Map<string, number>();
const hostGrantInflightMutationsByHostId = new Map<string, number>();
const hostGrantGapRecheckScheduled = new Set<string>();
let hostGrantMutationResetGen = 0;
let hostGrantsFetchGen = 0;
const hostGrantsFetchGenById = new Map<string, number>();
const hostGrantsLatestReqGenById = new Map<string, number>();
let wsGen = -1; // 建立连接时的会话代次快照；换代后旧 socket/异步回调一律作废
let pendingNotificationRead: { id: string; session: number } | null = null;
let connectionAttempt = 0;
let heartbeat: ReturnType<typeof setTimeout> | null = null;
let pongDeadline: ReturnType<typeof setTimeout> | null = null;

function clearHeartbeat() {
  if (heartbeat != null) clearTimeout(heartbeat);
  if (pongDeadline != null) clearTimeout(pongDeadline);
  heartbeat = pongDeadline = null;
}

function reconnectNow() {
  if (stopped || wsGen !== session()) return;
  connectionAttempt++;
  clearHeartbeat();
  const sock = ws;
  ws = null;
  if (sock) {
    sock.onclose = null;
    sock.close();
  }
  setState({ wsReady: false });
  scheduleReconnect(wsGen);
}

function scheduleHeartbeat(sock: WebSocket) {
  clearHeartbeat();
  heartbeat = setTimeout(() => {
    if (ws !== sock || sock.readyState !== WebSocket.OPEN) return;
    sock.send(JSON.stringify({ type: "ping" }));
    pongDeadline = setTimeout(reconnectNow, 3_000);
  }, 4_000);
}

function onOnline() {
  if (stopped || getState().wsReady) return;
  if (ws && (ws.readyState === WebSocket.CONNECTING || ws.readyState === WebSocket.OPEN)) return;
  if (reconnectTimer != null) clearTimeout(reconnectTimer);
  reconnectTimer = null;
  attempts = 0;
  void connect();
}

// ---- 同步水位（P1-9）：以「最高连续 seq」为准，缺口靠 sync 补齐 ----
const syncedSeq = new Map<string, number>(); // conv_id → 已确认连续的最大 seq
const syncInflight = new Set<string>(); // 每会话只允许一个未完成 sync
const readSeq = new Map<string, number>(); // conv_id → 已应用的最大 read_sync seq（P2-4 单调）

type Outgoing = {
  convId: string;
  clientMsgId: string;
  content: string;
  attachment?: AttachmentView;
  /** MM2：true 时发 reuse_attachment_id（撤回重编辑的附件复用），而不是 attachment_id */
  reuse?: boolean;
  replyToId?: string;
  /** UI4：kind=meeting 时服务端落 Meeting Card */
  kind?: string;
  /** 乐观消息原样存：刷新/重启后照它放回列表 */
  optimistic: MessageView;
  /** 永久失败的原因：不再自动重发，等用户重试或删除 */
  error?: string;
  sentOn?: WebSocket;
  /** 最近一次写入 socket 的时间（不持久化）：ack 看门狗据此判超时 */
  sentAt?: number;
};

/** ack 看门狗：发出 ACK_TIMEOUT_MS 未确认即重连重放，
 * 看门狗检查未确认的发送，超时后按原幂等键重放。 */
const ACK_TIMEOUT_MS = 10_000;
const ACK_WATCHDOG_MS = 3_000;
let ackWatchdog: number | null = null;

/** 未收到 ack 的发送。重连后按原 client_msg_id 重放，服务端幂等。
 * 持久化到 localStorage（按服务器 + 账号），刷新、退出、手机杀进程都不丢。 */
const outbox: Outgoing[] = [];
let outboxKey = "";

// ponytail: 同账号多标签页共用一个键、互相覆写；最坏是某页的待发记录没存上（发送本身幂等不重复），需要时按标签页分键再合并
function saveOutbox() {
  if (!outboxKey) return;
  try {
    if (outbox.length === 0) localStorage.removeItem(outboxKey);
    else localStorage.setItem(outboxKey, JSON.stringify(outbox.map(({ sentOn: _s, sentAt: _t, ...item }) => item)));
  } catch {}
}

/** 登录后取回本账号未发出的消息，放回各会话列表；连上后 flushOutbox 按原 client_msg_id 重发 */
function restoreOutbox() {
  const me = getState().me;
  outboxKey = me ? `chat_outbox:${serverScope()}:${me.id}` : "";
  outbox.length = 0;
  try {
    const saved: unknown = JSON.parse(localStorage.getItem(outboxKey) || "[]");
    if (Array.isArray(saved)) outbox.push(...saved.filter((x) => x?.clientMsgId && x.optimistic));
  } catch {}
  if (outbox.length === 0) return;
  setState((s) => {
    const messages = { ...s.messages };
    for (const item of outbox) {
      messages[item.convId] = upsertMessage(messages[item.convId] ?? [], {
        ...item.optimistic,
        send_error: item.error,
      });
    }
    return { messages };
  });
}

const SEND_ERROR_TEXT: Record<string, string> = {
  bad_message: "内容不合法（1–4000 字）",
  forbidden: "没有权限",
  not_friends: "对方已不是你的好友",
  bad_attachment: "附件无效",
  attachment_expired: "附件已过期",
  not_found: "会话不存在",
  bad_request: "内容不合法（1–4000 字）",
  bad_frame: "客户端版本过旧",
};

const PERMANENT_SEND_ERRORS = new Set([
  "bad_message",
  "forbidden",
  "not_friends",
  "bad_attachment",
  "attachment_expired",
  "not_found",
  "bad_request",
  "bad_frame",
]);

/** MM2：复用发送被服务端拒收时按这些码走「退回草稿 + chip 过期」路径 */
const REUSE_FAIL_CODES = new Set(["attachment_expired", "forbidden", "bad_request"]);

export function stopWs() {
  connectionAttempt++;
  clearHeartbeat();
  window.removeEventListener?.("offline", reconnectNow);
  window.removeEventListener?.("online", onOnline);
  stopped = true;
  wsGen = -1; // 使在途连接/回调全部失效（P1-10）
  const invalidatedGen = ++domainGen; // 使在途目录刷新/bootstrap 全部失效
  appliedGen.me = invalidatedGen;
  appliedGen.conversations = invalidatedGen;
  appliedGen.friends = invalidatedGen;
  appliedGen.requests = invalidatedGen;
  appliedGen.supervisors = invalidatedGen;
  appliedGen.acp = invalidatedGen;
  supervisorEventGen++;
  supervisorGlobalEventGen = 0;
  supervisorEventGenById.clear();
  acpHostEventGen++;
  acpHostGlobalEventGen = 0;
  acpHostEventGenById.clear();
  acpHostGrantEventGen++;
  acpHostGrantEventGenById.clear();
  acpHostGrantSummaryVersionById.clear();
  acpHostGrantExternalSummaryVersionById.clear();
  acpHostKnownRoleById.clear();
  acpHostDeletedVersionById.clear();
  acpHostGrantListVersionById.clear();
  hostGrantMemberVersionByHostId.clear();
  hostGrantLocalPatchVersionsByHostId.clear();
  hostGrantBaseListVersionByHostId.clear();
  hostGrantInflightMutationsByHostId.clear();
  hostGrantGapRecheckScheduled.clear();
  hostGrantMutationResetGen++;
  hostGrantsFetchGen++;
  hostGrantsFetchGenById.clear();
  hostGrantsLatestReqGenById.clear();
  pendingNotificationRead = null;
  // 只清内存：本地存的待发记录留给该账号下次登录
  outbox.length = 0;
  outboxKey = "";
  // P2-7：清理重连定时器并复位计数/水位，避免新会话继承旧状态
  if (reconnectTimer != null) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
  attempts = 0;
  syncedSeq.clear();
  syncInflight.clear();
  readSeq.clear();
  if (ackWatchdog != null) {
    clearTimeout(ackWatchdog);
    ackWatchdog = null;
  }
  if (ws) {
    ws.onclose = null;
    ws.close();
    ws = null;
  }
  setState({ wsReady: false });
}

export async function startWs() {
  stopped = false;
  wsGen = session(); // P1-10：绑定当前登录会话
  window.addEventListener?.("offline", reconnectNow);
  window.addEventListener?.("online", onOnline);
  restoreOutbox();
  scheduleAckWatchdog();
  await connect();
}

export async function refreshCatalogs(): Promise<void> {
  const gen = ++domainGen;
  const sess = session();
  const [conversations, friends, requests] = await Promise.all([
    convs.list(),
    friendsApi.list(),
    friendsApi.requests(),
  ]);
  if (sess !== session()) return;
  const applyConvs = gen >= appliedGen.conversations;
  const applyFriends = gen >= appliedGen.friends;
  const applyRequests = gen >= appliedGen.requests;
  if (!applyConvs && !applyFriends && !applyRequests) return;
  if (applyConvs) appliedGen.conversations = gen;
  if (applyFriends) appliedGen.friends = gen;
  if (applyRequests) appliedGen.requests = gen;
  setState((s) => {
    let next: AppState = { ...s };
    if (applyConvs) {
      next = {
        ...next,
        conversations: mergeConversationLists(s.conversations, conversations),
        avatars: absorbAvatarUsers(next.avatars, [
          s.me,
          ...conversations.map((c) => c.peer),
        ]),
      };
      for (const c of conversations) {
        if (c.last_message && s.messages[c.id]) {
          next = { ...next, ...applyRefreshed(next, c.id, [c.last_message]) };
        }
      }
    }
    if (applyFriends) {
      next = {
        ...next,
        friends,
        friendsLoaded: true,
        avatars: absorbAvatarUsers(
          next.avatars,
          friends.map((f) => f.user),
        ),
      };
    }
    if (applyRequests) {
      next = {
        ...next,
        requests,
        avatars: absorbAvatarUsers(next.avatars, [
          ...requests.incoming.map((r) => r.user),
          ...requests.outgoing.map((r) => r.user),
        ]),
      };
    }
    return next;
  });
  if (applyConvs) flushNotificationRead();
}

async function connect() {
  if (stopped) return;
  const attempt = ++connectionAttempt;
  const gen = wsGen;
  let ticket: string;
  try {
    ticket = (await convs.ticket()).ticket;
  } catch {
    if (gen === wsGen && attempt === connectionAttempt) scheduleReconnect(gen);
    return;
  }
  if (stopped || gen !== wsGen || gen !== session() || attempt !== connectionAttempt) return; // ticket 落地前会话已换代 → 丢弃
  if (ws) {
    clearHeartbeat();
    ws.onopen = ws.onmessage = ws.onclose = ws.onerror = null;
    ws.close();
  }
  const sock = new WebSocket(`${wsBase()}/v1/ws?ticket=${ticket}`);
  ws = sock;

  sock.onopen = () => {
    if (gen !== wsGen || gen !== session() || ws !== sock) return;
    attempts = 0;
    setState({ wsReady: true });
    scheduleHeartbeat(sock);
    flushAcpSubscriptions(sock);
    void afterOpen(sock, gen);
  };
  sock.onmessage = (ev) => {
    if (gen !== wsGen || gen !== session() || ws !== sock) return;
    scheduleHeartbeat(sock);
    try {
      const frame = JSON.parse(ev.data);
      if (frame.type === "pong") return;
      dispatch(frame as WsOut);
    } catch (e) {
      console.warn("bad ws frame", e);
    }
  };
  sock.onclose = () => {
    if (gen !== wsGen || gen !== session() || ws !== sock) return;
    setState({ wsReady: false });
    clearHeartbeat();
    if (!stopped) scheduleReconnect(gen);
  };
  sock.onerror = () => sock.close();
}

function supervisorEventId(data: unknown): string | null {
  if (!data || typeof data !== "object") return null;
  const d = data as Record<string, unknown>;
  if (typeof d.bot_user_id === "string" && d.bot_user_id) return d.bot_user_id;
  if (d.supervisor && typeof d.supervisor === "object") {
    const id = (d.supervisor as Record<string, unknown>).bot_user_id;
    if (typeof id === "string" && id) return id;
  }
  return null;
}

function validGrantVersion(v: unknown): number | null {
  return typeof v === "number" && Number.isFinite(v) && v >= 0 ? v : null;
}

function recordHostGrantSummaryVersion(
  hostId: string,
  version: unknown,
  role?: AcpHost["my_role"],
  opts?: { localPatch?: boolean; clearRole?: boolean },
) {
  const v = validGrantVersion(version);
  if (v === null) return;
  if (v > (acpHostGrantSummaryVersionById.get(hostId) ?? 0)) {
    acpHostGrantSummaryVersionById.set(hostId, v);
  }
  if (!opts?.localPatch && v > (acpHostGrantExternalSummaryVersionById.get(hostId) ?? 0)) {
    acpHostGrantExternalSummaryVersionById.set(hostId, v);
  }
  if (role) {
    const prev = acpHostKnownRoleById.get(hostId);
    if (!prev || v > prev.version) {
      acpHostKnownRoleById.set(hostId, { role, version: v });
    }
  } else if (opts?.clearRole) {
    const prev = acpHostKnownRoleById.get(hostId);
    if (prev && prev.version <= v) {
      acpHostKnownRoleById.delete(hostId);
    }
  }
}

type AuthoritativeHostGrant = {
  my_role?: AcpHost["my_role"];
  hasMyRole: boolean;
  owner_count?: number;
  is_team?: boolean;
  grant_version: number;
  hasFullHostFields: boolean;
};

function findAuthoritativeHostGrant(
  state: AppState,
  hostId: string,
  minVersion: number,
): AuthoritativeHostGrant | null {
  const pairedListVer = validGrantVersion(state.hostGrantVersions?.[hostId]);
  if (pairedListVer !== null && pairedListVer >= minVersion) {
    const liveGrants = state.hostGrants[hostId];
    if (liveGrants) {
      const derived = deriveHostGrantFields(liveGrants, state.me?.id);
      return {
        my_role: derived.my_role,
        hasMyRole: true,
        owner_count: derived.owner_count,
        is_team: derived.is_team,
        grant_version: pairedListVer,
        hasFullHostFields: true,
      };
    }
  }

  let bestHost: { host: AcpHost; ver: number } | null = null;
  for (const h of state.acpHosts) {
    if (h.id !== hostId) continue;
    const ver = validGrantVersion(h.grant_version);
    if (ver !== null && ver >= minVersion && (!bestHost || ver > bestHost.ver)) {
      bestHost = { host: h, ver };
    }
  }
  if (bestHost) {
    return {
      my_role: bestHost.host.my_role,
      hasMyRole: true,
      ...(bestHost.host.owner_count !== undefined ? { owner_count: bestHost.host.owner_count } : {}),
      ...(bestHost.host.is_team !== undefined ? { is_team: bestHost.host.is_team } : {}),
      grant_version: bestHost.ver,
      hasFullHostFields: true,
    };
  }

  let bestSup: { sup: SupervisorView; ver: number } | null = null;
  for (const sup of state.supervisors) {
    if (sup.host_id !== hostId) continue;
    const ver = validGrantVersion(sup.grant_version);
    if (ver !== null && ver >= minVersion && (!bestSup || ver > bestSup.ver)) {
      bestSup = { sup, ver };
    }
  }
  if (bestSup) {
    return {
      my_role: bestSup.sup.my_role,
      hasMyRole: true,
      grant_version: bestSup.ver,
      hasFullHostFields: false,
    };
  }

  const knownRole = acpHostKnownRoleById.get(hostId);
  if (knownRole && knownRole.version >= minVersion) {
    return {
      my_role: knownRole.role,
      hasMyRole: true,
      grant_version: knownRole.version,
      hasFullHostFields: false,
    };
  }

  return null;
}

function applySupervisorGrantOverlay(
  current: AppState,
  sup: SupervisorView,
  other: SupervisorView | undefined,
  hostGrantEvGen: number,
): SupervisorView {
  let result = sup;
  const baseVer = validGrantVersion(sup.grant_version);
  const otherVer = other ? validGrantVersion(other.grant_version) : null;
  if (other && baseVer !== null && otherVer !== null && otherVer > baseVer) {
    result = { ...result, my_role: other.my_role, grant_version: otherVer };
  }
  if ((acpHostGrantEventGenById.get(result.host_id) ?? 0) > hostGrantEvGen) {
    const liveGrants = current.hostGrants[result.host_id];
    const role = liveGrants ? deriveHostGrantFields(liveGrants, current.me?.id).my_role : undefined;
    const grantsVer = validGrantVersion(current.hostGrantVersions?.[result.host_id]);
    const resultVer = validGrantVersion(result.grant_version);
    if (liveGrants && (resultVer === null || (grantsVer !== null && grantsVer >= resultVer))) {
      result = {
        ...result,
        my_role: role as SupervisorView["my_role"],
        ...(grantsVer !== null ? { grant_version: grantsVer } : {}),
      };
    }
  }
  const resultVer = validGrantVersion(result.grant_version);
  const knownSummaryVer = acpHostGrantSummaryVersionById.get(result.host_id);
  if (resultVer !== null && knownSummaryVer !== undefined && resultVer < knownSummaryVer) {
    const auth = findAuthoritativeHostGrant(current, result.host_id, knownSummaryVer);
    if (auth?.hasMyRole) {
      result = {
        ...result,
        my_role: auth.my_role as SupervisorView["my_role"],
        grant_version: auth.grant_version,
      };
    }
  }
  return result;
}

function mergeSupervisorsSnapshot(
  current: AppState,
  incoming: SupervisorView[],
  supEvGen: number,
  hostEvGen: number,
  hostGrantEvGen: number,
): SupervisorView[] {
  const incomingById = new Map(incoming.map((x) => [x.bot_user_id, x]));
  if (supervisorGlobalEventGen > supEvGen) {
    const merged = current.supervisors.map((cur) =>
      applySupervisorGrantOverlay(current, cur, incomingById.get(cur.bot_user_id), hostGrantEvGen),
    );
    for (const sup of merged) {
      acpHostDeletedVersionById.delete(sup.host_id);
      recordHostGrantSummaryVersion(sup.host_id, sup.grant_version, sup.my_role);
    }
    return merged;
  }
  const currentById = new Map(current.supervisors.map((x) => [x.bot_user_id, x]));
  const result: SupervisorView[] = [];
  const seen = new Set<string>();
  for (const sup of incoming) {
    const id = sup.bot_user_id;
    seen.add(id);
    if ((supervisorEventGenById.get(id) ?? 0) > supEvGen) {
      const live = currentById.get(id);
      if (live) result.push(applySupervisorGrantOverlay(current, live, sup, hostGrantEvGen));
    } else {
      const deletedVer = acpHostDeletedVersionById.get(sup.host_id);
      const incomingVer = validGrantVersion(sup.grant_version);
      if (deletedVer !== undefined) {
        if (deletedVer !== null && incomingVer !== null) {
          if (incomingVer <= deletedVer) {
            continue;
          }
        } else if (
          (acpHostEventGenById.get(sup.host_id) ?? 0) > hostEvGen ||
          acpHostGlobalEventGen > hostEvGen
        ) {
          continue;
        }
      }
      result.push(applySupervisorGrantOverlay(current, sup, currentById.get(id), hostGrantEvGen));
    }
  }
  for (const cur of current.supervisors) {
    const id = cur.bot_user_id;
    if (!seen.has(id) && (supervisorEventGenById.get(id) ?? 0) > supEvGen) {
      result.push(applySupervisorGrantOverlay(current, cur, undefined, hostGrantEvGen));
    }
  }
  for (const sup of result) {
    acpHostDeletedVersionById.delete(sup.host_id);
    recordHostGrantSummaryVersion(sup.host_id, sup.grant_version, sup.my_role);
  }
  return result;
}

function acpHostEventId(data: unknown): string | null {
  if (!data || typeof data !== "object") return null;
  const d = data as Record<string, unknown>;
  if (typeof d.host_id === "string" && d.host_id) return d.host_id;
  if (d.host && typeof d.host === "object") {
    const id = (d.host as Record<string, unknown>).id;
    if (typeof id === "string" && id) return id;
  }
  return null;
}

function acpHostGrantVersion(data: unknown): number | null {
  if (!data || typeof data !== "object") return null;
  const v = (data as Record<string, unknown>).version;
  return typeof v === "number" && Number.isFinite(v) && v > 0 ? v : null;
}

function applyHostGrantOverlay(
  current: AppState,
  host: AcpHost,
  other: AcpHost | undefined,
  hostGrantEvGen: number,
): AcpHost {
  let result = host;
  const baseVer = validGrantVersion(host.grant_version);
  const otherVer = other ? validGrantVersion(other.grant_version) : null;
  if (other && baseVer !== null && otherVer !== null && otherVer > baseVer) {
    result = {
      ...result,
      my_role: other.my_role,
      ...(other.owner_count !== undefined ? { owner_count: other.owner_count } : {}),
      ...(other.is_team !== undefined ? { is_team: other.is_team } : {}),
      grant_version: otherVer,
    };
  }
  if ((acpHostGrantEventGenById.get(result.id) ?? 0) > hostGrantEvGen) {
    const liveGrants = current.hostGrants[result.id];
    const grantsVer = validGrantVersion(current.hostGrantVersions?.[result.id]);
    const resultVer = validGrantVersion(result.grant_version);
    if (liveGrants && (resultVer === null || (grantsVer !== null && grantsVer >= resultVer))) {
      const derived = deriveHostGrantFields(liveGrants, current.me?.id);
      result = {
        ...result,
        ...derived,
        my_role: derived.my_role,
        ...(grantsVer !== null ? { grant_version: grantsVer } : {}),
      };
    }
  }
  const resultVer = validGrantVersion(result.grant_version);
  const knownSummaryVer = acpHostGrantSummaryVersionById.get(result.id);
  if (resultVer !== null && knownSummaryVer !== undefined && resultVer < knownSummaryVer) {
    const auth = findAuthoritativeHostGrant(current, result.id, knownSummaryVer);
    if (auth) {
      result = {
        ...result,
        ...(auth.hasMyRole ? { my_role: auth.my_role } : {}),
        ...(auth.owner_count !== undefined ? { owner_count: auth.owner_count } : {}),
        ...(auth.is_team !== undefined ? { is_team: auth.is_team } : {}),
        ...(auth.hasFullHostFields ? { grant_version: auth.grant_version } : {}),
      };
    }
  }
  return result;
}

function mergeAcpBootstrapSnapshot(
  current: AppState,
  incoming: AcpBootstrap,
  hostEvGen: number,
  hostGrantEvGen: number,
): AcpBootstrap {
  const incomingById = new Map(incoming.hosts.map((h) => [h.id, h]));
  if (acpHostGlobalEventGen > hostEvGen) {
    const hosts = current.acpHosts.map((cur) =>
      applyHostGrantOverlay(current, cur, incomingById.get(cur.id), hostGrantEvGen),
    );
    for (const h of hosts) {
      acpHostDeletedVersionById.delete(h.id);
      recordHostGrantSummaryVersion(h.id, h.grant_version, h.my_role);
    }
    const liveHostIds = new Set(hosts.map((h) => h.id));
    const workspaces = incoming.workspaces.filter((w) => liveHostIds.has(w.host_id));
    const liveWsIds = new Set(workspaces.map((w) => w.id));
    return {
      ...incoming,
      hosts,
      agents: incoming.agents.filter((a) => liveHostIds.has(a.host_id)),
      workspaces,
      sessions: incoming.sessions.filter((x) => liveWsIds.has(x.workspace_id)),
    };
  }
  const currentById = new Map(current.acpHosts.map((h) => [h.id, h]));
  const deletedHostIds = new Set<string>();
  for (const [id, evGen] of acpHostEventGenById) {
    if (evGen > hostEvGen && !currentById.has(id)) {
      deletedHostIds.add(id);
    }
  }
  const mergedHosts: AcpHost[] = [];
  const seen = new Set<string>();
  for (const host of incoming.hosts) {
    const id = host.id;
    seen.add(id);
    if ((acpHostEventGenById.get(id) ?? 0) > hostEvGen) {
      const live = currentById.get(id);
      if (live) mergedHosts.push(applyHostGrantOverlay(current, live, host, hostGrantEvGen));
    } else {
      const deletedVer = acpHostDeletedVersionById.get(id);
      const incomingVer = validGrantVersion(host.grant_version);
      if (
        deletedVer !== undefined &&
        deletedVer !== null &&
        incomingVer !== null &&
        incomingVer <= deletedVer
      ) {
        deletedHostIds.add(id);
        continue;
      }
      mergedHosts.push(applyHostGrantOverlay(current, host, currentById.get(id), hostGrantEvGen));
    }
  }
  for (const cur of current.acpHosts) {
    const id = cur.id;
    if (!seen.has(id) && (acpHostEventGenById.get(id) ?? 0) > hostEvGen) {
      mergedHosts.push(applyHostGrantOverlay(current, cur, undefined, hostGrantEvGen));
    }
  }
  for (const h of mergedHosts) {
    acpHostDeletedVersionById.delete(h.id);
    recordHostGrantSummaryVersion(h.id, h.grant_version, h.my_role);
  }
  if (deletedHostIds.size === 0) {
    return { ...incoming, hosts: mergedHosts };
  }
  const removedWsIds = new Set(
    incoming.workspaces.filter((w) => deletedHostIds.has(w.host_id)).map((w) => w.id),
  );
  return {
    ...incoming,
    hosts: mergedHosts,
    agents: incoming.agents.filter((a) => !deletedHostIds.has(a.host_id)),
    workspaces: incoming.workspaces.filter((w) => !deletedHostIds.has(w.host_id)),
    sessions: incoming.sessions.filter((x) => !removedWsIds.has(x.workspace_id)),
  };
}

function applyBootstrapResult(
  bs: BootstrapResult,
  gen: number,
  supEvGen: number,
  hostEvGen: number,
  hostGrantEvGen: number,
) {
  const applyMe = bs.me !== undefined && gen >= appliedGen.me;
  const applySupervisors =
    bs.supervisors !== undefined &&
    !bs.degraded?.includes("supervisors") &&
    gen >= appliedGen.supervisors;
  const applyConvs = bs.conversations !== undefined && gen >= appliedGen.conversations;
  const applyFriends = bs.friends !== undefined && gen >= appliedGen.friends;
  const applyRequests = bs.requests !== undefined && gen >= appliedGen.requests;
  const applyAcp =
    bs.acp !== undefined &&
    !bs.degraded?.includes("acp") &&
    gen >= appliedGen.acp;
  if (!applyMe && !applySupervisors && !applyConvs && !applyFriends && !applyRequests && !applyAcp) {
    return;
  }
  if (applyMe) appliedGen.me = gen;
  if (applySupervisors) appliedGen.supervisors = gen;
  if (applyConvs) appliedGen.conversations = gen;
  if (applyFriends) appliedGen.friends = gen;
  if (applyRequests) appliedGen.requests = gen;
  if (applyAcp) appliedGen.acp = gen;

  setState((s) => {
    let next: AppState = { ...s };
    if (applyMe && bs.me !== undefined) {
      next = {
        ...next,
        me: bs.me,
        avatars: absorbAvatarUsers(next.avatars, [bs.me]),
      };
    }
    if (applySupervisors && bs.supervisors !== undefined) {
      next = {
        ...next,
        supervisors: mergeSupervisorsSnapshot(
          next,
          bs.supervisors,
          supEvGen,
          hostEvGen,
          hostGrantEvGen,
        ),
      };
    }
    if (applyConvs && bs.conversations !== undefined) {
      next = {
        ...next,
        conversations: mergeConversationLists(s.conversations, bs.conversations),
        avatars: absorbAvatarUsers(
          next.avatars,
          bs.conversations.map((c) => c.peer),
        ),
      };
      for (const c of bs.conversations) {
        if (c.last_message && s.messages[c.id]) {
          next = { ...next, ...applyRefreshed(next, c.id, [c.last_message]) };
        }
      }
    }
    if (applyFriends && bs.friends !== undefined) {
      next = {
        ...next,
        friends: bs.friends,
        friendsLoaded: true,
        avatars: absorbAvatarUsers(
          next.avatars,
          bs.friends.map((f) => f.user),
        ),
      };
    }
    if (applyRequests && bs.requests !== undefined) {
      next = {
        ...next,
        requests: bs.requests,
        avatars: absorbAvatarUsers(next.avatars, [
          ...bs.requests.incoming.map((r) => r.user),
          ...bs.requests.outgoing.map((r) => r.user),
        ]),
      };
    }
    if (applyAcp && bs.acp !== undefined) {
      const mergedAcp = mergeAcpBootstrapSnapshot(next, bs.acp, hostEvGen, hostGrantEvGen);
      next = { ...next, ...applyAcpBootstrap(next, mergedAcp) };
    }
    return next;
  });
  if (applyConvs) flushNotificationRead();
}

export async function refreshSupervisors(opts?: {
  isStale?: () => boolean;
}): Promise<boolean> {
  const sess = session();
  const gen = ++domainGen;
  const supEvGen = supervisorEventGen;
  const hostEvGen = acpHostEventGen;
  const hostGrantEvGen = acpHostGrantEventGen;
  const list = await supervisors.list();
  if (sess !== session() || gen < appliedGen.supervisors || opts?.isStale?.()) {
    return false;
  }
  appliedGen.supervisors = gen;
  setState((s) => ({
    supervisors: mergeSupervisorsSnapshot(s, list, supEvGen, hostEvGen, hostGrantEvGen),
  }));
  return true;
}

export async function refreshAcpBootstrap(opts?: {
  isStale?: () => boolean;
}): Promise<{ applied: boolean; snapshot: AcpBootstrap }> {
  const sess = session();
  const gen = ++domainGen;
  const hostEvGen = acpHostEventGen;
  const hostGrantEvGen = acpHostGrantEventGen;
  const snapshot = await acp.bootstrap({ includeTurns: false });
  if (sess !== session() || gen < appliedGen.acp || opts?.isStale?.()) {
    return { applied: false, snapshot };
  }
  appliedGen.acp = gen;
  let mergedSnapshot = snapshot;
  setState((cur) => {
    mergedSnapshot = mergeAcpBootstrapSnapshot(cur, snapshot, hostEvGen, hostGrantEvGen);
    return applyAcpBootstrap(cur, mergedSnapshot);
  });
  return { applied: true, snapshot: mergedSnapshot };
}

export function getHostGrantEventGen(hostId: string): number {
  return acpHostGrantEventGenById.get(hostId) ?? 0;
}

export function getHostGrantFetchGen(hostId: string): number {
  return hostGrantsFetchGenById.get(hostId) ?? 0;
}

function evaluateHostGrantGap(
  hostId: string,
  afterVersion?: number,
): {
  hasUnexplainedGap: boolean;
  hasUnexplainedGapAfter: boolean;
  maxLocalVer: number;
} {
  const baseListVer = hostGrantBaseListVersionByHostId.get(hostId);
  if (baseListVer === undefined || baseListVer < 0) {
    return { hasUnexplainedGap: false, hasUnexplainedGapAfter: false, maxLocalVer: -1 };
  }
  const localVersions = hostGrantLocalPatchVersionsByHostId.get(hostId);
  if (!localVersions || localVersions.size === 0) {
    return { hasUnexplainedGap: false, hasUnexplainedGapAfter: false, maxLocalVer: baseListVer };
  }
  let maxLocalVer = baseListVer;
  for (const v of localVersions) {
    if (v > maxLocalVer) maxLocalVer = v;
  }
  const currentListVer = acpHostGrantListVersionById.get(hostId) ?? -1;
  if (maxLocalVer <= baseListVer || currentListVer >= maxLocalVer) {
    return { hasUnexplainedGap: false, hasUnexplainedGapAfter: false, maxLocalVer };
  }
  let coveredCount = 0;
  for (const v of localVersions) {
    if (v > baseListVer && v <= maxLocalVer) coveredCount++;
  }
  const missingTotalCount = maxLocalVer - baseListVer - coveredCount;
  const inflight = hostGrantInflightMutationsByHostId.get(hostId) ?? 0;
  let hasUnexplainedGapAfter = false;
  if (afterVersion !== undefined && afterVersion < maxLocalVer) {
    const lowerBound = Math.max(baseListVer, afterVersion);
    let coveredAfterCount = 0;
    for (const v of localVersions) {
      if (v > lowerBound && v <= maxLocalVer) coveredAfterCount++;
    }
    const missingAfterCount = maxLocalVer - lowerBound - coveredAfterCount;
    hasUnexplainedGapAfter = missingAfterCount > inflight;
  }
  return {
    hasUnexplainedGap: missingTotalCount > inflight,
    hasUnexplainedGapAfter,
    maxLocalVer,
  };
}

export function beginHostGrantMutation(
  hostId: string,
): (opts?: {
  reconcile?: boolean;
  onRefresh?: (refreshPromise: Promise<HostGrantView[] | null>) => void;
}) => void {
  const sess = session();
  const resetGen = hostGrantMutationResetGen;
  hostGrantInflightMutationsByHostId.set(
    hostId,
    (hostGrantInflightMutationsByHostId.get(hostId) ?? 0) + 1,
  );
  let ended = false;
  return (opts) => {
    if (ended) return;
    ended = true;
    if (sess !== session() || resetGen !== hostGrantMutationResetGen) return;
    const prev = hostGrantInflightMutationsByHostId.get(hostId) ?? 0;
    if (prev <= 1) hostGrantInflightMutationsByHostId.delete(hostId);
    else hostGrantInflightMutationsByHostId.set(hostId, prev - 1);

    const reconcileIfNeeded = () => {
      if (sess !== session() || resetGen !== hostGrantMutationResetGen) return;
      if (!evaluateHostGrantGap(hostId).hasUnexplainedGap) return;
      const refreshP = refreshHostGrants(hostId);
      if (opts?.onRefresh) opts.onRefresh(refreshP);
      else void refreshP.catch(() => {});
    };

    if (opts?.reconcile === true) {
      reconcileIfNeeded();
    } else if (opts?.reconcile === undefined && !hostGrantGapRecheckScheduled.has(hostId)) {
      hostGrantGapRecheckScheduled.add(hostId);
      queueMicrotask(() => {
        hostGrantGapRecheckScheduled.delete(hostId);
        reconcileIfNeeded();
      });
    }
  };
}

export function hasCurrentFullHostGrants(hostId: string): boolean {
  const state = getState();
  if (state.hostGrants[hostId] === undefined) return false;
  const pairedVer = validGrantVersion(state.hostGrantVersions?.[hostId]);
  if (pairedVer === null) return false;
  const summaryVer = acpHostGrantSummaryVersionById.get(hostId) ?? 0;
  const listVer = acpHostGrantListVersionById.get(hostId) ?? 0;
  return pairedVer >= summaryVer && listVer >= summaryVer;
}

export function applyLocalHostGrantsPatch(
  hostId: string,
  beforeGrantEvGen: number,
  beforeSession: number,
  updater: (prev: HostGrantView[]) => HostGrantView[],
  opts?: {
    version?: number | null;
    beforeFetchGen?: number;
    targetUserId?: string;
    onRefresh?: (refreshPromise: Promise<HostGrantView[] | null>) => void;
  },
): boolean {
  if (beforeSession !== session()) return false;
  const triggerRefresh = () => {
    const refreshP = refreshHostGrants(hostId);
    if (opts?.onRefresh) opts.onRefresh(refreshP);
    else void refreshP.catch(() => {});
  };
  const version = validGrantVersion(opts?.version);
  if (version !== null) {
    const currentListVer = acpHostGrantListVersionById.get(hostId) ?? 0;
    const currentSummaryVer = acpHostGrantSummaryVersionById.get(hostId) ?? 0;
    const currentExternalSummaryVer = acpHostGrantExternalSummaryVersionById.get(hostId) ?? 0;
    // 若已应用相同或更新版本的完整权威列表（来自 WS 或较新 GET），丢弃较旧/已涵盖的本地写回执；
    // 但该在途请求可能曾被用于解释另一处更高版本缺口，退出前仍须复核是否还有未解释缺口
    if (version <= currentListVer) {
      if (evaluateHostGrantGap(hostId).hasUnexplainedGap) triggerRefresh();
      return false;
    }
    const stateListVer = validGrantVersion(getState().hostGrantVersions?.[hostId]);
    const trackedBaseListVer = hostGrantBaseListVersionByHostId.get(hostId);
    const knownFullListVer = acpHostGrantListVersionById.get(hostId);
    const baseListVer = Math.max(
      knownFullListVer ?? -1,
      stateListVer ?? -1,
      trackedBaseListVer ?? -1,
    );
    if (baseListVer >= 0) {
      hostGrantBaseListVersionByHostId.set(hostId, baseListVer);
    }
    let hasUnexplainedGap = false;
    let hasUnexplainedGapAfter = false;
    let maxLocalVer = version;
    if (baseListVer >= 0) {
      let localVersions = hostGrantLocalPatchVersionsByHostId.get(hostId);
      if (!localVersions) {
        localVersions = new Set<number>();
        hostGrantLocalPatchVersionsByHostId.set(hostId, localVersions);
      }
      localVersions.add(version);
      const gap = evaluateHostGrantGap(hostId, version);
      hasUnexplainedGap = gap.hasUnexplainedGap;
      hasUnexplainedGapAfter = gap.hasUnexplainedGapAfter;
      maxLocalVer = Math.max(version, gap.maxLocalVer);
    }
    if (opts?.targetUserId) {
      const memberVersions = hostGrantMemberVersionByHostId.get(hostId);
      const prevMemberVer = memberVersions?.get(opts.targetUserId) ?? 0;
      // 同一成员已应用更新的本地写回执时，丢弃较旧回执
      if (version <= prevMemberVer) {
        if (hasUnexplainedGap) triggerRefresh();
        return false;
      }
      // 仅当存在更高的外部摘要版本（非并发本地修改其他成员推高）时，无法确认该成员是否被外部改动，触发补拉
      if (version < currentExternalSummaryVer) {
        triggerRefresh();
        return false;
      }
      // 仅当严格位于本次回执之后（version, maxLocalVer] 存在未被在途本地写解释的缺口时，
      // 缺口内的外部修改才可能已覆盖该成员，此时放弃直接覆写并补拉收敛；
      // 若缺口严格早于本次回执（例如先有外部编辑 v2，再有本地 v3、v4），仍应用本地补丁并通过下方 hasUnexplainedGap 触发补拉
      if (hasUnexplainedGapAfter && version < maxLocalVer) {
        recordHostGrantSummaryVersion(hostId, version, undefined, { localPatch: true });
        triggerRefresh();
        return false;
      }
      let perHost = memberVersions;
      if (!perHost) {
        perHost = new Map<string, number>();
        hostGrantMemberVersionByHostId.set(hostId, perHost);
      }
      perHost.set(opts.targetUserId, version);
    } else if (version < currentSummaryVer) {
      // 未指定单成员目标时按宿主级摘要版本判旧，丢弃过期写回执并补拉最新权威列表以收敛
      triggerRefresh();
      return false;
    }
    // 记录摘要版本水位（不推进完整列表水位与外部摘要水位，确保同版本完整 WS/GET 仍可覆盖本地局部补丁，
    // 且并发修改不同成员的写回执不会互相阻塞），同时推进本地写代次以作废已在途的旧 GET
    recordHostGrantSummaryVersion(hostId, version, undefined, { localPatch: true });
    const writeGen = ++hostGrantsFetchGen;
    hostGrantsFetchGenById.set(hostId, writeGen);
    hostGrantsLatestReqGenById.set(hostId, writeGen);
    setState((cur) => {
      const prev = cur.hostGrants[hostId] ?? [];
      const next = updater(prev);
      const nextVersions = { ...(cur.hostGrantVersions ?? {}) };
      delete nextVersions[hostId];
      return {
        hostGrants: { ...cur.hostGrants, [hostId]: next },
        hostGrantVersions: nextVersions,
      };
    });
    // 若 (baseListVer, maxLocalVer] 存在未被在途本地写解释的缺口，仍须补拉完整权威列表以同步缺口内的外部变更
    if (hasUnexplainedGap) {
      triggerRefresh();
    }
    return true;
  } else {
    if ((acpHostGrantEventGenById.get(hostId) ?? 0) > beforeGrantEvGen) {
      if (evaluateHostGrantGap(hostId).hasUnexplainedGap) triggerRefresh();
      return false;
    }
    if (
      opts?.beforeFetchGen !== undefined &&
      (hostGrantsFetchGenById.get(hostId) ?? 0) > opts.beforeFetchGen
    ) {
      // 无版本号旧服务端：写入在途期间已有较新 GET/写入落地，不能盲目用旧写回执改写，触发重拉收敛
      triggerRefresh();
      return false;
    }
  }
  const writeGen = ++hostGrantsFetchGen;
  hostGrantsFetchGenById.set(hostId, writeGen);
  hostGrantsLatestReqGenById.set(hostId, writeGen);
  setState((cur) => {
    const prev = cur.hostGrants[hostId] ?? [];
    const next = updater(prev);
    const nextVersions = { ...(cur.hostGrantVersions ?? {}) };
    delete nextVersions[hostId];
    return {
      hostGrants: { ...cur.hostGrants, [hostId]: next },
      hostGrantVersions: nextVersions,
    };
  });
  if (evaluateHostGrantGap(hostId).hasUnexplainedGap) {
    triggerRefresh();
  }
  return true;
}

export async function refreshHostGrants(
  hostId: string,
  opts?: { isStale?: () => boolean; retriesLeft?: number },
): Promise<HostGrantView[] | null> {
  const sess = session();
  const reqGen = ++hostGrantsFetchGen;
  hostGrantsLatestReqGenById.set(hostId, reqGen);
  const grantEvGen = acpHostGrantEventGenById.get(hostId) ?? 0;
  const listVer = acpHostGrantListVersionById.get(hostId) ?? 0;
  const retriesLeft = opts?.retriesLeft ?? 1;
  let list: HostGrantView[];
  let rawVersion: number | null;
  try {
    ({ grants: list, version: rawVersion } = await acp.listGrantsWithVersion(hostId));
  } catch (e) {
    if (sess !== session() || opts?.isStale?.()) return null;
    if (
      (acpHostGrantListVersionById.get(hostId) ?? 0) > listVer &&
      hasCurrentFullHostGrants(hostId)
    ) {
      return getState().hostGrants[hostId] ?? null;
    }
    throw e;
  }
  if (sess !== session() || opts?.isStale?.()) return null;

  const version = validGrantVersion(rawVersion);
  if (version !== null) {
    const currentListVer = acpHostGrantListVersionById.get(hostId) ?? 0;
    const currentSummaryVer = acpHostGrantSummaryVersionById.get(hostId) ?? 0;
    if (version < currentListVer || version < currentSummaryVer) {
      if (
        currentListVer < currentSummaryVer &&
        retriesLeft > 0 &&
        (hostGrantsLatestReqGenById.get(hostId) ?? 0) === reqGen
      ) {
        return await refreshHostGrants(hostId, { ...opts, retriesLeft: retriesLeft - 1 });
      }
      return null;
    }
    if (version === currentListVer && (hostGrantsFetchGenById.get(hostId) ?? 0) > reqGen) {
      return null;
    }
    acpHostGrantListVersionById.set(hostId, version);
    hostGrantMemberVersionByHostId.delete(hostId);
    hostGrantLocalPatchVersionsByHostId.delete(hostId);
    hostGrantBaseListVersionByHostId.delete(hostId);
    const myId = getState().me?.id;
    const derived = deriveHostGrantFields(list, myId);
    recordHostGrantSummaryVersion(hostId, version, derived.my_role, {
      clearRole: Boolean(myId && !derived.my_role),
    });
    hostGrantsFetchGenById.set(hostId, reqGen);
    setState((cur) => {
      const grantFields = {
        ...deriveHostGrantFields(list, cur.me?.id),
        grant_version: version,
      };
      const acpHosts =
        grantFields.my_role &&
        cur.acpHosts.some(
          (h) => h.id === hostId && (validGrantVersion(h.grant_version) ?? 0) <= version,
        )
          ? cur.acpHosts.map((h) =>
              h.id === hostId && (validGrantVersion(h.grant_version) ?? 0) <= version
                ? { ...h, ...grantFields }
                : h,
            )
          : cur.acpHosts;
      const supervisors =
        grantFields.my_role &&
        (cur.supervisors ?? []).some(
          (sup) => sup.host_id === hostId && (validGrantVersion(sup.grant_version) ?? 0) <= version,
        )
          ? cur.supervisors.map((sup) =>
              sup.host_id === hostId && (validGrantVersion(sup.grant_version) ?? 0) <= version
                ? { ...sup, my_role: grantFields.my_role!, grant_version: version }
                : sup,
            )
          : cur.supervisors;
      return {
        hostGrants: { ...cur.hostGrants, [hostId]: list },
        hostGrantVersions: { ...(cur.hostGrantVersions ?? {}), [hostId]: version },
        ...(acpHosts !== cur.acpHosts ? { acpHosts } : {}),
        ...(supervisors !== cur.supervisors ? { supervisors } : {}),
      };
    });
    return list;
  }

  // 旧服务端未返回 X-Grant-Version：若请求期间到达了 WS host_grants_updated，无法直接判断新旧，
  // 丢弃本次响应并在未被更新请求取代时做有限次重拉以收敛到服务端最新列表
  const wsEvArrived = (acpHostGrantEventGenById.get(hostId) ?? 0) > grantEvGen;
  const listVerAdvanced = (acpHostGrantListVersionById.get(hostId) ?? 0) > listVer;
  const newerApplied = (hostGrantsFetchGenById.get(hostId) ?? 0) > reqGen;
  if (wsEvArrived || listVerAdvanced || newerApplied) {
    const superseded = (hostGrantsLatestReqGenById.get(hostId) ?? 0) > reqGen || newerApplied;
    if (wsEvArrived && !superseded && retriesLeft > 0) {
      void refreshHostGrants(hostId, { ...opts, retriesLeft: retriesLeft - 1 }).catch(() => {});
    }
    return null;
  }
  hostGrantsFetchGenById.set(hostId, reqGen);
  hostGrantMemberVersionByHostId.delete(hostId);
  hostGrantLocalPatchVersionsByHostId.delete(hostId);
  hostGrantBaseListVersionByHostId.delete(hostId);
  setState((cur) => {
    const nextVersions = { ...(cur.hostGrantVersions ?? {}) };
    delete nextVersions[hostId];
    return {
      hostGrants: { ...cur.hostGrants, [hostId]: list },
      hostGrantVersions: nextVersions,
    };
  });
  return list;
}

function retryDegradedOptionalSections(
  degraded: BootstrapOptionalSection[],
  gen: number,
) {
  if (degraded.includes("supervisors") && gen >= appliedGen.supervisors) {
    void refreshSupervisors().catch((e: unknown) => {
      console.warn("bootstrap degraded supervisors retry failed", e);
    });
  }
  if (degraded.includes("acp") && gen >= appliedGen.acp) {
    void refreshAcpBootstrap().catch((e: unknown) => {
      console.warn("bootstrap degraded acp retry failed", e);
    });
  }
}

async function runBootstrapInternal(): Promise<void> {
  const sess = session();
  const gen = ++domainGen;
  const supEvGen = supervisorEventGen;
  const hostEvGen = acpHostEventGen;
  const hostGrantEvGen = acpHostGrantEventGen;
  try {
    const bs = await bootstrap.fetch({ includeAcp: isDesktopShell() });
    if (sess !== session()) return;
    applyBootstrapResult(bs, gen, supEvGen, hostEvGen, hostGrantEvGen);
    if (bs.degraded?.length) {
      retryDegradedOptionalSections(bs.degraded, gen);
    }
  } catch (e: unknown) {
    console.warn("bootstrap failed", e);
  }
}

/** 独立发起一次启动/切账号 bootstrap（不阻塞于 WebSocket 握手） */
export function runBootstrap(): Promise<void> {
  return runBootstrapInternal();
}

async function afterOpen(sock: WebSocket, gen: number) {
  const alive = () =>
    !stopped && gen === wsGen && gen === session() && ws === sock && sock.readyState === WebSocket.OPEN;
  if (!alive()) return;
  // 1. 先立即恢复 WS 队列：重发待发消息并同步已缓存会话的 seq，避免慢目录/慢 bootstrap 延迟待发消息
  const s = getState();
  syncInflight.clear(); // 旧 socket 上的未完成 sync 随连接作废
  for (const conv of new Set([...Object.keys(s.messages), ...syncedSeq.keys()])) {
    const last = syncedSeq.get(conv) ?? contiguousSeq(s.messages[conv] ?? []);
    syncedSeq.set(conv, last);
    sock.send(
      JSON.stringify({
        type: "sync",
        conversation_id: conv,
        last_seq: last,
      }),
    );
    // seq 同步只补新消息；离线期间的编辑/删除/reaction 要靠按 id 回刷缓存补齐
    void refreshCachedMessages(conv, gen);
  }
  flushOutbox();
  // 2. 启动/重连恢复：始终在 WS onopen 之后发起一次全新的 /v1/bootstrap，
  // 补齐启动期 HTTP 与 WS 注册之间的空档（由按域代次保证更新的响应胜出）
  await runBootstrapInternal();
  if (!alive()) return;
  // 即使本次 bootstrap 失败或仅部分成功，只要会话已在 store 中，WS 打开后也要补发待发送的通知已读
  flushNotificationRead();
}

/**
 * 断线恢复第二步：把本地已缓存的 message id 分批（≤100）回读服务端最新状态，
 * 合并正文/墓碑/reaction/回复预览。会话已无权限时清空本地缓存。
 */
async function refreshCachedMessages(convId: string, gen: number) {
  const ids = (getState().messages[convId] ?? [])
    .filter((m) => !m.id.startsWith("client:"))
    .map((m) => m.id);
  for (let i = 0; i < ids.length; i += 100) {
    if (stopped || gen !== wsGen || gen !== session()) return;
    try {
      const p = await msgs.refresh(convId, ids.slice(i, i + 100));
      if (stopped || gen !== wsGen || gen !== session()) return;
      setState((cur) => applyRefreshed(cur, convId, p.messages));
    } catch (e) {
      if (stopped || gen !== wsGen || gen !== session()) return;
      let inaccessible = e instanceof ApiError && e.status === 403;
      if (e instanceof ApiError && e.status === 404) {
        try {
          await convs.detail(convId);
        } catch (detailError) {
          inaccessible = detailError instanceof ApiError && (detailError.status === 403 || detailError.status === 404);
        }
      }
      if (stopped || gen !== wsGen || gen !== session()) return;
      if (inaccessible) setState((cur) => dropConversationCache(cur, convId));
      else if (!(e instanceof ApiError && e.status === 404)) console.warn("message refresh failed", convId, e);
      return;
    }
  }
}

/** 缓存中已确认连续的最高 seq：从最小观测 seq 向上推进，遇到缺口即停（不含乐观消息）。 */
function contiguousSeq(msgs: MessageView[]): number {
  const seqs = msgs
    .filter((m) => !m.id.startsWith("client:"))
    .map((m) => m.seq)
    .sort((a, b) => a - b);
  if (!seqs.length) return 0;
  let w = seqs[0];
  for (const seq of seqs) {
    if (seq > w + 1) break;
    if (seq > w) w = seq;
  }
  return w;
}

/**
 * 实时消息计入连续水位（P1-9）：
 * - seq <= 水位：已覆盖，忽略；
 * - seq == 水位+1 或无基线（水位 0）：推进水位；
 * - seq 跳过水位：有缺口 → 发 sync 从水位处补齐。
 */
function trackIncomingSeq(conv: string, seq: number) {
  let wm = syncedSeq.get(conv);
  if (wm === undefined) {
    wm = contiguousSeq(getState().messages[conv] ?? []);
    syncedSeq.set(conv, wm);
  }
  if (seq <= wm) return;
  if (seq === wm + 1 || wm === 0) {
    syncedSeq.set(conv, seq);
  } else {
    requestSync(conv, wm);
  }
}

/** 从连续水位发起 sync（防抖：同会话只允许一个未完成请求） */
function requestSync(conv: string, lastSeq: number) {
  if (syncInflight.has(conv)) return;
  if (ws?.readyState !== WebSocket.OPEN) return;
  syncInflight.add(conv);
  wsSend({ type: "sync", conversation_id: conv, last_seq: lastSeq });
}

function scheduleReconnect(gen: number) {
  if (stopped || reconnectTimer != null) return;
  const delay = Math.min(15000, 1000 * 2 ** attempts++);
  reconnectTimer = window.setTimeout(() => {
    reconnectTimer = null;
    if (stopped || gen !== wsGen || gen !== session()) return; // P2-7/P1-10：换代后的定时器不动作
    void connect();
  }, delay);
}

/** force_logout reason → 登录页提示文案（V2 P1-5：新增改密/移出设备两类原因） */
export function kickReasonText(reason: string): string {
  switch (reason) {
    case "disabled":
      return "账号已被禁用，请联系管理员";
    case "password_reset":
      return "密码已被管理员重置，请重新登录";
    case "password_changed":
      return "密码已在其他设备修改，请重新登录";
    case "session_revoked":
      return "该设备已被移出登录，请重新登录";
    case "maintenance":
      return "服务器维护中，请稍后重新登录";
    case "restoring":
      return "正在恢复备份，完成后请重新登录";
    default:
      return "登录已失效，请重新登录";
  }
}

function dispatch(f: WsOut) {
  const s = getState();
  switch (f.type) {
    case "presence_init": {
      const online: Record<string, boolean> = {};
      f.online.forEach((u) => (online[u] = true));
      setState({ online });
      break;
    }
    case "presence":
      setState({
        online: { ...s.online, [f.user_id]: f.online },
        // 同步 DM 会话里 peer 的 last_seen_at（聊天头「最后在线」）
        conversations: f.last_seen_at
          ? s.conversations.map((c) =>
              c.peer?.id === f.user_id
                ? { ...c, peer: { ...c.peer, last_seen_at: f.last_seen_at } }
                : c,
            )
          : s.conversations,
      });
      break;
    case "message": {
      const msgWithCid =
        f.client_msg_id && !f.message.client_msg_id
          ? { ...f.message, client_msg_id: f.client_msg_id }
          : f.message;
      onMessage(msgWithCid);
      if (
        f.client_msg_id &&
        msgWithCid.sender_id === s.me?.id &&
        outbox.some((item) => item.clientMsgId === f.client_msg_id && item.convId === msgWithCid.conversation_id)
      ) {
        resolveSend(f.client_msg_id, msgWithCid);
      } else {
        trackIncomingSeq(msgWithCid.conversation_id, msgWithCid.seq);
      }
      // 主管发出正式回复后，自动收起非错误态的瞬态步骤条
      const curAct = getState().supervisorActivity[msgWithCid.conversation_id];
      if (
        curAct &&
        !curAct.is_error &&
        msgWithCid.kind !== "supervisor_approval" &&
        getState().supervisors.some((sup) => sup.bot_user_id === msgWithCid.sender_id)
      ) {
        setState((cur) => clearSupervisorActivity(cur, msgWithCid.conversation_id));
      }
      break;
    }
    case "message_ack": {
      resolveSend(f.client_msg_id, f.message);
      break;
    }
    case "sync_messages": {
      setState((cur) => applySyncMessages(cur, f.conversation_id, f.messages));
      // 服务端按 last_seq 之后连续有序返回 → 本页末尾即新水位
      const lastMsg = f.messages[f.messages.length - 1];
      if (lastMsg) {
        syncedSeq.set(
          f.conversation_id,
          Math.max(syncedSeq.get(f.conversation_id) ?? 0, lastMsg.seq),
        );
      }
      // P2-3：服务端分页（>500 条）→ 按新水位续拉；无 has_more 字段的旧服务端视为完结
      if (f.has_more && lastMsg) {
        syncInflight.delete(f.conversation_id);
        requestSync(f.conversation_id, lastMsg.seq);
      } else {
        syncInflight.delete(f.conversation_id);
      }
      break;
    }
    case "typing":
      setState({
        typing: {
          ...s.typing,
          [f.conversation_id]: { user: f.user, ts: Date.now() },
        },
      });
      break;
    case "read_sync": {
      // P2-4：单调推进——迟到的旧事件不得回退已读位置、清掉新未读
      if (f.seq <= (readSeq.get(f.conversation_id) ?? -1)) break;
      readSeq.set(f.conversation_id, f.seq);
      let incomplete = false;
      setState((cur) => ({
        conversations: cur.conversations.map((c) => {
          if (c.id !== f.conversation_id) return c;
          const unread = Math.min(c.unread_count, Math.max(0, c.last_seq - f.seq));
          const remaining = (cur.messages[c.id] ?? []).filter((m) =>
            !m.id.startsWith("client:") && m.seq > c.last_seq - unread && m.seq <= c.last_seq);
          const complete = remaining.length === unread;
          if (!complete) incomplete = true;
          return { ...c, unread_count: unread, has_mention: unread > 0 &&
            (remaining.some((m) => !m.deleted_at && m.mentions.includes(cur.me?.id ?? "")) || (!complete && c.has_mention)) };
        }),
      }));
      if (incomplete) void refreshCatalogs().catch((e) => console.warn("read refresh failed", e));
      break;
    }
    // 所有生命周期帧都携带完整视图（reactions 已个性化），统一整视图版本合并
    case "message_updated":
    case "message_deleted":
    case "reaction_update":
      setState((cur) => applyUpdatedMessage(cur, f.message));
      break;
    case "preference_updated": {
      // 偏好只发本人连接：直接按 conversation_id 合并；本地不认识该会话时拉目录兜底
      const knownConv = s.conversations.some((c) => c.id === f.conversation_id);
      setState((cur) => applyPrefUpdate(cur, f.conversation_id, f.preference));
      if (!knownConv)
        void refreshCatalogs().catch((e) => console.warn("refresh failed", e));
      break;
    }
    case "invalidate":
      void refreshByWhat(f.what);
      break;
    case "pins_updated":
      window.dispatchEvent(
        new CustomEvent("chat:pins", { detail: f.conversation_id }),
      );
      break;
    case "acp_event":
      if (f.event === "bootstrap_changed") {
        const connGen = wsGen;
        void refreshAcpBootstrap({
          isStale: () => stopped || connGen !== wsGen,
        }).catch(() => {});
      } else if (f.event === "host_grants_updated") {
        const hostId = acpHostEventId(f.data);
        const version = acpHostGrantVersion(f.data);
        if (hostId && version !== null) {
          const prevListVer = acpHostGrantListVersionById.get(hostId) ?? 0;
          const prevSummaryVer = acpHostGrantSummaryVersionById.get(hostId) ?? 0;
          // 丢弃重复/更旧的完整列表，以及严格落后于已知摘要版本的旧列表；
          // 允许尚未应用过的同版本完整列表（version === prevSummaryVer && version > prevListVer）刷新 hostGrants 缓存
          if (version <= prevListVer || version < prevSummaryVer) break;
          acpHostGrantListVersionById.set(hostId, version);
          hostGrantMemberVersionByHostId.delete(hostId);
          hostGrantLocalPatchVersionsByHostId.delete(hostId);
          hostGrantBaseListVersionByHostId.delete(hostId);
          const grants = (f.data as { grants?: HostGrantView[] } | null)?.grants;
          const myId = getState().me?.id;
          const derivedRole = Array.isArray(grants)
            ? deriveHostGrantFields(grants, myId).my_role
            : undefined;
          recordHostGrantSummaryVersion(hostId, version, derivedRole, {
            clearRole: Boolean(Array.isArray(grants) && myId && !derivedRole),
          });
        }
        if (hostId) acpHostGrantEventGenById.set(hostId, ++acpHostGrantEventGen);
        setState((cur) => applyAcpEvent(cur, f.event, f.data));
        if (version === null) {
          // 旧服务端未携带单调版本号时，WS 事件可能乱序到达；拉取权威 HTTP 快照以最终收敛
          const connGen = wsGen;
          void refreshSupervisors({
            isStale: () => stopped || connGen !== wsGen,
          }).catch(() => {});
          if (isDesktopShell() || getState().acpLoaded || getState().acpHosts.length > 0) {
            void refreshAcpBootstrap({
              isStale: () => stopped || connGen !== wsGen,
            }).catch(() => {});
          }
        }
      } else {
        let eventData = f.data;
        let needsAcpHydration = false;
        if (f.event === "host_upserted" || f.event === "host_deleted") {
          const hostId = acpHostEventId(f.data);
          let rawDeletedVer: number | null = null;
          if (f.event === "host_deleted" && hostId) {
            rawDeletedVer =
              f.data && typeof f.data === "object"
                ? validGrantVersion(
                    (f.data as { grant_version?: unknown; version?: unknown }).grant_version ??
                      (f.data as { version?: unknown }).version,
                  )
                : null;
            if (rawDeletedVer !== null) {
              const state = getState();
              const prevHost = state.acpHosts.find((h) => h.id === hostId);
              const prevHostVer = prevHost?.my_role
                ? validGrantVersion(prevHost.grant_version)
                : null;
              const prevSupVer = state.supervisors.reduce<number | null>((best, sup) => {
                if (sup.host_id !== hostId || !sup.my_role) return best;
                const v = validGrantVersion(sup.grant_version);
                return v !== null && (best === null || v > best) ? v : best;
              }, null);
              const knownRoleEntry = acpHostKnownRoleById.get(hostId);
              const knownRoleVer = knownRoleEntry?.role ? knownRoleEntry.version : null;
              const myId = state.me?.id;
              const pairedGrants = state.hostGrants[hostId];
              const pairedGrantsVer =
                myId &&
                Array.isArray(pairedGrants) &&
                pairedGrants.some((g) => g.user.id === myId)
                  ? validGrantVersion(state.hostGrantVersions?.[hostId])
                  : null;
              let knownAccessVer: number | null = null;
              for (const v of [prevHostVer, prevSupVer, knownRoleVer, pairedGrantsVer]) {
                if (v !== null && (knownAccessVer === null || v > knownAccessVer)) {
                  knownAccessVer = v;
                }
              }
              // 仅在更新版本明确确认当前用户仍具访问权时，才忽略迟到的低版本撤权通知，避免隐藏已重新授权的宿主
              if (knownAccessVer !== null && rawDeletedVer < knownAccessVer) {
                break;
              }
            }
          }
          if (f.event === "host_upserted" && f.data && typeof f.data === "object") {
            const host = (f.data as { host?: AcpHost }).host;
            if (host?.id) {
              const incomingVer = validGrantVersion(host.grant_version);
              if (acpHostDeletedVersionById.has(host.id)) {
                const deletedVer = acpHostDeletedVersionById.get(host.id) ?? null;
                if (deletedVer === null || incomingVer === null || incomingVer <= deletedVer) {
                  // 宿主已收到 host_deleted：
                  // - 无版本撤权通知（旧服务端）无法仅凭 WS host_upserted 判断是否早于撤权，须交由新拉取的权威 HTTP 快照确认；
                  // - 有版本撤权通知则丢弃未超过撤权版本水位的迟到 host_upserted，并触发权威 HTTP 确认。
                  const connGen = wsGen;
                  void refreshAcpBootstrap({
                    isStale: () => stopped || connGen !== wsGen,
                  }).catch(() => {});
                  break;
                }
                acpHostDeletedVersionById.delete(host.id);
              }
            }
          }
          const evGen = ++acpHostEventGen;
          if (hostId) acpHostEventGenById.set(hostId, evGen);
          else acpHostGlobalEventGen = evGen;
          if (f.event === "host_deleted" && hostId) {
            acpHostKnownRoleById.delete(hostId);
            hostGrantMemberVersionByHostId.delete(hostId);
            hostGrantLocalPatchVersionsByHostId.delete(hostId);
            hostGrantBaseListVersionByHostId.delete(hostId);
            if (rawDeletedVer !== null) {
              recordHostGrantSummaryVersion(hostId, rawDeletedVer);
              const prevDeleted = acpHostDeletedVersionById.get(hostId);
              const deletedVer = Math.max(
                typeof prevDeleted === "number" ? prevDeleted : 0,
                rawDeletedVer,
              );
              acpHostDeletedVersionById.set(hostId, deletedVer);
            } else {
              acpHostDeletedVersionById.set(hostId, null);
            }
          } else if (f.event === "host_upserted" && f.data && typeof f.data === "object") {
            const host = (f.data as { host?: AcpHost }).host;
            if (host?.id) {
              const incomingVer = validGrantVersion(host.grant_version);
              const knownSummaryVer = acpHostGrantSummaryVersionById.get(host.id);
              if (incomingVer !== null) {
                if (knownSummaryVer !== undefined && incomingVer < knownSummaryVer) {
                  const state = getState();
                  const auth = findAuthoritativeHostGrant(state, host.id, knownSummaryVer);
                  if (auth) {
                    let mergedHost: AcpHost = host;
                    if (!auth.hasFullHostFields) {
                      const prev = state.acpHosts.find((h) => h.id === host.id);
                      const prevVer = validGrantVersion(prev?.grant_version);
                      if (prev && prevVer !== null && prevVer > incomingVer) {
                        mergedHost = {
                          ...host,
                          ...(prev.owner_count !== undefined ? { owner_count: prev.owner_count } : {}),
                          ...(prev.is_team !== undefined ? { is_team: prev.is_team } : {}),
                          grant_version: prevVer,
                        };
                      }
                    }
                    eventData = {
                      ...(f.data as Record<string, unknown>),
                      host: {
                        ...mergedHost,
                        ...(auth.hasMyRole ? { my_role: auth.my_role } : {}),
                        ...(auth.owner_count !== undefined ? { owner_count: auth.owner_count } : {}),
                        ...(auth.is_team !== undefined ? { is_team: auth.is_team } : {}),
                        ...(auth.hasFullHostFields ? { grant_version: auth.grant_version } : {}),
                      },
                    };
                  } else {
                    const prev = state.acpHosts.find((h) => h.id === host.id);
                    if (prev) {
                      eventData = {
                        ...(f.data as Record<string, unknown>),
                        host: {
                          ...host,
                          my_role: prev.my_role,
                          ...(prev.owner_count !== undefined ? { owner_count: prev.owner_count } : {}),
                          ...(prev.is_team !== undefined ? { is_team: prev.is_team } : {}),
                          ...(prev.grant_version !== undefined ? { grant_version: prev.grant_version } : {}),
                        },
                      };
                    }
                  }
                  if (!auth?.hasFullHostFields) {
                    needsAcpHydration = true;
                  }
                } else {
                  recordHostGrantSummaryVersion(host.id, incomingVer, host.my_role);
                }
              }
            }
          }
        }
        if (f.event.startsWith("supervisor_")) {
          if (f.event === "supervisor_upserted" && f.data && typeof f.data === "object") {
            const sup = (f.data as { supervisor?: SupervisorView }).supervisor;
            if (sup?.host_id) {
              const incomingVer = validGrantVersion(sup.grant_version);
              if (acpHostDeletedVersionById.has(sup.host_id)) {
                const deletedVer = acpHostDeletedVersionById.get(sup.host_id) ?? null;
                if (deletedVer === null || incomingVer === null || incomingVer <= deletedVer) {
                  const connGen = wsGen;
                  void refreshSupervisors({
                    isStale: () => stopped || connGen !== wsGen,
                  }).catch(() => {});
                  break;
                }
                acpHostDeletedVersionById.delete(sup.host_id);
              }
              const knownSummaryVer = acpHostGrantSummaryVersionById.get(sup.host_id);
              if (incomingVer !== null) {
                if (knownSummaryVer !== undefined && incomingVer < knownSummaryVer) {
                  const state = getState();
                  const auth = findAuthoritativeHostGrant(state, sup.host_id, knownSummaryVer);
                  if (auth?.hasMyRole) {
                    eventData = {
                      ...(f.data as Record<string, unknown>),
                      supervisor: {
                        ...sup,
                        my_role: auth.my_role as SupervisorView["my_role"],
                        grant_version: auth.grant_version,
                      },
                    };
                  } else {
                    const prev = state.supervisors.find((x) => x.bot_user_id === sup.bot_user_id);
                    if (prev) {
                      eventData = {
                        ...(f.data as Record<string, unknown>),
                        supervisor: {
                          ...sup,
                          my_role: prev.my_role,
                          ...(prev.grant_version !== undefined ? { grant_version: prev.grant_version } : {}),
                        },
                      };
                    }
                  }
                } else {
                  recordHostGrantSummaryVersion(sup.host_id, incomingVer, sup.my_role);
                }
              }
            }
          }
          const evGen = ++supervisorEventGen;
          const supId = supervisorEventId(f.data);
          if (supId) supervisorEventGenById.set(supId, evGen);
          else supervisorGlobalEventGen = evGen;
        }
        setState((cur) => applyAcpEvent(cur, f.event, eventData));
        if (needsAcpHydration) {
          const connGen = wsGen;
          void refreshAcpBootstrap({
            isStale: () => stopped || connGen !== wsGen,
          }).catch(() => {});
        }
      }
      break;
    case "supervisor_activity":
      setState((cur) =>
        applySupervisorActivity(cur, {
          conversation_id: f.conversation_id,
          supervisor_bot_id: f.supervisor_bot_id,
          run_id: f.run_id,
          phase: f.phase,
          label: f.label,
          detail: f.detail ?? null,
          thinking_requested: f.thinking_requested ?? null,
          thinking_actual: f.thinking_actual ?? null,
          is_error: Boolean(f.is_error),
          ts: f.ts || Date.now(),
        }),
      );
      break;
    case "supervisor_approval_updated":
      setState((cur) =>
        applyApprovalUpdated(cur, f.conversation_id, f.message_id, f.approval),
      );
      break;
    case "subagent_stream":
      setState((cur) => applySubagentStreamEvent(cur, f.run_id, f.event, f.host_id));
      break;
    case "force_logout": {
      // 被踢下线（禁用/重置密码/改密/移出设备）：记本服务器的原因 → 停连接 → 回登录页
      sessionStorage.setItem(kickReasonKey(serverScope()), kickReasonText(f.reason));
      stopWs();
      clearSession();
      window.dispatchEvent(new Event("chat:logout"));
      break;
    }
    case "error": {
      // MM2：复用发送被拒（attachment_expired/forbidden/bad_request）→
      // 撤乐观气泡、文字退回草稿、chip 标「附件已过期」，由用户手动重发，绝不自动重发。
      const item = f.client_msg_id ? outbox.find((x) => x.clientMsgId === f.client_msg_id) : undefined;
      if (item?.reuse && REUSE_FAIL_CODES.has(f.code)) {
        takeOutbox(item.clientMsgId);
        const convId = item.convId;
        const content = item.content;
        const attachmentId = item.attachment?.id;
        setState((cur) => dropOptimistic(cur, convId, item.clientMsgId));
        updateDrafts((d) => failReuseSend(d, convId, attachmentId, content));
        // 打开着的会话需要同步 composer 文本态（draft 已改，组件据此回填）
        window.dispatchEvent(new CustomEvent("chat:composer-restore", { detail: { convId } }));
      } else if (f.client_msg_id && PERMANENT_SEND_ERRORS.has(f.code)) {
        markFailed(f.client_msg_id, SEND_ERROR_TEXT[f.code] ?? f.message);
      }
      console.warn("ws error", f.code, f.message);
      break;
    }
  }
}

/** 窗口在前台（可见且有焦点）：只有这时「打开着的会话」才算正在看 */
function inForeground(): boolean {
  return typeof document === "undefined" || (!document.hidden && document.hasFocus());
}

// 回到前台：补报当前打开会话的已读（后台期间不自动已读，未读数与标题才准确）
function readActiveOnReturn() {
  const s = getState();
  if (s.activeConv && isViewing(s, s.activeConv) && inForeground()) openConversation(s.activeConv);
}
if (typeof window !== "undefined") {
  window.addEventListener("focus", readActiveOnReturn);
  document.addEventListener("visibilitychange", readActiveOnReturn);
}

function onMessage(m: MessageView) {
  const known = getState().conversations.some((c) => c.id === m.conversation_id);
  const s = getState();
  const fg = inForeground();
  const isActive = isViewing(s, m.conversation_id) && fg;
  const mine = isOwnMessage(m, s.me?.id);
  setState((cur) => applyLiveMessage(cur, m, fg));
  if (!known) void refreshCatalogs().catch((e) => console.warn("refresh failed", e));
  // 当前打开且在前台的会话收到别人消息 → 上报已读
  if (isActive && !mine) sendRead(m.conversation_id, m.seq);
  // 最小应用内提示：静音会话被抑制（@我 除外）；点击打开会话
  const cur = getState();
  const existed = (s.messages[m.conversation_id] ?? []).some((x) => x.id === m.id)
    || s.conversations.some((c) => c.last_message?.id === m.id);
  if (!existed && shouldNotify(cur, m)) {
    const c = cur.conversations.find((x) => x.id === m.conversation_id);
    const tag = cur.me && m.mentions.includes(cur.me.id) ? "[有人@我] " : "";
    pushToast({
      convId: m.conversation_id,
      title: c ? convTitle(c) : "新消息",
      text: `${tag}${messageLine(m)}`,
    });
  }
  // P1-1 系统通知：窗口不在前台时弹出（与 toast 共用 !existed 去重；开关/权限/静音在内部判定）
  if (!existed) void notifyIncoming(cur, m, openConversation);
}

async function refreshByWhat(what: string) {
  try {
    if (what === "conversations" || what === "friends" || what === "requests") {
      await refreshCatalogs();
    } else if (what === "me") {
      const gen = ++domainGen;
      const sess = session();
      const me = await auth.me();
      if (sess === session() && gen >= appliedGen.me) {
        appliedGen.me = gen;
        setState({ me });
      }
    }
  } catch (e) {
    console.warn("refresh failed", e);
  }
}

/** 服务端以幂等键确认（message_ack 或给发送者的消息广播）：
 * 移出待发队列、按 ack 语义用真身替换乐观气泡。ack 对应条目已不在队列里
 * （如另一标签页清过）也照常并入真身，不丢消息。 */
function resolveSend(clientMsgId: string | null, real: MessageView) {
  const item = takeOutbox(clientMsgId);
  // MM2：复用发送成功 → 摘掉草稿上的「复用附件」chip（一次成功发送才算消耗）
  if (item?.reuse) updateDrafts((d) => clearReuseOnAck(d, item.convId, item.attachment?.id));
  setState((cur) => {
    const merged = { ...cur, ...applySyncMessages(cur, real.conversation_id, [real]) };
    return { ...merged, messages: { ...merged.messages,
      [real.conversation_id]: resolveAck(merged.messages[real.conversation_id] ?? [], clientMsgId, real),
    } };
  });
  trackIncomingSeq(real.conversation_id, real.seq);
}

function scheduleAckWatchdog() {
  if (stopped || ackWatchdog != null) return;
  ackWatchdog = window.setTimeout(() => {
    ackWatchdog = null;
    checkOutboxAcks();
    scheduleAckWatchdog();
  }, ACK_WATCHDOG_MS);
}

/** 超时后按原幂等键重放。仅凭正文或文件名无法判断是哪次发送。 */
function checkOutboxAcks() {
  const sock = ws;
  if (!sock || sock.readyState !== WebSocket.OPEN) return;
  const now = Date.now();
  if (outbox.some((item) =>
    !item.error && item.sentOn === sock && item.sentAt != null && now - item.sentAt >= ACK_TIMEOUT_MS
  )) {
    reconnectNow();
  }
}

function takeOutbox(clientMsgId: string | null): Outgoing | undefined {
  if (!clientMsgId) return;
  const i = outbox.findIndex((item) => item.clientMsgId === clientMsgId);
  if (i < 0) return;
  const [item] = outbox.splice(i, 1);
  saveOutbox();
  return item;
}

function setOptimisticError(item: Outgoing, sendError: string | undefined) {
  const id = `client:${item.clientMsgId}`;
  setState((s) => ({
    messages: {
      ...s.messages,
      [item.convId]: (s.messages[item.convId] ?? []).map((m) =>
        m.id === id ? { ...m, send_error: sendError } : m,
      ),
    },
  }));
}

function markFailed(clientMsgId: string, reason: string) {
  const item = outbox.find((x) => x.clientMsgId === clientMsgId);
  if (!item) return;
  item.error = reason;
  item.sentOn = undefined;
  saveOutbox();
  setOptimisticError(item, reason);
  if (isLocalSupervisorDm(item.convId)) {
    void hostBridge.discardLocalSupervisorMessage(clientMsgId).catch(() => {});
  }
}

/** 失败气泡「重试」：同一 client_msg_id 再发（失败的那次没落库，服务端不会重复） */
export function retrySend(clientMsgId: string) {
  const item = outbox.find((x) => x.clientMsgId === clientMsgId);
  if (!item) return;
  item.error = undefined;
  saveOutbox();
  setOptimisticError(item, undefined);
  flushOutbox();
}

/** 失败气泡「删除」：放弃这条（若关联离线本机主管回复则降级为仅本机） */
export function discardSend(clientMsgId: string) {
  const item = takeOutbox(clientMsgId);
  if (item) {
    setState((s) => dropOptimistic(s, item.convId, clientMsgId));
    if (isLocalSupervisorDm(item.convId)) {
      void hostBridge.discardLocalSupervisorMessage(clientMsgId).catch(() => {});
    }
  }
}

function flushOutbox() {
  if (wsGen !== session() || ws?.readyState !== WebSocket.OPEN) return;
  for (const item of outbox) {
    if (item.sentOn === ws || item.error) continue;
    ws.send(
      JSON.stringify({
        type: "send_message",
        conversation_id: item.convId,
        client_msg_id: item.clientMsgId,
        content: item.content,
        ...(item.reuse
          ? { reuse_attachment_id: item.attachment?.id } // MM2：撤回件复用（服务端校验上传者/TTL）
          : { attachment_id: item.attachment?.id }),
        reply_to_id: item.replyToId,
        ...(item.kind ? { kind: item.kind } : {}),
      }),
    );
    item.sentOn = ws;
    item.sentAt = Date.now();
  }
}

// ---------- 发送 ----------
export function wsSend(obj: unknown) {
  if (wsGen === session() && ws?.readyState === WebSocket.OPEN) ws.send(JSON.stringify(obj));
}

// ---------- ACP / 子代理按需订阅（引用计数 + 断线重连自动续订） ----------
const acpSubCounts = new Map<string, number>();
const subagentSubs = new Map<string, { hostId: string; runId: string; afterSeq?: number; count: number }>();

function flushAcpSubscriptions(sock: WebSocket) {
  for (const sessionId of acpSubCounts.keys()) {
    try {
      sock.send(JSON.stringify({ type: "acp_subscribe", session_id: sessionId }));
    } catch {}
  }
  for (const sub of subagentSubs.values()) {
    try {
      sock.send(
        JSON.stringify({
          type: "subagent_subscribe",
          host_id: sub.hostId,
          run_id: sub.runId,
          ...(sub.afterSeq != null ? { after_seq: sub.afterSeq } : {}),
        }),
      );
    } catch {}
  }
}

export function subscribeSubagentRun(hostId: string, runId: string, afterSeq?: number) {
  if (!hostId || !runId) return;
  const key = `${hostId}:${runId}`;
  const prev = subagentSubs.get(key);
  if (prev) {
    prev.count += 1;
    if (afterSeq != null) prev.afterSeq = afterSeq;
    return;
  }
  subagentSubs.set(key, { hostId, runId, afterSeq, count: 1 });
  wsSend({
    type: "subagent_subscribe",
    host_id: hostId,
    run_id: runId,
    ...(afterSeq != null ? { after_seq: afterSeq } : {}),
  });
}

export function unsubscribeSubagentRun(hostId: string, runId: string) {
  if (!hostId || !runId) return;
  const key = `${hostId}:${runId}`;
  const prev = subagentSubs.get(key);
  if (!prev) return;
  if (prev.count <= 1) {
    subagentSubs.delete(key);
    wsSend({ type: "subagent_unsubscribe", host_id: hostId, run_id: runId });
  } else {
    prev.count -= 1;
  }
}

export function subscribeAcpSession(sessionId: string) {
  if (!sessionId) return;
  const prev = acpSubCounts.get(sessionId) ?? 0;
  acpSubCounts.set(sessionId, prev + 1);
  if (prev === 0) wsSend({ type: "acp_subscribe", session_id: sessionId });
}

export function unsubscribeAcpSession(sessionId: string) {
  if (!sessionId) return;
  const prev = acpSubCounts.get(sessionId) ?? 0;
  if (prev <= 1) {
    acpSubCounts.delete(sessionId);
    if (prev === 1) wsSend({ type: "acp_unsubscribe", session_id: sessionId });
  } else {
    acpSubCounts.set(sessionId, prev - 1);
  }
}

export function sendChat(
  convId: string,
  content: string,
  attachment?: AttachmentView,
  replyTo?: MessageView,
  reuse?: boolean,
): string | undefined {
  const clientMsgId = newClientId();
  const me = getState().me;
  if (!me) return undefined;
  // MM2 fix3：复用发送的乐观附件打上 recalled 标——id 是撤回保留原件，
  // 公共 /v1/files/{id} 已 404，气泡只能渲染 chip 已取回的 object URL。
  const optimisticAtt =
    attachment && reuse ? { ...attachment, recalled: true } : attachment;
  const optimistic: MessageView = {
    id: `client:${clientMsgId}`,
    conversation_id: convId,
    seq: Number.MAX_SAFE_INTEGER - Math.floor(Math.random() * 1e6),
    sender_id: me.id,
    sender_username: me.username,
    sender_name: me.display_name,
    content:
      content ||
      (optimisticAtt
        ? optimisticAtt.duration_ms != null
          ? "[语音]"
          : optimisticAtt.mime.startsWith("image/")
            ? "[图片]"
            : `[文件] ${optimisticAtt.file_name}`
        : ""),
    kind: optimisticAtt
      ? optimisticAtt.duration_ms != null
        ? "audio"
        : optimisticAtt.mime.startsWith("image/")
          ? "image"
          : "file"
      : "text",
    attachment: optimisticAtt ?? null,
    mentions: [],
    reply_to_id: replyTo?.id ?? null,
    reply_to_preview: replyTo ? replyPreview(replyTo) : null,
    edited_at: null,
    edit_version: 0,
    deleted_at: null,
    reactions: [],
    created_at: new Date().toISOString(),
  };
  outbox.push({
    convId,
    clientMsgId,
    content,
    attachment,
    reuse,
    replyToId: replyTo?.id,
    optimistic,
  });
  saveOutbox();
  setState((s) => ({
    messages: {
      ...s.messages,
      [convId]: [...(s.messages[convId] ?? []), optimistic],
    },
  }));
  flushOutbox();
  // Host-First 回声驱动同步：桌面端给本机主管发纯文本私聊时，同时经 IPC 立即本地唤醒（离线可用；零新发信字段）
  if (!attachment && content.trim() && isLocalSupervisorDm(convId)) {
    const serverReplyId =
      replyTo && !replyTo.id.startsWith("client:") && !replyTo.id.startsWith("local:")
        ? replyTo.id
        : null;
    void hostBridge
      .sendLocalSupervisorMessage({
        conversationId: convId,
        clientMsgId,
        content,
        senderUserId: me.id,
        senderName: me.display_name,
        replyToId: serverReplyId,
      })
      .catch((e) => {
        console.warn("local supervisor wake failed, relying on server relay", e);
      });
  }
  return clientMsgId;
}

/** 发送 Meeting Card（kind=meeting）；content 为可加入的绝对 URL。遗留纯文本会议链接仍走 sendChat。 */
export function sendMeeting(convId: string, url: string): string | undefined {
  const clientMsgId = newClientId();
  const me = getState().me;
  if (!me) return undefined;
  const optimistic: MessageView = {
    id: `client:${clientMsgId}`,
    conversation_id: convId,
    seq: Number.MAX_SAFE_INTEGER - Math.floor(Math.random() * 1e6),
    sender_id: me.id,
    sender_username: me.username,
    sender_name: me.display_name,
    content: url,
    kind: "meeting",
    attachment: null,
    mentions: [],
    reply_to_id: null,
    reply_to_preview: null,
    edited_at: null,
    edit_version: 0,
    deleted_at: null,
    reactions: [],
    created_at: new Date().toISOString(),
  };
  outbox.push({
    convId,
    clientMsgId,
    content: url,
    kind: "meeting",
    optimistic,
  });
  saveOutbox();
  setState((s) => ({
    messages: {
      ...s.messages,
      [convId]: [...(s.messages[convId] ?? []), optimistic],
    },
  }));
  flushOutbox();
  return clientMsgId;
}

export function sendTyping(convId: string) {
  wsSend({ type: "typing", conversation_id: convId });
}

export function sendRead(convId: string, seq: number) {
  wsSend({ type: "read", conversation_id: convId, seq });
}

/**
 * 退出群聊：成功后本地立刻摘除该会话（不回拉 detail——已非成员只会 403）。
 * 「已非成员」错误（重复退出/别处已退）同样收口，返回 "already_left" 让界面给中文提示。
 */
export async function leaveGroup(convId: string): Promise<"left" | "already_left"> {
  let already = false;
  try {
    await convs.leave(convId);
  } catch (e) {
    if (!(e instanceof ApiError && e.code === "not_member")) throw e;
    already = true;
  }
  // 已退出的会话不再参与 seq 同步/回刷：水位与在途 sync 一并作废
  syncedSeq.delete(convId);
  readSeq.delete(convId);
  syncInflight.delete(convId);
  setState((s) => applyGroupLeft(s, convId));
  return already ? "already_left" : "left";
}

/**
 * 打开会话：切到聊天页、上报已读、本地清未读；
 * 归档会话被主动打开时即取消本人归档（§8.3，新普通消息不自动恢复）。
 */
export function openConversation(id: string) {
  const c = getState().conversations.find((x) => x.id === id);
  setState({ activeConv: id, tab: "chats" });
  markConversationRead(c);
}

export function openConversationFromNotification(id: string) {
  setState({ activeConv: id, tab: "chats" });
  pendingNotificationRead = { id, session: session() };
  flushNotificationRead();
}

function flushNotificationRead() {
  const pending = pendingNotificationRead;
  if (!pending) return;
  const s = getState();
  if (pending.session !== session() || !isViewing(s, pending.id)) {
    pendingNotificationRead = null;
    return;
  }
  if (!s.friendsLoaded || !s.wsReady || wsGen !== pending.session || ws?.readyState !== WebSocket.OPEN) return;
  const c = s.conversations.find((x) => x.id === pending.id);
  if (!c) return;
  pendingNotificationRead = null;
  markConversationRead(c);
}

function markConversationRead(c: ConversationView | undefined) {
  if (!c || c.unread_count <= 0 || c.last_seq <= 0) return;
  sendRead(c.id, c.last_seq);
  setState((cur) => ({
    conversations: cur.conversations.map((x) =>
      x.id === c.id ? { ...x, unread_count: 0, has_mention: false } : x,
    ),
  }));
}
