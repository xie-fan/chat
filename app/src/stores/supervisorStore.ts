import type {
  AcpTurn,
  BrainEventView,
  BrainRunView,
  DirectSessionView,
  HostGrantView,
  LocalAgent,
  LocalProject,
  ModelProfile,
  PendingReplyView,
  ScanRoot,
  SubagentIdentity,
  SubagentRunView,
  SupervisorActivityState,
  SupervisorApprovalView,
  SupervisorView,
} from "../types";
import { createStore } from "./createStore";

/** Bounded eviction caps for turn maps (matching brainEvents' 400-item per-run cap). */
export const MAX_SUBAGENT_TURN_RUNS = 50;
export const MAX_TURNS_PER_SUBAGENT = 400;
export const MAX_DIRECT_TURN_SESSIONS = 30;
export const MAX_TURNS_PER_DIRECT_SESSION = 400;

export interface SupervisorState {
  /** Machine Supervisor Agent (ADR-003 Host-First) */
  supervisors: SupervisorView[];
  hostGrants: Record<string, HostGrantView[]>;
  localAgents: LocalAgent[];
  modelProfiles: ModelProfile[];
  subagentIdentities: SubagentIdentity[];
  localProjects: LocalProject[];
  scanRoots: ScanRoot[];
  subagentRuns: SubagentRunView[];
  subagentTurns: Record<string, AcpTurn[]>;
  brainRuns: BrainRunView[];
  brainEvents: Record<string, BrainEventView[]>;
  supervisorActivity: Record<string, SupervisorActivityState>;
  localPendingReplies: Record<string, PendingReplyView[]>;
  localApprovals: Record<string, SupervisorApprovalView[]>;
  directSessions: DirectSessionView[];
  directTurns: Record<string, AcpTurn[]>;
}

const initialSupervisorState = (): SupervisorState => ({
  supervisors: [],
  hostGrants: {},
  localAgents: [],
  modelProfiles: [],
  subagentIdentities: [],
  localProjects: [],
  scanRoots: [],
  subagentRuns: [],
  subagentTurns: {},
  brainRuns: [],
  brainEvents: {},
  supervisorActivity: {},
  localPendingReplies: {},
  localApprovals: {},
  directSessions: [],
  directTurns: {},
});

const subagentTurnRecency: string[] = [];
const directTurnRecency: string[] = [];

function touchRecency(order: string[], key: string) {
  const idx = order.indexOf(key);
  if (idx >= 0) order.splice(idx, 1);
  order.push(key);
}

/**
 * Enforce deterministic size bounds on a `Record<string, AcpTurn[]>`:
 * - Caps each entry to the latest `maxPerKey` turns.
 * - Evicts least-recently-updated keys when total keys exceed `maxKeys`.
 */
export function enforceTurnMapCap(
  map: Record<string, AcpTurn[]>,
  maxKeys: number,
  maxPerKey: number,
  recency?: string[],
): Record<string, AcpTurn[]> {
  let next = map;
  const keys = Object.keys(map);
  for (const id of keys) {
    const list = map[id];
    if (list && list.length > maxPerKey) {
      if (next === map) next = { ...map };
      next[id] = list.slice(-maxPerKey);
    }
  }
  const currentKeys = Object.keys(next);
  if (currentKeys.length > maxKeys) {
    if (next === map) next = { ...map };
    const order = recency ? [...recency] : [...currentKeys];
    const keySet = new Set(currentKeys);
    const filteredOrder = order.filter((k) => keySet.has(k));
    for (const k of currentKeys) {
      if (!filteredOrder.includes(k)) filteredOrder.push(k);
    }
    const overflow = currentKeys.length - maxKeys;
    for (let i = 0; i < overflow && i < filteredOrder.length; i++) {
      delete next[filteredOrder[i]];
    }
    if (recency) {
      for (let i = recency.length - 1; i >= 0; i--) {
        if (!(recency[i] in next)) recency.splice(i, 1);
      }
    }
  }
  return next;
}

export const supervisorStore = createStore<SupervisorState>(initialSupervisorState, {
  transformPatch: (prev, patch) => {
    let nextPatch = patch;
    if (patch.subagentTurns !== undefined) {
      for (const id of Object.keys(patch.subagentTurns)) {
        if (patch.subagentTurns[id] !== prev.subagentTurns[id]) {
          touchRecency(subagentTurnRecency, id);
        }
      }
      const capped = enforceTurnMapCap(
        patch.subagentTurns,
        MAX_SUBAGENT_TURN_RUNS,
        MAX_TURNS_PER_SUBAGENT,
        subagentTurnRecency,
      );
      if (capped !== patch.subagentTurns) {
        nextPatch = { ...nextPatch, subagentTurns: capped };
      }
    }
    if (patch.directTurns !== undefined) {
      for (const id of Object.keys(patch.directTurns)) {
        if (patch.directTurns[id] !== prev.directTurns[id]) {
          touchRecency(directTurnRecency, id);
        }
      }
      const capped = enforceTurnMapCap(
        patch.directTurns,
        MAX_DIRECT_TURN_SESSIONS,
        MAX_TURNS_PER_DIRECT_SESSION,
        directTurnRecency,
      );
      if (capped !== patch.directTurns) {
        nextPatch = { ...nextPatch, directTurns: capped };
      }
    }
    return nextPatch;
  },
  onReset: () => {
    subagentTurnRecency.length = 0;
    directTurnRecency.length = 0;
  },
});

export const useSupervisorStore = supervisorStore.useStore;

// ---------- Supervisor 领域纯函数 ----------

export function upsertById<T extends { id: string }>(list: T[], item: T, append = true): T[] {
  const idx = list.findIndex((x) => x.id === item.id);
  if (idx >= 0) {
    const next = [...list];
    next[idx] = item;
    return next;
  }
  return append ? [...list, item] : [item, ...list];
}

export function upsertSupervisor(
  list: SupervisorView[],
  item: SupervisorView,
): SupervisorView[] {
  const idx = list.findIndex((x) => x.bot_user_id === item.bot_user_id);
  if (idx >= 0) {
    const next = [...list];
    next[idx] = item;
    return next;
  }
  return [item, ...list];
}

export function applySupervisorActivity(
  s: Pick<SupervisorState, "supervisorActivity">,
  act: SupervisorActivityState,
): Partial<SupervisorState> {
  const convId = act.conversation_id;
  if (!convId) return {};
  if (act.phase === "idle" || act.phase === "done") {
    const prev = s.supervisorActivity[convId];
    if (!prev) return {};
    // 保留错误态直到用户关闭或下一轮开始
    if (prev.is_error && act.run_id && prev.run_id === act.run_id && !act.is_error) {
      return {};
    }
    const next = { ...s.supervisorActivity };
    delete next[convId];
    return { supervisorActivity: next };
  }
  return {
    supervisorActivity: {
      ...s.supervisorActivity,
      [convId]: { ...act, ts: act.ts || Date.now() },
    },
  };
}

export function clearSupervisorActivity(
  s: Pick<SupervisorState, "supervisorActivity">,
  convId: string,
): Partial<SupervisorState> {
  if (!s.supervisorActivity[convId]) return {};
  const next = { ...s.supervisorActivity };
  delete next[convId];
  return { supervisorActivity: next };
}

export function applySubagentStreamEvent(
  s: Pick<SupervisorState, "subagentTurns" | "subagentRuns">,
  runId: string,
  rawEvent: unknown,
): Partial<SupervisorState> {
  if (!runId || !rawEvent || typeof rawEvent !== "object") return {};
  const ev = rawEvent as Record<string, unknown>;
  const items: Record<string, unknown>[] = Array.isArray(ev.batch)
    ? ev.batch.filter((x): x is Record<string, unknown> => !!x && typeof x === "object")
    : [ev];
  let curTurns = s.subagentTurns[runId] ?? [];
  let turnsChanged = false;
  let curRuns = s.subagentRuns;
  let runsChanged = false;
  for (const item of items) {
    const turn = (item.turn ?? (item.role && item.id ? item : null)) as AcpTurn | null;
    if (turn && typeof turn.id === "string") {
      curTurns = upsertById(curTurns, turn);
      turnsChanged = true;
    }
    const run = item.run as SubagentRunView | undefined;
    if (run && typeof run.id === "string") {
      curRuns = upsertById(curRuns, run, false);
      runsChanged = true;
    }
  }
  const patch: Partial<SupervisorState> = {};
  if (turnsChanged) {
    const sorted = [...curTurns].sort((a, b) => a.seq - b.seq);
    patch.subagentTurns = enforceTurnMapCap(
      {
        ...s.subagentTurns,
        [runId]: sorted.slice(-MAX_TURNS_PER_SUBAGENT),
      },
      MAX_SUBAGENT_TURN_RUNS,
      MAX_TURNS_PER_SUBAGENT,
    );
  }
  if (runsChanged) {
    patch.subagentRuns = curRuns;
  }
  return patch;
}
