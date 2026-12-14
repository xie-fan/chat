import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { isLocalAcpHost, isLocalSupervisorDm } from "../../acpHost";
import {
  ApiError,
  convs,
  files,
  msgs as msgsApi,
  serverInfo,
  serverScope,
  serverSupportsRecall,
  session,
  supervisors,
} from "../../api";
import { newClientId } from "../../clientId";
import { copyPlainText } from "../../clipboard";
import { saveAttachment } from "../../download";
import type { DraftReuse } from "../../drafts";
import {
  isLinuxDesktop,
  isManagedFileDrag,
  listenForNativeDrops,
  readNativeDropFile,
  takeNativeDropLink,
} from "../../fileDrop";
import { hostBridge } from "../../hostBridge";
import {
  patchReedit,
  readReedits,
  removeReedit,
  saveReedit,
  type ReeditEntry,
} from "../../reedit";
import {
  applyApprovalUpdated,
  applyLiveMessage,
  applyUpdatedMessage,
  getState,
  isReadonlyDm,
  mergeSubagentRunHosts,
  pushToast,
  setActiveBrainRunIds,
  setBrainEventsDetail,
  patchDraftAi,
  setDraftReuse,
  setState,
  shallowEqual,
  useAppSelector,
} from "../../store";
import type {
  ApprovalDecision,
  AttachmentView,
  BrainRunDetailView,
  SupervisorView,
  ChatRecord,
  MemberView,
  MessageView,
  PinEntry,
  SupervisorApprovalView,
  SupervisorSummaryView,
} from "../../types";
import { refreshAcpBootstrap, sendMeeting, isLocalAttachmentId, getPendingLocalFile } from "../../ws";
import EmptyState from "../EmptyState";
import { confirmDialog } from "../Modal";
import { hasOpenModalDialog } from "../useLightDismissDialog";
import { useMobileLayout } from "../useMobileViewport";
import { useSwipeBack } from "../useSwipeBack";
import { extractRemoteBrainHistoryRuns, mergeBrainRunsWithLiveEvents, mergeRefreshedBrainRuns } from "../supervisor/supervisorSteps";
import { isSubagentActive, isSupervisorUser } from "../supervisor/supervisorMeta";
import ChatComposer from "./ChatComposer";
import ChatHeader from "./ChatHeader";
import ChatOverlays from "./ChatOverlays";
import type { RecordViewState } from "./ChatRecordView";
import MessageTimeline from "./MessageTimeline";
import { BACK_PRIORITY, pushBackLayer, resetBackLayers } from "./backStack";
import {
  editRejected,
  ownsEditResult,
  prepareEditSubmission,
  uploadPendingAttachments,
  type ComposerHandle,
  type FwdBatchState,
  type FwdRecordState,
  type MsgMenuState,
  type PreviewState,
  type SheetState,
  type StagedPreviewState,
  type SupDrawerState,
  type TimelineHandle,
} from "./chatTypes";
import {
  FALLBACK_MERGED_TOAST,
  FALLBACK_SEPARATE_CAP,
  batchResultToast,
  fallbackSeparateToast,
  forwardRespToast,
  isOldServerUnsupported,
  prepareBatchSubmission,
  type BatchPayload,
} from "./forwardBatch";
import { meetingUrl } from "./meeting";
import {
  copyTextFor,
  isTombstone,
  menuItems,
  reeditTextFor,
  shouldOpenMenuOnClick,
  shouldOpenMenuOnContextMenu,
  type MenuAction,
  type MenuCtx,
  type MenuItem,
  type OverlayOpen,
} from "./msgMenu";
import {
  enterMultiSelect,
  orderedSelectedIds,
  pruneSelection,
  toggleSelect,
  type MultiSelect,
} from "./multiSelect";
import { useChatKeyboard } from "./useChatKeyboard";
import { bindStyles } from "../../styles/cx";
import styles from "./ChatView.module.css";

const cx = bindStyles(styles);

export { editRejected, ownsEditResult, prepareEditSubmission, uploadPendingAttachments };

const INITIAL_SUP_DRAWER: SupDrawerState = { open: false, tab: "subagents", runId: null };

export default function ChatView() {
  const activeConvId = useAppSelector((s) => s.activeConv);
  const conv = useAppSelector(
    (s) => s.conversations.find((c) => c.id === s.activeConv) ?? null,
  );
  const meId = useAppSelector((s) => s.me?.id);
  const readonly = useAppSelector((s) => {
    const c = s.conversations.find((x) => x.id === s.activeConv);
    return c ? isReadonlyDm(c, s) : false;
  });
  const editingActive = useAppSelector((s) => Boolean(s.editingMessage));
  const pendingJump = useAppSelector((s) => s.pendingJump);
  const allSupervisors = useAppSelector((s) => s.supervisors);
  const acpHosts = useAppSelector((s) => s.acpHosts);
  const reuse = useAppSelector((s) => (s.activeConv ? s.drafts[s.activeConv]?.reuse : undefined));

  const [members, setMembers] = useState<MemberView[]>([]);
  const [pins, setPins] = useState<PinEntry[]>([]);
  const [meetingBase, setMeetingBase] = useState("");
  const [reedits, setReedits] = useState<ReeditEntry[]>([]);
  const [reuseUrls, setReuseUrls] = useState<Record<string, string>>({});
  const reuseUrlsRef = useRef<Record<string, string>>({});
  reuseUrlsRef.current = reuseUrls;

  // Overlay & interaction states
  const [showInfo, setShowInfo] = useState(false);
  const [supDrawer, setSupDrawer] = useState<SupDrawerState>(INITIAL_SUP_DRAWER);
  const [supConfigHostId, setSupConfigHostId] = useState<string | null>(null);
  const [cancellingBrain, setCancellingBrain] = useState(false);
  const [showPoll, setShowPoll] = useState(false);
  const [emojiPick, setEmojiPick] = useState<string | null>(null);
  const [msgMenu, setMsgMenu] = useState<MsgMenuState | null>(null);
  const [sheet, setSheet] = useState<SheetState | null>(null);
  const [fwdMsg, setFwdMsg] = useState<MessageView | null>(null);
  const [fwdBatch, setFwdBatch] = useState<FwdBatchState | null>(null);
  const [fwdRecord, setFwdRecord] = useState<FwdRecordState | null>(null);
  const [ms, setMs] = useState<MultiSelect | null>(null);
  const [recordView, setRecordView] = useState<RecordViewState | null>(null);
  const [preview, setPreview] = useState<PreviewState | null>(null);
  const [stagedPreview, setStagedPreview] = useState<StagedPreviewState | null>(null);
  const [previewSeq, setPreviewSeq] = useState(0);
  const [previewCollapsed, setPreviewCollapsed] = useState(false);
  const [mutErr, setMutErr] = useState<string | null>(null);
  const [mutBusy, setMutBusy] = useState(false);
  const [hint, setHint] = useState<string | null>(null);

  const chatViewRef = useRef<HTMLElement>(null);
  const timelineRef = useRef<TimelineHandle>(null);
  const composerRef = useRef<ComposerHandle>(null);
  const viewOwnerRef = useRef<object | null>(null);
  const pinsRequest = useRef(0);
  const hintTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const batchSub = useRef<BatchPayload | null>(null);
  const recSub = useRef<{ outerId: string; attachmentId: string; targets: string[]; op: string } | null>(null);
  const rvRef = useRef<RecordViewState | null>(null);
  rvRef.current = recordView;
  const tapStart = useRef<{ x: number; y: number; t: number; type: string } | null>(null);
  const tapEnd = useRef<{ type: string; movedPx: number; pressMs: number } | null>(null);
  const lastPointer = useRef<{ type: string; ts: number }>({ type: "", ts: 0 });
  const sheetAt = useRef<OverlayOpen>({ at: 0, touch: false });
  const menuAt = useRef<OverlayOpen>({ at: 0, touch: false });
  const previewAt = useRef<OverlayOpen>({ at: 0, touch: false });

  const gen = session();
  const convId = conv?.id ?? null;
  const msMode = !!ms && !!conv && ms.convId === conv.id;
  const fileDropBlocked = !!(readonly || msMode || editingActive);

  const pinnedIds = useMemo(() => new Set(pins.map((p) => p.message.id)), [pins]);

  const activeSupervisor = useMemo(() => {
    if (!conv) return null;
    if (conv.kind === "dm" && conv.peer) {
      return allSupervisors.find((x) => x.bot_user_id === conv.peer!.id) ?? null;
    }
    return (
      members
        .map((m) => allSupervisors.find((x) => x.bot_user_id === m.user.id))
        .find((x): x is NonNullable<typeof x> => Boolean(x)) ?? null
    );
  }, [conv, allSupervisors, members]);

  const activeSupervisorHost = useMemo(() => {
    if (activeSupervisor) {
      return acpHosts.find((h) => h.id === activeSupervisor.host_id) ?? null;
    }
    if (conv?.kind === "dm" && conv.peer) {
      return acpHosts.find((h) => h.supervisor?.bot_user_id === conv.peer!.id) ?? null;
    }
    return null;
  }, [activeSupervisor, acpHosts, conv]);

  const supConfigHost = useAppSelector((s) =>
    supConfigHostId ? s.acpHosts.find((h) => h.id === supConfigHostId) ?? null : null,
  );
  useEffect(() => {
    if (supConfigHostId && !supConfigHost) setSupConfigHostId(null);
  }, [supConfigHostId, supConfigHost]);
  const isLocalSupDm = Boolean(conv && isLocalSupervisorDm(conv.id));

  const hasSupervisorMessages = useAppSelector((s) => {
    if (!convId) return false;
    return (s.messages[convId] ?? []).some(
      (m) => m.kind === "supervisor_approval" || (m.subagent_refs?.length ?? 0) > 0,
    );
  });

  const activeConvHasSupervisor = Boolean(
    conv &&
      (activeSupervisor ||
        (conv.kind === "dm" && isSupervisorUser(conv.peer)) ||
        members.some((m) => isSupervisorUser(m.user)) ||
        hasSupervisorMessages),
  );


  const localAgents = useAppSelector((s) => s.localAgents);
  const modelProfiles = useAppSelector((s) => s.modelProfiles);
  const subagentIdentities = useAppSelector((s) => s.subagentIdentities);
  const composerDraft = useAppSelector((s) => convId ? s.drafts[convId]?.ai : undefined);
  const defaultSupervisorTarget = useMemo(() => {
    if (activeSupervisor) return { bot_user_id: activeSupervisor.bot_user_id, username: activeSupervisor.username };
    const u = conv?.kind === "dm"
      ? conv.peer
      : members.find((m) => isSupervisorUser(m.user))?.user;
    return u && isSupervisorUser(u) ? { bot_user_id: u.id, username: u.username } : null;
  }, [activeSupervisor, conv?.kind, conv?.peer, members]);
  const composerSupervisor = useMemo(() => {
    if (conv?.kind !== "group") return activeSupervisor;
    const reply = composerDraft?.reply_to;
    const auto = composerDraft?.auto_mention_username;
    const explicitlyTargeted = allSupervisors.find((sup) =>
      (reply?.sender_id === sup.bot_user_id || (auto && auto.toLowerCase() === sup.username.toLowerCase())) &&
      members.some((m) => m.user.id === sup.bot_user_id),
    );
    return explicitlyTargeted ?? activeSupervisor;
  }, [conv?.kind, composerDraft?.reply_to, composerDraft?.auto_mention_username, allSupervisors, members, activeSupervisor]);
  const composerHostId = composerSupervisor?.host_id ?? (
    composerSupervisor === activeSupervisor ? activeSupervisorHost?.id : undefined
  );
  const summaryKey = composerSupervisor ? JSON.stringify([gen, composerSupervisor.bot_user_id, composerHostId]) : null;
  const [summaryState, setSummaryState] = useState<{ key: string; data: SupervisorSummaryView } | null>(null);
  const starterSummary = summaryKey && summaryState?.key === summaryKey ? summaryState.data : null;
  const isComposerSupervisorLocal = Boolean(composerHostId && isLocalAcpHost(composerHostId));

  // 主管欢迎卡与 AI 输入框共用同一宿主摘要；异步结果不得跨会话或宿主应用。
  useEffect(() => {
    if (!convId || !composerSupervisor || !summaryKey) return;
    let cancelled = false;
    const keep = (data: SupervisorSummaryView) => { if (!cancelled) setSummaryState({ key: summaryKey, data }); };
    if (isComposerSupervisorLocal) {
      void Promise.all([
        hostBridge.listIdentities(),
        hostBridge.listProjects(),
        hostBridge.listModelProfiles().then(
          (list) => ({ ok: true as const, list }),
          () => ({ ok: false as const, list: null }),
        ),
      ])
        .then(([ids, projs, profRes]) => {
          if (cancelled) return;
          const profMap = new Map((profRes.list ?? []).map((p) => [p.id, p]));
          const agMap = new Map(localAgents.map((a) => [a.id, a]));
          keep({
            host_online: true,
            identities: ids.map((it) => {
              const bound = (it.profiles ?? []).map((b, idx) => {
                const p = profMap.get(b.profile_id);
                const ag = p ? agMap.get(p.agent_id) : undefined;
                return {
                  order: idx + 1,
                  profile_id: b.profile_id,
                  profile_name: p?.name ?? b.profile_id,
                  agent_name: ag?.name ?? null,
                  agent_preset: ag?.preset ?? null,
                  supports_mcp: ag?.supports_mcp,
                  model: p ? p.model || ag?.default_model || "" : "",
                  thinking_level: p?.thinking_level || "",
                  preference: b.preference,
                };
              });
              const primary = bound[0];
              const primaryResolved = Boolean(primary && profRes.ok && profMap.has(primary.profile_id));
              const legacyAg = !primaryResolved && it.agent_id ? agMap.get(it.agent_id) : undefined;
              return {
                id: it.id,
                name: it.name,
                description: it.description,
                agent_name: primaryResolved ? primary.agent_name : (legacyAg?.name ?? primary?.agent_name ?? null),
                agent_preset: primaryResolved ? primary.agent_preset : (legacyAg?.preset ?? primary?.agent_preset ?? null),
                model: (primaryResolved ? primary.model : "") || it.model || legacyAg?.default_model || "",
                thinking_level: (primaryResolved ? primary.thinking_level : "") || it.thinking_level,
                profiles: bound,
                mode: it.mode,
                permission_policy: it.permission_policy,
                use_worktree: it.use_worktree,
                mcp_count: it.custom_mcp_servers?.length ?? 0,
              };
            }),
            projects: projs.map((p) => ({
              id: p.id,
              name: p.name,
              description: p.description,
              is_favorite: p.is_favorite,
            })),
            scan_roots_count: 0,
            schedules: [],
            permission_rules: [],
            agent_count: localAgents.length,
          });
        })
        .catch(() => {});
    } else if (composerSupervisor.host_online) {
      void supervisors
        .summary(composerSupervisor.bot_user_id)
        .then((sum) => {
          keep(sum);
        })
        .catch(() => {});
    } else {
      setSummaryState(null);
    }
    return () => {
      cancelled = true;
    };
  }, [convId, summaryKey, composerSupervisor?.bot_user_id, composerSupervisor?.host_online, isComposerSupervisorLocal, localAgents, modelProfiles, subagentIdentities]);


  // 窄化订阅：仅监测当前打开的菜单/面板/预览/记录查看页目标消息是否变为墓碑
  const watchedTombstoneState = useAppSelector((s) => {
    if (!convId || (!msgMenu && !sheet && !preview?.m && !recordView)) return "";
    const list = s.messages[convId] ?? [];
    const dead = (id: string | null | undefined) =>
      !!id && !!list.find((m) => m.id === id && isTombstone(m));
    const flags = [
      dead(msgMenu?.m.id) ? "m" : "",
      dead(sheet?.m.id) ? "s" : "",
      dead(preview?.m?.id) ? "p" : "",
      recordView && list.find((m) => m.id === recordView.outerId)?.deleted_at ? "r" : "",
    ];
    return flags.join("");
  });

  const recordDead = watchedTombstoneState.includes("r");

  // 窄化订阅：仅在多选模式下收编已变墓碑的选中项
  const msMsgsForPrune = useAppSelector((s) => (msMode && convId ? s.messages[convId] : null));

  const acpWsReady = useAppSelector((s) => s.wsReady);
  const acpLoaded = useAppSelector((s) => s.acpLoaded);
  const acpFetchGuardRef = useRef<{
    sess: number;
    prevWsReady: boolean;
    inflight: Map<string, number>;
    resolvedMissing: Set<string>;
    reqSeq: number;
    appliedSeq: number;
  }>({
    sess: -1,
    prevWsReady: acpWsReady,
    inflight: new Map(),
    resolvedMissing: new Set(),
    reqSeq: 0,
    appliedSeq: 0,
  });
  const missingSupervisorHostId = activeSupervisor?.host_id ?? null;

  // 非桌面端启动时跳过 ACP 全量拉取；打开主管会话时若尚未加载 ACP 或当前主管宿主不在本地快照中，按需补拉宿主列表，
  // 确保「主管与子代理身份配置」按钮立即可用（区分在途/失败与「成功但确实无该宿主」，并按请求序号防止乱序覆写）
  useEffect(() => {
    const sess = session();
    const guard = acpFetchGuardRef.current;
    if (guard.sess !== sess) {
      guard.sess = sess;
      guard.inflight.clear();
      guard.resolvedMissing.clear();
      guard.appliedSeq = ++guard.reqSeq;
    } else if (!guard.prevWsReady && acpWsReady) {
      guard.inflight.clear();
      guard.resolvedMissing.clear();
      guard.appliedSeq = ++guard.reqSeq;
    }
    guard.prevWsReady = acpWsReady;

    if (!activeConvHasSupervisor || activeSupervisorHost) return;
    if (acpLoaded && !missingSupervisorHostId) return;
    const attemptKey = missingSupervisorHostId ? `host:${missingSupervisorHostId}` : "__initial__";
    if (guard.inflight.has(attemptKey) || guard.resolvedMissing.has(attemptKey)) return;
    const seq = ++guard.reqSeq;
    guard.inflight.set(attemptKey, seq);

    void refreshAcpBootstrap({ isStale: () => seq <= guard.appliedSeq })
      .then(({ applied, snapshot: bs }) => {
        if (guard.inflight.get(attemptKey) === seq) {
          guard.inflight.delete(attemptKey);
        }
        if (!applied || sess !== session() || seq <= guard.appliedSeq) return;
        guard.appliedSeq = seq;
        const hostFound = missingSupervisorHostId
          ? bs.hosts.some((h) => h.id === missingSupervisorHostId)
          : Boolean(
              conv?.kind === "dm" &&
                conv.peer &&
                bs.hosts.some((h) => h.supervisor?.bot_user_id === conv.peer!.id),
            );
        if (!hostFound) {
          guard.resolvedMissing.add(attemptKey);
        }
      })
      .catch(() => {
        if (guard.inflight.get(attemptKey) === seq) {
          guard.inflight.delete(attemptKey);
        }
      });
  }, [activeConvHasSupervisor, acpLoaded, activeSupervisorHost, missingSupervisorHostId, acpWsReady, convId]);

  useEffect(() => {
    if (!msMode || !convId || !msMsgsForPrune) return;
    setMs((cur) => (cur && cur.convId === convId ? pruneSelection(cur, msMsgsForPrune) : cur));
  }, [msMode, convId, msMsgsForPrune]);

  // 窄化订阅：仅当当前持有 reuseUrls 时才检查哪些 URL 仍被草稿或待发气泡引用
  const activeReuseIdsKey = useAppSelector((s) => {
    const keys = Object.keys(reuseUrlsRef.current);
    if (keys.length === 0) return "";
    const inUse: string[] = [];
    for (const id of keys) {
      let used = false;
      for (const d of Object.values(s.drafts)) {
        if (d.reuse && !d.reuse.expired && d.reuse.attachment_id === id) {
          used = true;
          break;
        }
      }
      if (!used) {
        for (const list of Object.values(s.messages)) {
          if (
            list.some(
              (m) => m.attachment?.recalled && m.id.startsWith("client:") && m.attachment.id === id,
            )
          ) {
            used = true;
            break;
          }
        }
      }
      if (used) inUse.push(id);
    }
    return inUse.join(",");
  });

  const showHint = useCallback((t: string) => {
    setHint(t);
    if (hintTimer.current) clearTimeout(hintTimer.current);
    hintTimer.current = setTimeout(() => setHint(null), 1800);
  }, []);

  // A queued local attachment becomes an authenticated server attachment after ACK.
  // Only observe the open preview's row, not every timeline update.
  const previewMessageId = preview?.m?.id;
  const previewClientId = preview?.m?.client_msg_id ||
    (previewMessageId?.startsWith("client:") ? previewMessageId.slice("client:".length) : undefined);
  const previewAttId = preview?.att.id;
  const previewLive = useAppSelector((state) => {
    if (!convId || !previewMessageId) return undefined;
    const rows = state.messages[convId];
    return rows?.find((row) => row.id === previewMessageId ||
      Boolean(previewClientId && row.client_msg_id === previewClientId)) ??
      (previewMessageId.startsWith("client:") && previewAttId && !isLocalAttachmentId(previewAttId)
        ? rows?.find((row) => !row.id.startsWith("client:") && row.attachment?.id === previewAttId)
        : undefined);
  });
  useEffect(() => {
    if (!previewLive || !previewMessageId) return;
    if (isTombstone(previewLive)) {
      // The optimistic id may have been replaced in the same update as a recall.
      if (previewLive.id !== previewMessageId) {
        setPreview(null);
        showHint("该消息已被撤回");
      }
      return;
    }
    setPreview((cur) => {
      if (!cur?.m || cur.m.id !== previewMessageId) return cur;
      if (isLocalAttachmentId(cur.att.id) && previewLive.attachment &&
          !isLocalAttachmentId(previewLive.attachment.id)) {
        return { ...cur, att: previewLive.attachment, m: previewLive, localFile: undefined };
      }
      return previewLive.id !== cur.m.id || (previewLive.attachment && previewLive.attachment.id !== cur.att.id)
        ? { ...cur, att: previewLive.attachment ?? cur.att, m: previewLive, localFile: undefined }
        : cur;
    });
  }, [previewLive, previewMessageId, showHint]);

  // 目标消息变墓碑时关闭对应的菜单/面板/预览/记录查看页
  useEffect(() => {
    if (!watchedTombstoneState) return;
    if (watchedTombstoneState.includes("m")) setMsgMenu(null);
    if (watchedTombstoneState.includes("s")) setSheet(null);
    if (watchedTombstoneState.includes("p")) {
      setPreview(null);
      showHint("该消息已被撤回");
    }
    if (watchedTombstoneState.includes("r")) {
      setRecordView((cur) => (cur ? { ...cur, loading: false, error: true } : cur));
      setPreview((cur) =>
        cur?.rec && recordView && cur.rec.outerId === recordView.outerId ? null : cur,
      );
    }
  }, [watchedTombstoneState, recordView, showHint]);

  // objectURL 回收（窄化后仅在 tracked key 集合缩减时执行）
  useEffect(() => {
    const keys = Object.keys(reuseUrlsRef.current);
    if (keys.length === 0) return;
    const inUse = new Set(activeReuseIdsKey ? activeReuseIdsKey.split(",") : []);
    setReuseUrls((cur) => {
      const dead = Object.keys(cur).filter((id) => !inUse.has(id));
      if (dead.length === 0) return cur;
      for (const id of dead) URL.revokeObjectURL(cur[id]);
      const next = { ...cur };
      for (const id of dead) delete next[id];
      return next;
    });
  }, [activeReuseIdsKey]);

  useEffect(
    () => () => {
      for (const u of Object.values(reuseUrlsRef.current)) URL.revokeObjectURL(u);
    },
    [],
  );

  // MM2：复用 chip 缩略图加载
  const reuseId = reuse?.attachment_id ?? null;
  useEffect(() => {
    if (!convId || !reuse || reuse.expired || !reuseId || reuse.kind !== "image" || !serverSupportsRecall()) {
      return;
    }
    let alive = true;
    files
      .recalledUrl(reuseId, { thumb: true })
      .then((u) => {
        if (alive) setReuseUrls((m) => (m[reuseId] ? m : { ...m, [reuseId]: u }));
        else URL.revokeObjectURL(u);
      })
      .catch(() => {
        if (alive) setDraftReuse(convId, { ...reuse, expired: true });
      });
    return () => {
      alive = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [convId, reuseId, reuse?.expired]);

  // 服务器信息（会议基准地址）
  useEffect(() => {
    let alive = true;
    serverInfo()
      .then((info) => {
        if (alive) setMeetingBase(info.meeting_base_url ?? "");
      })
      .catch(() => {
        if (alive) setMeetingBase("");
      });
    return () => {
      alive = false;
    };
  }, []);

  // 会话切换复位与群成员拉取
  useEffect(() => {
    const token = {};
    viewOwnerRef.current = token;
    const stillCurrent = () =>
      token === viewOwnerRef.current && gen === session() && getState().activeConv === convId;

    setMembers([]);
    if (conv?.kind === "group") {
      convs
        .detail(conv.id)
        .then((d) => {
          if (stillCurrent()) setMembers(d.members);
        })
        .catch(() => {
          if (stillCurrent()) setMembers([]);
        });
    }
    setShowInfo(false);
    setSupDrawer(INITIAL_SUP_DRAWER);
    setSupConfigHostId(null);
    setEmojiPick(null);
    setMsgMenu(null);
    setSheet(null);
    setMutErr(null);
    setMs(null);
    setRecordView(null);
    setFwdBatch(null);
    setFwdRecord(null);
    setFwdMsg(null);
    setPreview(null);
    setStagedPreview(null);
    setPreviewCollapsed(false);
    batchSub.current = null;
    recSub.current = null;
    setMutBusy(false);
    return () => {
      if (viewOwnerRef.current === token) viewOwnerRef.current = null;
    };
  }, [convId, conv?.kind, gen]);

  // 置顶列表加载与实时刷新
  const loadPins = useCallback((id: string) => {
    const req = ++pinsRequest.current;
    convs
      .pins(id)
      .then((rows) => {
        if (req === pinsRequest.current) setPins(rows);
      })
      .catch(() => {
        if (req === pinsRequest.current) setPins([]);
      });
  }, []);

  useEffect(() => {
    if (!convId) return;
    setPins([]);
    loadPins(convId);
    const onPins = (e: Event) => {
      if ((e as CustomEvent<string>).detail === convId) loadPins(convId);
    };
    window.addEventListener("chat:pins", onPins);
    return () => {
      pinsRequest.current++;
      window.removeEventListener("chat:pins", onPins);
    };
  }, [convId, loadPins]);

  // MM2：重新编辑暂存 + 登出清理
  useEffect(() => {
    const uid = getState().me?.id;
    const reload = () => setReedits(uid ? readReedits(localStorage, serverScope(), uid) : []);
    reload();
    const tick = setInterval(reload, 30_000);
    const onLogout = () => {
      composerRef.current?.clearPendingUploads();
      setReedits([]);
      setMs(null);
      setRecordView(null);
      setFwdMsg(null);
      setFwdBatch(null);
      setFwdRecord(null);
      setPreview(null);
      setStagedPreview(null);
      setPreviewCollapsed(false);
      batchSub.current = null;
      recSub.current = null;
      resetBackLayers();
    };
    window.addEventListener("chat:logout", onLogout);
    return () => {
      clearInterval(tick);
      window.removeEventListener("chat:logout", onLogout);
    };
  }, [convId]);

  // 打开包含主管的会话时刷新子代理摘要与本地待同步条目
  useEffect(() => {
    if (!conv || !activeConvHasSupervisor) return;
    let alive = true;
    const hostId = activeSupervisor?.host_id ?? activeSupervisorHost?.id ?? null;
    if (hostId && isLocalAcpHost(hostId)) {
      void Promise.all([
        hostBridge.listSubagents(conv.id, 60).catch(() => []),
        hostBridge.listPendingReplies(conv.id).catch(() => []),
        hostBridge.listPendingApprovals(conv.id).catch(() => []),
      ]).then(([runs, replies, approvals]) => {
        if (!alive) return;
        setState((cur) => {
          const byId = new Map(cur.subagentRuns.map((r) => [r.id, r]));
          for (const r of runs) byId.set(r.id, r);
          const serverMsgs = cur.messages[conv.id] ?? [];
          const seenIds = new Set(serverMsgs.filter((m) => !m.id.startsWith("client:")).map((m) => m.id));
          const seenCids = new Set(serverMsgs.map((m) => m.client_msg_id).filter(Boolean));
          const unsynced = replies.filter(
            (r) =>
              r.status !== "synced" &&
              !(r.server_msg_id && seenIds.has(r.server_msg_id)) &&
              !seenCids.has(r.reply_client_msg_id),
          );
          const seenApprs = new Set(
            serverMsgs.map((m) => m.supervisor_approval?.id).filter((x): x is string => Boolean(x)),
          );
          const localOnlyApprs = approvals.filter(
            (a) => !seenApprs.has(a.id) && !(a.server_approval_id && seenApprs.has(a.server_approval_id)),
          );
          const subagentRunHosts = mergeSubagentRunHosts(cur.subagentRunHosts, runs, hostId);
          return {
            ...(subagentRunHosts !== cur.subagentRunHosts ? { subagentRunHosts } : {}),
            subagentRuns: Array.from(byId.values()).sort(
              (a, b) => Date.parse(b.updated_at) - Date.parse(a.updated_at),
            ),
            localPendingReplies: { ...cur.localPendingReplies, [conv.id]: unsynced },
            localApprovals: { ...cur.localApprovals, [conv.id]: localOnlyApprs },
          };
        });
      });
    } else if (activeSupervisor && activeSupervisor.host_online) {
      void supervisors
        .listSubagents(activeSupervisor.bot_user_id, { conversationId: conv.id, limit: 40 })
        .then((res) => {
          if (!alive || !res.runs?.length) return;
          setState((cur) => {
            const byId = new Map(cur.subagentRuns.map((r) => [r.id, r]));
            for (const r of res.runs) byId.set(r.id, r);
            const subagentRunHosts = mergeSubagentRunHosts(cur.subagentRunHosts, res.runs, activeSupervisor.host_id);
            return {
              ...(subagentRunHosts !== cur.subagentRunHosts ? { subagentRunHosts } : {}),
              subagentRuns: Array.from(byId.values()).sort(
                (a, b) => Date.parse(b.updated_at) - Date.parse(a.updated_at),
              ),
            };
          });
        })
        .catch(() => {});
    }
    return () => {
      alive = false;
    };
  }, [
    conv?.id,
    activeConvHasSupervisor,
    activeSupervisor?.bot_user_id,
    activeSupervisor?.host_online,
    activeSupervisorHost?.id,
  ]);

  const [convBrainRunsByConv, setConvBrainRunsByConv] = useState<
    Record<string, BrainRunDetailView[]>
  >({});
  const [brainRunsLoading, setBrainRunsLoading] = useState(false);
  const brainRunsReqSeqRef = useRef<Record<string, number>>({});
  const expandedBrainRunIdsRef = useRef(new Set<string>());
  const handleBrainRunExpandedChange = useCallback((expanded: boolean, id: string) => {
    if (!id) return;
    if (expanded) expandedBrainRunIdsRef.current.add(id);
    else expandedBrainRunIdsRef.current.delete(id);
    setActiveBrainRunIds(expandedBrainRunIdsRef.current);
  }, []);
  useEffect(() => {
    expandedBrainRunIdsRef.current.clear();
    setActiveBrainRunIds([]);
    return () => {
      expandedBrainRunIdsRef.current.clear();
      setActiveBrainRunIds([]);
    };
  }, [convId, gen]);
  const prevActiveRunIdRef = useRef<string | null>(null);

  const convSupervisors = useMemo(() => {
    if (!conv) return [] as SupervisorView[];
    if (conv.kind === "dm" && conv.peer) {
      const found = allSupervisors.find((x) => x.bot_user_id === conv.peer!.id);
      return found ? [found] : [];
    }
    const byBot = new Map<string, SupervisorView>();
    for (const m of members) {
      const sup = allSupervisors.find((x) => x.bot_user_id === m.user.id);
      if (sup) byBot.set(sup.bot_user_id, sup);
    }
    if (byBot.size === 0 && activeSupervisor) {
      byBot.set(activeSupervisor.bot_user_id, activeSupervisor);
    }
    return Array.from(byBot.values());
  }, [
    conv?.id,
    conv?.kind,
    conv?.peer?.id,
    members,
    allSupervisors,
    activeSupervisor,
  ]);

  const localSupervisorBotId = useMemo(
    () =>
      acpHosts.find((h) => isLocalAcpHost(h.id))?.supervisor?.bot_user_id ??
      (activeSupervisor && isLocalAcpHost(activeSupervisor.host_id)
        ? activeSupervisor.bot_user_id
        : null),
    [acpHosts, activeSupervisor?.host_id, activeSupervisor?.bot_user_id],
  );

  const refreshConvBrainRuns = useCallback(async () => {
    if (!conv || !activeConvHasSupervisor) return;
    const convId = conv.id;
    const visit = viewOwnerRef.current;
    const cacheKey = `${gen}:${convId}`;
    const isCurrent = () => visit !== null && viewOwnerRef.current === visit &&
      gen === session() && getState().activeConv === convId;
    const reqSeq = (brainRunsReqSeqRef.current[cacheKey] ?? 0) + 1;
    brainRunsReqSeqRef.current[cacheKey] = reqSeq;
    setBrainRunsLoading(true);
    try {
      const targets = convSupervisors;
      const fetched: BrainRunDetailView[] = [];
      const refreshedBotIds = new Set<string>();

      if (targets.length > 0) {
        const results = await Promise.all(
          targets.map(async (sup) => {
            if (isLocalAcpHost(sup.host_id)) {
              try {
                const rows = await hostBridge.listBrainRuns(convId, 40);
                return {
                  ok: true as const,
                  botId: sup.bot_user_id,
                  runs: rows.map((r) => ({
                    ...r,
                    supervisor_bot_id: r.supervisor_bot_id ?? sup.bot_user_id,
                  })),
                };
              } catch {
                return { ok: false as const, botId: sup.bot_user_id, runs: [] as BrainRunDetailView[] };
              }
            }
            if (sup.host_online) {
              const res = await supervisors
                .getBrainHistory(sup.bot_user_id, {
                  conversationId: convId,
                  limit: 40,
                })
                .catch(() => null);
              const remoteRuns = extractRemoteBrainHistoryRuns(res);
              if (remoteRuns) {
                return {
                  ok: true as const,
                  botId: sup.bot_user_id,
                  runs: remoteRuns.map((r) => ({
                    ...r,
                    supervisor_bot_id: r.supervisor_bot_id ?? sup.bot_user_id,
                  })),
                };
              }
              return { ok: false as const, botId: sup.bot_user_id, runs: [] as BrainRunDetailView[] };
            }
            return { ok: false as const, botId: sup.bot_user_id, runs: [] as BrainRunDetailView[] };
          }),
        );
        for (const res of results) {
          if (res.ok) {
            refreshedBotIds.add(res.botId);
            fetched.push(...res.runs);
          }
        }
      } else {
        const hostId = activeSupervisor?.host_id ?? activeSupervisorHost?.id ?? null;
        if (hostId && isLocalAcpHost(hostId)) {
          const fallbackBotId =
            activeSupervisor?.bot_user_id ??
            activeSupervisorHost?.supervisor?.bot_user_id ??
            (conv.kind === "dm" ? conv.peer?.id ?? null : null);
          try {
            const rows = await hostBridge.listBrainRuns(convId, 40);
            if (fallbackBotId) refreshedBotIds.add(fallbackBotId);
            fetched.push(
              ...rows.map((r) => ({
                ...r,
                supervisor_bot_id: r.supervisor_bot_id ?? fallbackBotId ?? undefined,
              })),
            );
          } catch {
            // 保持已有缓存不变
          }
        }
      }

      if (!isCurrent() || brainRunsReqSeqRef.current[cacheKey] !== reqSeq) return;
      if (refreshedBotIds.size > 0) {
        setConvBrainRunsByConv((prev) => ({
          ...prev,
          [cacheKey]: mergeRefreshedBrainRuns(prev[cacheKey] ?? [], fetched, refreshedBotIds, convId),
        }));
      } else if (fetched.length > 0) {
        const dedup = new Map<string, BrainRunDetailView>();
        for (const r of fetched) {
          if (r.conversation_id === convId) dedup.set(r.id, r);
        }
        setConvBrainRunsByConv((prev) => ({
          ...prev,
          [cacheKey]: Array.from(dedup.values()),
        }));
      }
      for (const r of fetched) {
        if (r.conversation_id === convId && expandedBrainRunIdsRef.current.has(r.id) && r.events?.length) {
          setBrainEventsDetail(r.id, r.events);
        }
      }
    } finally {
      if (
        isCurrent() &&
        brainRunsReqSeqRef.current[cacheKey] === reqSeq
      ) {
        setBrainRunsLoading(false);
      }
    }
  }, [
    gen,
    conv?.id,
    conv?.kind,
    conv?.peer?.id,
    activeConvHasSupervisor,
    convSupervisors,
    activeSupervisor?.bot_user_id,
    activeSupervisor?.host_id,
    activeSupervisorHost?.id,
    activeSupervisorHost?.supervisor?.bot_user_id,
  ]);

  useEffect(() => {
    setBrainRunsLoading(false);
    if (!conv || !activeConvHasSupervisor) return;
    void refreshConvBrainRuns();
  }, [conv?.id, activeConvHasSupervisor, refreshConvBrainRuns]);

  const activeRunIdForConv = useAppSelector((s) => convId ? s.supervisorActivity[convId]?.run_id ?? null : null);

  useEffect(() => {
    const prevRunId = prevActiveRunIdRef.current;
    prevActiveRunIdRef.current = activeRunIdForConv;
    if (prevRunId && !activeRunIdForConv && conv && activeConvHasSupervisor) {
      void refreshConvBrainRuns();
    }
  }, [activeRunIdForConv, conv?.id, activeConvHasSupervisor, refreshConvBrainRuns]);

  const cachedRuns = convId ? convBrainRunsByConv[`${gen}:${convId}`] : undefined;
  const liveRuns = useAppSelector((s) => s.brainRuns.filter((r) => r.conversation_id === convId), shallowEqual);
  const relevantRunIds = useMemo(
    () => [...new Set([...(cachedRuns ?? []), ...liveRuns].map((r) => r.id))],
    [cachedRuns, liveRuns],
  );
  const liveEventsByRun = useAppSelector(
    (s) => Object.fromEntries(relevantRunIds.filter((id) => s.brainEvents[id]).map((id) => [id, s.brainEvents[id]])),
    shallowEqual,
  );
  const mergedBrainRuns = useMemo(() => {
    if (!convId) return [] as BrainRunDetailView[];
    return mergeBrainRunsWithLiveEvents({
      convId,
      convRuns: cachedRuns ?? [],
      liveRuns,
      liveEventsByRun,
      localSupervisorBotId,
    });
  }, [convId, cachedRuns, liveRuns, liveEventsByRun, localSupervisorBotId]);

  useEffect(() => {
    setCancellingBrain(false);
  }, [convId, activeRunIdForConv]);

  // V2 P3-1：消费全局搜索跳转
  useEffect(() => {
    if (!pendingJump || !convId || pendingJump.convId !== convId) return;
    setState({ pendingJump: null });
    timelineRef.current?.jumpToMessage(pendingJump.messageId, pendingJump.seq);
  }, [pendingJump, convId]);

  // 记录查看页按需拉取 GET /record
  useEffect(() => {
    if (!recordView?.loading) return;
    const outerId = recordView.outerId;
    let alive = true;
    msgsApi
      .record(outerId)
      .then((rec) => {
        if (!alive) return;
        setRecordView((cur) =>
          cur && cur.outerId === outerId && cur.loading
            ? { ...cur, loading: false, levels: [{ title: rec.title, items: rec.items }] }
            : cur,
        );
      })
      .catch(() => {
        if (!alive) return;
        setRecordView((cur) =>
          cur && cur.outerId === outerId ? { ...cur, loading: false, error: true } : cur,
        );
      });
    return () => {
      alive = false;
    };
  }, [recordView?.outerId, recordView?.loading]);

  // Linux 桌面原生文件/链接拖拽
  useEffect(() => {
    if (!convId || !isLinuxDesktop()) return;
    let disposed = false;
    const stillActive = () => !disposed && gen === session() && getState().activeConv === convId;
    const subscription = listenForNativeDrops(async (paths, target) => {
      if (!stillActive()) return;
      if (!chatViewRef.current?.contains(target)) return;
      const localPaths = paths.filter((path) => path.startsWith("/"));
      if (!localPaths.length) {
        const input = composerRef.current?.getTextarea();
        const path = paths.find((p) => /^https?:\/\//i.test(p));
        if (!path || !input || target !== input || input.disabled || input.readOnly) return;
        const link = await takeNativeDropLink(path).catch(() => null);
        if (
          !link ||
          !stillActive() ||
          input !== composerRef.current?.getTextarea() ||
          input.disabled ||
          input.readOnly
        ) {
          return;
        }
        input.focus();
        input.setRangeText(link, input.selectionStart, input.selectionEnd, "end");
        input.dispatchEvent(new Event("input", { bubbles: true }));
        return;
      }
      if (fileDropBlocked || target.closest('input[type="file"]')) return;
      const results = await Promise.allSettled(localPaths.map(readNativeDropFile));
      if (!stillActive()) return;
      const picked: File[] = [];
      for (const result of results) {
        if (result.status === "fulfilled") picked.push(result.value);
        else pushToast({ title: "添加附件失败", text: String(result.reason) });
      }
      if (picked.length) composerRef.current?.addPending(picked);
    });
    void subscription.catch(() => {});
    return () => {
      disposed = true;
      void subscription.then((unlisten) => unlisten()).catch(() => {});
    };
  }, [convId, fileDropBlocked, gen]);

  // 键盘 Escape 优先级编排 + Android 返回键层栈（单一常驻监听）
  const closeAllPreview = useCallback(() => {
    setPreview(null);
    setStagedPreview(null);
    setPreviewCollapsed(false);
  }, []);

  const closeForward = useCallback(() => {
    setFwdMsg(null);
    setFwdBatch(null);
    setFwdRecord(null);
  }, []);

  const popRecordLevel = useCallback(() => {
    setRecordView((cur) =>
      cur && cur.levels.length > 1 ? { ...cur, levels: cur.levels.slice(0, -1) } : null,
    );
  }, []);

  const closeRecordView = useCallback(() => setRecordView(null), []);
  const exitMultiSelect = useCallback(() => setMs(null), []);

  const previewBlocksBack = Boolean((preview || stagedPreview) && !previewCollapsed);
  const fwdOpen = Boolean(fwdMsg || fwdBatch || fwdRecord);
  const isMobileLayout = useMobileLayout();

  const handleCloseInfo = useCallback(() => setShowInfo(false), []);
  const handleCloseSheet = useCallback(() => setSheet(null), []);
  const handleCloseConversation = useCallback(() => setState({ activeConv: null }), []);

  // 移动端全屏会话页注册为 page 级返回层（低于所有浮层/弹窗）
  useEffect(() => {
    if (!isMobileLayout || !convId) return;
    return pushBackLayer(handleCloseConversation, { priority: BACK_PRIORITY.page });
  }, [isMobileLayout, convId, handleCloseConversation]);

  const hasChatOverlayOpen = Boolean(
    showInfo ||
      showPoll ||
      fwdOpen ||
      recordView ||
      previewBlocksBack ||
      msgMenu ||
      sheet ||
      supDrawer.open ||
      supConfigHost ||
      msMode,
  );

  useSwipeBack({
    ref: chatViewRef,
    enabled: isMobileLayout && Boolean(convId) && !hasChatOverlayOpen,
    canStart: () => !hasOpenModalDialog(),
    onBack: handleCloseConversation,
  });

  useChatKeyboard({
    msMode,
    showInfo,
    recordView,
    previewBlocksBack,
    fwdOpen,
    msgMenuOpen: Boolean(msgMenu),
    sheetOpen: Boolean(sheet),
    onExitMultiSelect: exitMultiSelect,
    onCloseInfo: handleCloseInfo,
    onCloseSheet: handleCloseSheet,
    onPopRecordLevel: popRecordLevel,
    onCloseRecordView: closeRecordView,
    onCloseAllPreview: closeAllPreview,
    onCloseForward: closeForward,
  });

  // ===== 回调（稳定引用，保证 Memo 子树不抖动） =====
  const getMenuCtx = useCallback((): MenuCtx => {
    const c = conv;
    return {
      meId,
      myRole: c?.kind === "group" && c.owner_id === meId ? "owner" : undefined,
      convType: c?.kind ?? "dm",
      now: Date.now(),
      readOnly: !!readonly,
      serverSupportsRecall: serverSupportsRecall(),
      hasSupervisor: activeConvHasSupervisor,
    };
  }, [conv, meId, readonly, activeConvHasSupervisor]);

  const itemsFor = useCallback(
    (m: MessageView): MenuItem[] => menuItems(m, { ...getMenuCtx(), pinned: pinnedIds.has(m.id) }),
    [getMenuCtx, pinnedIds],
  );

  const openPreview = useCallback(
    (att: AttachmentView, m?: MessageView, rec?: { outerId: string; attachmentId: string }) => {
      previewAt.current = { at: Date.now(), touch: lastPointer.current.type === "touch" };
      setStagedPreview(null);
      const localFile = isLocalAttachmentId(att.id) ? getPendingLocalFile(att.id) : undefined;
      setPreview({ att, m: m ?? null, rec, localFile });
      setPreviewSeq((n) => n + 1);
    },
    [],
  );

  const openPendingFilePreview = useCallback((file: File, index: number) => {
    previewAt.current = { at: Date.now(), touch: lastPointer.current.type === "touch" };
    setPreview(null);
    setStagedPreview({
      kind: "pending",
      file,
      id: `${file.name}:${file.size}:${file.lastModified}:${index}`,
    });
    setPreviewSeq((n) => n + 1);
  }, []);

  const openReusePreview = useCallback((chip: DraftReuse) => {
    if (chip.expired) return;
    previewAt.current = { at: Date.now(), touch: lastPointer.current.type === "touch" };
    setPreview(null);
    setStagedPreview({ kind: "reuse", reuse: chip });
    setPreviewSeq((n) => n + 1);
  }, []);

  const openMenu = useCallback(
    (m: MessageView, x: number, y: number) => {
      if (itemsFor(m).length === 0) return;
      setSheet(null);
      menuAt.current = { at: Date.now(), touch: lastPointer.current.type === "touch" };
      setMsgMenu({ x, y, m });
    },
    [itemsFor],
  );

  const openSheet = useCallback(
    (m: MessageView) => {
      if (itemsFor(m).length === 0) return;
      setMsgMenu(null);
      sheetAt.current = { at: Date.now(), touch: true };
      setSheet({ m });
    },
    [itemsFor],
  );

  const doCopy = useCallback(
    async (m: MessageView) => {
      showHint((await copyPlainText(copyTextFor(m))) ? "已复制" : "复制失败");
    },
    [showHint],
  );

  const askSupervisorAbout = useCallback((m: MessageView) => {
    composerRef.current?.askSupervisorAbout(m);
  }, []);

  const startReply = useCallback((m: MessageView) => {
    setState({ replyingTo: m, editingMessage: null });
    patchDraftAi(m.conversation_id, { reply_to: undefined });
    setMutErr(null);
    composerRef.current?.focus();
  }, []);

  const startEdit = useCallback((m: MessageView) => {
    composerRef.current?.startEdit(m);
  }, []);

  const doRecall = useCallback(
    async (m: MessageView) => {
      if (!convId) return;
      setMsgMenu(null);
      setSheet(null);
      if (mutBusy) return;
      if (!(await confirmDialog("撤回这条消息？所有人将看到“消息已撤回”", { danger: true }))) {
        return;
      }
      const mine = m.sender_id === meId;
      const canReedit =
        mine &&
        !!meId &&
        serverSupportsRecall() &&
        (m.kind === "text" || !!m.attachment) &&
        m.kind !== "poll" &&
        m.kind !== "audio";
      if (canReedit && meId) {
        saveReedit(localStorage, serverScope(), meId, {
          conversation_id: convId,
          message_id: m.id,
          text: reeditTextFor(m),
          reply_to: m.reply_to_preview?.message_id ?? null,
          ...(m.attachment
            ? {
                attachment: {
                  id: m.attachment.id,
                  file_name: m.attachment.file_name,
                  mime: m.attachment.mime,
                  size: m.attachment.size,
                  kind: m.kind,
                },
              }
            : {}),
          savedAt: Date.now(),
        });
        setReedits(readReedits(localStorage, serverScope(), meId));
      }
      setMutBusy(true);
      setMutErr(null);
      try {
        const tomb = await msgsApi.recall(m.id, newClientId());
        setState((st) => applyUpdatedMessage(st, tomb));
        if (canReedit && meId) {
          patchReedit(localStorage, serverScope(), meId, m.id, {
            recalled_attachment_id: tomb.recalled_attachment_id ?? null,
          });
          setReedits(readReedits(localStorage, serverScope(), meId));
        }
      } catch (e) {
        if (canReedit && meId) {
          removeReedit(localStorage, serverScope(), meId, m.id);
          setReedits(readReedits(localStorage, serverScope(), meId));
        }
        if (e instanceof ApiError && e.code === "recall_expired") {
          setMutErr("超过 24 小时的消息不能撤回");
        } else {
          setMutErr(e instanceof Error ? e.message : "撤回失败");
        }
      } finally {
        setMutBusy(false);
      }
    },
    [convId, meId, mutBusy],
  );

  const reeditMsg = useCallback(
    async (entry: ReeditEntry) => {
      if (!meId || !convId) return;
      removeReedit(localStorage, serverScope(), meId, entry.message_id);
      setReedits(readReedits(localStorage, serverScope(), meId));
      if (entry.conversation_id !== convId) return;
      if (entry.text) {
        await composerRef.current?.applyReeditText(entry.text);
      }
      const rid = entry.recalled_attachment_id;
      if (entry.attachment && rid && serverSupportsRecall()) {
        setDraftReuse(convId, {
          attachment_id: rid,
          file_name: entry.attachment.file_name,
          mime: entry.attachment.mime,
          size: entry.attachment.size,
          kind: entry.attachment.kind,
          conversation_id: convId,
        });
      }
      composerRef.current?.focus();
    },
    [convId, meId],
  );

  const unpinMsg = useCallback(
    async (messageId: string) => {
      if (!convId) return;
      await convs.unpin(convId, messageId);
      setPins((rows) => rows.filter((p) => p.message.id !== messageId));
    },
    [convId],
  );

  const doPin = useCallback(
    async (m: MessageView) => {
      if (!convId) return;
      setMsgMenu(null);
      setMutErr(null);
      try {
        if (pinnedIds.has(m.id)) await unpinMsg(m.id);
        else {
          await convs.pin(convId, m.id);
          loadPins(convId);
        }
      } catch (e) {
        setMutErr(e instanceof Error ? e.message : "置顶失败");
      }
    },
    [convId, pinnedIds, unpinMsg, loadPins],
  );

  const doFavorite = useCallback(
    async (m: MessageView) => {
      setMsgMenu(null);
      const self = getState().conversations.find((c) => c.kind === "self");
      if (!self || mutBusy) return;
      setMutBusy(true);
      setMutErr(null);
      try {
        const resp = await msgsApi.forward(m.id, [self.id], newClientId());
        const r = resp.results[0];
        if (r?.ok && r.message) {
          setState((st) => ({ ...st, ...applyLiveMessage(st, r.message!) }));
          pushToast({ convId: self.id, title: "收藏", text: "已收藏到文件传输助手" });
        } else {
          setMutErr(r?.message_text ?? "收藏失败");
        }
      } catch (e) {
        setMutErr(e instanceof Error ? e.message : "收藏失败");
      } finally {
        setMutBusy(false);
      }
    },
    [mutBusy],
  );

  const toggleReaction = useCallback(async (m: MessageView, emoji: string) => {
    const key = `${m.id}:${emoji}`;
    if (getState().reactionPending[key]) return;
    setState((st) => ({
      reactionPending: { ...st.reactionPending, [key]: true },
    }));
    setMutErr(null);
    try {
      const mine = (m.reactions ?? []).some((r) => r.emoji === emoji && r.reacted_by_me);
      const res = await msgsApi.react(m.id, emoji, !mine, newClientId());
      setState((st) => applyUpdatedMessage(st, res));
    } catch (e) {
      setMutErr(e instanceof Error ? e.message : "表情操作失败");
    } finally {
      setState((st) => {
        const next = { ...st.reactionPending };
        delete next[key];
        return { reactionPending: next };
      });
    }
  }, []);

  const onEnterMultiSelect = useCallback(
    (m: MessageView) => {
      if (!convId) return;
      setMsgMenu(null);
      setSheet(null);
      setMs(enterMultiSelect(convId, m));
    },
    [convId],
  );

  const toggleMs = useCallback(
    (m: MessageView) => {
      setMs((cur) => {
        if (!cur || cur.convId !== convId) return cur;
        const r = toggleSelect(cur, m);
        if (r.toast) showHint(r.toast);
        return r.next;
      });
    },
    [convId, showHint],
  );

  const openBatchForward = useCallback(
    (mode: "separate" | "merged") => {
      if (!msMode || !ms || ms.ids.size === 0 || !convId) return;
      const ids = orderedSelectedIds(ms, getState().messages[convId] ?? []);
      if (ids.length === 0) return;
      setFwdBatch({ mode, ids });
    },
    [msMode, ms, convId],
  );

  const runBatchFallback = useCallback(async (p: BatchPayload) => {
    if (p.mode === "merged") {
      pushToast({ title: "转发", text: FALLBACK_MERGED_TOAST });
      return;
    }
    let sent = 0;
    for (const id of p.message_ids.slice(0, FALLBACK_SEPARATE_CAP)) {
      try {
        const r = await msgsApi.forward(id, p.targets, newClientId());
        const oks = r.results.filter((x) => x.ok && x.message);
        for (const x of oks) setState((st) => applyLiveMessage(st, x.message!));
        if (r.results.some((x) => x.ok)) sent++;
      } catch {
        break;
      }
    }
    pushToast({ title: "转发", text: fallbackSeparateToast(sent, p.message_ids.length) });
    if (sent > 0) setMs(null);
  }, []);

  const runBatchForward = useCallback(
    async (p: BatchPayload): Promise<void> => {
      try {
        const resp = await msgsApi.forwardBatch(
          p.conversation_id,
          p.message_ids,
          p.targets,
          p.mode,
          p.client_op_id,
        );
        const t = batchResultToast(resp);
        pushToast({ title: "转发", text: t.text });
        if (t.ok >= 1) {
          setMs(null);
          batchSub.current = null;
        }
      } catch (e) {
        if (isOldServerUnsupported(e)) {
          await runBatchFallback(p);
          batchSub.current = null;
        } else if (e instanceof ApiError) {
          pushToast({ title: "转发失败", text: e.message || "转发失败" });
          if ([400, 403, 404, 409, 422].includes(e.status)) batchSub.current = null;
        } else {
          pushToast(
            {
              title: "转发失败",
              text: "结果未确认；点「重试」以同一请求重发（幂等，不会重复）",
              action: { label: "重试", run: () => void runBatchForward(p) },
            },
            { timeoutMs: 0 },
          );
        }
      }
    },
    [runBatchFallback],
  );

  const submitBatchForward = useCallback(
    async (mode: "separate" | "merged", ids: string[], targets: string[]) => {
      if (!convId) return;
      const p = prepareBatchSubmission(batchSub.current, convId, ids, targets, mode);
      batchSub.current = p;
      await runBatchForward(p);
    },
    [convId, runBatchForward],
  );

  const runRecordForward = useCallback(
    async (p: { outerId: string; attachmentId: string; targets: string[]; op: string }) => {
      try {
        const resp = await msgsApi.forward(p.outerId, p.targets, p.op, {
          recordAttachmentId: p.attachmentId,
        });
        const oks = resp.results.filter((r) => r.ok && r.message);
        for (const r of oks) setState((st) => applyLiveMessage(st, r.message!));
        pushToast({ title: "转发", text: forwardRespToast(resp).text });
        if (oks.length > 0) recSub.current = null;
      } catch (e) {
        if (e instanceof ApiError) {
          pushToast({ title: "转发失败", text: e.message || "转发失败" });
          recSub.current = null;
        } else {
          pushToast(
            {
              title: "转发失败",
              text: "结果未确认；点「重试」以同一请求重发（幂等，不会重复）",
              action: { label: "重试", run: () => void runRecordForward(p) },
            },
            { timeoutMs: 0 },
          );
        }
      }
    },
    [],
  );

  const submitRecordForward = useCallback(
    async (outerId: string, attachmentId: string, targets: string[]) => {
      const sorted = [...targets].sort();
      const prev = recSub.current;
      const p =
        prev &&
        prev.outerId === outerId &&
        prev.attachmentId === attachmentId &&
        prev.targets.join("\n") === sorted.join("\n")
          ? prev
          : { outerId, attachmentId, targets: sorted, op: newClientId() };
      recSub.current = p;
      await runRecordForward(p);
    },
    [runRecordForward],
  );

  const openRecord = useCallback((m: MessageView) => {
    setMsgMenu(null);
    setSheet(null);
    setRecordView({ outerId: m.id, levels: [], loading: true, error: false });
  }, []);

  const pushRecordLevel = useCallback((rec: ChatRecord) => {
    setRecordView((cur) =>
      cur ? { ...cur, levels: [...cur.levels, { title: rec.title, items: rec.items }] } : cur,
    );
  }, []);

  const openRecordPreview = useCallback(
    (att: AttachmentView) => {
      const outerId = rvRef.current?.outerId;
      if (!outerId) return;
      openPreview(att, undefined, { outerId, attachmentId: att.id });
    },
    [openPreview],
  );

  const runMenuAction = useCallback(
    (m: MessageView, action: MenuAction) => {
      setMsgMenu(null);
      setSheet(null);
      switch (action) {
        case "preview":
          if (m.attachment) openPreview(m.attachment, m);
          break;
        case "reply":
          startReply(m);
          break;
        case "ask_supervisor":
          askSupervisorAbout(m);
          break;
        case "copy":
          void doCopy(m);
          break;
        case "forward":
          setFwdMsg(m);
          break;
        case "download":
          if (m.attachment) void saveAttachment(m.attachment);
          break;
        case "multi":
          onEnterMultiSelect(m);
          break;
        case "recall":
          void doRecall(m);
          break;
        case "reaction":
          setEmojiPick(m.id);
          break;
        case "edit":
          startEdit(m);
          break;
        case "pin":
          void doPin(m);
          break;
        case "favorite":
          void doFavorite(m);
          break;
      }
    },
    [openPreview, startReply, askSupervisorAbout, doCopy, onEnterMultiSelect, doRecall, startEdit, doPin, doFavorite],
  );

  const handleResolveApproval = useCallback(
    async (approval: SupervisorApprovalView, decision: ApprovalDecision) => {
      const hasExplicitServerId = Object.prototype.hasOwnProperty.call(approval, "server_approval_id");
      const isHostLocalSource = Boolean(approval.local_id) || hasExplicitServerId;
      const serverId = isHostLocalSource
        ? (approval.server_approval_id ?? null)
        : (approval.host_id ? approval.id : null);
      const isSyncedServerApproval = !!serverId && !serverId.startsWith("local:");
      const applyDecision = (updated: SupervisorApprovalView) =>
        setState((cur) =>
          applyApprovalUpdated(cur, approval.conversation_id, approval.message_id, updated),
        );
      if (isSyncedServerApproval) {
        if (!getState().wsReady) {
          throw new Error("当前已断开服务器连接，已同步审批需等待重连后由服务端确认");
        }
        try {
          applyDecision(await supervisors.resolveApproval(serverId, decision));
        } catch (e) {
          if (!(e instanceof ApiError && e.status === 409)) throw e;
          if (e.approval?.id === serverId && e.approval.conversation_id === approval.conversation_id) {
            applyDecision(e.approval);
          }
          showHint("该审批已被其他端处理");
        }
        return;
      }
      const localHost = isLocalAcpHost(
        approval.host_id ?? activeSupervisor?.host_id ?? activeSupervisorHost?.id,
      );
      if (!localHost || conv?.kind !== "dm") {
        throw new Error("未同步审批仅可在本机宿主的私聊中处理");
      }
      applyDecision(await hostBridge.resolveApprovalLocal({
        approvalId: approval.id,
        decision,
        decidedByName: getState().me?.display_name,
      }));
    },
    [activeSupervisor?.host_id, activeSupervisorHost?.id, conv?.kind, showHint],
  );

  const handleCancelBrainRun = useCallback(async (
    convId: string,
    runId?: string,
    targetBotId?: string | null,
  ) => {
    if (cancellingBrain) return;
    const visit = viewOwnerRef.current;
    const isCurrent = () => visit !== null && visit === viewOwnerRef.current &&
      session() === gen && getState().activeConv === convId;
    if (!isCurrent()) return;
    setCancellingBrain(true);
    try {
      const targetSup = targetBotId
        ? convSupervisors.find((x) => x.bot_user_id === targetBotId) ??
          allSupervisors.find((x) => x.bot_user_id === targetBotId) ??
          null
        : activeSupervisor ?? null;
      const targetHostId =
        targetSup?.host_id ??
        (targetBotId
          ? acpHosts.find((h) => h.supervisor?.bot_user_id === targetBotId)?.id ?? null
          : activeSupervisorHost?.id ?? null);
      const localHost = isLocalAcpHost(targetHostId);
      if (localHost) {
        await hostBridge.cancelBrainRun({
          runId: runId ?? null,
          conversationId: convId,
          cancelSubagents: false,
          reason: "用户手动停止",
        });
      } else if (targetSup) {
        await supervisors.cancelBrainRun(targetSup.bot_user_id, {
          runId,
          conversationId: convId,
          cancelSubagents: false,
          reason: "用户手动停止",
        });
      } else if (targetBotId) {
        await supervisors.cancelBrainRun(targetBotId, {
          runId,
          conversationId: convId,
          cancelSubagents: false,
          reason: "用户手动停止",
        });
      } else {
        throw new Error("未找到当前执行轮次所属的主管");
      }
      if (!isCurrent()) return;
      const runningSubs = getState().subagentRuns.filter(
        (r) => r.conversation_id === convId && isSubagentActive(r.status),
      ).length;
      setHint(
        runningSubs > 0
          ? `已请求停止主管执行（仍有 ${runningSubs} 个子代理在运行，可在右侧「子代理」栏单独取消）`
          : "已请求停止主管执行",
      );
    } catch (e) {
      if (!isCurrent()) return;
      setMutErr(e instanceof Error ? e.message : "停止主管执行失败");
      setCancellingBrain(false);
    }
  }, [gen, cancellingBrain, convSupervisors, allSupervisors, activeSupervisor, acpHosts, activeSupervisorHost?.id]);

  const startMeeting = useCallback(async () => {
    if (!convId || !meetingBase || readonly) return;
    if (!(await confirmDialog("发起视频会议？将在本会话发送一条会议卡片。", { okText: "发起" }))) {
      return;
    }
    sendMeeting(convId, meetingUrl(meetingBase));
  }, [convId, meetingBase, readonly]);

  // 气泡手势回调
  const onBubblePointerDown = useCallback((e: React.PointerEvent) => {
    lastPointer.current = { type: e.pointerType ?? "", ts: Date.now() };
    tapStart.current = { x: e.clientX, y: e.clientY, t: Date.now(), type: e.pointerType ?? "" };
    tapEnd.current = null;
  }, []);

  const onBubblePointerUp = useCallback((e: React.PointerEvent) => {
    const st = tapStart.current;
    tapStart.current = null;
    if (!st) return;
    tapEnd.current = {
      type: st.type,
      movedPx: Math.hypot(e.clientX - st.x, e.clientY - st.y),
      pressMs: Date.now() - st.t,
    };
  }, []);

  const onBubbleClick = useCallback(
    (m: MessageView, e: React.MouseEvent) => {
      const tap = tapEnd.current;
      tapEnd.current = null;
      if (msMode) return;
      if (!tap || tap.type !== "touch") return;
      const sel =
        typeof window !== "undefined" && window.getSelection
          ? (window.getSelection()?.toString() ?? "")
          : "";
      if (
        shouldOpenMenuOnClick({
          pointerType: tap.type,
          movedPx: tap.movedPx,
          pressMs: tap.pressMs,
          target: e.target,
          hasSelection: sel.length > 0,
        })
      ) {
        openSheet(m);
      }
    },
    [msMode, openSheet],
  );

  const onMsgContextMenu = useCallback(
    (m: MessageView, e: React.MouseEvent) => {
      e.preventDefault();
      e.stopPropagation();
      if (msMode) return;
      if (!shouldOpenMenuOnContextMenu(lastPointer.current.type)) return;
      openMenu(m, e.clientX, e.clientY);
    },
    [msMode, openMenu],
  );

  const handleJump = useCallback((id: string, seq: number) => {
    timelineRef.current?.jumpToMessage(id, seq);
  }, []);

  const handleScrollToBottom = useCallback(() => {
    timelineRef.current?.scrollToBottom();
  }, []);

  const handleApplyStarterPrompt = useCallback((prompt: string) => {
    composerRef.current?.applyStarterPrompt(prompt);
  }, []);

  const handleClearStagedPreviewForFile = useCallback((file: File) => {
    setStagedPreview((cur) => (cur?.kind === "pending" && cur.file === file ? null : cur));
  }, []);

  const handleClearStagedPreviewForFiles = useCallback((sentFiles: File[]) => {
    setStagedPreview((cur) =>
      cur?.kind === "pending" && sentFiles.includes(cur.file) ? null : cur,
    );
  }, []);

  const handleClearStagedPreviewForReuse = useCallback((attachmentId: string) => {
    setStagedPreview((cur) =>
      cur?.kind === "reuse" && cur.reuse.attachment_id === attachmentId ? null : cur,
    );
  }, []);

  const handleToggleInfo = useCallback(() => setShowInfo((v) => !v), []);
  const handleOpenSupConfig = useCallback(() => {
    if (activeSupervisorHost) setSupConfigHostId(activeSupervisorHost.id);
  }, [activeSupervisorHost]);
  const handleCloseSupConfig = useCallback(() => setSupConfigHostId(null), []);
  const handleCloseSupDrawer = useCallback(() => setSupDrawer(INITIAL_SUP_DRAWER), []);
  const handleOpenSupConfigFromDrawer = useCallback((targetHostId: string) => {
    if (!getState().acpHosts.some((h) => h.id === targetHostId)) return;
    setSupDrawer(INITIAL_SUP_DRAWER);
    setSupConfigHostId(targetHostId);
  }, []);
  const handleOpenPoll = useCallback(() => setShowPoll(true), []);
  const handleClosePoll = useCallback(() => setShowPoll(false), []);
  const handleClearEmojiPick = useCallback(() => setEmojiPick(null), []);
  const handleCloseMsgMenu = useCallback(() => setMsgMenu(null), []);
  const handleCloseFwdMsg = useCallback(() => setFwdMsg(null), []);
  const handleCloseFwdBatch = useCallback(() => setFwdBatch(null), []);
  const handleCloseFwdRecord = useCallback(() => setFwdRecord(null), []);

  if (!activeConvId || !conv) {
    return (
      <main className={cx("chat-view empty")}>
        <EmptyState
          title="选择一个会话开始聊天"
          detail="从左侧列表打开会话，或去联系人发起聊天"
          testId="chat-empty"
        />
      </main>
    );
  }

  return (
    <main
      ref={chatViewRef}
      data-drawer-host=""
      className={cx("chat-view")}
      onDragOverCapture={(e) => {
        if (!isManagedFileDrag(e)) return;
        e.preventDefault();
        e.dataTransfer.dropEffect = fileDropBlocked ? "none" : "copy";
      }}
      onDropCapture={(e) => {
        if (!e.dataTransfer.files.length || !isManagedFileDrag(e)) return;
        e.preventDefault();
        if (!fileDropBlocked) composerRef.current?.addPending(e.dataTransfer.files);
      }}
      onPointerDownCapture={(e) => {
        lastPointer.current = { type: e.pointerType ?? "", ts: Date.now() };
      }}
    >
      <ChatHeader
        conv={conv}
        readonly={readonly}
        isLocalSupDm={isLocalSupDm}
        activeSupervisor={activeSupervisor}
        activeSupervisorHost={activeSupervisorHost}
        activeConvHasSupervisor={activeConvHasSupervisor}
        meetingBase={meetingBase}
        pins={pins}
        onStartMeeting={() => void startMeeting()}
        onToggleInfo={handleToggleInfo}
        onOpenSupDrawer={setSupDrawer}
        onOpenSupConfig={handleOpenSupConfig}
        onUnpin={unpinMsg}
        onJump={handleJump}
      />

      <MessageTimeline
        ref={timelineRef}
        conv={conv}
        readonly={readonly}
        members={members}
        activeSupervisor={activeSupervisor}
        activeSupervisorHost={activeSupervisorHost}
        starterSummary={starterSummary}
        ms={ms}
        msMode={msMode}
        emojiPick={emojiPick}
        pinnedIds={pinnedIds}
        reedits={reedits}
        reuseUrls={reuseUrls}
        activeConvHasSupervisor={activeConvHasSupervisor}
        mergedBrainRuns={mergedBrainRuns}
        brainRunsLoading={brainRunsLoading}
        onRefreshBrainRuns={refreshConvBrainRuns}
        onBrainRunExpandedChange={handleBrainRunExpandedChange}
        convSupervisors={convSupervisors}
        cancellingBrain={cancellingBrain}
        getMenuCtx={getMenuCtx}
        itemsFor={itemsFor}
        onToggleMs={toggleMs}
        onBubblePointerDown={onBubblePointerDown}
        onBubblePointerUp={onBubblePointerUp}
        onBubbleClick={onBubbleClick}
        onMsgContextMenu={onMsgContextMenu}
        onStartReply={startReply}
        onAskSupervisor={activeConvHasSupervisor ? askSupervisorAbout : undefined}
        onCopy={(m) => void doCopy(m)}
        onForward={setFwdMsg}
        onOpenMenu={openMenu}
        onOpenSheet={openSheet}
        onSetEmojiPick={setEmojiPick}
        onToggleReaction={(m, emoji) => void toggleReaction(m, emoji)}
        onStartEdit={startEdit}
        onRecall={(m) => void doRecall(m)}
        onPin={(m) => void doPin(m)}
        onFavorite={(m) => void doFavorite(m)}
        onReedit={(entry) => void reeditMsg(entry)}
        onOpenPreview={openPreview}
        onOpenRecord={openRecord}
        onResolveApproval={handleResolveApproval}
        onCancelBrainRun={handleCancelBrainRun}
        onOpenSupDrawer={setSupDrawer}
        onApplyStarterPrompt={handleApplyStarterPrompt}
        onSetMutErr={setMutErr}
      />

      <ChatComposer
        ref={composerRef}
        conv={conv}
        readonly={readonly}
        isLocalSupDm={isLocalSupDm}
        members={members}
        msMode={msMode}
        ms={ms}
        activeConvHasSupervisor={activeConvHasSupervisor}
        activeSupervisorTarget={defaultSupervisorTarget}
        starterSummary={starterSummary}
        isActiveSupervisorLocal={isComposerSupervisorLocal}
        onShowHint={showHint}
        onRestoreSelection={setMs}
        msSelectedCount={ms?.ids.size ?? 0}
        reuse={reuse}
        reuseUrls={reuseUrls}
        emojiPickOpen={Boolean(emojiPick)}
        mutBusy={mutBusy}
        mutErr={mutErr}
        viewOwnerRef={viewOwnerRef}
        onSetMutBusy={setMutBusy}
        onSetMutErr={setMutErr}
        onClearEmojiPick={handleClearEmojiPick}
        onOpenPoll={handleOpenPoll}
        onOpenPendingFilePreview={openPendingFilePreview}
        onOpenReusePreview={openReusePreview}
        onClearStagedPreviewForFile={handleClearStagedPreviewForFile}
        onClearStagedPreviewForFiles={handleClearStagedPreviewForFiles}
        onClearStagedPreviewForReuse={handleClearStagedPreviewForReuse}
        onOpenBatchForward={openBatchForward}
        onExitMultiSelect={exitMultiSelect}
        onScrollToBottom={handleScrollToBottom}
      />

      <ChatOverlays
        conv={conv}
        showInfo={showInfo}
        showPoll={showPoll}
        fwdMsg={fwdMsg}
        fwdBatch={fwdBatch}
        fwdRecord={fwdRecord}
        recordView={recordView}
        recordDead={recordDead}
        preview={preview}
        stagedPreview={stagedPreview}
        previewSeq={previewSeq}
        reuseUrls={reuseUrls}
        msgMenu={msgMenu}
        sheet={sheet}
        supDrawer={supDrawer}
        supConfigHost={supConfigHost}
        activeSupervisor={activeSupervisor}
        activeSupervisorHost={activeSupervisorHost}
        hint={hint}
        menuAtRef={menuAt}
        sheetAtRef={sheetAt}
        previewAtRef={previewAt}
        itemsFor={itemsFor}
        onCloseInfo={handleCloseInfo}
        onOpenPreview={openPreview}
        onClosePoll={handleClosePoll}
        onCloseFwdMsg={handleCloseFwdMsg}
        onCloseFwdBatch={handleCloseFwdBatch}
        onCloseFwdRecord={handleCloseFwdRecord}
        onSubmitBatchForward={submitBatchForward}
        onSubmitRecordForward={submitRecordForward}
        onSetFwdRecord={setFwdRecord}
        onCloseRecordView={closeRecordView}
        onPopRecordLevel={popRecordLevel}
        onPushRecordLevel={pushRecordLevel}
        onOpenRecordPreview={openRecordPreview}
        onCloseAllPreview={closeAllPreview}
        onPreviewCollapsedChange={setPreviewCollapsed}
        onCloseMsgMenu={handleCloseMsgMenu}
        onCloseSheet={handleCloseSheet}
        onRunMenuAction={runMenuAction}
        onCloseSupDrawer={handleCloseSupDrawer}
        onOpenSupConfigFromDrawer={handleOpenSupConfigFromDrawer}
        onCloseSupConfig={handleCloseSupConfig}
      />
    </main>
  );
}
