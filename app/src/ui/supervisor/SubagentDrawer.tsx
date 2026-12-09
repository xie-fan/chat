import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import { supervisors as supervisorsApi } from "../../api";
import { hostBridge } from "../../hostBridge";
import { isLocalAcpHost } from "../../acpHost";
import { useShallow } from "zustand/react/shallow";
import {
  compareRfc3339,
  compareTurnSnapshots,
  getActiveSubagentRunId,
  getLegacyApprovalEpoch,
  getState,
  getSubagentDetailGen,
  latestSubagentAttemptIndex,
  mergeSubagentRuns,
  nextSubagentDetailRequestGen,
  noteLegacyApprovalFloor,
  noteLiveSubagentTimestamp,
  onLegacyApprovalReconcile,
  setActiveBrainRunIds,
  setActiveSubagentRunId,
  setState,
  setSubagentTurnsDetail,
  useAppStore,
} from "../../store";
import type {
  AcpDiffItem,
  AcpTurn,
  BrainRunDetailView,
  SubagentRefView,
  SubagentRunView,
  SupervisorApprovalView,
  SupervisorDelegationView,
  SupervisorView,
} from "../../types";
import { subscribeSubagentRun, unsubscribeSubagentRun } from "../../ws";
import {
  AcpTurnItem,
  groupTurnsForDisplay,
  ProcessGroupCard,
} from "../acp/AcpTurnView";
import type { ParsedFileRef } from "../filePathRef";
import {
  ChevronLeftIcon,
  ChevronRightIcon,
  CpuIcon,
  GitBranchIcon,
  RefreshIcon,
  XIcon,
} from "../icons";
import { confirmDialog } from "../Modal";
import {
  approvalStatusMeta,
  brainEventKindLabel,
  brainStatusMeta,
  brainTriggerLabel,
  fmtElapsedMs,
  formatThinkingBadge,
  hostRoleRank,
  isSubagentActive,
  subagentStateMeta,
} from "./supervisorMeta";
import { LIGHT_DISMISS_PROPS, useLightDismissDialog } from "./useLightDismissDialog";

type TopTab = "subagents" | "brain" | "delegations";
type FilterTab = "all" | "active" | "done";
type DetailTab = "output" | "prompt" | "diff";

const LEGACY_RECONCILE_RETRY_DELAYS_MS = [500, 1000, 2000] as const;
const MAX_LEGACY_RECONCILE_RETRIES = LEGACY_RECONCILE_RETRY_DELAYS_MS.length;

export interface SubagentDrawerProps {
  supervisor?: SupervisorView | null;
  conversationId?: string | null;
  hostId?: string | null;
  initialTab?: TopTab;
  initialRunId?: string | null;
  initialFallbackRef?: SubagentRefView | null;
  initialFallbackApproval?: SupervisorApprovalView | null;
  onOpenConfig?: () => void;
  onClose: () => void;
}

interface NumberedDiffLine {
  raw: string;
  oldNo: number | null;
  newNo: number | null;
  cls: string;
}

const HUNK_RE = /^@@\s+-(\d+)(?:,\d+)?\s+\+(\d+)(?:,\d+)?\s+@@/;

export function parseDiffLinesWithNumbers(lines: string[]): NumberedDiffLine[] {
  let oldLine: number | null = null;
  let newLine: number | null = null;
  return lines.map((raw) => {
    const hunk = HUNK_RE.exec(raw);
    if (hunk) {
      oldLine = Number(hunk[1]);
      newLine = Number(hunk[2]);
      return { raw, oldNo: null, newNo: null, cls: "sup-diff-line is-hunk" };
    }
    if (raw.startsWith("+++") || raw.startsWith("---")) {
      return { raw, oldNo: null, newNo: null, cls: "sup-diff-line is-meta" };
    }
    if (raw.startsWith("+")) {
      const cur = newLine;
      if (newLine !== null) newLine += 1;
      return { raw, oldNo: null, newNo: cur, cls: "sup-diff-line is-add" };
    }
    if (raw.startsWith("-")) {
      const cur = oldLine;
      if (oldLine !== null) oldLine += 1;
      return { raw, oldNo: cur, newNo: null, cls: "sup-diff-line is-del" };
    }
    const o = oldLine;
    const n = newLine;
    if (oldLine !== null) oldLine += 1;
    if (newLine !== null) newLine += 1;
    return { raw, oldNo: o, newNo: n, cls: "sup-diff-line" };
  });
}

function fmtStepClock(tsMs: number | null): string {
  if (tsMs === null || !Number.isFinite(tsMs)) return "";
  const d = new Date(tsMs);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

function eventTsMs(ev: { created_at?: string; payload?: Record<string, unknown> }): number | null {
  const rawTs = ev.payload?.ts;
  if (typeof rawTs === "number" && Number.isFinite(rawTs)) return rawTs;
  if (ev.created_at) {
    const parsed = Date.parse(ev.created_at);
    if (Number.isFinite(parsed)) return parsed;
  }
  return null;
}

function diffStatusLabel(status?: string | null): string | null {
  switch (status) {
    case "added":
      return "新增";
    case "deleted":
      return "删除";
    case "renamed":
      return "重命名";
    default:
      return null;
  }
}

function useIsWideViewport(): boolean {
  const [wide, setWide] = useState(() =>
    typeof window !== "undefined" && typeof window.matchMedia === "function"
      ? window.matchMedia("(min-width: 960px)").matches
      : false,
  );
  useEffect(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") return;
    const mq = window.matchMedia("(min-width: 960px)");
    const onChange = (e: MediaQueryListEvent) => setWide(e.matches);
    setWide(mq.matches);
    mq.addEventListener("change", onChange);
    return () => mq.removeEventListener("change", onChange);
  }, []);
  return wide;
}

function fmtShortTime(iso?: string | null): string {
  if (!iso) return "";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return "";
  return d.toLocaleString(undefined, {
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}

const DRAWER_WIDTH_STORAGE_KEY = "chat.supDrawerWidth";
const DEFAULT_DRAWER_WIDTH = 440;
const MIN_DRAWER_WIDTH = 360;
const MAX_DRAWER_WIDTH = 900;
const WIDE_DIFF_DRAWER_WIDTH = 760;

function readSavedDrawerWidth(): number {
  try {
    const raw = window.localStorage?.getItem(DRAWER_WIDTH_STORAGE_KEY);
    const n = raw ? Number(raw) : NaN;
    if (Number.isFinite(n) && n >= MIN_DRAWER_WIDTH && n <= MAX_DRAWER_WIDTH) {
      return Math.round(n);
    }
  } catch {}
  return DEFAULT_DRAWER_WIDTH;
}

function matchDiffFile(diffFile: string, refPath: string): boolean {
  const normA = diffFile.replace(/\\/g, "/").replace(/^\.\//, "").toLowerCase();
  const normB = refPath.replace(/\\/g, "/").replace(/^\.\//, "").toLowerCase();
  if (!normA || !normB) return false;
  if (normA === normB) return true;
  if (normB.endsWith(`/${normA}`) || normA.endsWith(`/${normB}`)) return true;
  const baseA = normA.split("/").pop() ?? "";
  const baseB = normB.split("/").pop() ?? "";
  return Boolean(baseA && baseA === baseB);
}

function diffRowDomId(file: string, lineNo: number): string {
  const safe = file.replace(/[^A-Za-z0-9_-]/g, "_");
  return `sup-diff-line-${safe}-${lineNo}`;
}

function extractDiffItems(diff: SubagentRunView["diff"]): AcpDiffItem[] {
  if (!diff) return [];
  if (Array.isArray(diff)) return diff;
  const files = (diff as { files?: unknown }).files;
  if (Array.isArray(files)) return files as AcpDiffItem[];
  return [];
}

export default function SubagentDrawer({
  supervisor,
  conversationId,
  hostId,
  initialTab = "subagents",
  initialRunId = null,
  initialFallbackRef = null,
  initialFallbackApproval = null,
  onOpenConfig,
  onClose,
}: SubagentDrawerProps) {
  const s = useAppStore(
    useShallow((st) => ({
      supervisors: st.supervisors,
      brainRuns: st.brainRuns,
      brainEvents: st.brainEvents,
      subagentRuns: st.subagentRuns,
      subagentTurns: st.subagentTurns,
      supervisorActivity: st.supervisorActivity,
      messages: st.messages,
    })),
  );
  const titleId = useId();
  const followupInputId = useId();
  const isWide = useIsWideViewport();
  const dialogRef = useLightDismissDialog(onClose, { nonModal: isWide });
  const [copiedFallbackCmd, setCopiedFallbackCmd] = useState(false);

  const resolvedHostId = hostId ?? supervisor?.host_id ?? initialFallbackRef?.host_id ?? null;
  const resolvedSup = useMemo(
    () =>
      supervisor ??
      (resolvedHostId
        ? s.supervisors.find((x) => x.host_id === resolvedHostId) ?? null
        : null),
    [supervisor, resolvedHostId, s.supervisors],
  );
  const isLocal = isLocalAcpHost(resolvedHostId);
  const hostOnline = isLocal || Boolean(resolvedSup?.host_online);
  const canOperate = isLocal || hostRoleRank(resolvedSup?.my_role) >= 2;

  const [topTab, setTopTab] = useState<TopTab>(initialTab);
  const [filter, setFilter] = useState<FilterTab>("all");
  const [selectedRunId, setSelectedRunId] = useState<string | null>(initialRunId);
  const [detailTab, setDetailTab] = useState<DetailTab>("output");
  const [loading, setLoading] = useState(false);
  const [remoteOffline, setRemoteOffline] = useState(false);
  const [err, setErr] = useState("");
  const errSourceRef = useRef<"detail" | "action" | null>(null);
  const setErrWithSource = useCallback((msg: string, source: "detail" | "action" | null) => {
    errSourceRef.current = msg ? source : null;
    setErr(msg);
  }, []);
  const [brainRuns, setBrainRuns] = useState<BrainRunDetailView[]>([]);
  const [delegations, setDelegations] = useState<SupervisorDelegationView[]>([]);
  const [followupText, setFollowupText] = useState("");
  const followupInputRef = useRef<HTMLInputElement | null>(null);
  const [copiedDiffKey, setCopiedDiffKey] = useState<string | null>(null);
  const [expandedBrainIds, setExpandedBrainIds] = useState<Record<string, boolean>>({});
  const [acting, setActing] = useState(false);
  const [worktreeMsg, setWorktreeMsg] = useState("");
  const [drawerWidth, setDrawerWidth] = useState<number>(readSavedDrawerWidth);
  const [wideDiffMode, setWideDiffMode] = useState(false);
  const [resizing, setResizing] = useState(false);
  const [diffJumpTarget, setDiffJumpTarget] = useState<{ file: string; line?: number } | null>(
    null,
  );
  const lastAutoSyncSigRef = useRef<string>("");

  const insertDiffLineRef = useCallback((file: string, lineNo: number) => {
    const token = `\`${file}:${lineNo}\` `;
    setFollowupText((prev) => {
      if (!prev.trim()) return token;
      return prev.endsWith(" ") ? `${prev}${token}` : `${prev} ${token}`;
    });
    window.requestAnimationFrame(() => {
      const el = followupInputRef.current;
      if (el) {
        el.focus();
        const len = el.value.length;
        try {
          el.setSelectionRange(len, len);
        } catch {}
      }
    });
  }, []);

  useEffect(() => {
    setTopTab(initialTab);
  }, [initialTab]);

  useEffect(() => {
    setSelectedRunId(initialRunId);
    setDetailTab("output");
    setWorktreeMsg("");
  }, [initialRunId]);

  const upsertRuns = useCallback(
    (runs: SubagentRunView[], opts?: { legacyApprovalEpoch?: number }) => {
      if (runs.length === 0) return;
      setState((cur) => ({
        subagentRuns: mergeSubagentRuns(cur.subagentRuns, runs, opts),
      }));
    },
    [],
  );

  const refreshSubagents = useCallback(async () => {
    setLoading(true);
    setErrWithSource("", null);
    try {
      if (isLocal) {
        setRemoteOffline(false);
        const rows = await hostBridge.listSubagents(conversationId ?? null, 80);
        upsertRuns(rows);
      } else if (resolvedSup) {
        const res = await supervisorsApi.listSubagents(resolvedSup.bot_user_id, {
          conversationId: conversationId ?? undefined,
          limit: 80,
        });
        setRemoteOffline(!res.host_online);
        upsertRuns(res.runs ?? []);
      }
    } catch (e) {
      setErrWithSource(e instanceof Error ? e.message : "加载子代理列表失败", "detail");
    } finally {
      setLoading(false);
    }
  }, [isLocal, resolvedSup, conversationId, upsertRuns, setErrWithSource]);

  const refreshBrain = useCallback(async () => {
    setLoading(true);
    setErrWithSource("", null);
    try {
      if (isLocal) {
        setRemoteOffline(false);
        const rows = await hostBridge.listBrainRuns(conversationId ?? null, 40);
        setBrainRuns(rows);
      } else if (resolvedSup) {
        const res = await supervisorsApi.getBrainHistory(resolvedSup.bot_user_id, {
          conversationId: conversationId ?? undefined,
          limit: 40,
        });
        setRemoteOffline(!res.host_online);
        setBrainRuns(res.runs ?? []);
      }
    } catch (e) {
      setErrWithSource(e instanceof Error ? e.message : "加载主管推理记录失败", "detail");
    } finally {
      setLoading(false);
    }
  }, [isLocal, resolvedSup, conversationId, setErrWithSource]);

  const refreshDelegations = useCallback(async () => {
    if (!resolvedSup) return;
    setLoading(true);
    setErrWithSource("", null);
    try {
      const rows = await supervisorsApi.listDelegations(resolvedSup.bot_user_id);
      setDelegations(rows);
    } catch (e) {
      setErrWithSource(e instanceof Error ? e.message : "加载跨机委派记录失败", "detail");
    } finally {
      setLoading(false);
    }
  }, [resolvedSup, setErrWithSource]);

  const selectedRunIdRef = useRef<string | null>(selectedRunId);
  selectedRunIdRef.current = selectedRunId;
  const foregroundLoadGenRef = useRef(0);
  const reconcileInflightRef = useRef<Set<string>>(new Set());
  const reconcilePendingRef = useRef<Map<string, boolean>>(new Map());
  const reconcileRetryTimersRef = useRef<Map<string, ReturnType<typeof setTimeout>>>(new Map());
  const reconcileRetryCountsRef = useRef<Map<string, number>>(new Map());
  const reconcileSuccessSeqRef = useRef<number>(0);
  const legacyDetailCommitSeqRef = useRef<number>(0);
  const lastLegacyDetailByRunRef = useRef<
    Map<
      string,
      {
        seq: number;
        status: SubagentRunView["status"];
        updatedAt: string;
        attemptIndex: number | null;
        turns: AcpTurn[];
      }
    >
  >(new Map());
  const mountedRef = useRef(true);

  const recordLegacyDetailCommit = useCallback(
    (runId: string, run: SubagentRunView, turns: AcpTurn[]) => {
      if (
        (run.status_rev != null && Number.isFinite(run.status_rev)) ||
        !isSubagentActive(run.status)
      ) {
        lastLegacyDetailByRunRef.current.delete(runId);
        return;
      }
      legacyDetailCommitSeqRef.current += 1;
      lastLegacyDetailByRunRef.current.set(runId, {
        seq: legacyDetailCommitSeqRef.current,
        status: run.status,
        updatedAt: run.updated_at || run.started_at,
        attemptIndex: latestSubagentAttemptIndex(run),
        turns,
      });
    },
    [],
  );

  const clearReconcileRetryTimer = useCallback((runId?: string) => {
    if (runId !== undefined) {
      const timer = reconcileRetryTimersRef.current.get(runId);
      if (timer !== undefined) {
        clearTimeout(timer);
        reconcileRetryTimersRef.current.delete(runId);
      }
      return;
    }
    for (const timer of reconcileRetryTimersRef.current.values()) {
      clearTimeout(timer);
    }
    reconcileRetryTimersRef.current.clear();
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      reconcilePendingRef.current.clear();
      clearReconcileRetryTimer();
      reconcileRetryCountsRef.current.clear();
      reconcileSuccessSeqRef.current = 0;
      legacyDetailCommitSeqRef.current = 0;
      lastLegacyDetailByRunRef.current.clear();
      errSourceRef.current = null;
    };
  }, [clearReconcileRetryTimer]);

  const reconcileLegacyApproval = useCallback(
    async (runId: string, opts?: { force?: boolean }): Promise<void> => {
      if (isLocal || !resolvedSup || !resolvedSup.host_online) return;
      clearReconcileRetryTimer(runId);
      if (reconcileInflightRef.current.has(runId)) {
        const prevForce = reconcilePendingRef.current.get(runId) ?? false;
        reconcilePendingRef.current.set(runId, prevForce || Boolean(opts?.force));
        return;
      }
      const beforeRun = getState().subagentRuns.find((r) => r.id === runId);
      if (
        !beforeRun ||
        (beforeRun.status_rev != null && Number.isFinite(beforeRun.status_rev))
      ) {
        reconcileRetryCountsRef.current.delete(runId);
        return;
      }
      const legacyApprovalEpoch = getLegacyApprovalEpoch(runId);
      const isAmbiguousWaitingApproval = beforeRun.status === "running";
      const isAmbiguousLegacyResume =
        beforeRun.status === "waiting_approval" &&
        (legacyApprovalEpoch > 0 || Boolean(opts?.force));
      if (!isAmbiguousWaitingApproval && !isAmbiguousLegacyResume) {
        reconcileRetryCountsRef.current.delete(runId);
        return;
      }
      const observedStatus = beforeRun.status;
      const observedUpdatedAt = beforeRun.updated_at || beforeRun.started_at;
      const observedAttempt = latestSubagentAttemptIndex(beforeRun);
      const startDetailCommitSeq = lastLegacyDetailByRunRef.current.get(runId)?.seq ?? 0;
      reconcileInflightRef.current.add(runId);
      try {
        const detail = await supervisorsApi.getSubagentDetail(resolvedSup.bot_user_id, runId);
        if (!mountedRef.current) return;
        const isSelectedNow = selectedRunIdRef.current === runId;
        reconcileRetryCountsRef.current.delete(runId);
        if (isSelectedNow) {
          reconcileSuccessSeqRef.current += 1;
          setRemoteOffline(false);
          if (errSourceRef.current === "detail") {
            setErrWithSource("", null);
          }
        }
        const detailTurns = detail.turns ?? [];
        const currentRun = getState().subagentRuns.find((r) => r.id === runId);
        const currentUpdatedAt = currentRun ? currentRun.updated_at || currentRun.started_at : "";
        const currentAttempt = currentRun ? latestSubagentAttemptIndex(currentRun) : null;
        const sameAttempt =
          observedAttempt === null || currentAttempt === null || observedAttempt === currentAttempt;
        const tsCmp =
          currentUpdatedAt && observedUpdatedAt
            ? compareRfc3339(currentUpdatedAt, observedUpdatedAt)
            : null;
        const detailIsLegacy =
          detail.run.status_rev == null || !Number.isFinite(detail.run.status_rev);
        const detailAttempt = latestSubagentAttemptIndex(detail.run);
        const isLegacyDetailWaitingApproval =
          observedStatus === "running" &&
          detail.run.status === "waiting_approval" &&
          detailIsLegacy &&
          currentRun !== undefined &&
          currentRun.status === "running" &&
          (currentRun.status_rev == null || !Number.isFinite(currentRun.status_rev)) &&
          sameAttempt;
        const isUnchangedRunningSnapshot =
          tsCmp !== null ? tsCmp === 0 : currentUpdatedAt === observedUpdatedAt;
        if (isLegacyDetailWaitingApproval) {
          if (isUnchangedRunningSnapshot) {
            noteLiveSubagentTimestamp(runId, observedUpdatedAt);
            noteLegacyApprovalFloor(runId, observedUpdatedAt);
            setState((cur) => ({
              subagentRuns: mergeSubagentRuns(cur.subagentRuns, [detail.run], { live: true }),
            }));
            recordLegacyDetailCommit(runId, detail.run, detailTurns);
          } else {
            const prevCommit = lastLegacyDetailByRunRef.current.get(runId);
            const prevCommitMatchesCurrent =
              prevCommit !== undefined &&
              prevCommit.seq > startDetailCommitSeq &&
              prevCommit.status === "running" &&
              (prevCommit.attemptIndex === null ||
                detailAttempt === null ||
                prevCommit.attemptIndex === detailAttempt) &&
              (prevCommit.updatedAt && currentUpdatedAt
                ? compareRfc3339(prevCommit.updatedAt, currentUpdatedAt) === 0
                : prevCommit.updatedAt === currentUpdatedAt);
            if (
              prevCommitMatchesCurrent &&
              compareTurnSnapshots(detailTurns, prevCommit.turns) > 0
            ) {
              noteLiveSubagentTimestamp(runId, currentUpdatedAt);
              noteLegacyApprovalFloor(runId, currentUpdatedAt);
              setState((cur) => ({
                subagentRuns: mergeSubagentRuns(cur.subagentRuns, [detail.run], { live: true }),
              }));
              recordLegacyDetailCommit(runId, detail.run, detailTurns);
            } else {
              // currentRun is running on the same attempt with a different updated_at
              // (forward advance or NTP clock rollback). Do not overwrite currentRun directly
              // (preserving #4853801122 if detail.run was stale), and schedule one authoritative
              // follow-up reconcile with observedUpdatedAt = currentUpdatedAt so that if the host
              // genuinely entered a new waiting_approval whose WS frame was dropped (#4853904875),
              // the drawer settles cleanly on "待审批".
              reconcilePendingRef.current.set(runId, true);
            }
          }
        } else {
          const prevCommit = lastLegacyDetailByRunRef.current.get(runId);
          const supersededByNewerEpoch =
            detail.run.status === "running" &&
            getLegacyApprovalEpoch(runId) > legacyApprovalEpoch;
          const hasOverlappingContradiction =
            detailIsLegacy &&
            !supersededByNewerEpoch &&
            (detail.run.status === "running" || detail.run.status === "waiting_approval") &&
            prevCommit !== undefined &&
            prevCommit.seq > startDetailCommitSeq &&
            prevCommit.status !== detail.run.status &&
            (prevCommit.status === "running" || prevCommit.status === "waiting_approval") &&
            (prevCommit.attemptIndex === null ||
              detailAttempt === null ||
              prevCommit.attemptIndex === detailAttempt) &&
            currentRun !== undefined &&
            currentRun.status === prevCommit.status &&
            (currentRun.status_rev == null || !Number.isFinite(currentRun.status_rev)) &&
            (currentAttempt === null || detailAttempt === null || currentAttempt === detailAttempt);
          if (hasOverlappingContradiction) {
            const turnsCmp = compareTurnSnapshots(detailTurns, prevCommit.turns);
            if (turnsCmp > 0) {
              if (detail.run.status === "waiting_approval" && currentRun.status === "running") {
                noteLiveSubagentTimestamp(runId, currentUpdatedAt);
                noteLegacyApprovalFloor(runId, currentUpdatedAt);
                setState((cur) => ({
                  subagentRuns: mergeSubagentRuns(cur.subagentRuns, [detail.run], {
                    live: true,
                  }),
                }));
              } else {
                upsertRuns([detail.run], { legacyApprovalEpoch });
              }
              recordLegacyDetailCommit(runId, detail.run, detailTurns);
            } else if (turnsCmp === 0) {
              // Overlapping legacy HTTP detail responses contradicted each other with
              // equivalent turns (e.g. delayed reconcile "running" vs newer manual refresh
              // "waiting_approval" on the same epoch). Keep current state and run one
              // authoritative follow-up reconcile after both requests have settled.
              reconcilePendingRef.current.set(runId, true);
            }
            // When turnsCmp < 0, prevCommit strictly dominates detail.turns -> skip overwrite.
          } else {
            upsertRuns([detail.run], { legacyApprovalEpoch });
            if (!supersededByNewerEpoch) {
              recordLegacyDetailCommit(runId, detail.run, detailTurns);
            }
          }
        }
        if (isSelectedNow) {
          setSubagentTurnsDetail(runId, detailTurns, {
            requestGen: getSubagentDetailGen(),
          });
        }
      } catch {
        // 静默补拉遇瞬时错误（如 503）时有界退避重试，避免状态滞留在待审批
        const retryCount = reconcileRetryCountsRef.current.get(runId) ?? 0;
        if (
          mountedRef.current &&
          !reconcilePendingRef.current.has(runId) &&
          retryCount < MAX_LEGACY_RECONCILE_RETRIES
        ) {
          const delayMs =
            LEGACY_RECONCILE_RETRY_DELAYS_MS[retryCount] ??
            LEGACY_RECONCILE_RETRY_DELAYS_MS[LEGACY_RECONCILE_RETRY_DELAYS_MS.length - 1];
          reconcileRetryCountsRef.current.set(runId, retryCount + 1);
          clearReconcileRetryTimer(runId);
          const timer = setTimeout(() => {
            reconcileRetryTimersRef.current.delete(runId);
            void reconcileLegacyApproval(runId, opts);
          }, delayMs);
          reconcileRetryTimersRef.current.set(runId, timer);
        }
      } finally {
        reconcileInflightRef.current.delete(runId);
        if (reconcilePendingRef.current.has(runId) && mountedRef.current) {
          const pendingForce = reconcilePendingRef.current.get(runId) ?? false;
          reconcilePendingRef.current.delete(runId);
          void reconcileLegacyApproval(runId, pendingForce ? { force: true } : undefined);
        }
      }
    },
    [
      isLocal,
      resolvedSup,
      upsertRuns,
      clearReconcileRetryTimer,
      setErrWithSource,
      recordLegacyDetailCommit,
    ],
  );

  const loadRunDetail = useCallback(
    async (runId: string): Promise<SubagentRunView | null> => {
      if (selectedRunIdRef.current !== runId) return null;
      const fgGen = ++foregroundLoadGenRef.current;
      const reqGen = nextSubagentDetailRequestGen();
      const legacyApprovalEpoch = getLegacyApprovalEpoch(runId);
      const startReconcileSuccessSeq = reconcileSuccessSeqRef.current;
      const startDetailCommitSeq = lastLegacyDetailByRunRef.current.get(runId)?.seq ?? 0;
      const isCurrent = () =>
        getSubagentDetailGen() === reqGen && selectedRunIdRef.current === runId;
      const isLatestForeground = () =>
        foregroundLoadGenRef.current === fgGen && selectedRunIdRef.current === runId;
      setLoading(true);
      setErrWithSource("", null);
      try {
        if (isLocal) {
          setRemoteOffline(false);
          const detail = await hostBridge.getSubagentDetail(runId);
          if (!isCurrent()) return null;
          const curBefore = getState().subagentRuns.find((r) => r.id === runId);
          const resolvedAmbiguity =
            !isSubagentActive(detail.run.status) ||
            (detail.run.status_rev != null && Number.isFinite(detail.run.status_rev)) ||
            (curBefore !== undefined && detail.run.status !== curBefore.status);
          if (resolvedAmbiguity) {
            clearReconcileRetryTimer(runId);
            reconcileRetryCountsRef.current.delete(runId);
          }
          upsertRuns([detail.run], { legacyApprovalEpoch });
          setSubagentTurnsDetail(runId, detail.turns ?? [], { requestGen: reqGen });
          return detail.run;
        } else if (resolvedSup) {
          if (!resolvedSup.host_online) {
            if (isCurrent()) setRemoteOffline(true);
            return null;
          }
          const detail = await supervisorsApi.getSubagentDetail(
            resolvedSup.bot_user_id,
            runId,
          );
          if (!isCurrent()) return null;
          const detailTurns = detail.turns ?? [];
          const curBefore = getState().subagentRuns.find((r) => r.id === runId);
          const detailIsLegacy =
            detail.run.status_rev == null || !Number.isFinite(detail.run.status_rev);
          const detailAttempt = latestSubagentAttemptIndex(detail.run);
          const curAttempt = curBefore ? latestSubagentAttemptIndex(curBefore) : null;
          const prevCommit = lastLegacyDetailByRunRef.current.get(runId);
          const supersededByNewerEpoch =
            detail.run.status === "running" &&
            getLegacyApprovalEpoch(runId) > legacyApprovalEpoch;
          const hasOverlappingContradiction =
            detailIsLegacy &&
            !supersededByNewerEpoch &&
            (detail.run.status === "running" || detail.run.status === "waiting_approval") &&
            prevCommit !== undefined &&
            prevCommit.seq > startDetailCommitSeq &&
            prevCommit.status !== detail.run.status &&
            (prevCommit.status === "running" || prevCommit.status === "waiting_approval") &&
            (prevCommit.attemptIndex === null ||
              detailAttempt === null ||
              prevCommit.attemptIndex === detailAttempt) &&
            curBefore !== undefined &&
            curBefore.status === prevCommit.status &&
            (curBefore.status_rev == null || !Number.isFinite(curBefore.status_rev)) &&
            (curAttempt === null || detailAttempt === null || curAttempt === detailAttempt);
          setRemoteOffline(false);
          let needConflictReconcile = false;
          if (hasOverlappingContradiction) {
            const turnsCmp = compareTurnSnapshots(detailTurns, prevCommit.turns);
            if (turnsCmp > 0) {
              if (detail.run.status === "waiting_approval" && curBefore.status === "running") {
                const curUpdatedAt = curBefore.updated_at || curBefore.started_at;
                noteLiveSubagentTimestamp(runId, curUpdatedAt);
                noteLegacyApprovalFloor(runId, curUpdatedAt);
                setState((cur) => ({
                  subagentRuns: mergeSubagentRuns(cur.subagentRuns, [detail.run], {
                    live: true,
                  }),
                }));
              } else {
                upsertRuns([detail.run], { legacyApprovalEpoch });
              }
              recordLegacyDetailCommit(runId, detail.run, detailTurns);
            } else if (turnsCmp === 0) {
              needConflictReconcile = true;
            }
          } else {
            const resolvedAmbiguity =
              !isSubagentActive(detail.run.status) ||
              !detailIsLegacy ||
              (curBefore !== undefined && detail.run.status !== curBefore.status);
            if (resolvedAmbiguity) {
              clearReconcileRetryTimer(runId);
              reconcileRetryCountsRef.current.delete(runId);
            }
            upsertRuns([detail.run], { legacyApprovalEpoch });
            if (!supersededByNewerEpoch) {
              recordLegacyDetailCommit(runId, detail.run, detailTurns);
            }
          }
          setSubagentTurnsDetail(runId, detailTurns, { requestGen: reqGen });
          if (needConflictReconcile) {
            void reconcileLegacyApproval(runId, { force: true });
          }
          return detail.run;
        }
        return null;
      } catch (e) {
        if (!isCurrent()) return null;
        if (reconcileSuccessSeqRef.current !== startReconcileSuccessSeq) return null;
        const msg = e instanceof Error ? e.message : "加载子代理详情失败";
        if (msg.includes("离线") || msg.includes("offline") || msg.includes("503")) {
          setRemoteOffline(true);
        } else {
          setErrWithSource(msg, "detail");
        }
        return null;
      } finally {
        if (isLatestForeground()) setLoading(false);
      }
    },
    [
      isLocal,
      resolvedSup,
      upsertRuns,
      clearReconcileRetryTimer,
      setErrWithSource,
      recordLegacyDetailCommit,
      reconcileLegacyApproval,
    ],
  );

  useEffect(() => {
    if (topTab === "subagents") void refreshSubagents();
    else if (topTab === "brain") void refreshBrain();
    else if (topTab === "delegations") void refreshDelegations();
  }, [topTab, refreshSubagents, refreshBrain, refreshDelegations]);

  useEffect(() => {
    const shouldReconcile = !isLocal && Boolean(resolvedSup) && hostOnline;
    if (!shouldReconcile) return;
    return onLegacyApprovalReconcile((runId) => {
      clearReconcileRetryTimer(runId);
      reconcileRetryCountsRef.current.delete(runId);
      void reconcileLegacyApproval(runId);
    });
  }, [isLocal, resolvedSup, hostOnline, clearReconcileRetryTimer, reconcileLegacyApproval]);

  useEffect(() => {
    setActiveSubagentRunId(selectedRunId);
    return () => {
      if (selectedRunId && getActiveSubagentRunId() === selectedRunId) {
        setActiveSubagentRunId(null);
      }
    };
  }, [selectedRunId]);

  useEffect(() => {
    const openIds = Object.keys(expandedBrainIds).filter((id) => expandedBrainIds[id]);
    setActiveBrainRunIds(openIds);
  }, [expandedBrainIds]);

  useEffect(() => {
    return () => {
      setActiveBrainRunIds([]);
    };
  }, []);

  useEffect(() => {
    if (!selectedRunId) {
      setLoading(false);
      return;
    }
    const shouldSubscribe = !isLocal && Boolean(resolvedHostId) && hostOnline;
    if (shouldSubscribe && resolvedHostId) {
      const existing = getState().subagentTurns[selectedRunId] ?? [];
      const afterSeq = existing.length > 0 ? existing[existing.length - 1].seq : undefined;
      subscribeSubagentRun(resolvedHostId, selectedRunId, afterSeq);
    }
    void loadRunDetail(selectedRunId);
    return () => {
      reconcileSuccessSeqRef.current = 0;
      if (shouldSubscribe && resolvedHostId) {
        unsubscribeSubagentRun(resolvedHostId, selectedRunId);
      }
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [selectedRunId, isLocal, resolvedHostId, hostOnline]);

  // 合并 store 中实时推送的本地 brainRuns
  const mergedBrainRuns = useMemo(() => {
    const mergeEvents = (
      fetched?: BrainRunDetailView["events"],
      live?: BrainRunDetailView["events"],
    ) => {
      if (!live?.length) return fetched ?? [];
      if (!fetched?.length) return live;
      const merged = [...fetched];
      for (const ev of live) {
        if (!merged.some((e) => e.id === ev.id && e.seq === ev.seq)) {
          merged.push(ev);
        }
      }
      return merged.sort((a, b) => a.seq - b.seq);
    };
    const map = new Map<string, BrainRunDetailView>();
    for (const r of brainRuns) {
      map.set(r.id, {
        ...r,
        events: mergeEvents(r.events, s.brainEvents[r.id]),
      });
    }
    for (const r of s.brainRuns) {
      if (conversationId && r.conversation_id !== conversationId) continue;
      const prev = map.get(r.id);
      const isFallback =
        r.status === "unknown" ||
        r.trigger_kind === "unknown" ||
        (!r.model && !r.thinking_requested && !r.thinking_actual && !r.finished_at);
      map.set(r.id, {
        ...(isFallback && prev ? { ...r, ...prev } : { ...prev, ...r }),
        events: mergeEvents(prev?.events, s.brainEvents[r.id]),
      });
    }
    return Array.from(map.values()).sort(
      (a, b) => Date.parse(b.started_at) - Date.parse(a.started_at),
    );
  }, [brainRuns, s.brainRuns, s.brainEvents, conversationId]);

  const scopedRuns = useMemo(() => {
    return s.subagentRuns.filter((r) => {
      if (conversationId && r.conversation_id && r.conversation_id !== conversationId) {
        return false;
      }
      return true;
    });
  }, [s.subagentRuns, conversationId]);

  const filteredRuns = useMemo(() => {
    return scopedRuns.filter((r) => {
      if (filter === "active") return isSubagentActive(r.status);
      if (filter === "done") return !isSubagentActive(r.status);
      return true;
    });
  }, [scopedRuns, filter]);

  const selectedRun = useMemo(
    () => (selectedRunId ? s.subagentRuns.find((r) => r.id === selectedRunId) ?? null : null),
    [s.subagentRuns, selectedRunId],
  );
  const selectedTurns: AcpTurn[] = useMemo(() => {
    const raw = selectedRunId ? s.subagentTurns[selectedRunId] ?? [] : [];
    if (!selectedRun || isSubagentActive(selectedRun.status)) return raw;
    const settledStatus =
      selectedRun.status === "completed"
        ? "completed"
        : selectedRun.status === "cancelled"
          ? "cancelled"
          : "failed";
    return raw.map((t) =>
      t.status === "streaming" ||
      t.status === "running" ||
      t.status === "pending" ||
      t.status === "in_progress"
        ? { ...t, status: t.role === "permission" ? "cancelled" : settledStatus }
        : t,
    );
  }, [s.subagentTurns, selectedRunId, selectedRun]);
  const groupedTurns = useMemo(() => groupTurnsForDisplay(selectedTurns), [selectedTurns]);
  const diffItems = useMemo(() => extractDiffItems(selectedRun?.diff), [selectedRun?.diff]);
  const effectiveDrawerCssWidth = useMemo(() => {
    const target = wideDiffMode ? Math.max(drawerWidth, WIDE_DIFF_DRAWER_WIDTH) : drawerWidth;
    return `min(${target}px, ${wideDiffMode ? "76vw" : "68vw"})`;
  }, [drawerWidth, wideDiffMode]);

  useEffect(() => {
    const dlg = dialogRef.current;
    const hostEl = dlg?.closest(".chat-view, .acp-shell") as HTMLElement | null;
    if (!hostEl) return;
    if (isWide) {
      hostEl.style.setProperty("--sup-drawer-w", effectiveDrawerCssWidth);
      return () => {
        hostEl.style.removeProperty("--sup-drawer-w");
      };
    }
    hostEl.style.removeProperty("--sup-drawer-w");
    return undefined;
  }, [dialogRef, isWide, effectiveDrawerCssWidth]);

  const startResize = useCallback(
    (e: React.PointerEvent<HTMLDivElement>) => {
      if (!isWide) return;
      e.preventDefault();
      const startX = e.clientX;
      const startW = wideDiffMode ? Math.max(drawerWidth, WIDE_DIFF_DRAWER_WIDTH) : drawerWidth;
      if (wideDiffMode) setWideDiffMode(false);
      setResizing(true);
      const onMove = (ev: PointerEvent) => {
        const delta = startX - ev.clientX;
        const maxAllowed = Math.min(
          MAX_DRAWER_WIDTH,
          Math.max(MIN_DRAWER_WIDTH, Math.round(window.innerWidth * 0.72)),
        );
        const next = Math.max(MIN_DRAWER_WIDTH, Math.min(maxAllowed, Math.round(startW + delta)));
        setDrawerWidth(next);
      };
      const onUp = (ev: PointerEvent) => {
        window.removeEventListener("pointermove", onMove);
        window.removeEventListener("pointerup", onUp);
        window.removeEventListener("pointercancel", onUp);
        setResizing(false);
        const delta = startX - ev.clientX;
        const maxAllowed = Math.min(
          MAX_DRAWER_WIDTH,
          Math.max(MIN_DRAWER_WIDTH, Math.round(window.innerWidth * 0.72)),
        );
        const finalW = Math.max(MIN_DRAWER_WIDTH, Math.min(maxAllowed, Math.round(startW + delta)));
        try {
          window.localStorage?.setItem(DRAWER_WIDTH_STORAGE_KEY, String(finalW));
        } catch {}
      };
      window.addEventListener("pointermove", onMove);
      window.addEventListener("pointerup", onUp);
      window.addEventListener("pointercancel", onUp);
    },
    [isWide, drawerWidth, wideDiffMode],
  );

  const activeCount = useMemo(
    () => scopedRuns.filter((r) => isSubagentActive(r.status)).length,
    [scopedRuns],
  );
  const currentStep = conversationId ? s.supervisorActivity[conversationId] ?? null : null;

  // 远端模式：当会话内出现新的 subagent_refs / 审批关联 run_id 或状态变化时自动刷新子代理列表，无需手动点刷新
  const convSyncSig = useMemo(() => {
    if (!conversationId) return "";
    const list = s.messages[conversationId] ?? [];
    const tokens: string[] = [];
    for (let i = Math.max(0, list.length - 40); i < list.length; i++) {
      const m = list[i];
      if (m.subagent_refs?.length) {
        for (const r of m.subagent_refs) tokens.push(`ref:${r.run_id}:${r.status}`);
      }
      if (m.supervisor_approval?.subagent_run_id) {
        tokens.push(`appr:${m.supervisor_approval.subagent_run_id}:${m.supervisor_approval.status}`);
      }
    }
    if (currentStep?.run_id) {
      tokens.push(`step:${currentStep.run_id}:${currentStep.phase}`);
    }
    return tokens.join("|");
  }, [conversationId, s.messages, currentStep?.run_id, currentStep?.phase]);

  useEffect(() => {
    if (isLocal || !hostOnline || topTab !== "subagents" || !convSyncSig) return;
    if (lastAutoSyncSigRef.current === convSyncSig) return;
    const isInitial = lastAutoSyncSigRef.current === "";
    lastAutoSyncSigRef.current = convSyncSig;
    if (isInitial) return;
    const timer = window.setTimeout(() => {
      void refreshSubagents();
    }, 350);
    return () => window.clearTimeout(timer);
  }, [isLocal, hostOnline, topTab, convSyncSig, refreshSubagents]);

  // 点击输出中的 file:// 文件引用时，优先跳转到当前或同会话最近包含该文件变更的「变更 Diff」行
  const handlePreviewFileRef = useCallback(
    (ref: ParsedFileRef) => {
      const hitSelf = diffItems.find((d) => matchDiffFile(d.file, ref.path));
      if (hitSelf) {
        setDetailTab("diff");
        setDiffJumpTarget({ file: hitSelf.file, line: ref.lineStart });
        return;
      }
      const sibling = scopedRuns.find((r) =>
        extractDiffItems(r.diff).some((d) => matchDiffFile(d.file, ref.path)),
      );
      if (sibling) {
        const hitSib = extractDiffItems(sibling.diff).find((d) => matchDiffFile(d.file, ref.path));
        if (hitSib) {
          setSelectedRunId(sibling.id);
          setDetailTab("diff");
          setDiffJumpTarget({ file: hitSib.file, line: ref.lineStart });
        }
      }
    },
    [diffItems, scopedRuns],
  );

  const hasAnyDiffInConv = useMemo(
    () =>
      diffItems.length > 0 ||
      scopedRuns.some((r) => extractDiffItems(r.diff).length > 0),
    [diffItems, scopedRuns],
  );

  useEffect(() => {
    if (!diffJumpTarget || detailTab !== "diff") return;
    const raf = window.requestAnimationFrame(() => {
      const targetId = diffJumpTarget.line
        ? diffRowDomId(diffJumpTarget.file, diffJumpTarget.line)
        : null;
      const el = targetId ? document.getElementById(targetId) : null;
      if (el && typeof el.scrollIntoView === "function") {
        el.scrollIntoView({ behavior: "smooth", block: "center" });
      }
    });
    const clearTimer = window.setTimeout(() => setDiffJumpTarget(null), 3200);
    return () => {
      window.cancelAnimationFrame(raf);
      window.clearTimeout(clearTimer);
    };
  }, [diffJumpTarget, detailTab, selectedRunId]);

  const handleCancel = async (run: SubagentRunView) => {
    if (!(await confirmDialog(`确定取消子代理「${run.title || run.identity_name}」？`, { danger: true, okText: "取消执行" }))) {
      return;
    }
    setActing(true);
    setErrWithSource("", null);
    try {
      if (isLocal) {
        await hostBridge.cancelSubagent(run.id, "用户手动取消");
      } else if (resolvedSup) {
        await supervisorsApi.cancelSubagent(resolvedSup.bot_user_id, run.id, "用户手动取消");
      }
      await loadRunDetail(run.id);
    } catch (e) {
      setErrWithSource(e instanceof Error ? e.message : "取消失败", "action");
    } finally {
      setActing(false);
    }
  };

  const handleFollowup = async (run: SubagentRunView) => {
    const text = followupText.trim();
    if (!text) return;
    setActing(true);
    setErrWithSource("", null);
    try {
      if (isLocal) {
        await hostBridge.followupSubagent(run.id, text);
      } else if (resolvedSup) {
        await supervisorsApi.followupSubagent(resolvedSup.bot_user_id, run.id, text);
      }
      setFollowupText("");
      await loadRunDetail(run.id);
    } catch (e) {
      setErrWithSource(e instanceof Error ? e.message : "追问失败", "action");
    } finally {
      setActing(false);
    }
  };

  const handleMergeWorktree = async (run: SubagentRunView) => {
    if (!(await confirmDialog(`将 worktree 分支 ${run.worktree_branch ?? ""} 的改动合回主工作区？`, { okText: "合回" }))) {
      return;
    }
    setActing(true);
    setErrWithSource("", null);
    setWorktreeMsg("");
    try {
      const res = await hostBridge.mergeWorktree(run.id);
      if (!res.ok) {
        setErrWithSource(res.message || "合回失败", "action");
      } else {
        setWorktreeMsg(res.message || "已合回主工作区");
      }
    } catch (e) {
      setErrWithSource(e instanceof Error ? e.message : "合回失败", "action");
    } finally {
      setActing(false);
    }
  };

  const handleCleanupWorktree = async (run: SubagentRunView) => {
    if (!(await confirmDialog("确定清理该子代理的临时 worktree 目录？", { danger: true, okText: "清理" }))) {
      return;
    }
    setActing(true);
    setErrWithSource("", null);
    try {
      await hostBridge.cleanupWorktree(run.id);
      setWorktreeMsg("worktree 已清理");
      await loadRunDetail(run.id);
    } catch (e) {
      setErrWithSource(e instanceof Error ? e.message : "清理失败", "action");
    } finally {
      setActing(false);
    }
  };

  const closeDialog = () => {
    const el = dialogRef.current;
    if (el && typeof el.close === "function" && el.open) el.close();
    else onClose();
  };

  const activeFallback =
    !selectedRun && selectedRunId && initialFallbackRef?.run_id === selectedRunId
      ? initialFallbackRef
      : null;
  const activeFallbackApproval =
    !selectedRun &&
    !activeFallback &&
    selectedRunId &&
    initialFallbackApproval &&
    (!initialFallbackApproval.subagent_run_id ||
      initialFallbackApproval.subagent_run_id === selectedRunId)
      ? initialFallbackApproval
      : null;

  return (
    <dialog
      ref={dialogRef}
      {...(isWide ? {} : LIGHT_DISMISS_PROPS)}
      className={`sup-drawer-dialog${isWide ? " is-docked" : ""}${resizing ? " is-resizing" : ""}`}
      style={isWide ? ({ width: effectiveDrawerCssWidth } as React.CSSProperties) : undefined}
      aria-labelledby={titleId}
      data-testid="subagent-drawer"
    >
      {isWide && (
        <div
          className="sup-drawer-resizer"
          role="separator"
          aria-orientation="vertical"
          aria-label="拖拽调整侧栏宽度"
          title="拖拽调整侧栏宽度"
          data-testid="subagent-drawer-resizer"
          onPointerDown={startResize}
        />
      )}
      <div className="sup-drawer-panel">
        <header className="sup-drawer-head">
          <div className="row" style={{ gap: 8, minWidth: 0 }}>
            {selectedRunId && topTab === "subagents" ? (
              <button
                type="button"
                className="icon-btn"
                title="返回子代理列表"
                aria-label="返回子代理列表"
                onClick={() => {
                  setSelectedRunId(null);
                  setErrWithSource("", null);
                  setWorktreeMsg("");
                }}
              >
                <ChevronLeftIcon size={16} />
              </button>
            ) : (
              <CpuIcon size={16} />
            )}
            <h2 id={titleId} className="sup-drawer-title">
              {selectedRun && topTab === "subagents"
                ? selectedRun.title || selectedRun.identity_name
                : activeFallback && topTab === "subagents"
                  ? activeFallback.title || activeFallback.identity_name
                  : activeFallbackApproval && topTab === "subagents"
                    ? `${activeFallbackApproval.identity_name || "子代理"} · 审批详情`
                    : resolvedSup
                      ? `${resolvedSup.display_name} · 子代理`
                      : "子代理"}
            </h2>
            {isLocal && <span className="sup-local-tag">本机直连</span>}
          </div>
          <div className="row" style={{ gap: 4 }}>
            {isWide && (
              <button
                type="button"
                className="btn-ghost sup-mini-btn"
                data-testid="drawer-wide-toggle"
                title={wideDiffMode ? "恢复默认侧栏宽度" : "加宽侧栏以便阅读输出与 Diff"}
                onClick={() => setWideDiffMode((v) => !v)}
              >
                {wideDiffMode ? "还原" : "宽屏"}
              </button>
            )}
            {onOpenConfig && (
              <button
                type="button"
                className="btn-ghost sup-mini-btn"
                onClick={onOpenConfig}
              >
                配置
              </button>
            )}
            <button
              type="button"
              className="icon-btn"
              title="刷新"
              aria-label="刷新"
              disabled={loading}
              onClick={() => {
                if (selectedRunId && topTab === "subagents") void loadRunDetail(selectedRunId);
                else if (topTab === "subagents") void refreshSubagents();
                else if (topTab === "brain") void refreshBrain();
                else void refreshDelegations();
              }}
            >
              <RefreshIcon size={14} />
            </button>
            <button
              type="button"
              className="icon-btn"
              title="关闭"
              aria-label="关闭"
              onClick={closeDialog}
            >
              <XIcon size={16} />
            </button>
          </div>
        </header>

        {/* 顶层导航：即使 0 个子代理也可随时直达「主管推理」 */}
        <div className="sup-top-tabs" role="tablist" aria-label="侧栏视图">
          <button
            type="button"
            role="tab"
            aria-selected={topTab === "subagents"}
            className={`sup-tab-btn${topTab === "subagents" ? " on" : ""}`}
            data-testid="drawer-tab-subagents"
            onClick={() => setTopTab("subagents")}
          >
            子代理 ({scopedRuns.length}
            {activeCount > 0 ? ` · ${activeCount} 活跃` : ""})
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={topTab === "brain"}
            className={`sup-tab-btn${topTab === "brain" ? " on" : ""}`}
            data-testid="drawer-tab-brain"
            onClick={() => setTopTab("brain")}
          >
            主管推理
          </button>
          {resolvedSup && (
            <button
              type="button"
              role="tab"
              aria-selected={topTab === "delegations"}
              className={`sup-tab-btn${topTab === "delegations" ? " on" : ""}`}
              data-testid="drawer-tab-delegations"
              onClick={() => setTopTab("delegations")}
            >
              跨机委派
            </button>
          )}
        </div>

        {remoteOffline && (
          <div className="sup-offline-banner" role="status">
            {topTab === "subagents" && selectedRunId && selectedTurns.length > 0
              ? "宿主机当前离线，以下为离线前已加载的缓存记录；连线后可刷新最新状态。"
              : "宿主机当前离线，仅展示消息内缓存的精简摘要；连线后可按需拉取完整实时输出。"}
          </div>
        )}

        {err && (
          <div style={{ padding: "8px 16px 0" }}>
            <div className="auth-err" role="alert">
              {err}
            </div>
          </div>
        )}

        {worktreeMsg && (
          <div style={{ padding: "8px 16px 0" }}>
            <div className="sup-notice-ok" role="status">
              {worktreeMsg}
            </div>
          </div>
        )}

        {/* ===== Tab 1: 子代理列表 / 详情 ===== */}
        {topTab === "subagents" && !selectedRunId && (
          <>
            <div className="sup-filter-bar" role="tablist" aria-label="子代理状态筛选">
              {(
                [
                  ["all", `全部 (${scopedRuns.length})`],
                  ["active", `运行中 (${activeCount})`],
                  ["done", `已结束 (${scopedRuns.length - activeCount})`],
                ] as const
              ).map(([k, label]) => (
                <button
                  key={k}
                  type="button"
                  role="tab"
                  aria-selected={filter === k}
                  className={`sup-pill-filter${filter === k ? " on" : ""}`}
                  onClick={() => setFilter(k)}
                >
                  {label}
                </button>
              ))}
            </div>
            <div className="sup-drawer-body">
              {loading && scopedRuns.length === 0 ? (
                <div className="muted sup-empty-pad">正在加载子代理…</div>
              ) : filteredRuns.length === 0 ? (
                <div className="muted sup-empty-pad">
                  {remoteOffline
                    ? "宿主机离线，暂无可拉取的子代理明细"
                    : "当前暂无子代理运行记录，可直接切换「主管推理」查看主管状态"}
                </div>
              ) : (
                <ul className="sup-task-list" role="list">
                  {filteredRuns.map((run) => {
                    const meta = subagentStateMeta(run.status);
                    const active = isSubagentActive(run.status);
                    const thinking = formatThinkingBadge(
                      run.thinking_requested,
                      run.thinking_actual,
                    );
                    const elapsed = fmtElapsedMs(run.elapsed_ms);
                    return (
                      <li key={run.id}>
                        <button
                          type="button"
                          className="sup-task-row"
                          data-testid={`subagent-row-${run.id}`}
                          onClick={() => {
                            setSelectedRunId(run.id);
                            setDetailTab("output");
                          }}
                        >
                          <div className="row between" style={{ gap: 8 }}>
                            <span className="sup-task-row-title">
                              {run.identity_name || "子代理"}
                              {run.project_name ? ` · ${run.project_name}` : ""}
                            </span>
                            <span className={`sup-state-pill tone-${meta.tone}`}>
                              {active && <i className="sup-state-dot" aria-hidden="true" />}
                              {meta.label}
                            </span>
                          </div>
                          {run.title && run.title !== run.identity_name && (
                            <div className="sup-task-row-prog">{run.title}</div>
                          )}
                          <div className="sup-task-row-sub">
                            {run.agent_name && <span>{run.agent_name}</span>}
                            {run.model && <span>· {run.model}</span>}
                            {thinking && (
                              <span className={thinking.includes("→") ? "sup-warn-text" : ""}>
                                · {thinking}
                              </span>
                            )}
                            <span style={{ marginLeft: "auto" }}>
                              {elapsed || fmtShortTime(run.updated_at || run.started_at)}
                            </span>
                          </div>
                        </button>
                      </li>
                    );
                  })}
                </ul>
              )}
            </div>
          </>
        )}

        {topTab === "subagents" && selectedRunId && (
          <>
            {selectedRun ? (
              <>
                <div className="sup-detail-meta">
                  <div className="row" style={{ gap: 6, flexWrap: "wrap" }}>
                    {(() => {
                      const meta = subagentStateMeta(selectedRun.status);
                      return (
                        <span className={`sup-state-pill tone-${meta.tone}`}>
                          {isSubagentActive(selectedRun.status) && (
                            <i className="sup-state-dot" aria-hidden="true" />
                          )}
                          {meta.label}
                        </span>
                      );
                    })()}
                    <span className="acp-chip">{selectedRun.identity_name}</span>
                    {selectedRun.profile_name &&
                      selectedRun.profile_name !== selectedRun.agent_name && (
                        <span className="acp-chip" title="当前/最终生效模型档位">
                          档位: {selectedRun.profile_name}
                        </span>
                      )}
                    {selectedRun.agent_name && (
                      <span className="acp-chip">{selectedRun.agent_name}</span>
                    )}
                    {selectedRun.attempts && selectedRun.attempts.length > 1 && (
                      <span
                        className="acp-chip is-warn"
                        data-testid="subagent-fallback-badge"
                        title={selectedRun.attempts
                          .map(
                            (a) =>
                              `#${a.attempt_index} ${a.profile_name} [${a.status}]${a.error_text ? `: ${a.error_text}` : ""}`,
                          )
                          .join("\n")}
                      >
                        已回退 ({selectedRun.attempts.length} 次尝试)
                      </span>
                    )}
                    {selectedRun.model && (
                      <span className="acp-chip">{selectedRun.model}</span>
                    )}
                    {(() => {
                      const th = formatThinkingBadge(
                        selectedRun.thinking_requested,
                        selectedRun.thinking_actual,
                      );
                      if (!th) return null;
                      return (
                        <span
                          className={`acp-chip${th.includes("→") ? " is-warn" : ""}`}
                          title={
                            th.includes("→")
                              ? `请求 ${selectedRun.thinking_requested}，实际生效 ${selectedRun.thinking_actual}`
                              : `思考强度：${th}`
                          }
                        >
                          思考: {th}
                        </span>
                      );
                    })()}
                    <span className="acp-chip">
                      {selectedRun.mode === "write" ? "读写" : "只读"}
                    </span>
                    {selectedRun.worktree_branch && (
                      <span className="acp-chip">
                        <GitBranchIcon size={11} /> {selectedRun.worktree_branch}
                      </span>
                    )}
                  </div>
                  {selectedRun.attempts && selectedRun.attempts.length > 1 && (
                    <div className="sup-attempt-trail" data-testid="subagent-attempt-trail">
                      <span className="muted">回退轨迹：</span>
                      {selectedRun.attempts.map((a, idx) => (
                        <span key={`${a.attempt_index}-${a.profile_name}`} className="sup-attempt-step">
                          {idx > 0 && <span className="muted">→</span>}
                          <span
                            className={`acp-chip${
                              a.status === "failed"
                                ? " is-err"
                                : a.status === "completed"
                                  ? " is-ok"
                                  : ""
                            }`}
                            title={a.error_text || a.status}
                          >
                            {a.profile_name}
                            {a.status === "completed"
                              ? "\u00a0✓"
                              : a.status === "failed"
                                ? "\u00a0✕"
                                : a.status === "running"
                                  ? "\u00a0…"
                                  : ""}
                          </span>
                        </span>
                      ))}
                    </div>
                  )}
                  <div className="row between" style={{ gap: 8, marginTop: 6 }}>
                    <span
                      className="muted sup-cwd-text"
                      title={selectedRun.cwd || selectedRun.project_name}
                    >
                      {selectedRun.cwd
                        ? `${selectedRun.project_name} · ${selectedRun.cwd}`
                        : selectedRun.project_name}
                    </span>
                    <div className="row" style={{ gap: 6 }}>
                      {selectedRun.elapsed_ms != null && (
                        <span className="muted" style={{ fontSize: 11.5 }}>
                          {fmtElapsedMs(selectedRun.elapsed_ms)}
                        </span>
                      )}
                      {isSubagentActive(selectedRun.status) && canOperate && (
                        <button
                          type="button"
                          className="danger sup-mini-btn"
                          disabled={acting}
                          onClick={() => void handleCancel(selectedRun)}
                        >
                          取消
                        </button>
                      )}
                    </div>
                  </div>
                  {isLocal &&
                    selectedRun.use_worktree &&
                    selectedRun.worktree_path &&
                    !isSubagentActive(selectedRun.status) && (
                      <div className="row" style={{ gap: 6, marginTop: 6 }}>
                        <button
                          type="button"
                          className="btn-ghost sup-mini-btn"
                          disabled={acting}
                          onClick={() => void handleMergeWorktree(selectedRun)}
                        >
                          合回主工作区
                        </button>
                        <button
                          type="button"
                          className="btn-ghost sup-mini-btn"
                          disabled={acting}
                          onClick={() => void handleCleanupWorktree(selectedRun)}
                        >
                          清理 worktree
                        </button>
                      </div>
                    )}
                  {!isLocal &&
                    selectedRun.use_worktree &&
                    selectedRun.worktree_branch &&
                    !isSubagentActive(selectedRun.status) && (
                      <div className="muted" style={{ fontSize: 11.5, marginTop: 6 }}>
                        worktree 分支需在宿主机桌面客户端中合回或清理
                      </div>
                    )}
                  {selectedRun.error_text && (
                    <div className="sup-notice-err" style={{ marginTop: 8 }} role="alert">
                      {selectedRun.error_text}
                    </div>
                  )}
                </div>

                <div className="sup-filter-bar" role="tablist" aria-label="子代理详情视图">
                  <button
                    type="button"
                    role="tab"
                    aria-selected={detailTab === "output"}
                    className={`sup-pill-filter${detailTab === "output" ? " on" : ""}`}
                    onClick={() => setDetailTab("output")}
                  >
                    实时输出 ({selectedTurns.length})
                  </button>
                  <button
                    type="button"
                    role="tab"
                    aria-selected={detailTab === "prompt"}
                    className={`sup-pill-filter${detailTab === "prompt" ? " on" : ""}`}
                    onClick={() => setDetailTab("prompt")}
                  >
                    任务提示词
                  </button>
                  <button
                    type="button"
                    role="tab"
                    aria-selected={detailTab === "diff"}
                    className={`sup-pill-filter${detailTab === "diff" ? " on" : ""}`}
                    onClick={() => setDetailTab("diff")}
                  >
                    变更 Diff ({diffItems.length})
                  </button>
                </div>

                <div className="sup-drawer-body">
                  {detailTab === "output" && (
                    <div className="sup-turns-list">
                      {groupedTurns.length === 0 ? (
                        <div className="muted sup-empty-pad">
                          {isSubagentActive(selectedRun.status)
                            ? "等待子代理首个输出…"
                            : "暂无过程输出"}
                        </div>
                      ) : (
                        groupedTurns.map((entry) =>
                          entry.kind === "turn" ? (
                            <AcpTurnItem
                              key={entry.turn.id}
                              turn={entry.turn}
                              onDownloadAttachment={() => {}}
                              onReplyPermission={() => {}}
                              onPreviewFilePath={hasAnyDiffInConv ? handlePreviewFileRef : undefined}
                            />
                          ) : (
                            <ProcessGroupCard
                              key={entry.id}
                              turns={entry.turns}
                              onDownloadAttachment={() => {}}
                              onReplyPermission={() => {}}
                              onPreviewFilePath={hasAnyDiffInConv ? handlePreviewFileRef : undefined}
                            />
                          ),
                        )
                      )}
                    </div>
                  )}

                  {detailTab === "prompt" && (
                    <div className="sup-section">
                      <div className="muted" style={{ fontSize: 12, marginBottom: 6 }}>
                        主管编写并下发给「{selectedRun.identity_name}」的完整提示词
                      </div>
                      <pre className="sup-pre">{selectedRun.prompt || "(空)"}</pre>
                      {selectedRun.summary && (
                        <>
                          <div className="muted" style={{ fontSize: 12, margin: "12px 0 6px" }}>
                            回传摘要
                          </div>
                          <pre className="sup-pre">{selectedRun.summary}</pre>
                        </>
                      )}
                    </div>
                  )}

                  {detailTab === "diff" && (
                    <div className="sup-section">
                      {diffItems.length === 0 ? (
                        <div className="muted sup-empty-pad">
                          {isSubagentActive(selectedRun.status)
                            ? "任务运行中，完成后将生成相对基线的变更 Diff"
                            : "本轮运行相对基线无新增文件变更"}
                        </div>
                      ) : (
                        diffItems.map((d, idx) => {
                          const stLabel = diffStatusLabel(d.status);
                          const diffKey = `${d.file}-${idx}`;
                          const numbered = d.diff_lines?.length
                            ? parseDiffLinesWithNumbers(d.diff_lines)
                            : [];
                          const allowQuote = canOperate && hostOnline;
                          const isJumpFile = diffJumpTarget?.file === d.file;
                          return (
                            <details
                              key={diffKey}
                              className="sup-details"
                              open={idx < 2 || isJumpFile}
                            >
                              <summary className="sup-sec-summary">
                                <ChevronRightIcon size={13} className="sup-chev" />
                                <code className="sup-mono">{d.file}</code>
                                {stLabel && (
                                  <span className={`sup-diff-badge is-${d.status}`}>{stLabel}</span>
                                )}
                                <span className="sup-diff-stat" style={{ marginLeft: "auto" }}>
                                  <span className="is-add">+{d.added}</span>
                                  {" / "}
                                  <span className="is-del">-{d.removed}</span>
                                </span>
                                {d.diff_lines && d.diff_lines.length > 0 && (
                                  <button
                                    type="button"
                                    className="btn-ghost sup-diff-copy"
                                    onClick={(e) => {
                                      e.preventDefault();
                                      e.stopPropagation();
                                      try {
                                        void navigator.clipboard?.writeText(
                                          d.diff_lines!.join("\n"),
                                        );
                                      } catch {}
                                      setCopiedDiffKey(diffKey);
                                      window.setTimeout(
                                        () =>
                                          setCopiedDiffKey((cur) =>
                                            cur === diffKey ? null : cur,
                                          ),
                                        1500,
                                      );
                                    }}
                                  >
                                    {copiedDiffKey === diffKey ? "已复制" : "复制"}
                                  </button>
                                )}
                              </summary>
                              <div className="sup-pre sup-diff-pre" role="region" aria-label={`${d.file} 变更预览`}>
                                {numbered.length > 0 ? (
                                  numbered.map((row, i) => {
                                    const targetLine = row.newNo ?? row.oldNo;
                                    const isHighlighted = Boolean(
                                      isJumpFile &&
                                        diffJumpTarget?.line !== undefined &&
                                        (row.newNo === diffJumpTarget.line ||
                                          row.oldNo === diffJumpTarget.line),
                                    );
                                    return (
                                      <div
                                        key={i}
                                        id={
                                          targetLine !== null
                                            ? diffRowDomId(d.file, targetLine)
                                            : undefined
                                        }
                                        className={`${row.cls} sup-diff-row${isHighlighted ? " is-highlight" : ""}`}
                                      >
                                        <span className="sup-diff-ln is-old" aria-hidden="true">
                                          {row.oldNo ?? ""}
                                        </span>
                                        {allowQuote && targetLine !== null ? (
                                          <button
                                            type="button"
                                            className="sup-diff-ln is-new is-quoteable"
                                            title={`点击引用 ${d.file}:${targetLine} 到追问框`}
                                            aria-label={`引用 ${d.file} 第 ${targetLine} 行`}
                                            onClick={() => insertDiffLineRef(d.file, targetLine)}
                                          >
                                            {row.newNo ?? ""}
                                          </button>
                                        ) : (
                                          <span className="sup-diff-ln is-new" aria-hidden="true">
                                            {row.newNo ?? ""}
                                          </span>
                                        )}
                                        <span className="sup-diff-code">{row.raw}</span>
                                      </div>
                                    );
                                  })
                                ) : (
                                  <div className="muted" style={{ padding: "4px 10px" }}>
                                    (无 diff 预览)
                                  </div>
                                )}
                              </div>
                            </details>
                          );
                        })
                      )}
                    </div>
                  )}
                </div>

                {canOperate && hostOnline && (
                  <form
                    className="sup-followup-bar"
                    onSubmit={(e) => {
                      e.preventDefault();
                      void handleFollowup(selectedRun);
                    }}
                  >
                    <label htmlFor={followupInputId} className="visually-hidden">
                      向该子代理追问
                    </label>
                    <input
                      ref={followupInputRef}
                      id={followupInputId}
                      type="text"
                      value={followupText}
                      onChange={(e) => setFollowupText(e.target.value)}
                      placeholder={
                        selectedRun.status === "failed" ||
                        selectedRun.status === "cancelled" ||
                        selectedRun.status === "timed_out"
                          ? "任务已中断，输入内容将重新追问…"
                          : "向该子代理追加要求或追问…"
                      }
                      disabled={acting}
                    />
                    <button
                      type="submit"
                      className="btn-primary sup-mini-btn"
                      disabled={acting || !followupText.trim()}
                    >
                      {selectedRun.status === "failed" ||
                      selectedRun.status === "cancelled" ||
                      selectedRun.status === "timed_out"
                        ? "重新追问"
                        : "追问"}
                    </button>
                  </form>
                )}
              </>
            ) : activeFallback ? (
              <div className="sup-drawer-body">
                <div className="sup-section">
                  <div className="row between" style={{ gap: 8, marginBottom: 8 }}>
                    <strong>{activeFallback.identity_name}</strong>
                    <span
                      className={`sup-state-pill tone-${subagentStateMeta(activeFallback.status).tone}`}
                    >
                      {subagentStateMeta(activeFallback.status).label}
                    </span>
                  </div>
                  <div className="muted" style={{ fontSize: 12.5, lineHeight: 1.6 }}>
                    <div>标题：{activeFallback.title || "—"}</div>
                    {activeFallback.agent_name && <div>Agent：{activeFallback.agent_name}</div>}
                    {activeFallback.project_name && <div>项目：{activeFallback.project_name}</div>}
                    {activeFallback.model && <div>模型：{activeFallback.model}</div>}
                    {activeFallback.elapsed_ms != null && (
                      <div>耗时：{fmtElapsedMs(activeFallback.elapsed_ms)}</div>
                    )}
                    {activeFallback.summary && (
                      <pre className="sup-pre" style={{ marginTop: 8 }}>
                        {activeFallback.summary}
                      </pre>
                    )}
                  </div>
                </div>
              </div>
            ) : activeFallbackApproval ? (
              <div className="sup-drawer-body">
                <div className="sup-section sup-appr-fallback-card" data-testid="approval-fallback-card">
                  {(() => {
                    const am = approvalStatusMeta(activeFallbackApproval.status);
                    const fullCmd =
                      activeFallbackApproval.command_preview ||
                      activeFallbackApproval.tool_title ||
                      activeFallbackApproval.tool_kind ||
                      "";
                    return (
                      <>
                        <div className="row between" style={{ gap: 8, marginBottom: 10 }}>
                          <strong>{activeFallbackApproval.identity_name || "子代理"} · 审批详情</strong>
                          <span className={`sup-state-pill tone-${am.tone}`}>
                            {am.symbol} {am.label}
                          </span>
                        </div>
                        <div className="muted" style={{ fontSize: 12.5, lineHeight: 1.7 }}>
                          {activeFallbackApproval.project_name && (
                            <div>项目：{activeFallbackApproval.project_name}</div>
                          )}
                          {activeFallbackApproval.tool_title && (
                            <div>操作：{activeFallbackApproval.tool_title}</div>
                          )}
                          {activeFallbackApproval.decided_by_name && (
                            <div>处理人：{activeFallbackApproval.decided_by_name}</div>
                          )}
                          {activeFallbackApproval.subagent_run_id && (
                            <div>
                              关联运行：<code className="sup-mono">{activeFallbackApproval.subagent_run_id}</code>
                            </div>
                          )}
                        </div>
                        {fullCmd && (
                          <div style={{ marginTop: 10 }}>
                            <div className="row between" style={{ marginBottom: 4 }}>
                              <span className="muted" style={{ fontSize: 12 }}>完整命令</span>
                              <button
                                type="button"
                                className="sup-step-link"
                                onClick={() => {
                                  try {
                                    void navigator.clipboard?.writeText(fullCmd);
                                  } catch {}
                                  setCopiedFallbackCmd(true);
                                  window.setTimeout(() => setCopiedFallbackCmd(false), 1500);
                                }}
                              >
                                {copiedFallbackCmd ? "已复制" : "复制命令"}
                              </button>
                            </div>
                            <pre className="sup-pre sup-mono">{fullCmd}</pre>
                          </div>
                        )}
                        <div className="muted" style={{ fontSize: 12, marginTop: 10 }}>
                          {remoteOffline
                            ? "宿主机当前离线，连线后点击右上角刷新可拉取关联子代理完整输出。"
                            : "宿主机暂未保留该关联子代理的运行明细（可能已清理或尚未落盘），当前展示消息内缓存的审批信息。"}
                        </div>
                      </>
                    );
                  })()}
                </div>
              </div>
            ) : (
              <div className="muted sup-empty-pad">
                {loading ? "正在拉取子代理详情…" : "未找到该子代理记录"}
              </div>
            )}
          </>
        )}

        {/* ===== Tab 2: 主管推理（0 子代理时也能直接看） ===== */}
        {topTab === "brain" && (
          <div className="sup-drawer-body">
            {currentStep && (
              <div className={`sup-brain-live${currentStep.is_error ? " is-error" : ""}`}>
                <strong>{currentStep.is_error ? "最近异常" : "当前步骤"}：</strong>
                <span>{currentStep.label}</span>
                {currentStep.detail && <div className="muted">{currentStep.detail}</div>}
              </div>
            )}
            {loading && mergedBrainRuns.length === 0 ? (
              <div className="muted sup-empty-pad">正在加载主管推理记录…</div>
            ) : mergedBrainRuns.length === 0 ? (
              <div className="muted sup-empty-pad">暂无主管唤醒记录</div>
            ) : (
              <ul className="sup-brain-list" role="list">
                {mergedBrainRuns.map((run) => {
                  const th = formatThinkingBadge(
                    run.thinking_requested,
                    run.thinking_actual,
                  );
                  const stMeta = brainStatusMeta(run.status);
                  const isErr = stMeta.tone === "err" || Boolean(run.error_text);
                  const trimmedFinal = (run.final_text ?? "").trim();
                  const visibleEvents = (run.events ?? []).filter((ev) => {
                    if (ev.kind !== "final_text" || !trimmedFinal) return true;
                    const evText = String(ev.payload?.text ?? "").trim();
                    return evText !== trimmedFinal;
                  });
                  return (
                    <li key={run.id} className={`sup-brain-item${isErr ? " is-error" : ""}`}>
                      <div className="row between" style={{ gap: 6 }}>
                        <span className="sup-brain-head">
                          {brainTriggerLabel(run.trigger_kind)}
                          {run.status === "unknown" && run.trigger_kind === "unknown"
                            ? ""
                            : run.resumed
                              ? " · 热复用"
                              : " · 冷启动"}
                        </span>
                        <span className={`sup-state-pill tone-${isErr ? "err" : stMeta.tone}`}>
                          {stMeta.label}
                        </span>
                      </div>
                      <div className="sup-task-row-sub" style={{ marginTop: 4 }}>
                        {run.model && <span>{run.model}</span>}
                        {th && <span>{run.model ? `· ${th}` : th}</span>}
                        {run.started_at && run.finished_at && (() => {
                          const ms = Date.parse(run.finished_at) - Date.parse(run.started_at);
                          const label = ms >= 0 ? fmtElapsedMs(ms) : "";
                          return label ? (
                            <span>{run.model || th ? `· ${label}` : label}</span>
                          ) : null;
                        })()}
                        <span style={{ marginLeft: "auto" }}>{fmtShortTime(run.started_at)}</span>
                      </div>
                      {run.error_text && (
                        <div className="sup-notice-err" style={{ marginTop: 6 }}>
                          {run.error_text}
                        </div>
                      )}
                      {visibleEvents.length > 0 && (
                        <details
                          className="sup-details"
                          style={{ marginTop: 6 }}
                          open={Boolean(expandedBrainIds[run.id])}
                          onToggle={(e) => {
                            const isOpen = e.currentTarget.open;
                            setExpandedBrainIds((prev) =>
                              Boolean(prev[run.id]) === isOpen
                                ? prev
                                : { ...prev, [run.id]: isOpen },
                            );
                          }}
                        >
                          <summary className="sup-sec-summary">
                            <ChevronRightIcon size={12} className="sup-chev" />
                            <span>执行步骤 ({visibleEvents.length})</span>
                          </summary>
                          <ul className="sup-brain-steps" role="list">
                            {visibleEvents.map((ev, evIdx) => {
                              const curTs = eventTsMs(ev);
                              const prevTs = evIdx > 0 ? eventTsMs(visibleEvents[evIdx - 1]) : null;
                              const deltaLabel =
                                curTs !== null && prevTs !== null && curTs > prevTs
                                  ? `+${fmtElapsedMs(curTs - prevTs)}`
                                  : "";
                              const clock = fmtStepClock(curTs);
                              const evMain = String(
                                ev.payload?.label ??
                                  ev.payload?.tool ??
                                  ev.payload?.error ??
                                  ev.payload?.text ??
                                  JSON.stringify(ev.payload),
                              ).slice(0, 260);
                              const evDetail =
                                typeof ev.payload?.detail === "string" &&
                                ev.payload.detail.trim() &&
                                ev.payload.detail.trim() !== evMain
                                  ? ev.payload.detail.trim().slice(0, 240)
                                  : "";
                              return (
                                <li key={`${run.id}-${ev.seq}`} className="sup-brain-step-row">
                                  <span className="sup-brain-ev-kind">
                                    {brainEventKindLabel(ev.kind)}
                                  </span>
                                  <span className="sup-brain-ev-text">
                                    <span>{evMain}</span>
                                    {evDetail && (
                                      <span className="sup-brain-ev-detail">{evDetail}</span>
                                    )}
                                  </span>
                                  {(clock || deltaLabel) && (
                                    <span className="sup-brain-ev-time">
                                      {deltaLabel ? `${deltaLabel} · ${clock}` : clock}
                                    </span>
                                  )}
                                </li>
                              );
                            })}
                          </ul>
                        </details>
                      )}
                      {run.final_text && (
                        <pre className="sup-pre" style={{ marginTop: 6 }}>
                          {run.final_text}
                        </pre>
                      )}
                    </li>
                  );
                })}
              </ul>
            )}
          </div>
        )}

        {/* ===== Tab 3: 跨机委派 ===== */}
        {topTab === "delegations" && (
          <div className="sup-drawer-body">
            {loading && delegations.length === 0 ? (
              <div className="muted sup-empty-pad">正在加载跨机委派…</div>
            ) : delegations.length === 0 ? (
              <div className="muted sup-empty-pad">暂无跨机委派记录</div>
            ) : (
              <ul className="sup-task-list" role="list">
                {delegations.map((d) => (
                  <li key={d.id} className="sup-brain-item">
                    <div className="row between" style={{ gap: 8 }}>
                      <strong>{d.title || d.goal.slice(0, 40)}</strong>
                      <span
                        className={`sup-state-pill tone-${subagentStateMeta(d.state).tone}`}
                      >
                        {subagentStateMeta(d.state).label}
                      </span>
                    </div>
                    <div className="sup-task-row-sub" style={{ marginTop: 4 }}>
                      <span>跳数 L{d.hop_depth}</span>
                      <span style={{ marginLeft: "auto" }}>{fmtShortTime(d.updated_at)}</span>
                    </div>
                    <div className="sup-task-row-prog">{d.goal}</div>
                    {d.result_summary && (
                      <pre className="sup-pre" style={{ marginTop: 6 }}>
                        {d.result_summary}
                      </pre>
                    )}
                    {d.error_text && (
                      <div className="sup-notice-err" style={{ marginTop: 6 }}>
                        {d.error_text}
                      </div>
                    )}
                  </li>
                ))}
              </ul>
            )}
          </div>
        )}
      </div>
    </dialog>
  );
}
