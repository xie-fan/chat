import { mergeBrainEvents } from "../brainEvents";
import type { StateCreator } from "zustand";
import type {
  AcpTurn,
  BrainEventView,
  BrainRunView,
  DirectSessionView,
  HostGrantView,
  HostRole,
  LocalAgent,
  LocalProject,
  ModelProfile,
  PendingReplyView,
  ScanRoot,
  SubagentIdentity,
  SubagentRunStatus,
  SubagentRunView,
  SupervisorActivityState,
  SupervisorApprovalView,
  SupervisorView,
} from "../types";

/** Bounded eviction caps for supervisor turn/event maps. */
export const MAX_SUBAGENT_TURN_RUNS = 50;
export const MAX_TURNS_PER_SUBAGENT = 400;
export const MAX_DIRECT_TURN_SESSIONS = 30;
export const MAX_TURNS_PER_DIRECT_SESSION = 400;
export const MAX_BRAIN_EVENT_RUNS = 50;
export const MAX_EVENTS_PER_BRAIN_RUN = 400;
export const MAX_EVICTED_BRAIN_RUN_META = 200;

export function isActiveSubagentStatus(status: SubagentRunStatus | string): boolean {
  return status === "pending" || status === "running" || status === "waiting_approval";
}

/** 宿主已确认的最高 grant_version 授权角色快照。 */
export interface HostConfirmedRole {
  role?: HostRole;
  version: number;
}

export interface SupervisorState {
  /** Machine Supervisor Agent (ADR-003 Host-First) */
  supervisors: SupervisorView[];
  hostGrants: Record<string, HostGrantView[]>;
  /** host_id -> hostGrants[host_id] 对应的服务端 grant_version；无版本写入（如 HTTP GET）会清除该条目 */
  hostGrantVersions?: Record<string, number>;
  /** host_id -> 已确认的最高 grant_version 授权角色（不随主管删除清空，随 host_deleted 或会话重置清除） */
  hostConfirmedRoles?: Record<string, HostConfirmedRole>;
  localAgents: LocalAgent[];
  modelProfiles: ModelProfile[];
  subagentIdentities: SubagentIdentity[];
  localProjects: LocalProject[];
  scanRoots: ScanRoot[];
  subagentRuns: SubagentRunView[];
  /** run_id -> 已确认的来源 host_id（跨 SubagentDrawer 关闭/重开保留，会话重置时清空） */
  subagentRunHosts?: Record<string, string>;
  subagentTurns: Record<string, AcpTurn[]>;
  brainRuns: BrainRunView[];
  brainEvents: Record<string, BrainEventView[]>;
  supervisorActivity: Record<string, SupervisorActivityState>;
  /** 按 brain run_id 累积的实时步骤轨迹（远端/移动端也能即时展开查看与后端一致的步骤明细） */
  supervisorStepTrails: Record<string, SupervisorActivityState[]>;
  localPendingReplies: Record<string, PendingReplyView[]>;
  localApprovals: Record<string, SupervisorApprovalView[]>;
  directSessions: DirectSessionView[];
  directTurns: Record<string, AcpTurn[]>;
}

export const initialSupervisorState = (): SupervisorState => ({
  supervisors: [],
  hostGrants: {},
  hostGrantVersions: {},
  hostConfirmedRoles: {},
  localAgents: [],
  modelProfiles: [],
  subagentIdentities: [],
  localProjects: [],
  scanRoots: [],
  subagentRuns: [],
  subagentRunHosts: {},
  subagentTurns: {},
  brainRuns: [],
  brainEvents: {},
  supervisorActivity: {},
  supervisorStepTrails: {},
  localPendingReplies: {},
  localApprovals: {},
  directSessions: [],
  directTurns: {},
});

export function createSupervisorSlice<S extends SupervisorState>(): StateCreator<
  S,
  [],
  [],
  SupervisorState
> {
  return () => initialSupervisorState();
}

export const subagentTurnRecency: string[] = [];
export const directTurnRecency: string[] = [];
export const brainEventRecency: string[] = [];

let activeSubagentRunId: string | null = null;
let activeDirectSessionId: string | null = null;
let activeBrainRunIds: Set<string> = new Set();
let subagentDetailGen = 0;
let directDetailGen = 0;
let brainDetailGen = 0;
interface LegacyApprovalFloorEntry {
  floorTs: string;
  epoch: number;
}

const evictedBrainRunMeta = new Map<string, BrainRunView>();
const lastLiveSubagentUpdatedAt = new Map<string, string>();
const legacyApprovalFloor = new Map<string, LegacyApprovalFloorEntry>();
let legacyApprovalEpochSeq = 0;
const MAX_LIVE_SUBAGENT_WATERMARKS = 200;
const legacyApprovalReconcileListeners = new Set<(runId: string) => void>();

/**
 * Subscribe to ambiguous legacy-host approval/resume rejections (when a legacy host
 * without `status_rev` emits a live `waiting_approval` frame whose `updated_at` lags behind
 * `existing.updated_at` and the live watermark has not yet caught up, OR emits/returns a
 * non-exact `running` frame with `updated_at <= floorTs` against a confirmed `waiting_approval`).
 * Listeners perform an authoritative detail fetch to distinguish stale/delayed frames from
 * genuine transitions (including under NTP clock rollback).
 */
export function onLegacyApprovalReconcile(listener: (runId: string) => void): () => void {
  legacyApprovalReconcileListeners.add(listener);
  return () => {
    legacyApprovalReconcileListeners.delete(listener);
  };
}

function notifyLegacyApprovalReconcile(runId: string): void {
  if (!runId || legacyApprovalReconcileListeners.size === 0) return;
  queueMicrotask(() => {
    for (const listener of legacyApprovalReconcileListeners) {
      listener(runId);
    }
  });
}

export function noteLiveSubagentTimestamp(runId: string, ts: string): void {
  if (!runId || !ts) return;
  const prev = lastLiveSubagentUpdatedAt.get(runId);
  if (prev !== undefined) {
    const cmp = compareRfc3339(ts, prev);
    if (cmp !== null && cmp <= 0) return;
    lastLiveSubagentUpdatedAt.delete(runId);
  }
  lastLiveSubagentUpdatedAt.set(runId, ts);
  while (lastLiveSubagentUpdatedAt.size > MAX_LIVE_SUBAGENT_WATERMARKS) {
    const oldestKey = lastLiveSubagentUpdatedAt.keys().next().value;
    if (oldestKey === undefined) break;
    lastLiveSubagentUpdatedAt.delete(oldestKey);
  }
}

export function getLegacyApprovalEpoch(runId: string): number {
  return legacyApprovalFloor.get(runId)?.epoch ?? 0;
}

export function noteLegacyApprovalFloor(runId: string, ts: string): void {
  if (!runId || !ts) return;
  const prev = legacyApprovalFloor.get(runId);
  if (prev !== undefined) {
    const cmp = compareRfc3339(ts, prev.floorTs);
    if (cmp !== null && cmp <= 0) return;
    legacyApprovalFloor.delete(runId);
  }
  legacyApprovalEpochSeq += 1;
  legacyApprovalFloor.set(runId, { floorTs: ts, epoch: legacyApprovalEpochSeq });
  while (legacyApprovalFloor.size > MAX_LIVE_SUBAGENT_WATERMARKS) {
    const oldestKey = legacyApprovalFloor.keys().next().value;
    if (oldestKey === undefined) break;
    legacyApprovalFloor.delete(oldestKey);
  }
}

export function cacheEvictedBrainRun(run: BrainRunView): void {
  if (evictedBrainRunMeta.has(run.id)) {
    evictedBrainRunMeta.delete(run.id);
  }
  evictedBrainRunMeta.set(run.id, run);
  while (evictedBrainRunMeta.size > MAX_EVICTED_BRAIN_RUN_META) {
    const oldestKey = evictedBrainRunMeta.keys().next().value;
    if (oldestKey === undefined) break;
    evictedBrainRunMeta.delete(oldestKey);
  }
}

export function getEvictedBrainRun(runId: string): BrainRunView | undefined {
  return evictedBrainRunMeta.get(runId);
}

export function dropEvictedBrainRun(runId: string): void {
  evictedBrainRunMeta.delete(runId);
}

export function setActiveSubagentRunId(runId: string | null): void {
  if (activeSubagentRunId !== runId) {
    subagentDetailGen += 1;
  }
  activeSubagentRunId = runId;
  if (runId) touchTurnRecency(subagentTurnRecency, runId);
}

export function getActiveSubagentRunId(): string | null {
  return activeSubagentRunId;
}

export function nextSubagentDetailRequestGen(): number {
  subagentDetailGen += 1;
  return subagentDetailGen;
}

export function getSubagentDetailGen(): number {
  return subagentDetailGen;
}

export function setActiveDirectSessionId(sessionId: string | null): void {
  if (activeDirectSessionId !== sessionId) {
    directDetailGen += 1;
  }
  activeDirectSessionId = sessionId;
  if (sessionId) touchTurnRecency(directTurnRecency, sessionId);
}

export function getActiveDirectSessionId(): string | null {
  return activeDirectSessionId;
}

export function nextDirectDetailRequestGen(): number {
  directDetailGen += 1;
  return directDetailGen;
}

export function getDirectDetailGen(): number {
  return directDetailGen;
}

export function setActiveBrainRunIds(runIds: Iterable<string>): void {
  const next = new Set<string>();
  for (const id of runIds) {
    if (!id) continue;
    next.add(id);
    touchTurnRecency(brainEventRecency, id);
  }
  activeBrainRunIds = next;
}

export function getActiveBrainRunIds(): ReadonlySet<string> {
  return activeBrainRunIds;
}

export function nextBrainDetailRequestGen(): number {
  brainDetailGen += 1;
  return brainDetailGen;
}

export function getBrainDetailGen(): number {
  return brainDetailGen;
}

export function touchTurnRecency(order: string[], key: string): void {
  const idx = order.indexOf(key);
  if (idx >= 0) order.splice(idx, 1);
  order.push(key);
}

export function resetTurnRecency(): void {
  subagentTurnRecency.length = 0;
  directTurnRecency.length = 0;
  brainEventRecency.length = 0;
  activeSubagentRunId = null;
  activeDirectSessionId = null;
  activeBrainRunIds = new Set();
  subagentDetailGen = 0;
  directDetailGen = 0;
  brainDetailGen = 0;
  evictedBrainRunMeta.clear();
  lastLiveSubagentUpdatedAt.clear();
  legacyApprovalFloor.clear();
  legacyApprovalEpochSeq = 0;
}

/**
 * Enforce deterministic size bounds on a `Record<string, T[]>`:
 * - Caps entries to the latest `maxPerKey` items (skipping truncation only for `protectedIds`).
 * - Evicts least-recently-accessed keys when total keys exceed `maxKeys`
 *   (skipping eviction for both `protectedIds` and `evictionProtectedIds`).
 */
export function enforceTurnMapCap<T = AcpTurn>(
  map: Record<string, T[]>,
  maxKeys: number,
  maxPerKey: number,
  recency?: string[],
  protectedIds?: ReadonlySet<string>,
  evictionProtectedIds?: ReadonlySet<string>,
): Record<string, T[]> {
  let next = map;
  const keys = Object.keys(map);
  for (const id of keys) {
    if (protectedIds?.has(id)) continue;
    const list = map[id];
    if (list && list.length > maxPerKey) {
      if (next === map) next = { ...map };
      next[id] = list.slice(-maxPerKey);
    }
  }
  const currentKeys = Object.keys(next);
  if (currentKeys.length > maxKeys) {
    const keySet = new Set(currentKeys);
    const tracked = recency ? recency.filter((k) => keySet.has(k)) : [];
    const trackedSet = new Set(tracked);
    const untracked = currentKeys.filter((k) => !trackedSet.has(k));
    const filteredOrder = [...untracked, ...tracked];
    let overflow = currentKeys.length - maxKeys;
    for (let i = 0; i < filteredOrder.length && overflow > 0; i++) {
      const id = filteredOrder[i];
      if (protectedIds?.has(id) || evictionProtectedIds?.has(id)) continue;
      if (id in next) {
        if (next === map) next = { ...map };
        delete next[id];
        overflow--;
      }
    }
    if (recency) {
      for (let i = recency.length - 1; i >= 0; i--) {
        if (!(recency[i] in next)) recency.splice(i, 1);
      }
    }
  }
  return next;
}

/**
 * Enforce deterministic size bounds on `brainRuns` in tandem with `brainEvents`:
 * - Evicts least-recently-accessed non-protected runs when total runs exceed `maxRuns`.
 */
export function enforceBrainRunsCap(
  runs: BrainRunView[],
  maxRuns: number,
  recency?: string[],
  protectedIds?: ReadonlySet<string>,
): BrainRunView[] {
  if (runs.length <= maxRuns) return runs;
  const idSet = new Set(runs.map((r) => r.id));
  const tracked = recency ? recency.filter((k) => idSet.has(k)) : [];
  const trackedSet = new Set(tracked);
  const untracked: string[] = [];
  for (let i = runs.length - 1; i >= 0; i--) {
    const id = runs[i].id;
    if (!trackedSet.has(id)) untracked.push(id);
  }
  const evictionOrder = [...untracked, ...tracked];
  const toEvict = new Set<string>();
  let overflow = runs.length - maxRuns;
  for (let i = 0; i < evictionOrder.length && overflow > 0; i++) {
    const id = evictionOrder[i];
    if (protectedIds?.has(id)) continue;
    if (!toEvict.has(id)) {
      toEvict.add(id);
      overflow--;
    }
  }
  if (toEvict.size === 0) return runs;
  const next = runs.filter((r) => !toEvict.has(r.id));
  if (recency) {
    for (let i = recency.length - 1; i >= 0; i--) {
      if (toEvict.has(recency[i])) recency.splice(i, 1);
    }
  }
  return next;
}

// ---------- Supervisor 领域纯函数 ----------

const TERMINAL_TURN_STATUSES = new Set([
  "completed",
  "failed",
  "cancelled",
  "approved",
  "denied",
]);

/**
 * Compare two RFC 3339 timestamps preserving full sub-millisecond precision (up to 9 fractional digits).
 * Returns `1` if `a > b`, `-1` if `a < b`, `0` if equal, or `null` if either timestamp is unparseable.
 */
export function compareRfc3339(a: string, b: string): number | null {
  const msA = Date.parse(a);
  const msB = Date.parse(b);
  if (!Number.isFinite(msA) || !Number.isFinite(msB)) return null;
  if (msA !== msB) return msA > msB ? 1 : -1;
  const fracA = (a.match(/\d{2}:\d{2}:\d{2}\.(\d+)/)?.[1] ?? "").padEnd(9, "0").slice(0, 9);
  const fracB = (b.match(/\d{2}:\d{2}:\d{2}\.(\d+)/)?.[1] ?? "").padEnd(9, "0").slice(0, 9);
  if (fracA !== fracB) return fracA > fracB ? 1 : -1;
  return 0;
}

function pickFresherTurn(existing: AcpTurn, incoming: AcpTurn): AcpTurn {
  const tsCmp = compareRfc3339(existing.updated_at, incoming.updated_at);
  if (tsCmp !== null && tsCmp !== 0) {
    return tsCmp > 0 ? existing : incoming;
  }
  const existingTerminal = TERMINAL_TURN_STATUSES.has(existing.status);
  const incomingTerminal = TERMINAL_TURN_STATUSES.has(incoming.status);
  if (existingTerminal !== incomingTerminal) {
    return existingTerminal ? existing : incoming;
  }
  return incoming;
}

/**
 * Merge a fetched detail snapshot with live turns already in the store by `id`,
 * keeping the fresher version on collision and sorting ascending by `seq`.
 */
export function mergeTurnSnapshot(existing: AcpTurn[], snapshot: AcpTurn[]): AcpTurn[] {
  const byId = new Map<string, AcpTurn>();
  for (const t of snapshot) {
    byId.set(t.id, t);
  }
  for (const t of existing) {
    const prev = byId.get(t.id);
    byId.set(t.id, prev ? pickFresherTurn(t, prev) : t);
  }
  return Array.from(byId.values()).sort((a, b) => a.seq - b.seq || a.id.localeCompare(b.id));
}

const TERMINAL_SUBAGENT_STATUSES = new Set<string>([
  "completed",
  "failed",
  "cancelled",
  "timed_out",
]);

export function latestSubagentAttemptIndex(run: SubagentRunView): number | null {
  if (!Array.isArray(run.attempts)) return null;
  let maxIdx = 0;
  for (const a of run.attempts) {
    if (typeof a.attempt_index === "number" && a.attempt_index > maxIdx) {
      maxIdx = a.attempt_index;
    }
  }
  return maxIdx;
}

/**
 * Pick the fresher `SubagentRunView` on `id` collision:
 * 1. Compare host-assigned monotonic `status_rev` when present on both.
 * 2. Legacy-host live compatibility: when `status_rev` is absent and `opts?.live` is true,
 *    allow a same-attempt `running` -> `waiting_approval` transition even if the legacy host
 *    did not bump `updated_at` on the second permission request, ONLY once the live stream
 *    has already observed `updated_at >= existing.updated_at` (so a stale queued
 *    `waiting_approval(t1)` arriving after an HTTP detail snapshot `running(t2)` is rejected,
 *    and terminal `existing` runs still reject older/equal-timestamp non-terminal frames).
 * 3. Fall back to full-precision RFC 3339 `updated_at` (or `started_at`).
 * 4. Fall back to latest `attempt_index` (so a newer follow-up / fallback attempt wins even on equal timestamps).
 * 5. Break remaining same-attempt ties in favor of terminal status / `finished_at`.
 */
export function pickFresherSubagentRun(
  existing: SubagentRunView,
  incoming: SubagentRunView,
  opts?: { live?: boolean; legacyApprovalEpoch?: number },
): SubagentRunView {
  const existingRev =
    typeof existing.status_rev === "number" && Number.isFinite(existing.status_rev)
      ? existing.status_rev
      : undefined;
  const incomingRev =
    typeof incoming.status_rev === "number" && Number.isFinite(incoming.status_rev)
      ? incoming.status_rev
      : undefined;
  const hasBothRevs = existingRev !== undefined && incomingRev !== undefined;
  if (hasBothRevs && existingRev !== incomingRev) {
    return existingRev > incomingRev ? existing : incoming;
  }
  const existingAttempt = latestSubagentAttemptIndex(existing);
  const incomingAttempt = latestSubagentAttemptIndex(incoming);
  if (
    !hasBothRevs &&
    opts?.live &&
    existing.status === "running" &&
    incoming.status === "waiting_approval" &&
    (existingAttempt === null || incomingAttempt === null || existingAttempt === incomingAttempt)
  ) {
    const liveWatermark = lastLiveSubagentUpdatedAt.get(incoming.id);
    const liveReachedExisting =
      liveWatermark !== undefined &&
      (compareRfc3339(liveWatermark, existing.updated_at || existing.started_at) ?? -1) >= 0;
    if (liveReachedExisting) {
      return incoming;
    }
  }
  const floorEntry =
    !hasBothRevs && existing.status === "waiting_approval"
      ? legacyApprovalFloor.get(existing.id)
      : undefined;
  if (
    floorEntry !== undefined &&
    (existingAttempt === null || incomingAttempt === null || existingAttempt === incomingAttempt)
  ) {
    if (TERMINAL_SUBAGENT_STATUSES.has(incoming.status)) {
      return incoming;
    }
    if (!opts?.live && opts?.legacyApprovalEpoch !== undefined) {
      return opts.legacyApprovalEpoch >= floorEntry.epoch ? incoming : existing;
    }
    if (
      opts?.live &&
      legacyApprovalReconcileListeners.size > 0 &&
      incoming.status !== "waiting_approval"
    ) {
      return existing;
    }
    const existingTs = existing.updated_at || existing.started_at;
    const incomingTs = incoming.updated_at || incoming.started_at;
    const floorCmp = compareRfc3339(floorEntry.floorTs, existingTs);
    const effectiveExistingTs =
      floorCmp !== null && floorCmp > 0 ? floorEntry.floorTs : existingTs;
    const incomingVsFloor = compareRfc3339(incomingTs, effectiveExistingTs);
    if (incomingVsFloor !== null) {
      return incomingVsFloor > 0 ? incoming : existing;
    }
  }
  const tsCmp = compareRfc3339(
    existing.updated_at || existing.started_at,
    incoming.updated_at || incoming.started_at,
  );
  if (tsCmp !== null && tsCmp !== 0) {
    return tsCmp > 0 ? existing : incoming;
  }
  if (existingAttempt !== null && incomingAttempt !== null && existingAttempt !== incomingAttempt) {
    return existingAttempt > incomingAttempt ? existing : incoming;
  }
  const existingTerminal = TERMINAL_SUBAGENT_STATUSES.has(existing.status);
  const incomingTerminal = TERMINAL_SUBAGENT_STATUSES.has(incoming.status);
  if (existingTerminal !== incomingTerminal) {
    return existingTerminal ? existing : incoming;
  }
  if (Boolean(existing.finished_at) !== Boolean(incoming.finished_at)) {
    return existing.finished_at ? existing : incoming;
  }
  return incoming;
}

/**
 * Merge incoming `SubagentRunView` metadata into `existing` by `id`, keeping the fresher
 * version (by `status_rev` / `updated_at`) on collision and sorting descending by `updated_at` / `started_at`.
 * Returns `existing` unchanged if no run is added or updated.
 */
export function mergeSubagentRuns(
  existing: SubagentRunView[],
  incoming: SubagentRunView[],
  opts?: { live?: boolean; legacyApprovalEpoch?: number },
): SubagentRunView[] {
  if (incoming.length === 0) return existing;
  const byId = new Map<string, SubagentRunView>(existing.map((r) => [r.id, r]));
  let changed = false;
  let reconcileIds: Set<string> | null = null;
  for (const run of incoming) {
    const cur = byId.get(run.id);
    const chosen = cur ? pickFresherSubagentRun(cur, run, opts) : run;
    if (opts?.live) {
      noteLiveSubagentTimestamp(run.id, run.updated_at || run.started_at);
    }
    if (cur && chosen === run) {
      const curRev =
        typeof cur.status_rev === "number" && Number.isFinite(cur.status_rev)
          ? cur.status_rev
          : undefined;
      const runRev =
        typeof run.status_rev === "number" && Number.isFinite(run.status_rev)
          ? run.status_rev
          : undefined;
      const hasBothRevs = curRev !== undefined && runRev !== undefined;
      if (
        !hasBothRevs &&
        opts?.live &&
        cur.status === "running" &&
        run.status === "waiting_approval"
      ) {
        const observedTs = cur.updated_at || cur.started_at;
        if (observedTs) {
          noteLegacyApprovalFloor(run.id, observedTs);
        }
      } else if (
        !hasBothRevs &&
        opts?.live &&
        cur.status === "waiting_approval" &&
        run.status === "waiting_approval"
      ) {
        const curAtt = latestSubagentAttemptIndex(cur);
        const runAtt = latestSubagentAttemptIndex(run);
        if (runRev !== undefined || (curAtt !== null && runAtt !== null && runAtt > curAtt)) {
          legacyApprovalFloor.delete(run.id);
        } else if (curAtt === null || runAtt === null || curAtt === runAtt) {
          const floorEntry = legacyApprovalFloor.get(cur.id);
          if (floorEntry !== undefined) {
            legacyApprovalEpochSeq += 1;
            floorEntry.epoch = legacyApprovalEpochSeq;
          }
        }
      } else {
        const curAtt = latestSubagentAttemptIndex(cur);
        const runAtt = latestSubagentAttemptIndex(run);
        if (
          chosen.status !== "waiting_approval" ||
          runRev !== undefined ||
          (curAtt !== null && runAtt !== null && runAtt > curAtt)
        ) {
          legacyApprovalFloor.delete(run.id);
        }
      }
    } else if (cur && chosen === cur) {
      const curRev =
        typeof cur.status_rev === "number" && Number.isFinite(cur.status_rev)
          ? cur.status_rev
          : undefined;
      const runRev =
        typeof run.status_rev === "number" && Number.isFinite(run.status_rev)
          ? run.status_rev
          : undefined;
      const hasBothRevs = curRev !== undefined && runRev !== undefined;
      if (!hasBothRevs && cur.status === "waiting_approval" && run.status === "running") {
        const curAtt = latestSubagentAttemptIndex(cur);
        const runAtt = latestSubagentAttemptIndex(run);
        const floorEntry = legacyApprovalFloor.get(cur.id);
        if (
          floorEntry !== undefined &&
          (curAtt === null || runAtt === null || curAtt === runAtt)
        ) {
          const incomingTs = run.updated_at || run.started_at;
          if (
            incomingTs !== floorEntry.floorTs &&
            compareRfc3339(incomingTs, floorEntry.floorTs) !== 0
          ) {
            if (!reconcileIds) reconcileIds = new Set();
            reconcileIds.add(run.id);
          }
        }
      } else if (
        !hasBothRevs &&
        opts?.live &&
        cur.status === "waiting_approval" &&
        run.status === "waiting_approval"
      ) {
        const curAtt = latestSubagentAttemptIndex(cur);
        const runAtt = latestSubagentAttemptIndex(run);
        const floorEntry = legacyApprovalFloor.get(cur.id);
        if (
          floorEntry !== undefined &&
          (curAtt === null || runAtt === null || curAtt === runAtt)
        ) {
          legacyApprovalEpochSeq += 1;
          floorEntry.epoch = legacyApprovalEpochSeq;
        }
      }
    } else if (
      !cur &&
      (chosen.status !== "waiting_approval" ||
        (typeof chosen.status_rev === "number" && Number.isFinite(chosen.status_rev)))
    ) {
      legacyApprovalFloor.delete(run.id);
    }
    if (!cur || chosen !== cur) {
      byId.set(run.id, chosen);
      changed = true;
    }
  }
  if (reconcileIds) {
    for (const id of reconcileIds) {
      notifyLegacyApprovalReconcile(id);
    }
  }
  if (!changed) return existing;
  return Array.from(byId.values()).sort(
    (a, b) => compareRfc3339(b.updated_at || b.started_at, a.updated_at || a.started_at) ?? 0,
  );
}

/**
 * Merge a fetched brain-event snapshot with live events already in the store by `id` + `seq`,
 * sorted ascending by `seq`.
 */
export function mergeBrainEventSnapshot(
  existing: BrainEventView[],
  snapshot: BrainEventView[],
): BrainEventView[] {
  // A fetched snapshot wins on duplicate real IDs; newer live-only steps remain.
  return mergeBrainEvents(existing, snapshot);
}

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
  s: Pick<SupervisorState, "supervisorActivity" | "supervisorStepTrails">,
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
  const normalized: SupervisorActivityState = { ...act, ts: act.ts || Date.now() };
  let nextTrails = s.supervisorStepTrails;
  const runId = normalized.run_id?.trim();
  const label = normalized.label?.trim();
  if (runId && label) {
    const curTrail = s.supervisorStepTrails[runId] ?? [];
    const last = curTrail[curTrail.length - 1];
    const sameExact =
      last &&
      last.phase === normalized.phase &&
      last.label === normalized.label &&
      (last.detail ?? "") === (normalized.detail ?? "") &&
      Boolean(last.is_error) === Boolean(normalized.is_error);
    if (!sameExact) {
      const replaceThinkingPlaceholder =
        last &&
        last.phase === "thinking" &&
        normalized.phase === "thinking" &&
        last.label === normalized.label &&
        !(last.detail ?? "").trim();
      const updated = replaceThinkingPlaceholder
        ? [...curTrail.slice(0, -1), normalized]
        : [...curTrail, normalized].slice(-100);
      nextTrails = { ...s.supervisorStepTrails, [runId]: updated };
      const keys = Object.keys(nextTrails);
      if (keys.length > 60) {
        const trimmed = { ...nextTrails };
        for (const oldKey of keys.slice(0, keys.length - 60)) {
          if (oldKey !== runId) delete trimmed[oldKey];
        }
        nextTrails = trimmed;
      }
    }
  }
  return {
    supervisorActivity: {
      ...s.supervisorActivity,
      [convId]: normalized,
    },
    ...(nextTrails !== s.supervisorStepTrails ? { supervisorStepTrails: nextTrails } : {}),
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

export function mergeSubagentRunHosts(
  prev: Record<string, string> | undefined,
  runs: readonly { id: string }[],
  hostId: string | null | undefined,
): Record<string, string> | undefined {
  if (!hostId || runs.length === 0) return prev;
  let next: Record<string, string> | null = null;
  for (const r of runs) {
    if (!r.id) continue;
    if (prev?.[r.id] !== hostId) {
      if (!next) next = { ...(prev ?? {}) };
      next[r.id] = hostId;
    }
  }
  return next ?? prev;
}

export function applySubagentStreamEvent(
  s: Pick<SupervisorState, "subagentTurns" | "subagentRuns" | "subagentRunHosts">,
  runId: string,
  rawEvent: unknown,
  hostId?: string | null,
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
  let curRunHosts = hostId
    ? mergeSubagentRunHosts(s.subagentRunHosts, [{ id: runId }], hostId)
    : s.subagentRunHosts;
  for (const item of items) {
    const turn = (item.turn ?? (item.role && item.id ? item : null)) as AcpTurn | null;
    if (turn && typeof turn.id === "string") {
      curTurns = upsertById(curTurns, turn);
      turnsChanged = true;
      if (typeof turn.updated_at === "string" && turn.updated_at) {
        noteLiveSubagentTimestamp(runId, turn.updated_at);
      }
    }
    const run = item.run as SubagentRunView | undefined;
    if (run && typeof run.id === "string") {
      if (hostId) {
        curRunHosts = mergeSubagentRunHosts(curRunHosts, [run], hostId);
      }
      const prevRun = curRuns.find((r) => r.id === run.id);
      const nextRuns = mergeSubagentRuns(curRuns, [run], { live: true });
      if (nextRuns !== curRuns) {
        curRuns = nextRuns;
        runsChanged = true;
      } else if (
        prevRun &&
        prevRun.status === "running" &&
        run.status === "waiting_approval" &&
        (prevRun.status_rev == null || !Number.isFinite(prevRun.status_rev)) &&
        (run.status_rev == null || !Number.isFinite(run.status_rev))
      ) {
        notifyLegacyApprovalReconcile(run.id);
      }
    }
  }
  const patch: Partial<SupervisorState> = {};
  if (turnsChanged) {
    const sorted = [...curTurns].sort((a, b) => a.seq - b.seq);
    patch.subagentTurns = {
      ...s.subagentTurns,
      [runId]: sorted,
    };
  }
  if (runsChanged) {
    patch.subagentRuns = curRuns;
  }
  if (curRunHosts !== s.subagentRunHosts) {
    patch.subagentRunHosts = curRunHosts;
  }
  return patch;
}
