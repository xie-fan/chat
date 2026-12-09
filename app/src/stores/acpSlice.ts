import type { StateCreator } from "zustand";
import type {
  AcpActivityPhase,
  AcpActivityState,
  AcpAgent,
  AcpBootstrap,
  AcpHost,
  AcpSession,
  AcpSessionTurnsPage,
  AcpSettings,
  AcpTurn,
  AcpUsageStats,
  AcpWorkspace,
} from "../types";

export interface AcpState {
  /** ACP Agent 工作区状态 */
  acpSettings: AcpSettings;
  acpHosts: AcpHost[];
  acpAgents: AcpAgent[];
  acpWorkspaces: AcpWorkspace[];
  acpSessions: AcpSession[];
  acpLoaded: boolean;
  acpActivity: Record<string, AcpActivityState>;
  activeAcpHostId: string | null;
  activeAcpWorkspaceId: string | null;
  activeAcpSessionId: string | null;
  /** 懒加载过的 ACP 会话 id（避免重复拉全量 turns） */
  acpTurnsLoaded: Record<string, boolean>;
}

export const initialAcpState = (): AcpState => ({
  acpSettings: { default_permission: "auto_read" },
  acpHosts: [],
  acpAgents: [],
  acpWorkspaces: [],
  acpSessions: [],
  acpLoaded: false,
  acpActivity: {},
  activeAcpHostId: null,
  activeAcpWorkspaceId: null,
  activeAcpSessionId: null,
  acpTurnsLoaded: {},
});

export function createAcpSlice<S extends AcpState>(): StateCreator<S, [], [], AcpState> {
  return () => initialAcpState();
}

// ---------- ACP Workspace 状态归并与选择器 ----------

export function pendingAcpApprovalsCount(sessions: AcpSession[]): number {
  let n = 0;
  for (const s of sessions) {
    for (const t of s.turns ?? []) {
      if (t.role === "permission" && t.status === "pending") n++;
    }
  }
  return n;
}

export function reconcileAcpSelection(
  cur: Pick<
    AcpState,
    | "acpHosts"
    | "acpWorkspaces"
    | "acpSessions"
    | "activeAcpHostId"
    | "activeAcpWorkspaceId"
    | "activeAcpSessionId"
  >,
): Pick<AcpState, "activeAcpHostId" | "activeAcpWorkspaceId" | "activeAcpSessionId"> {
  const hostId =
    cur.acpHosts.find((h) => h.id === cur.activeAcpHostId)?.id ??
    cur.acpHosts.find((h) => h.online)?.id ??
    cur.acpHosts[0]?.id ??
    null;

  const hostWorkspaces = hostId
    ? cur.acpWorkspaces.filter((w) => w.host_id === hostId)
    : cur.acpWorkspaces;

  const currentSess = cur.acpSessions.find((s) => s.id === cur.activeAcpSessionId) ?? null;
  let wsId: string | null =
    hostWorkspaces.find((w) => w.id === cur.activeAcpWorkspaceId)?.id ??
    (currentSess ? hostWorkspaces.find((w) => w.id === currentSess.workspace_id)?.id : undefined) ??
    hostWorkspaces[0]?.id ??
    null;

  const sessInWs = wsId ? cur.acpSessions.filter((s) => s.workspace_id === wsId) : [];
  let sessId: string | null =
    sessInWs.find((s) => s.id === cur.activeAcpSessionId)?.id ?? sessInWs[0]?.id ?? null;

  // 若选中的会话不属于当前 host 的第一个目录，优先保住同 host 下有会话的目录
  if (!sessId && hostWorkspaces.length > 0) {
    const withSess = hostWorkspaces.find((w) =>
      cur.acpSessions.some((s) => s.workspace_id === w.id),
    );
    if (withSess) {
      wsId = withSess.id;
      sessId = cur.acpSessions.find((s) => s.workspace_id === wsId)?.id ?? null;
    }
  }

  return {
    activeAcpHostId: hostId,
    activeAcpWorkspaceId: wsId,
    activeAcpSessionId: sessId,
  };
}

const VALID_ACTIVITY_PHASES = new Set<AcpActivityPhase>([
  "connecting",
  "thinking",
  "tooling",
  "responding",
  "waiting_permission",
  "compacting",
  "retrying",
  "idle",
]);

function normalizeActivityUsage(raw: unknown): AcpUsageStats | undefined {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return undefined;
  const obj = raw as Record<string, unknown>;
  const u: AcpUsageStats = {};
  let hasAny = false;
  for (const key of [
    "input_tokens",
    "output_tokens",
    "cache_read",
    "total_tokens",
    "context_used",
    "context_size",
  ] as const) {
    const val = obj[key];
    if (typeof val === "number" && Number.isFinite(val)) {
      u[key] = val;
      hasAny = true;
    }
  }
  return hasAny ? u : undefined;
}

function pruneAcpActivity(
  cur: Record<string, AcpActivityState>,
  sessions: AcpSession[],
): Record<string, AcpActivityState> {
  const keep = new Set(sessions.map((s) => s.id));
  let changed = false;
  const next: Record<string, AcpActivityState> = {};
  for (const [id, act] of Object.entries(cur)) {
    if (keep.has(id)) next[id] = act;
    else changed = true;
  }
  return changed ? next : cur;
}

function settleInactiveActivity(
  cur: Record<string, AcpActivityState>,
  sess: AcpSession,
): Record<string, AcpActivityState> | undefined {
  if (sess.running) return undefined;
  const prev = cur[sess.id];
  if (!prev || prev.phase === "idle") return undefined;
  const next = { ...cur };
  if (prev.usage) {
    next[sess.id] = {
      ...prev,
      phase: "idle",
      detail: "",
      updatedAt: Date.now(),
    };
  } else {
    delete next[sess.id];
  }
  return next;
}

function upsertById<T extends { id: string }>(list: T[], item: T, append = true): T[] {
  const idx = list.findIndex((x) => x.id === item.id);
  if (idx >= 0) {
    const next = [...list];
    next[idx] = item;
    return next;
  }
  return append ? [...list, item] : [item, ...list];
}

export function applyAcpBootstrap(
  s: Pick<
    AcpState,
    "acpActivity" | "activeAcpHostId" | "activeAcpWorkspaceId" | "activeAcpSessionId"
  >,
  bs: AcpBootstrap,
): Partial<AcpState> {
  const acpSessions = bs.sessions;
  const pruned = pruneAcpActivity(s.acpActivity, acpSessions);
  let acpActivity = pruned;
  const sessById = new Map(acpSessions.map((x) => [x.id, x]));
  for (const [id, act] of Object.entries(pruned)) {
    const sess = sessById.get(id);
    if (sess && !sess.running && act.phase !== "idle") {
      const settled = settleInactiveActivity(acpActivity, sess);
      if (settled) acpActivity = settled;
    }
  }
  const nextBase = {
    acpSettings: bs.settings,
    acpHosts: bs.hosts,
    acpAgents: bs.agents,
    acpWorkspaces: bs.workspaces,
    acpSessions,
    acpLoaded: true,
    acpActivity,
    activeAcpHostId: s.activeAcpHostId,
    activeAcpWorkspaceId: s.activeAcpWorkspaceId,
    activeAcpSessionId: s.activeAcpSessionId,
  };
  return {
    ...nextBase,
    ...reconcileAcpSelection(nextBase),
  };
}

export function mergeSessionTurns(
  s: Pick<AcpState, "acpSessions" | "acpTurnsLoaded">,
  page: AcpSessionTurnsPage,
): Partial<AcpState> {
  const incoming = page.session;
  const prev = s.acpSessions.find((x) => x.id === incoming.id);
  const byId = new Map<string, AcpTurn>();
  for (const t of prev?.turns ?? []) byId.set(t.id, t);
  for (const t of page.turns) byId.set(t.id, t);
  const turns = Array.from(byId.values()).sort((a, b) => a.seq - b.seq);
  const merged: AcpSession = { ...prev, ...incoming, turns };
  return {
    acpSessions: upsertById(s.acpSessions, merged, false),
    acpTurnsLoaded: { ...s.acpTurnsLoaded, [incoming.id]: true },
  };
}

export function applyAcpOnlyEvent(
  s: AcpState,
  event: string,
  data: Record<string, unknown>,
): Partial<AcpState> {
  switch (event) {
    case "settings_updated": {
      const settings = data.settings as AcpSettings | undefined;
      return settings ? { acpSettings: settings } : {};
    }
    case "host_upserted": {
      const host = data.host as AcpHost | undefined;
      if (!host) return {};
      const prev = s.acpHosts.find((h) => h.id === host.id);
      let mergedHost = host;
      if (
        prev &&
        typeof prev.grant_version === "number" &&
        typeof host.grant_version === "number" &&
        prev.grant_version > host.grant_version
      ) {
        mergedHost = {
          ...host,
          my_role: prev.my_role,
          ...(prev.owner_count !== undefined ? { owner_count: prev.owner_count } : {}),
          ...(prev.is_team !== undefined ? { is_team: prev.is_team } : {}),
          grant_version: prev.grant_version,
        };
      }
      const acpHosts = upsertById(s.acpHosts, mergedHost);
      return {
        acpHosts,
        ...reconcileAcpSelection({ ...s, acpHosts }),
      };
    }
    case "host_deleted": {
      const hostId = String(data.host_id ?? "");
      const acpHosts = s.acpHosts.filter((h) => h.id !== hostId);
      const removedWsIds = new Set(
        s.acpWorkspaces.filter((w) => w.host_id === hostId).map((w) => w.id),
      );
      const acpWorkspaces = s.acpWorkspaces.filter((w) => w.host_id !== hostId);
      const acpAgents = s.acpAgents.filter((a) => a.host_id !== hostId);
      const acpSessions = s.acpSessions.filter((x) => !removedWsIds.has(x.workspace_id));
      const acpActivity = pruneAcpActivity(s.acpActivity, acpSessions);
      return {
        acpHosts,
        acpAgents,
        acpWorkspaces,
        acpSessions,
        ...(acpActivity !== s.acpActivity ? { acpActivity } : {}),
        ...reconcileAcpSelection({
          ...s,
          acpHosts,
          acpWorkspaces,
          acpSessions,
        }),
      };
    }
    case "agent_upserted": {
      const agent = data.agent as AcpAgent | undefined;
      if (!agent) return {};
      return { acpAgents: upsertById(s.acpAgents, agent) };
    }
    case "agent_deleted": {
      const agentId = String(data.agent_id ?? "");
      const acpAgents = s.acpAgents.filter((a) => a.id !== agentId);
      const acpSessions = s.acpSessions.filter((x) => x.agent_id !== agentId);
      const acpActivity = pruneAcpActivity(s.acpActivity, acpSessions);
      return {
        acpAgents,
        acpSessions,
        ...(acpActivity !== s.acpActivity ? { acpActivity } : {}),
        ...reconcileAcpSelection({ ...s, acpSessions }),
      };
    }
    case "workspace_upserted": {
      const ws = data.workspace as AcpWorkspace | undefined;
      if (!ws) return {};
      const acpWorkspaces = upsertById(s.acpWorkspaces, ws, false);
      return {
        acpWorkspaces,
        ...reconcileAcpSelection({ ...s, acpWorkspaces }),
      };
    }
    case "workspace_deleted": {
      const wsId = String(data.workspace_id ?? "");
      const acpWorkspaces = s.acpWorkspaces.filter((w) => w.id !== wsId);
      const acpSessions = s.acpSessions.filter((x) => x.workspace_id !== wsId);
      const acpActivity = pruneAcpActivity(s.acpActivity, acpSessions);
      return {
        acpWorkspaces,
        acpSessions,
        ...(acpActivity !== s.acpActivity ? { acpActivity } : {}),
        ...reconcileAcpSelection({ ...s, acpWorkspaces, acpSessions }),
      };
    }
    case "session_upserted": {
      const incoming = data.session as AcpSession | undefined;
      if (!incoming) return {};
      const prev = s.acpSessions.find((x) => x.id === incoming.id);
      const merged: AcpSession = {
        ...incoming,
        turns: incoming.turns ?? prev?.turns,
      };
      const acpSessions = upsertById(s.acpSessions, merged, false);
      const settledActivity = settleInactiveActivity(s.acpActivity, merged);
      return {
        acpSessions,
        ...(settledActivity ? { acpActivity: settledActivity } : {}),
        ...reconcileAcpSelection({ ...s, acpSessions }),
      };
    }
    case "session_deleted": {
      const sessId = String(data.session_id ?? "");
      const acpSessions = s.acpSessions.filter((x) => x.id !== sessId);
      const acpActivity = pruneAcpActivity(s.acpActivity, acpSessions);
      return {
        acpSessions,
        ...(acpActivity !== s.acpActivity ? { acpActivity } : {}),
        ...reconcileAcpSelection({ ...s, acpSessions }),
      };
    }
    case "turn_upserted": {
      const sessId = String(data.session_id ?? "");
      const turn = data.turn as AcpTurn | undefined;
      if (!sessId || !turn) return {};
      const acpSessions = s.acpSessions.map((sess) => {
        if (sess.id !== sessId) return sess;
        const turns = upsertById(sess.turns ?? [], turn);
        turns.sort((a, b) => a.seq - b.seq);
        return { ...sess, turns };
      });
      return { acpSessions };
    }
    case "session_activity": {
      const sessId = String(data.session_id ?? "");
      if (!sessId) return {};
      const rawPhase = String(data.phase ?? "idle").trim() as AcpActivityPhase;
      const phase: AcpActivityPhase = VALID_ACTIVITY_PHASES.has(rawPhase) ? rawPhase : "idle";
      const detail = String(data.detail ?? "").trim();
      const incomingUsage = normalizeActivityUsage(data.usage);
      const prev = s.acpActivity[sessId];
      const now = Date.now();
      if (phase === "idle") {
        if (!prev && !incomingUsage) return {};
        const mergedUsage = incomingUsage
          ? { ...(prev?.usage ?? {}), ...incomingUsage }
          : prev?.usage;
        const next = { ...s.acpActivity };
        if (mergedUsage) {
          next[sessId] = {
            phase: "idle",
            detail: "",
            startedAt: prev?.startedAt ?? now,
            updatedAt: now,
            usage: mergedUsage,
          };
        } else {
          delete next[sessId];
        }
        return { acpActivity: next };
      }
      const wasActive = prev && prev.phase !== "idle";
      const nextUsage = incomingUsage
        ? { ...(prev?.usage ?? {}), ...incomingUsage }
        : prev?.usage;
      return {
        acpActivity: {
          ...s.acpActivity,
          [sessId]: {
            phase,
            detail,
            startedAt: wasActive ? prev.startedAt : now,
            updatedAt: now,
            ...(nextUsage ? { usage: nextUsage } : {}),
          },
        },
      };
    }
    default:
      return {};
  }
}
