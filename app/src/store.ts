import { create } from "zustand";
import { useRef } from "react";
import { loadSession, serverScope } from "./api";
import { nativeClearSnapshot, nativeDesktop, nativeSaveSnapshot } from "./nativeCore";
import { newClientId } from "./clientId";
import {
  clearSentAiRefs,
  hasDraftAiFields,
  mergeDraftAi,
  setDraftText,
  writeDrafts,
  type DraftAiContext,
  type DraftAiPatch,
  type DraftEntry,
  type DraftReuse,
  type DraftTextEditRange,
  type SentAiReplyRef,
} from "./drafts";
import type { HostBridgeEvent } from "./hostBridge";
import {
  cacheKey,
  clearRecent,
  getRecent,
  removeLocalCache,
  serializeSnapshot,
  touchRecent,
  writeLocalCache,
} from "./localCache";
import type {
  AcpHost,
  AcpTurn,
  BrainEventView,
  BrainRunView,
  ConversationView,
  HostGrantView,
  HostRole,
  MessageView,
  SupervisorApprovalView,
  SupervisorView,
} from "./types";

import {
  applyAcpBootstrap,
  applyAcpOnlyEvent,
  createAcpSlice,
  initialAcpState,
  mergeSessionTurns,
  pendingAcpApprovalsCount,
  reconcileAcpSelection,
  type AcpState,
} from "./stores/acpSlice";
import {
  absorbAvatarUsers,
  activeToastTimerCount,
  clearToastTimer,
  clearToastTimers,
  createAuthShellSlice,
  deleteToastTimerRef,
  initialAuthShellState,
  mergeAvatar,
  senderAvatar,
  setToastTimer,
  type AppTab,
  type AuthShellState,
  type AvatarInfo,
  type Toast,
} from "./stores/authShellSlice";
import {
  applyPrefUpdate,
  convAvatarText,
  convTitle,
  compareMessages,
  createChatSlice,
  dropOptimistic,
  enforceMessageCaps,
  fetchForward,
  initialChatState,
  isArchived,
  isMuted,
  isOwnMessage,
  isPinned,
  MAX_MESSAGE_CONVS,
  MAX_MESSAGES_PER_CONV,
  mergeConversationLists,
  prependMessages,
  replyPreview,
  resetMessageRecency,
  resolveAck,
  selectLast,
  selectMessage,
  sortConversations,
  touchMessageRecency,
  upsertMessage,
  type ChatState,
} from "./stores/chatSlice";
import {
  createContactsSlice,
  initialContactsState,
  isReadonlyDm,
  type ContactsState,
} from "./stores/contactsSlice";
import {
  applyHarnessEvent,
  createHarnessSlice,
  harnessRailSummary,
  initialHarnessState,
  sortHarnessMachines,
  upsertHarnessMessage,
  upsertHarnessMachine,
  type HarnessState,
} from "./stores/harnessSlice";
import {
  createPresenceSlice,
  initialPresenceState,
  type PresenceState,
} from "./stores/presenceSlice";
import {
  createPersonalAgentSlice,
  initialPersonalAgentState,
  isNewerPersonalAgentView,
  isPersonalAgentActiveDm,
  isPersonalAgentDm,
  isPersonalAgentEnabled,
  isPersonalAgentUser,
  paTimestamp,
  personalAgentAccountKeyOf,
  selectPersonalAgent,
  type PersonalAgentState,
  type PersonalAgentStatus,
  type PersonalAgentTaskEventSignal,
} from "./stores/personalAgentSlice";
import {
  applySubagentStreamEvent,
  applySupervisorActivity,
  brainEventRecency,
  cacheEvictedBrainRun,
  clearSupervisorActivity,
  compareRfc3339,
  createSupervisorSlice,
  directTurnRecency,
  dropEvictedBrainRun,
  enforceBrainRunsCap,
  enforceTurnMapCap,
  getActiveBrainRunIds,
  getActiveDirectSessionId,
  getActiveSubagentRunId,
  getBrainDetailGen,
  getDirectDetailGen,
  getEvictedBrainRun,
  getLegacyApprovalEpoch,
  getSubagentDetailGen,
  initialSupervisorState,
  isActiveSubagentStatus,
  latestSubagentAttemptIndex,
  MAX_BRAIN_EVENT_RUNS,
  MAX_DIRECT_TURN_SESSIONS,
  MAX_EVENTS_PER_BRAIN_RUN,
  MAX_SUBAGENT_TURN_RUNS,
  MAX_TURNS_PER_DIRECT_SESSION,
  MAX_TURNS_PER_SUBAGENT,
  mergeBrainEventSnapshot,
  mergeSubagentRunHosts,
  mergeSubagentRuns,
  mergeTurnSnapshot,
  nextBrainDetailRequestGen,
  nextDirectDetailRequestGen,
  nextSubagentDetailRequestGen,
  noteLegacyApprovalFloor,
  noteLiveSubagentTimestamp,
  onLegacyApprovalReconcile,
  resetTurnRecency,
  setActiveBrainRunIds,
  setActiveDirectSessionId,
  setActiveSubagentRunId,
  subagentTurnRecency,
  touchTurnRecency,
  upsertById,
  upsertSupervisor,
  type HostConfirmedRole,
  type SupervisorState,
} from "./stores/supervisorSlice";

export {
  // Auth / shell / avatar / toast helpers
  absorbAvatarUsers,
  mergeAvatar,
  senderAvatar,
  clearToastTimers,
  activeToastTimerCount,
  // Chat helpers & cap constants
  convTitle,
  isOwnMessage,
  convAvatarText,
  replyPreview,
  upsertMessage,
  fetchForward,
  prependMessages,
  isPinned,
  isArchived,
  isMuted,
  applyPrefUpdate,
  sortConversations,
  mergeConversationLists,
  dropOptimistic,
  resolveAck,
  enforceMessageCaps,
  MAX_MESSAGE_CONVS,
  MAX_MESSAGES_PER_CONV,
  // Contacts helpers
  isReadonlyDm,
  // Harness helpers
  applyHarnessEvent,
  harnessRailSummary,
  sortHarnessMachines,
  upsertHarnessMessage,
  upsertHarnessMachine,
  // Personal Agent helpers (reusable by T12a / T12b / T13)
  personalAgentAccountKeyOf,
  selectPersonalAgent,
  isPersonalAgentDm,
  isPersonalAgentActiveDm,
  isPersonalAgentUser,
  isPersonalAgentEnabled,
  isNewerPersonalAgentView,
  paTimestamp,
  // ACP helpers
  pendingAcpApprovalsCount,
  reconcileAcpSelection,
  applyAcpBootstrap,
  mergeSessionTurns,
  // Supervisor helpers & cap constants
  applySupervisorActivity,
  clearSupervisorActivity,
  applySubagentStreamEvent,
  compareRfc3339,
  enforceTurnMapCap,
  latestSubagentAttemptIndex,
  setActiveSubagentRunId,
  getActiveSubagentRunId,
  nextSubagentDetailRequestGen,
  getSubagentDetailGen,
  getLegacyApprovalEpoch,
  noteLegacyApprovalFloor,
  noteLiveSubagentTimestamp,
  onLegacyApprovalReconcile,
  setActiveDirectSessionId,
  getActiveDirectSessionId,
  nextDirectDetailRequestGen,
  getDirectDetailGen,
  setActiveBrainRunIds,
  getActiveBrainRunIds,
  nextBrainDetailRequestGen,
  getBrainDetailGen,
  mergeTurnSnapshot,
  mergeSubagentRuns,
  mergeSubagentRunHosts,
  mergeBrainEventSnapshot,
  MAX_SUBAGENT_TURN_RUNS,
  MAX_TURNS_PER_SUBAGENT,
  MAX_DIRECT_TURN_SESSIONS,
  MAX_TURNS_PER_DIRECT_SESSION,
  MAX_BRAIN_EVENT_RUNS,
  MAX_EVENTS_PER_BRAIN_RUN,
};

export type {
  AppTab,
  AuthShellState,
  AvatarInfo,
  Toast,
  ChatState,
  PresenceState,
  ContactsState,
  HarnessState,
  PersonalAgentState,
  PersonalAgentStatus,
  AcpState,
  HostConfirmedRole,
  SupervisorState,
};

/** Composite application state composed from six typed Zustand domain slices. */
export type AppState = AuthShellState &
  ChatState &
  PresenceState &
  ContactsState &
  HarnessState &
  PersonalAgentState &
  AcpState &
  SupervisorState;

function validGrantVersion(v: unknown): number | null {
  return typeof v === "number" && Number.isFinite(v) && v >= 0 ? v : null;
}

/** 宿主当前有效角色及版本解析结果。 */
export interface EffectiveHostRoleInfo {
  role: HostRole | undefined;
  version: number | null;
  grantsKnown: boolean;
  pairedGrantsVer: number | null;
  myGrantRole: HostRole | undefined;
}

export type HostRoleState = Pick<
  AppState,
  "me" | "acpHosts" | "supervisors" | "hostGrants" | "hostGrantVersions" | "hostConfirmedRoles"
>;

/**
 * 解析当前用户在指定宿主上的最新已确认角色及版本信息：
 * 在 hostGrants（配对 hostGrantVersions）、acpHosts、supervisors 与 hostConfirmedRoles 之间
 * 取 grant_version 最高者（同版本按 grants > host > supervisor > confirmed 决胜），
 * 无版本号旧协议回退到 liveHost.my_role ?? existing?.my_role。
 */
export function resolveEffectiveHostRoleInfo(
  s: HostRoleState,
  hostOrId: AcpHost | string | null | undefined,
  fallbackSup?: SupervisorView | null,
): EffectiveHostRoleInfo {
  const hostId = typeof hostOrId === "string" ? hostOrId : hostOrId?.id;
  const fallbackHost = typeof hostOrId === "object" && hostOrId ? hostOrId : null;
  if (!hostId) {
    return {
      role: fallbackSup?.my_role,
      version: null,
      grantsKnown: false,
      pairedGrantsVer: null,
      myGrantRole: undefined,
    };
  }
  const liveHost = s.acpHosts.find((x) => x.id === hostId) ?? fallbackHost;
  const matchingFallbackSup =
    fallbackSup && fallbackSup.host_id === hostId ? fallbackSup : null;
  const existing =
    (s.supervisors ?? []).find((x) => x.host_id === hostId) ?? matchingFallbackSup;
  const liveGrants = s.hostGrants[hostId];
  const pairedGrantsVer = validGrantVersion(s.hostGrantVersions?.[hostId]);
  const hostGrantVer = validGrantVersion(liveHost?.grant_version);
  const supGrantVer = validGrantVersion(existing?.grant_version);
  const confirmedEntry = s.hostConfirmedRoles?.[hostId];
  const confirmedGrantVer = validGrantVersion(confirmedEntry?.version);
  const grantsKnown = Boolean(s.me?.id && Array.isArray(liveGrants));
  const myGrantRole: HostRole | undefined = grantsKnown
    ? liveGrants!.find((g) => g.user.id === s.me!.id)?.role
    : undefined;

  let bestVersioned: { version: number; role: HostRole | undefined } | null = null;
  if (grantsKnown && pairedGrantsVer !== null) {
    bestVersioned = { version: pairedGrantsVer, role: myGrantRole };
  }
  if (hostGrantVer !== null && (!bestVersioned || hostGrantVer > bestVersioned.version)) {
    bestVersioned = { version: hostGrantVer, role: liveHost?.my_role };
  }
  if (supGrantVer !== null && (!bestVersioned || supGrantVer > bestVersioned.version)) {
    bestVersioned = { version: supGrantVer, role: existing?.my_role };
  }
  if (
    confirmedGrantVer !== null &&
    (!bestVersioned || confirmedGrantVer > bestVersioned.version)
  ) {
    bestVersioned = { version: confirmedGrantVer, role: confirmedEntry?.role };
  }
  return {
    role: bestVersioned ? bestVersioned.role : (liveHost?.my_role ?? existing?.my_role),
    version: bestVersioned ? bestVersioned.version : null,
    grantsKnown,
    pairedGrantsVer,
    myGrantRole,
  };
}

export function resolveEffectiveHostRole(
  s: HostRoleState,
  hostOrId: AcpHost | string | null | undefined,
  fallbackSup?: SupervisorView | null,
): HostRole | undefined {
  return resolveEffectiveHostRoleInfo(s, hostOrId, fallbackSup).role;
}

function initialAppState(): AppState {
  return {
    ...initialAuthShellState(),
    ...initialChatState(),
    ...initialPresenceState(),
    ...initialContactsState(),
    ...initialHarnessState(),
    ...initialPersonalAgentState(),
    ...initialAcpState(),
    ...initialSupervisorState(),
  };
}

/**
 * Typed Zustand store composed from six domain slices:
 * auth shell, chat, presence, contacts, ACP, and supervisor.
 */
export function shallowEqual<T>(a: T, b: T): boolean {
  if (Object.is(a, b)) return true;
  if (typeof a !== "object" || a === null || typeof b !== "object" || b === null) return false;
  if (Array.isArray(a) || Array.isArray(b)) {
    if (!Array.isArray(a) || !Array.isArray(b) || a.length !== b.length) return false;
    for (let i = 0; i < a.length; i++) {
      if (!Object.is(a[i], b[i])) return false;
    }
    return true;
  }
  const ka = Object.keys(a as Record<string, unknown>);
  const kb = Object.keys(b as Record<string, unknown>);
  if (ka.length !== kb.length) return false;
  for (const k of ka) {
    if (
      !Object.prototype.hasOwnProperty.call(b, k) ||
      !Object.is((a as Record<string, unknown>)[k], (b as Record<string, unknown>)[k])
    ) {
      return false;
    }
  }
  return true;
}

/** Signatures used by draft/pagination selectors, backed by the Zustand store. */
export function useAppSelector<T>(
  selector: (state: AppState) => T,
  equal: (a: T, b: T) => boolean = Object.is,
): T {
  const ref = useRef<{ value: T }>();
  return useAppStore((next) => {
    const value = selector(next);
    if (ref.current && equal(ref.current.value, value)) return ref.current.value;
    ref.current = { value };
    return value;
  });
}

export const useAppStore = create<AppState>()((...a) => ({
  ...createAuthShellSlice<AppState>()(...a),
  ...createChatSlice<AppState>()(...a),
  ...createPresenceSlice<AppState>()(...a),
  ...createContactsSlice<AppState>()(...a),
  ...createHarnessSlice<AppState>()(...a),
  ...createPersonalAgentSlice<AppState>()(...a),
  ...createAcpSlice<AppState>()(...a),
  ...createSupervisorSlice<AppState>()(...a),
}));

/** Imperative snapshot access for non-React modules (`ws.ts`, `acpHost.ts`, tests). */
export function getState(): AppState {
  return useAppStore.getState();
}

interface SetStateOptions {
  preserveSubagentRunId?: string;
  preserveDirectSessionId?: string;
  preserveBrainRunId?: string;
}

function transformPatch(
  prev: AppState,
  patch: Partial<AppState>,
  opts?: SetStateOptions,
): Partial<AppState> {
  let nextPatch = patch;

  // 1. Absorb `me` avatar info automatically when `me` changes, and drop stale
  //    account-scoped personal agent state on account switch / logout.
  if ("me" in nextPatch && nextPatch.me !== prev.me) {
    const baseAvatars = nextPatch.avatars ?? prev.avatars;
    const absorbed = absorbAvatarUsers(baseAvatars, [nextPatch.me]);
    if (absorbed !== baseAvatars) {
      nextPatch = { ...nextPatch, avatars: absorbed };
    }
    if (
      nextPatch.me?.id !== prev.me?.id &&
      !("personalAgent" in nextPatch) &&
      !("personalAgentStatus" in nextPatch) &&
      !("personalAgentAccountKey" in nextPatch)
    ) {
      nextPatch = { ...nextPatch, ...initialPersonalAgentState() };
    }
  }

  const pa = nextPatch.personalAgent;
  const paAgentUserId = pa?.agent_user_id;
  if ("personalAgent" in nextPatch && pa && paAgentUserId) {
    const baseAvatars = nextPatch.avatars ?? prev.avatars;
    const curAv = baseAvatars[paAgentUserId];
    const merged = mergeAvatar(curAv, { version: pa.avatar_version, has: pa.has_avatar });
    if (curAv?.version !== merged.version || curAv?.has !== merged.has) {
      nextPatch = {
        ...nextPatch,
        avatars: { ...baseAvatars, [paAgentUserId]: merged },
      };
    }
  }

  const p = nextPatch;
  const me = p.me === undefined ? prev.me : p.me;
  // hostGrants 与 hostGrantVersions 成对维护：若外部未携带版本地改写某主机的 hostGrants，
  // 自动清除该主机的来源版本，避免无版本列表被误当作高版本参与摘要合并。
  let hostGrantVersionsPatch: { hostGrantVersions: Record<string, number> } | undefined;
  if (p.hostGrants !== undefined && p.hostGrantVersions === undefined) {
    const prevVersions = prev.hostGrantVersions ?? {};
    let nextVersions: Record<string, number> | null = null;
    for (const hostId of Object.keys(prevVersions)) {
      if (p.hostGrants[hostId] !== prev.hostGrants[hostId]) {
        if (!nextVersions) nextVersions = { ...prevVersions };
        delete nextVersions[hostId];
      }
    }
    if (nextVersions) hostGrantVersionsPatch = { hostGrantVersions: nextVersions };
  }
  const nextHostGrants = p.hostGrants ?? prev.hostGrants;
  const nextHostGrantVersions =
    p.hostGrantVersions ?? hostGrantVersionsPatch?.hostGrantVersions ?? prev.hostGrantVersions ?? {};
  const baseConfirmed = p.hostConfirmedRoles ?? prev.hostConfirmedRoles ?? {};
  let nextConfirmed: Record<string, HostConfirmedRole> | null = null;
  if (
    p.supervisors !== undefined ||
    p.acpHosts !== undefined ||
    p.hostGrants !== undefined ||
    p.hostGrantVersions !== undefined ||
    p.me !== undefined
  ) {
    const absorbRole = (
      hostId: string,
      version: unknown,
      role: HostRole | undefined,
      preferOnTie: boolean,
    ) => {
      if (!hostId) return;
      const v = validGrantVersion(version);
      if (v === null) return;
      const cur = (nextConfirmed ?? baseConfirmed)[hostId];
      if (!cur || v > cur.version || (preferOnTie && v === cur.version)) {
        if (cur && cur.version === v && cur.role === role) return;
        if (!nextConfirmed) nextConfirmed = { ...baseConfirmed };
        nextConfirmed[hostId] = role !== undefined ? { role, version: v } : { version: v };
      }
    };
    if (p.supervisors !== undefined) {
      for (const sup of p.supervisors) {
        absorbRole(sup.host_id, sup.grant_version, sup.my_role, false);
      }
    }
    if (p.acpHosts !== undefined) {
      for (const h of p.acpHosts) {
        absorbRole(h.id, h.grant_version, h.my_role, true);
      }
    }
    if (
      (p.hostGrants !== undefined || p.hostGrantVersions !== undefined || p.me !== undefined) &&
      me?.id
    ) {
      for (const [hostId, ver] of Object.entries(nextHostGrantVersions)) {
        const list = nextHostGrants[hostId];
        if (!Array.isArray(list)) continue;
        const mine = list.find((g) => g.user.id === me.id)?.role;
        absorbRole(hostId, ver, mine, true);
      }
    }
  }
  if (hostGrantVersionsPatch || nextConfirmed) {
    nextPatch = {
      ...nextPatch,
      ...(hostGrantVersionsPatch ?? {}),
      ...(nextConfirmed ? { hostConfirmedRoles: nextConfirmed } : {}),
    };
  }

  // 2. Enforce bounded eviction caps on `messages` while keeping `activeConv` intact.
  const nextActive = nextPatch.activeConv !== undefined ? nextPatch.activeConv : prev.activeConv;
  if (nextActive) touchMessageRecency(nextActive);

  if (nextPatch.messages !== undefined) {
    for (const id of Object.keys(nextPatch.messages)) {
      if (nextPatch.messages[id] !== prev.messages[id]) {
        touchMessageRecency(id);
      }
    }
    const baseHasMore = nextPatch.hasMore ?? prev.hasMore;
    const baseHistoryLoaded = nextPatch.historyLoaded ?? prev.historyLoaded;
    const capped = enforceMessageCaps(
      nextPatch.messages,
      nextActive,
      baseHasMore,
      baseHistoryLoaded,
    );
    if (capped.changed) {
      nextPatch = {
        ...nextPatch,
        messages: capped.messages,
        ...(capped.hasMore !== baseHasMore ? { hasMore: capped.hasMore } : {}),
        ...(capped.historyLoaded !== baseHistoryLoaded
          ? { historyLoaded: capped.historyLoaded }
          : {}),
      };
    }
  }

  // 3. Enforce bounded eviction caps on `subagentTurns` (preserving active/explicitly-fetched detail).
  if (nextPatch.subagentTurns !== undefined) {
    for (const id of Object.keys(nextPatch.subagentTurns)) {
      if (nextPatch.subagentTurns[id] !== prev.subagentTurns[id]) {
        touchTurnRecency(subagentTurnRecency, id);
      }
    }
    const protectedIds = new Set<string>();
    const activeRun = getActiveSubagentRunId();
    if (activeRun) protectedIds.add(activeRun);
    if (opts?.preserveSubagentRunId) protectedIds.add(opts.preserveSubagentRunId);
    const capped = enforceTurnMapCap(
      nextPatch.subagentTurns,
      MAX_SUBAGENT_TURN_RUNS,
      MAX_TURNS_PER_SUBAGENT,
      subagentTurnRecency,
      protectedIds.size > 0 ? protectedIds : undefined,
    );
    if (capped !== nextPatch.subagentTurns) {
      nextPatch = { ...nextPatch, subagentTurns: capped };
    }
  }

  // 4. Enforce bounded eviction caps on `directTurns` (preserving active/explicitly-fetched detail).
  if (nextPatch.directTurns !== undefined) {
    for (const id of Object.keys(nextPatch.directTurns)) {
      if (nextPatch.directTurns[id] !== prev.directTurns[id]) {
        touchTurnRecency(directTurnRecency, id);
      }
    }
    const protectedIds = new Set<string>();
    const activeSession = getActiveDirectSessionId();
    if (activeSession) protectedIds.add(activeSession);
    if (opts?.preserveDirectSessionId) protectedIds.add(opts.preserveDirectSessionId);
    const capped = enforceTurnMapCap(
      nextPatch.directTurns,
      MAX_DIRECT_TURN_SESSIONS,
      MAX_TURNS_PER_DIRECT_SESSION,
      directTurnRecency,
      protectedIds.size > 0 ? protectedIds : undefined,
    );
    if (capped !== nextPatch.directTurns) {
      nextPatch = { ...nextPatch, directTurns: capped };
    }
  }

  // 5. Enforce bounded eviction caps on `brainEvents` & `brainRuns` in tandem:
  //    - `untruncatedIds`: expanded/viewed runs and explicit detail fetches (skip both
  //      eviction and per-run 400-event truncation).
  //    - `evictionProtectedIds`: also includes parent runs with active child `subagentRuns`
  //      so they are not evicted while live subagents run, while still enforcing the
  //      per-run 400-event cap unless expanded/fetched.
  if (nextPatch.brainEvents !== undefined || nextPatch.brainRuns !== undefined) {
    const untruncatedIds = new Set<string>(getActiveBrainRunIds());
    if (opts?.preserveBrainRunId) untruncatedIds.add(opts.preserveBrainRunId);
    const evictionProtectedIds = new Set<string>(untruncatedIds);
    const currentSubagentRuns = nextPatch.subagentRuns ?? prev.subagentRuns;
    for (const sr of currentSubagentRuns) {
      if (sr.brain_run_id && isActiveSubagentStatus(sr.status)) {
        evictionProtectedIds.add(sr.brain_run_id);
      }
    }

    if (nextPatch.brainRuns !== undefined) {
      const prevById = new Map(prev.brainRuns.map((r) => [r.id, r]));
      // Iterate tail-to-head because `brainRuns` is ordered newest-first.
      for (let i = nextPatch.brainRuns.length - 1; i >= 0; i--) {
        const r = nextPatch.brainRuns[i];
        dropEvictedBrainRun(r.id);
        if (prevById.get(r.id) !== r) {
          touchTurnRecency(brainEventRecency, r.id);
        }
      }
    }

    if (nextPatch.brainEvents !== undefined) {
      for (const id of Object.keys(nextPatch.brainEvents)) {
        if (nextPatch.brainEvents[id] !== prev.brainEvents[id]) {
          touchTurnRecency(brainEventRecency, id);
        }
      }
    }

    const evictedBrainIds = new Set<string>();

    if (nextPatch.brainEvents !== undefined) {
      const capped = enforceTurnMapCap(
        nextPatch.brainEvents,
        MAX_BRAIN_EVENT_RUNS,
        MAX_EVENTS_PER_BRAIN_RUN,
        brainEventRecency,
        untruncatedIds.size > 0 ? untruncatedIds : undefined,
        evictionProtectedIds.size > 0 ? evictionProtectedIds : undefined,
      );
      if (capped !== nextPatch.brainEvents) {
        for (const id of Object.keys(nextPatch.brainEvents)) {
          if (!(id in capped)) evictedBrainIds.add(id);
        }
        nextPatch = { ...nextPatch, brainEvents: capped };
      }
    }

    const baseBrainRuns = nextPatch.brainRuns ?? prev.brainRuns;
    let nextBrainRuns = baseBrainRuns;
    if (evictedBrainIds.size > 0) {
      for (const r of baseBrainRuns) {
        if (evictedBrainIds.has(r.id)) cacheEvictedBrainRun(r);
      }
      nextBrainRuns = baseBrainRuns.filter((r) => !evictedBrainIds.has(r.id));
    }

    if (nextBrainRuns.length > MAX_BRAIN_EVENT_RUNS) {
      const cappedRuns = enforceBrainRunsCap(
        nextBrainRuns,
        MAX_BRAIN_EVENT_RUNS,
        brainEventRecency,
        evictionProtectedIds.size > 0 ? evictionProtectedIds : undefined,
      );
      if (cappedRuns !== nextBrainRuns) {
        const keptRunIds = new Set(cappedRuns.map((r) => r.id));
        for (const r of nextBrainRuns) {
          if (!keptRunIds.has(r.id)) {
            evictedBrainIds.add(r.id);
            cacheEvictedBrainRun(r);
          }
        }
        nextBrainRuns = cappedRuns;
      }
    }

    if (nextBrainRuns !== baseBrainRuns) {
      nextPatch = { ...nextPatch, brainRuns: nextBrainRuns };
    }

    if (evictedBrainIds.size > 0) {
      const baseBrainEvents = nextPatch.brainEvents ?? prev.brainEvents;
      let nextBrainEvents = baseBrainEvents;
      for (const id of evictedBrainIds) {
        if (id in nextBrainEvents) {
          if (nextBrainEvents === baseBrainEvents) nextBrainEvents = { ...baseBrainEvents };
          delete nextBrainEvents[id];
        }
      }
      if (nextBrainEvents !== baseBrainEvents) {
        nextPatch = { ...nextPatch, brainEvents: nextBrainEvents };
      }
    }
  }

  return nextPatch;
}

function setStateWithOptions(
  patch: Partial<AppState> | ((s: AppState) => Partial<AppState>),
  opts?: SetStateOptions,
): void {
  const prev = useAppStore.getState();
  const raw = typeof patch === "function" ? patch(prev) : patch;
  if (!raw || typeof raw !== "object") return;
  if (Object.keys(raw).length === 0) return;

  const transformed = transformPatch(prev, raw, opts);
  const changed: Partial<AppState> = {};
  let hasChange = false;
  for (const key of Object.keys(transformed) as Array<keyof AppState>) {
    const val = transformed[key];
    if (!Object.is(prev[key], val)) {
      (changed as Record<string, unknown>)[key] = val;
      hasChange = true;
    }
  }
  if (!hasChange) return;

  useAppStore.setState(changed);
}

/**
 * Imperative state update with patch transforms (avatar absorption, eviction caps)
 * and strict no-op bailouts for empty or unchanged patches.
 */
export function setState(patch: Partial<AppState> | ((s: AppState) => Partial<AppState>)): void {
  setStateWithOptions(patch);
}

/**
 * Explicitly merge full subagent turn detail into the store without truncation/eviction for `runId`.
 * When `opts.requestGen` is supplied, stale responses (generation mismatch or switched-away run) are dropped.
 */
export function setSubagentTurnsDetail(
  runId: string,
  turns: AcpTurn[],
  opts?: { requestGen?: number },
): boolean {
  if (
    opts?.requestGen !== undefined &&
    (opts.requestGen !== getSubagentDetailGen() || getActiveSubagentRunId() !== runId)
  ) {
    return false;
  }
  setStateWithOptions(
    (cur) => ({
      subagentTurns: {
        ...cur.subagentTurns,
        [runId]: mergeTurnSnapshot(cur.subagentTurns[runId] ?? [], turns),
      },
    }),
    { preserveSubagentRunId: runId },
  );
  return true;
}

/**
 * Explicitly merge full direct-session turn detail into the store without truncation/eviction for `sessionId`.
 * When `opts.requestGen` is supplied, stale responses (generation mismatch or switched-away session) are dropped.
 */
export function setDirectTurnsDetail(
  sessionId: string,
  turns: AcpTurn[],
  opts?: { requestGen?: number },
): boolean {
  if (
    opts?.requestGen !== undefined &&
    (opts.requestGen !== getDirectDetailGen() || getActiveDirectSessionId() !== sessionId)
  ) {
    return false;
  }
  setStateWithOptions(
    (cur) => ({
      directTurns: {
        ...cur.directTurns,
        [sessionId]: mergeTurnSnapshot(cur.directTurns[sessionId] ?? [], turns),
      },
    }),
    { preserveDirectSessionId: sessionId },
  );
  return true;
}

/**
 * Explicitly merge full brain-run event detail into the store without truncation/eviction for `runId`.
 * When `opts.requestGen` is supplied, stale responses (generation mismatch or collapsed run) are dropped.
 */
export function setBrainEventsDetail(
  runId: string,
  events: BrainEventView[],
  opts?: { requestGen?: number },
): boolean {
  if (
    opts?.requestGen !== undefined &&
    (opts.requestGen !== getBrainDetailGen() || !getActiveBrainRunIds().has(runId))
  ) {
    return false;
  }
  setStateWithOptions(
    (cur) => ({
      brainEvents: {
        ...cur.brainEvents,
        [runId]: mergeBrainEventSnapshot(cur.brainEvents[runId] ?? [], events),
      },
    }),
    { preserveBrainRunId: runId },
  );
  return true;
}

// ---------- Avatar & Toast actions ----------

/** 图片 404：该版本记为无头像，避免反复请求。 */
export function noteAvatarMiss(userId: string, version: number): void {
  setState((s) => {
    const merged = mergeAvatar(s.avatars[userId], { version, has: false });
    if (s.avatars[userId]?.version === merged.version && s.avatars[userId]?.has === merged.has) {
      return {};
    }
    return {
      avatars: { ...s.avatars, [userId]: merged },
    };
  });
}

function scheduleToastDismiss(id: string, ms = 5000): void {
  setToastTimer(
    id,
    setTimeout(() => {
      deleteToastTimerRef(id);
      dismissToast(id);
    }, ms),
  );
}

/** timeoutMs 传 0 = 常驻不自动消失（MM4「下载中…」在途提示，由结果 toast 接替） */
export function pushToast(t: Omit<Toast, "id" | "ts">, opts?: { timeoutMs?: number }): string {
  const id = newClientId();
  setState((s) => {
    const kept = s.toasts.slice(-3);
    if (s.toasts.length > kept.length) {
      for (const old of s.toasts.slice(0, s.toasts.length - kept.length)) clearToastTimer(old.id);
    }
    return {
      toasts: [...kept, { ...t, id, ts: Date.now() }],
    };
  });
  const ms = opts?.timeoutMs ?? 5000;
  if (ms > 0) scheduleToastDismiss(id, ms);
  return id;
}

/** MM4：更新已弹出的 toast（下载中 → 结果）；结果重新计 5s 消失 */
export function updateToast(id: string, patch: Partial<Omit<Toast, "id" | "ts">>): void {
  clearToastTimer(id);
  let exists = false;
  setState((s) => {
    if (!s.toasts.some((t) => t.id === id)) return {};
    exists = true;
    return {
      toasts: s.toasts.map((t) => (t.id === id ? { ...t, ...patch } : t)),
    };
  });
  if (exists) scheduleToastDismiss(id);
}

export function dismissToast(id: string): void {
  clearToastTimer(id);
  setState((s) => {
    const next = s.toasts.filter((t) => t.id !== id);
    return next.length === s.toasts.length ? {} : { toasts: next };
  });
}

// ---------- 本地快照（T1：离线启动回放用） ----------

let cacheTimer: ReturnType<typeof setTimeout> | null = null;
let suppressCachePersist = false;

export function cancelCachePersist(): void {
  if (cacheTimer != null) {
    clearTimeout(cacheTimer);
    cacheTimer = null;
  }
}

export function scheduleCachePersist(): void {
  if (suppressCachePersist) return;
  cancelCachePersist();
  cacheTimer = setTimeout(persistSnapshot, 500);
}

export function persistSnapshot() {
  cancelCachePersist();
  const { me, conversations, messages, friends } = useAppStore.getState();
  // 凭据已清（登出/被踢/换号）就不得再写：防抖窗口里清过的快照不能被救活
  if (!me || typeof localStorage === "undefined" || loadSession()?.user.id !== me.id) return;
  // 已打开过的会话排前（touchRecent 顺序），仅被别的路径加载过消息的排后——丢消息时也先丢后者
  const recent = getRecent().filter((id) => messages[id]?.length);
  const ids = [...recent, ...Object.keys(messages).filter((id) => !recent.includes(id))];
  // Windows 待发消息由 SQLite 队列单独恢复，快照只包含已确认的消息。
  const data = { conversations, friends, recent: ids, messages };
  if (nativeDesktop) {
    const snapshot = serializeSnapshot(data, true);
    if (snapshot) nativeSaveSnapshot(snapshot);
    return Boolean(snapshot);
  }
  writeLocalCache(localStorage, cacheKey(serverScope(), me.id), data);
}

function withoutCachePersist(fn: () => void) {
  suppressCachePersist = true;
  cancelCachePersist();
  try {
    fn();
  } finally {
    cancelCachePersist();
    suppressCachePersist = false;
  }
}

/** 清理本机已落盘的消息缓存与内存中已确认消息（保留 seq <= 0 的待发队列），并重置历史加载标记。 */
export function clearLocalMessageCache(): void {
  withoutCachePersist(() => {
    clearRecent();
    resetMessageRecency();
    const me = useAppStore.getState().me;
    if (me && typeof localStorage !== "undefined") {
      removeLocalCache(localStorage, cacheKey(serverScope(), me.id));
    }
    if (nativeDesktop) void nativeClearSnapshot().catch(console.error);
    useAppStore.setState((s) => {
      const messages: Record<string, MessageView[]> = {};
      for (const id in s.messages) {
        const pending = s.messages[id].filter((m) => m.seq <= 0);
        if (pending.length) messages[id] = pending;
      }
      return { messages, historyLoaded: {}, hasMore: {} };
    });
  });
}

useAppStore.subscribe((next, prev) => {
  if (next.activeConv !== prev.activeConv && next.activeConv) {
    touchRecent(next.activeConv);
  }
  if (
    !suppressCachePersist &&
    (next.me !== prev.me ||
      next.conversations !== prev.conversations ||
      next.messages !== prev.messages ||
      next.friends !== prev.friends ||
      next.activeConv !== prev.activeConv)
  ) {
    scheduleCachePersist();
  }
});

// ---------- 会话草稿（V2 P1-3） ----------

let draftTimer: ReturnType<typeof setTimeout> | null = null;
const pendingDraftText = new Map<string, DraftEntry | undefined>();

function cancelDraftTimer(): void {
  if (draftTimer != null) clearTimeout(draftTimer);
  draftTimer = null;
}

function applyDraftEntry(
  base: Record<string, DraftEntry>,
  convId: string,
  entry: DraftEntry | undefined,
): Record<string, DraftEntry> {
  const prev = base[convId];
  if (entry === prev || (entry?.text === prev?.text && entry?.reuse === prev?.reuse && entry?.ai === prev?.ai)) {
    return base;
  }
  const next = { ...base };
  if (entry) next[convId] = entry;
  else delete next[convId];
  return next;
}

function mergedDraftsSnapshot(base: Record<string, DraftEntry>): Record<string, DraftEntry> {
  let next = base;
  for (const [convId, entry] of pendingDraftText) {
    next = applyDraftEntry(next, convId, entry);
  }
  return next;
}

function persistDraftsToStorage(drafts: Record<string, DraftEntry>) {
  const { me } = getState();
  if (me && typeof localStorage !== "undefined") {
    writeDrafts(localStorage, serverScope(), me.id, drafts);
  }
}

function scheduleDraftPersist() {
  cancelDraftTimer();
  draftTimer = setTimeout(() => {
    draftTimer = null;
    persistDraftsToStorage(mergedDraftsSnapshot(getState().drafts));
  }, 300);
}

/** 读取某会话最新草稿（优先取未广播的活跃输入缓冲） */
export function getDraft(convId: string): DraftEntry | undefined {
  return pendingDraftText.has(convId) ? pendingDraftText.get(convId) : getState().drafts[convId];
}

/** 输入时逐次更新提及位置，但不广播全局 store；仍沿用 300ms 防抖落盘。 */
export function stageDraftText(convId: string, text: string, editRange?: DraftTextEditRange) {
  const prev = getDraft(convId);
  if ((prev?.text ?? "") === text) return;
  pendingDraftText.set(convId, setDraftText(prev ? { [convId]: prev } : {}, convId, text, editRange)[convId]);
  scheduleDraftPersist();
}

/** 把暂存的活跃草稿同步进全局 store（失焦 / 切会话 / 发送 / pagehide 时调用） */
export function commitDraft(convId?: string) {
  let next: Record<string, DraftEntry>;
  const drafts = getState().drafts;
  if (convId !== undefined) {
    if (!pendingDraftText.has(convId)) return;
    const entry = pendingDraftText.get(convId);
    pendingDraftText.delete(convId);
    next = applyDraftEntry(drafts, convId, entry);
  } else {
    if (pendingDraftText.size === 0) return;
    next = mergedDraftsSnapshot(drafts);
    pendingDraftText.clear();
  }
  if (next !== drafts) setState({ drafts: next });
  scheduleDraftPersist();
}

/** 草稿表更新统一入口：合并未广播的活跃输入缓冲 + state 立即生效 + localStorage 防抖 300ms 落盘 */
export function updateDrafts(fn: (d: Record<string, DraftEntry>) => Record<string, DraftEntry>) {
  setState((s) => {
    const base = mergedDraftsSnapshot(s.drafts);
    pendingDraftText.clear();
    const next = fn(base);
    return next === s.drafts ? {} : { drafts: next };
  });
  scheduleDraftPersist();
}

/** 更新某会话草稿文本，并同步跟踪自动 @提及位置。 */
export function setDraft(convId: string, text: string, editRange?: DraftTextEditRange) {
  stageDraftText(convId, text, editRange);
  commitDraft(convId);
}

/** 挂上/摘掉某会话的「复用附件」chip；chip 独立存在（文字可为空） */
export function setDraftReuse(convId: string, reuse: DraftReuse | null): void {
  updateDrafts((d) => {
    const next = { ...d };
    const cur = next[convId] ?? { text: "" };
    if (reuse) next[convId] = { ...cur, reuse };
    else if (cur.text || cur.ai) next[convId] = { text: cur.text, ...(cur.ai ? { ai: cur.ai } : {}) };
    else delete next[convId];
    return next;
  });
}

/** 局部合并某会话草稿中的 AI 结构化选择（仅改传入字段，避免陈旧闭包覆写最新选择） */
export function patchDraftAi(convId: string, patch: DraftAiPatch) {
  updateDrafts((d) => mergeDraftAi(d, convId, patch));
}

/** 发送完成后基于最新草稿仅清理本次发送快照中的引用消息与回复目标，保留上传期间修改的其他 AI 选项与新引用 */
export function clearDraftAiSentRefs(
  convId: string,
  sentIds: readonly string[],
  sentReply?: SentAiReplyRef | string,
) {
  if (sentIds.length === 0 && !sentReply) return;
  updateDrafts((d) => clearSentAiRefs(d, convId, sentIds, sentReply));
}

/** 更新某会话草稿中的 AI 结构化选择（项目/身份/模型/思考/权限/引用消息） */
export function setDraftAi(convId: string, ai: DraftAiContext | null) {
  updateDrafts((d) => {
    const next = { ...d };
    const cur = next[convId] ?? { text: "" };
    const hasAi = hasDraftAiFields(ai ?? undefined);
    if (hasAi && ai) {
      next[convId] = { ...cur, ai };
    } else if (cur.text || cur.reuse) {
      next[convId] = { text: cur.text, ...(cur.reuse ? { reuse: cur.reuse } : {}) };
    } else {
      delete next[convId];
    }
    return next;
  });
}

/** 立即把当前草稿表落盘（pagehide 时调用，堵住防抖窗口丢草稿） */
export function flushDrafts() {
  cancelDraftTimer();
  const merged = mergedDraftsSnapshot(getState().drafts);
  pendingDraftText.clear();
  if (merged !== getState().drafts) {
    setState({ drafts: merged });
  }
  persistDraftsToStorage(merged);
}

/**
 * 原子重置所有六个领域切片，取消在途缓存/草稿/toast 定时器。
 * 返回空对象以兼容旧调用 `setState(resetSessionState())`。
 */
export function resetSessionState(): Partial<AppState> {
  pendingDraftText.clear();
  withoutCachePersist(() => {
    cancelDraftTimer();
    clearToastTimers();
    resetMessageRecency();
    resetTurnRecency();
    useAppStore.setState(initialAppState());
  });
  return {};
}

// ---------- 跨领域纯函数 ----------

/** 这个会话此刻是否正打开在会话页上 */
export function isViewing(
  s: Pick<ChatState, "activeConv"> & Pick<AuthShellState, "tab">,
  id: string,
): boolean {
  return s.activeConv === id && s.tab === "chats";
}

/**
 * 新消息是否触发应用内提示：非本人所发、非当前打开的会话；
 * 静音会话抑制提示，但 @本人 可突破静音（§8.3）。
 */
export function shouldNotify(
  s: Pick<AuthShellState, "me" | "tab"> & Pick<ChatState, "activeConv" | "conversations">,
  m: MessageView,
): boolean {
  if (s.me == null || isOwnMessage(m, s.me.id) || m.notify_silent) return false;
  if (isViewing(s, m.conversation_id)) return false;
  const conv = s.conversations.find((c) => c.id === m.conversation_id);
  if (conv && isMuted(conv) && !m.mentions.includes(s.me.id)) return false;
  return true;
}

/** 重连批量刷新：回包按同一 id+version 规则合并；last_message 引用同 id 时换新 */
export function applyRefreshed(
  s: Pick<ChatState, "messages" | "conversations" | "replyingTo"> &
    Pick<SupervisorState, "localPendingReplies" | "localApprovals">,
  convId: string,
  incoming: MessageView[],
): Partial<AppState> {
  if (incoming.length === 0) return {};
  const cached = s.messages[convId] ?? [];
  const byId = new Map(cached.map((m) => [m.id, m]));
  const merge = (m: MessageView) => {
    const old = byId.get(m.id);
    byId.set(m.id, old ? selectMessage(old, m) : m);
  };
  for (const c of s.conversations) {
    if (c.id === convId && c.last_message) merge(c.last_message);
  }
  incoming.filter((m) => m.conversation_id === convId).forEach(merge);
  const withReply = (m: MessageView): MessageView => {
    if (m.deleted_at || m.reply_to_preview === null) return m;
    const source = m.reply_to_id && byId.get(m.reply_to_id);
    return source && !(m.reply_to_preview?.deleted && !source.deleted_at)
      ? { ...m, reply_to_preview: replyPreview(source) }
      : m;
  };
  const ids = new Set([
    ...cached.map((m) => m.id),
    ...incoming.filter((m) => m.conversation_id === convId).map((m) => m.id),
  ]);
  const list = [...ids].map((id) => withReply(byId.get(id)!)).sort(compareMessages);
  // 服务端消息回显到达后，清除对应的本机待补传回复与重复审批条目（零重复气泡）
  const convIncoming = incoming.filter(
    (m) => m.conversation_id === convId && !m.id.startsWith("client:"),
  );
  let localPendingReplies = s.localPendingReplies;
  const curPending = s.localPendingReplies[convId];
  if (curPending?.length && convIncoming.length) {
    const seenIds = new Set(convIncoming.map((m) => m.id));
    const seenClientIds = new Set(convIncoming.map((m) => m.client_msg_id).filter(Boolean));
    const filtered = curPending.filter(
      (r) =>
        !(r.server_msg_id && seenIds.has(r.server_msg_id)) &&
        !seenClientIds.has(r.reply_client_msg_id),
    );
    if (filtered.length !== curPending.length) {
      localPendingReplies = { ...s.localPendingReplies, [convId]: filtered };
    }
  }
  let localApprovals = s.localApprovals;
  const curAppr = s.localApprovals[convId];
  if (curAppr?.length && convIncoming.length) {
    const syncedApprIds = new Set(
      convIncoming
        .map((m) => m.supervisor_approval?.id)
        .filter((id): id is string => Boolean(id)),
    );
    if (syncedApprIds.size > 0) {
      const filtered = curAppr.filter(
        (a) =>
          !syncedApprIds.has(a.id) &&
          !(a.server_approval_id && syncedApprIds.has(a.server_approval_id)),
      );
      if (filtered.length !== curAppr.length) {
        localApprovals = { ...s.localApprovals, [convId]: filtered };
      }
    }
  }
  return {
    messages: { ...s.messages, [convId]: list },
    ...(localPendingReplies !== s.localPendingReplies ? { localPendingReplies } : {}),
    ...(localApprovals !== s.localApprovals ? { localApprovals } : {}),
    conversations: s.conversations.map((c) =>
      c.id === convId && c.last_message
        ? { ...c, last_message: withReply(byId.get(c.last_message.id)!) }
        : c,
    ),
    replyingTo:
      s.replyingTo?.conversation_id === convId
        ? withReply(byId.get(s.replyingTo.id) ?? s.replyingTo)
        : s.replyingTo,
  };
}

/** 生命周期广播（编辑/删除/reaction）唯一合并入口 */
export function applyUpdatedMessage(
  s: Pick<ChatState, "messages" | "conversations" | "replyingTo"> &
    Pick<SupervisorState, "localPendingReplies" | "localApprovals">,
  m: MessageView,
): Partial<AppState> {
  return applyRefreshed(s, m.conversation_id, [m]);
}

/**
 * 实时消息。同一 id 再投递一次不重复加未读。
 * foreground=false（窗口在后台）时打开着的会话也照常计未读，回到前台再补报已读。
 */
export function applyLiveMessage(
  s: Pick<AuthShellState, "me" | "tab"> &
    Pick<ChatState, "activeConv" | "conversations" | "messages" | "replyingTo"> &
    Pick<PresenceState, "typing"> &
    Pick<SupervisorState, "localPendingReplies" | "localApprovals">,
  m: MessageView,
  foreground = true,
): Partial<AppState> {
  const list = s.messages[m.conversation_id] ?? [];
  const exists =
    list.some((x) => x.id === m.id) || s.conversations.some((c) => c.last_message?.id === m.id);
  const refreshed = applyRefreshed(s, m.conversation_id, [m]);
  const isActive = isViewing(s, m.conversation_id) && foreground;
  const mine = isOwnMessage(m, s.me?.id);
  const { [m.conversation_id]: _typing, ...typing } = s.typing;
  return {
    ...refreshed,
    conversations: sortConversations(
      (refreshed.conversations ?? s.conversations).map((c) =>
        c.id === m.conversation_id
          ? {
              ...c,
              last_message: selectLast(
                c.last_message,
                refreshed.messages?.[m.conversation_id].find((x) => x.id === m.id) ?? m,
              ),
              last_seq: Math.max(c.last_seq, m.seq),
              unread_count: exists || mine || isActive ? c.unread_count : c.unread_count + 1,
              has_mention:
                c.has_mention ||
                (!exists && !mine && !isActive && s.me != null && m.mentions.includes(s.me.id)),
            }
          : c,
      ),
    ),
    typing,
  };
}

/** 断线补齐。未读以目录刷新为准，这里只补线程和更新的预览。 */
export function applySyncMessages(
  s: Pick<ChatState, "conversations" | "messages" | "replyingTo"> &
    Pick<PresenceState, "typing"> &
    Pick<SupervisorState, "localPendingReplies" | "localApprovals">,
  conversationId: string,
  incoming: MessageView[],
): Partial<AppState> {
  if (incoming.length === 0) return {};
  const refreshed = applyRefreshed(s, conversationId, incoming);
  const { [conversationId]: _typing, ...typing } = s.typing;
  return {
    ...refreshed,
    typing,
    conversations: sortConversations(
      (refreshed.conversations ?? s.conversations).map((c) => {
        if (c.id !== conversationId) return c;
        let last = c.last_message;
        let lastSeq = c.last_seq;
        for (const m of refreshed.messages?.[conversationId] ?? incoming) {
          if (m.id.startsWith("client:")) continue;
          last = selectLast(last, m);
          if (m.seq > lastSeq) lastSeq = m.seq;
        }
        return { ...c, last_message: last, last_seq: lastSeq };
      }),
    ),
  };
}

/** 目录快照和 read_sync 共用同一条已读边界，只保留边界之后的未读与提及。 */
export function applyReadWatermark(
  s: Pick<AppState, "messages" | "me">,
  c: ConversationView,
  seq: number,
): { conversation: ConversationView; incomplete: boolean } {
  const unread = Math.min(c.unread_count, Math.max(0, c.last_seq - seq));
  if (unread === 0) {
    return {
      conversation: c.unread_count || c.has_mention ? { ...c, unread_count: 0, has_mention: false } : c,
      incomplete: false,
    };
  }
  const remaining = (s.messages[c.id] ?? []).filter((m) =>
    !m.id.startsWith("client:") && m.seq > c.last_seq - unread && m.seq <= c.last_seq);
  const last = c.last_message;
  if (last?.seq === c.last_seq && !remaining.some((m) => m.seq === last.seq)) remaining.push(last);
  const incomplete = remaining.length !== unread;
  const mentioned = remaining.some((m) => !m.deleted_at && m.mentions.includes(s.me?.id ?? ""));
  return {
    conversation: { ...c, unread_count: unread, has_mention: mentioned || (incomplete && c.has_mention) },
    incomplete,
  };
}

/** 会话不再可访问（refresh 403/404）：丢弃本地消息缓存与滚动状态 */
export function dropConversationCache(
  s: Pick<ChatState, "messages" | "hasMore" | "historyLoaded"> & Pick<PresenceState, "typing">,
  convId: string,
): Partial<AppState> {
  const messages = { ...s.messages };
  delete messages[convId];
  const hasMore = { ...s.hasMore };
  delete hasMore[convId];
  const historyLoaded = { ...s.historyLoaded };
  delete historyLoaded[convId];
  const typing = { ...s.typing };
  delete typing[convId];
  return { messages, hasMore, historyLoaded, typing };
}

/**
 * 退群/解散后的本地收口：列表摘掉该会话，正在看它则切走，本地消息缓存一并丢弃。
 * 不能再回拉 detail——已非成员只会 403，会把整次刷新拖垮。
 */
export function applyGroupLeft(
  s: Pick<
    ChatState,
    "messages" | "hasMore" | "historyLoaded" | "conversations" | "activeConv" | "pendingJump"
  > &
    Pick<PresenceState, "typing">,
  convId: string,
): Partial<AppState> {
  return {
    ...dropConversationCache(s, convId),
    conversations: s.conversations.filter((c) => c.id !== convId),
    ...(s.activeConv === convId ? { activeConv: null } : {}),
    ...(s.pendingJump?.convId === convId ? { pendingJump: null } : {}),
  };
}

export function applyApprovalUpdated(
  s: Pick<ChatState, "messages" | "conversations"> &
    Pick<SupervisorState, "localApprovals" | "subagentRuns" | "subagentRunHosts">,
  convId: string,
  messageId: string | null | undefined,
  approval: SupervisorApprovalView,
): Partial<AppState> {
  const matchMsg = (m: MessageView) =>
    Boolean(
      (messageId && m.id === messageId) ||
        m.supervisor_approval?.id === approval.id ||
        m.supervisor_approval?.server_approval_id === approval.id ||
        (approval.server_approval_id &&
          m.supervisor_approval?.id === approval.server_approval_id),
    );
  const list = s.messages[convId];
  const messages = list?.some(matchMsg)
    ? {
        ...s.messages,
        [convId]: list.map((m) => (matchMsg(m) ? { ...m, supervisor_approval: approval } : m)),
      }
    : s.messages;
  const conversations = s.conversations.some(
    (c) => c.id === convId && c.last_message && matchMsg(c.last_message),
  )
    ? s.conversations.map((c) =>
        c.id === convId && c.last_message && matchMsg(c.last_message)
          ? { ...c, last_message: { ...c.last_message, supervisor_approval: approval } }
          : c,
      )
    : s.conversations;
  const curLocal = s.localApprovals[convId];
  const localApprovals = curLocal?.some(
    (a) => a.id === approval.id || a.server_approval_id === approval.id,
  )
    ? {
        ...s.localApprovals,
        [convId]: curLocal.map((a) =>
          a.id === approval.id || a.server_approval_id === approval.id
            ? { ...a, ...approval }
            : a,
        ),
      }
    : s.localApprovals;
  // 审批状态变更后同步更新对应 subagentRun 的 waiting_approval ↔ running，避免远端 UI 角标滞留
  let subagentRuns = s.subagentRuns;
  let subagentRunHosts = s.subagentRunHosts;
  const runId = approval.subagent_run_id;
  if (runId) {
    if (approval.host_id) {
      subagentRunHosts = mergeSubagentRunHosts(subagentRunHosts, [{ id: runId }], approval.host_id);
    }
    const target = s.subagentRuns.find((r) => r.id === runId);
    if (target) {
      if (
        approval.status === "pending" &&
        (target.status === "running" || target.status === "pending")
      ) {
        subagentRuns = s.subagentRuns.map((r) =>
          r.id === runId ? { ...r, status: "waiting_approval" } : r,
        );
      } else if (approval.status !== "pending" && target.status === "waiting_approval") {
        const nextMsgs = messages[convId] ?? [];
        const nextLocal = localApprovals[convId] ?? [];
        const hasOtherPending =
          nextMsgs.some(
            (m) =>
              m.supervisor_approval &&
              m.supervisor_approval.subagent_run_id === runId &&
              m.supervisor_approval.status === "pending",
          ) || nextLocal.some((a) => a.subagent_run_id === runId && a.status === "pending");
        if (!hasOtherPending) {
          subagentRuns = s.subagentRuns.map((r) =>
            r.id === runId ? { ...r, status: "running" } : r,
          );
        }
      }
    }
  }
  return {
    ...(messages !== s.messages ? { messages } : {}),
    ...(conversations !== s.conversations ? { conversations } : {}),
    ...(localApprovals !== s.localApprovals ? { localApprovals } : {}),
    ...(subagentRuns !== s.subagentRuns ? { subagentRuns } : {}),
    ...(subagentRunHosts !== s.subagentRunHosts ? { subagentRunHosts } : {}),
  };
}

export function applyLocalHostEvent(
  s: AppState,
  ev: HostBridgeEvent,
  localHostId?: string | null,
): Partial<AppState> {
  switch (ev.type) {
    case "host_status": {
      if (!ev.host_id) return {};
      const acpHosts = s.acpHosts.map((h) =>
        h.id === ev.host_id ? { ...h, online: ev.online } : h,
      );
      const supervisors = s.supervisors.map((sup) =>
        sup.host_id === ev.host_id ? { ...sup, host_online: ev.online } : sup,
      );
      return { acpHosts, supervisors };
    }
    case "supervisor_step":
      return applySupervisorActivity(s, ev);
    case "supervisor_local_reply": {
      const convId = ev.conversation_id;
      const serverMsgs = s.messages[convId] ?? [];
      if (
        serverMsgs.some(
          (m) =>
            !m.id.startsWith("client:") &&
            ((ev.reply_client_msg_id && m.client_msg_id === ev.reply_client_msg_id) ||
              (ev.server_msg_id && m.id === ev.server_msg_id)),
        )
      ) {
        return {};
      }
      const prev = s.localPendingReplies[convId] ?? [];
      const idx = prev.findIndex(
        (r) => r.id === ev.id || r.reply_client_msg_id === ev.reply_client_msg_id,
      );
      const nextList = idx >= 0 ? prev.map((r, i) => (i === idx ? ev : r)) : [...prev, ev];
      const act = s.supervisorActivity[convId];
      const clearAct = act && !act.is_error ? clearSupervisorActivity(s, convId) : {};
      return {
        ...clearAct,
        localPendingReplies: { ...s.localPendingReplies, [convId]: nextList },
      };
    }
    case "reply_status_updated": {
      const convId = ev.conversation_id;
      const prev = s.localPendingReplies[convId];
      if (!prev?.length) return {};
      const serverMsgs = s.messages[convId] ?? [];
      const echoed =
        ev.status === "synced" &&
        serverMsgs.some(
          (m) =>
            !m.id.startsWith("client:") &&
            ((ev.server_msg_id && m.id === ev.server_msg_id) ||
              m.client_msg_id === ev.reply_client_msg_id),
        );
      const nextList = echoed
        ? prev.filter((r) => r.id !== ev.id && r.reply_client_msg_id !== ev.reply_client_msg_id)
        : prev.map((r) =>
            r.id === ev.id || r.reply_client_msg_id === ev.reply_client_msg_id
              ? {
                  ...r,
                  status: ev.status,
                  server_msg_id: ev.server_msg_id ?? r.server_msg_id,
                  error_text: ev.error_text ?? r.error_text,
                }
              : r,
          );
      return {
        localPendingReplies: { ...s.localPendingReplies, [convId]: nextList },
      };
    }
    case "message_id_bound": {
      const convId = ev.conversation_id;
      const prev = s.localPendingReplies[convId];
      if (!prev?.length) return {};
      const nextList = prev.map((r) =>
        r.source_client_msg_id === ev.client_msg_id
          ? { ...r, reply_to_server_msg_id: ev.server_msg_id }
          : r,
      );
      return {
        localPendingReplies: { ...s.localPendingReplies, [convId]: nextList },
      };
    }
    case "subagent_upserted": {
      const nextRuns = mergeSubagentRuns(s.subagentRuns, [ev.run], { live: true });
      const subagentRunHosts = mergeSubagentRunHosts(s.subagentRunHosts, [ev.run], localHostId);
      return {
        ...(nextRuns !== s.subagentRuns ? { subagentRuns: nextRuns } : {}),
        ...(subagentRunHosts !== s.subagentRunHosts ? { subagentRunHosts } : {}),
      };
    }
    case "subagent_turn": {
      if (typeof ev.turn.updated_at === "string" && ev.turn.updated_at) {
        noteLiveSubagentTimestamp(ev.run_id, ev.turn.updated_at);
      }
      const nextTurns = upsertById(s.subagentTurns[ev.run_id] ?? [], ev.turn).sort(
        (a, b) => a.seq - b.seq,
      );
      return {
        subagentTurns: { ...s.subagentTurns, [ev.run_id]: nextTurns },
      };
    }
    case "brain_run_upserted":
      return { brainRuns: upsertById(s.brainRuns, ev.run, false) };
    case "brain_event": {
      const cur = s.brainEvents[ev.run_id] ?? [];
      if (cur.some((e) => e.id === ev.event.id && e.seq === ev.event.seq)) return {};
      // Normalize real/synthetic collisions before enforcing the cache cap.
      const next = mergeBrainEventSnapshot(cur, [ev.event]);
      const patch: Partial<AppState> = {
        brainEvents: { ...s.brainEvents, [ev.run_id]: next },
      };
      if (!s.brainRuns.some((r) => r.id === ev.run_id)) {
        const restored = getEvictedBrainRun(ev.run_id);
        const runRow: BrainRunView = restored ?? {
          id: ev.run_id,
          conversation_id: ev.conversation_id || ev.event.conversation_id,
          trigger_kind: "unknown",
          status: "unknown",
          resumed: false,
          model: "",
          thinking_requested: "",
          thinking_actual: "",
          started_at: ev.event.created_at || new Date().toISOString(),
        };
        patch.brainRuns = upsertById(s.brainRuns, runRow, false);
      }
      return patch;
    }
    case "approval_created":
    case "approval_updated": {
      const convId = ev.conversation_id;
      const appr = ev.approval;
      const serverHas = (s.messages[convId] ?? []).some(
        (m) =>
          m.supervisor_approval &&
          (m.supervisor_approval.id === appr.id ||
            (appr.server_approval_id && m.supervisor_approval.id === appr.server_approval_id)),
      );
      const updatedMsgs = applyApprovalUpdated(s, convId, appr.message_id, appr);
      if (serverHas) return updatedMsgs;
      const prev = s.localApprovals[convId] ?? [];
      const idx = prev.findIndex(
        (a) =>
          a.id === appr.id ||
          (appr.server_approval_id && a.server_approval_id === appr.server_approval_id),
      );
      const nextList =
        idx >= 0 ? prev.map((a, i) => (i === idx ? { ...a, ...appr } : a)) : [...prev, appr];
      return {
        ...updatedMsgs,
        localApprovals: { ...s.localApprovals, [convId]: nextList },
      };
    }
    case "direct_session_upserted":
      return { directSessions: upsertById(s.directSessions, ev.session, false) };
    case "direct_turn": {
      const nextTurns = upsertById(s.directTurns[ev.session_id] ?? [], ev.turn).sort(
        (a, b) => a.seq - b.seq,
      );
      return {
        directTurns: { ...s.directTurns, [ev.session_id]: nextTurns },
      };
    }
    default:
      return {};
  }
}

export function deriveHostGrantFields(
  grants: HostGrantView[],
  myUserId?: string,
): Pick<AcpHost, "my_role" | "owner_count" | "is_team"> {
  const owner_count = grants.filter((g) => g.role === "owner").length;
  const is_team = grants.some((g) => g.role !== "owner") || owner_count > 1;
  const mine = myUserId ? grants.find((g) => g.user.id === myUserId) : undefined;
  return {
    ...(mine ? { my_role: mine.role } : {}),
    owner_count,
    is_team,
  };
}

function omitKey<T>(map: Record<string, T> | undefined, key: string): Record<string, T> | undefined {
  if (!key || !map || !(key in map)) return undefined;
  const next = { ...map };
  delete next[key];
  return next;
}

export function applyAcpEvent(
  s: AppState,
  event: string,
  raw: unknown,
): Partial<AppState> {
  const data = (raw ?? {}) as Record<string, unknown>;
  switch (event) {
    case "host_deleted": {
      const hostId = String(data.host_id ?? "");
      const supervisors =
        hostId && s.supervisors.some((sup) => sup.host_id === hostId)
          ? s.supervisors.filter((sup) => sup.host_id !== hostId)
          : undefined;
      const hostConfirmedRoles = omitKey(s.hostConfirmedRoles, hostId);
      const hostGrants = omitKey(s.hostGrants, hostId);
      const hostGrantVersions = omitKey(s.hostGrantVersions, hostId);
      return {
        ...applyAcpOnlyEvent(s, event, data),
        ...(supervisors ? { supervisors } : {}),
        ...(hostConfirmedRoles ? { hostConfirmedRoles } : {}),
        ...(hostGrants ? { hostGrants } : {}),
        ...(hostGrantVersions ? { hostGrantVersions } : {}),
      };
    }
    case "host_grants_updated": {
      const hostId = String(data.host_id ?? "");
      const grants = data.grants as HostGrantView[] | undefined;
      if (!hostId || !Array.isArray(grants)) return {};
      const version =
        typeof data.version === "number" && Number.isFinite(data.version) && data.version > 0
          ? data.version
          : undefined;
      const grantFields = {
        ...deriveHostGrantFields(grants, s.me?.id),
        ...(version !== undefined ? { grant_version: version } : {}),
      };
      const hasKnownMe = Boolean(s.me?.id);
      const acpHosts =
        hasKnownMe && s.acpHosts.some((h) => h.id === hostId)
          ? s.acpHosts.map((h) =>
              h.id === hostId ? { ...h, ...grantFields, my_role: grantFields.my_role } : h,
            )
          : s.acpHosts;
      const supervisors =
        hasKnownMe && (s.supervisors ?? []).some((sup) => sup.host_id === hostId)
          ? s.supervisors.map((sup) =>
              sup.host_id === hostId
                ? {
                    ...sup,
                    my_role: grantFields.my_role as SupervisorView["my_role"],
                    ...(version !== undefined ? { grant_version: version } : {}),
                  }
                : sup,
            )
          : s.supervisors;
      const nextHostGrantVersions = { ...(s.hostGrantVersions ?? {}) };
      if (version !== undefined) {
        nextHostGrantVersions[hostId] = version;
      } else {
        delete nextHostGrantVersions[hostId];
      }
      return {
        hostGrants: { ...s.hostGrants, [hostId]: grants },
        hostGrantVersions: nextHostGrantVersions,
        ...(acpHosts !== s.acpHosts ? { acpHosts } : {}),
        ...(supervisors !== s.supervisors ? { supervisors } : {}),
      };
    }
    case "supervisor_upserted": {
      const sup = data.supervisor as SupervisorView | undefined;
      if (!sup?.bot_user_id) return {};
      const prev = (s.supervisors ?? []).find((x) => x.bot_user_id === sup.bot_user_id);
      let mergedSup = sup;
      if (
        prev &&
        typeof prev.grant_version === "number" &&
        typeof sup.grant_version === "number" &&
        prev.grant_version > sup.grant_version
      ) {
        mergedSup = {
          ...sup,
          my_role: prev.my_role,
          grant_version: prev.grant_version,
        };
      }
      const supervisors = upsertSupervisor(s.supervisors ?? [], mergedSup);
      const acpHosts = s.acpHosts.map((h) =>
        h.id === sup.host_id
          ? {
              ...h,
              supervisor: {
                bot_user_id: sup.bot_user_id,
                username: sup.username,
                display_name: sup.display_name,
                driver_kind: sup.driver_kind,
                disabled: Boolean(sup.disabled_at),
              },
            }
          : h,
      );
      return { supervisors, acpHosts };
    }
    case "supervisor_deleted": {
      const botUserId = String(data.bot_user_id ?? "");
      const hostId = String(data.host_id ?? "");
      const supervisors = (s.supervisors ?? []).filter((x) => x.bot_user_id !== botUserId);
      const acpHosts = s.acpHosts.map((h) =>
        (hostId && h.id === hostId) || h.supervisor?.bot_user_id === botUserId
          ? { ...h, supervisor: null }
          : h,
      );
      return { supervisors, acpHosts };
    }
    default:
      return applyAcpOnlyEvent(s, event, data);
  }
}
