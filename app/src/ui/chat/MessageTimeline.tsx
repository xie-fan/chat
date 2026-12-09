import { forwardRef, memo, useCallback, useEffect, useImperativeHandle, useMemo, useRef, useState } from "react";
import { isLocalAcpHost } from "../../acpHost";
import { hostBridge } from "../../hostBridge";
import { supervisors } from "../../api";
import { reeditFresh, type ReeditEntry } from "../../reedit";
import {
  clearSupervisorActivity,
  isOwnMessage,
  replyPreview,
  setState,
  useAppSelector,
} from "../../store";
import type {
  AcpHost,
  ApprovalDecision,
  AttachmentView,
  ConversationView,
  MemberView,
  MessageView,
  ReplyPreview,
  SupervisorApprovalView,
  SupervisorSummaryView,
  SupervisorView,
} from "../../types";
import Skeleton from "../Skeleton";
import { CpuIcon } from "../icons";
import ApprovalInlineBar from "../supervisor/ApprovalInlineBar";
import SupervisorStepBar from "../supervisor/SupervisorStepBar";
import { hostRoleRank, isSupervisorUser } from "../supervisor/supervisorMeta";
import MessageRow from "./MessageRow";
import { stopActiveAudio } from "./AudioBubble";
import { inBubbleGroup } from "./bubbleGroup";
import type { SupDrawerState, TimelineHandle } from "./chatTypes";
import { isTombstone, type MenuCtx } from "./msgMenu";
import type { MultiSelect } from "./multiSelect";
import { useChatPagination } from "./useChatPagination";
import { useTimelineScroll } from "./useTimelineScroll";

const EMPTY_MSGS: MessageView[] = [];
const EMPTY_REPLIES: never[] = [];
const EMPTY_APPROVALS: SupervisorApprovalView[] = [];
let nextTimelineVisitId = 0;

export interface MessageTimelineProps {
  conv: ConversationView;
  readonly: boolean;
  members: MemberView[];
  activeSupervisor: SupervisorView | null;
  activeSupervisorHost: AcpHost | null;
  ms: MultiSelect | null;
  msMode: boolean;
  emojiPick: string | null;
  pinnedIds: ReadonlySet<string>;
  reedits: ReeditEntry[];
  reuseUrls: Record<string, string>;
  cancellingBrain: boolean;
  getMenuCtx: () => MenuCtx;
  onToggleMs: (m: MessageView) => void;
  onBubblePointerDown: (e: React.PointerEvent) => void;
  onBubblePointerUp: (e: React.PointerEvent) => void;
  onBubbleClick: (m: MessageView, e: React.MouseEvent) => void;
  onMsgContextMenu: (m: MessageView, e: React.MouseEvent) => void;
  onStartReply: (m: MessageView) => void;
  onCopy: (m: MessageView) => void;
  onForward: (m: MessageView) => void;
  onOpenMenu: (m: MessageView, x: number, y: number) => void;
  onOpenSheet: (m: MessageView) => void;
  onSetEmojiPick: (id: string | null) => void;
  onToggleReaction: (m: MessageView, emoji: string) => void;
  onStartEdit: (m: MessageView) => void;
  onRecall: (m: MessageView) => void;
  onPin: (m: MessageView) => void;
  onFavorite: (m: MessageView) => void;
  onReedit: (entry: ReeditEntry) => void;
  onOpenPreview: (att: AttachmentView, m?: MessageView) => void;
  onOpenRecord: (m: MessageView) => void;
  onResolveApproval: (approval: SupervisorApprovalView, decision: ApprovalDecision) => Promise<void>;
  onCancelBrainRun: (convId: string, runId?: string) => void;
  onOpenSupDrawer: (state: SupDrawerState) => void;
  onApplyStarterPrompt: (prompt: string) => void;
  onSetMutErr: (err: string | null) => void;
}

const MessageTimeline = memo(
  forwardRef<TimelineHandle, MessageTimelineProps>(function MessageTimeline(
    {
      conv,
      readonly,
      members,
      activeSupervisor,
      activeSupervisorHost,
      ms,
      msMode,
      emojiPick,
      pinnedIds,
      reedits,
      reuseUrls,
      cancellingBrain,
      getMenuCtx,
      onToggleMs,
      onBubblePointerDown,
      onBubblePointerUp,
      onBubbleClick,
      onMsgContextMenu,
      onStartReply,
      onCopy,
      onForward,
      onOpenMenu,
      onOpenSheet,
      onSetEmojiPick,
      onToggleReaction,
      onStartEdit,
      onRecall,
      onPin,
      onFavorite,
      onReedit,
      onOpenPreview,
      onOpenRecord,
      onResolveApproval,
      onCancelBrainRun,
      onOpenSupDrawer,
      onApplyStarterPrompt,
      onSetMutErr,
    },
    ref,
  ) {
    const meId = useAppSelector((s) => s.me?.id);
    const msgs = useAppSelector((s) => s.messages[conv.id] ?? EMPTY_MSGS);
    const hasMore = useAppSelector((s) => s.hasMore[conv.id] ?? false);
    const pendingReplies = useAppSelector((s) => s.localPendingReplies[conv.id] ?? EMPTY_REPLIES);
    const localApprovals = useAppSelector((s) => s.localApprovals[conv.id] ?? EMPTY_APPROVALS);
    const activeStep = useAppSelector((s) => s.supervisorActivity[conv.id]);
    const typing = useAppSelector((s) => s.typing[conv.id]);
    const allSupervisors = useAppSelector((s) => s.supervisors);
    const subagentRuns = useAppSelector((s) => s.subagentRuns);
    const localAgents = useAppSelector((s) => s.localAgents);
    const modelProfiles = useAppSelector((s) => s.modelProfiles);
    const subagentIdentities = useAppSelector((s) => s.subagentIdentities);

    const [pollBusy, setPollBusy] = useState<Record<string, boolean>>({});
    const [starterSummary, setStarterSummary] = useState<SupervisorSummaryView | null>(null);
    const [typingTick, setTypingTick] = useState(0);

    const activeVisitIdRef = useRef(0);
    const visitConvRef = useRef<string | null>(null);
    if (visitConvRef.current !== conv.id) {
      visitConvRef.current = conv.id;
      activeVisitIdRef.current = ++nextTimelineVisitId;
    }
    const visitId = activeVisitIdRef.current;
    const isVisitActive = useCallback((id: number) => activeVisitIdRef.current === id, []);

    const handleSetPollBusy = useCallback((msgId: string, busy: boolean) => {
      setPollBusy((b) => (b[msgId] === busy ? b : { ...b, [msgId]: busy }));
    }, []);

    // 切换会话或离开聊天页时清空投票忙碌态、失效旧会话访问并停止正在播放的语音
    useEffect(() => {
      const currentVisit = visitId;
      activeVisitIdRef.current = currentVisit;
      setPollBusy({});
      return () => {
        if (activeVisitIdRef.current === currentVisit) {
          activeVisitIdRef.current = 0;
        }
        stopActiveAudio();
      };
    }, [visitId]);

    // 输入提示 5 秒到期定时器（迁移自 #48），无需外部 store 触发即可自动隐藏
    const typingTs = typing?.ts;
    useEffect(() => {
      if (typingTs == null) return;
      const remaining = typingTs + 5000 - Date.now();
      if (remaining <= 0) return;
      const timer = setTimeout(() => setTypingTick((n) => n + 1), remaining);
      return () => clearTimeout(timer);
    }, [typingTs, typingTick]);

    // 空会话主管欢迎卡片的摘要拉取
    const activeConvMsgCount = msgs.length;
    useEffect(() => {
      if (conv.kind !== "dm" || !activeSupervisor || activeConvMsgCount > 0) {
        setStarterSummary(null);
        return;
      }
      let cancelled = false;
      const localHost = isLocalAcpHost(activeSupervisor.host_id ?? activeSupervisorHost?.id);
      if (localHost) {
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
            setStarterSummary({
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
      } else if (activeSupervisor.host_online) {
        void supervisors
          .summary(activeSupervisor.bot_user_id)
          .then((sum) => {
            if (!cancelled) setStarterSummary(sum);
          })
          .catch(() => {});
      }
      return () => {
        cancelled = true;
      };
    }, [
      conv.id,
      conv.kind,
      activeSupervisor?.bot_user_id,
      activeSupervisor?.host_id,
      activeSupervisor?.host_online,
      activeSupervisorHost?.id,
      activeConvMsgCount,
      localAgents,
      modelProfiles,
      subagentIdentities,
    ]);

    const displayMsgs = useMemo<MessageView[]>(() => {
      if (pendingReplies.length === 0) return msgs;
      const syntheticReplies: MessageView[] = pendingReplies
        .filter((r) => {
          if (r.status === "synced") {
            return !msgs.some(
              (m) =>
                !m.id.startsWith("client:") &&
                ((r.server_msg_id && m.id === r.server_msg_id) ||
                  m.client_msg_id === r.reply_client_msg_id),
            );
          }
          return true;
        })
        .map((r, idx) => {
          const quoteTarget =
            (r.reply_to_server_msg_id
              ? msgs.find((x) => x.id === r.reply_to_server_msg_id)
              : undefined) ??
            (r.source_client_msg_id
              ? msgs.find((x) => x.id === `client:${r.source_client_msg_id}`)
              : undefined);
          return {
            id: `local:reply:${r.id}`,
            conversation_id: conv.id,
            seq: Number.MAX_SAFE_INTEGER - 1000 + idx,
            sender_id: activeSupervisor?.bot_user_id ?? conv.peer?.id ?? "supervisor",
            sender_username: activeSupervisor?.username ?? conv.peer?.username ?? "supervisor",
            sender_name: activeSupervisor?.display_name ?? conv.peer?.display_name ?? "机器主管",
            content: r.content,
            kind: "text",
            attachment: null,
            mentions: [],
            reply_to_id: quoteTarget?.id ?? r.reply_to_server_msg_id ?? null,
            reply_to_preview: quoteTarget ? replyPreview(quoteTarget) : null,
            edited_at: null,
            edit_version: 0,
            deleted_at: null,
            reactions: [],
            subagent_refs: r.subagent_refs?.length ? r.subagent_refs : null,
            client_msg_id: r.reply_client_msg_id,
            local_sync_status: r.status,
            local_only_reason: r.error_text ?? null,
            created_at: r.created_at,
          };
        });
      return syntheticReplies.length > 0 ? [...msgs, ...syntheticReplies] : msgs;
    }, [msgs, pendingReplies, conv.id, conv.peer, activeSupervisor]);

    const supervisorSenderIds = useMemo(() => {
      const ids = new Set<string>();
      for (const sup of allSupervisors) ids.add(sup.bot_user_id);
      if (conv.kind === "dm" && isSupervisorUser(conv.peer)) {
        ids.add(conv.peer!.id);
      }
      for (const mem of members) {
        if (isSupervisorUser(mem.user)) ids.add(mem.user.id);
      }
      return ids;
    }, [allSupervisors, conv.kind, conv.peer, members]);

    const latestRefIndex = useMemo(() => {
      const map = new Map<string, number>();
      displayMsgs.forEach((msgItem, idx) => {
        if (isTombstone(msgItem) || !msgItem.subagent_refs?.length) return;
        for (const r of msgItem.subagent_refs) {
          map.set(r.run_id, idx);
        }
      });
      return map;
    }, [displayMsgs]);

    const freshReeditMap = useMemo(() => {
      const map = new Map<string, ReeditEntry>();
      for (const entry of reedits) {
        if (reeditFresh(entry)) map.set(entry.message_id, entry);
      }
      return map;
    }, [reedits]);

    const { loadingMore, loadMore, fetchRangeForJump } = useChatPagination(conv.id, conv.last_seq);

    const bottomStickKey = `${activeStep?.ts ?? ""}:${activeStep?.phase ?? ""}:${activeStep?.label ?? ""}:${activeStep?.is_error ? 1 : 0}:${localApprovals.length}:${typing?.ts ?? ""}`;

    const {
      scrollRef,
      headerRef,
      listRef,
      virtualizer,
      totalSize,
      scrollMargin,
      flashId,
      onScroll,
      scrollToBottom,
      jumpToMessage,
    } = useTimelineScroll({
      convId: conv.id,
      displayMsgs,
      hasMore,
      loadingMore,
      onLoadMore: loadMore,
      fetchRangeForJump,
      bottomStickKey,
    });

    useImperativeHandle(
      ref,
      () => ({
        scrollToBottom,
        jumpToMessage: (id: string, seq: number) => {
          void jumpToMessage(id, seq);
        },
      }),
      [scrollToBottom, jumpToMessage],
    );

    const handleJumpPreview = useCallback(
      (p: ReplyPreview) => {
        void jumpToMessage(p.message_id, p.seq);
      },
      [jumpToMessage],
    );

    const typingFresh = typing && Date.now() - typing.ts < 5000;
    const showSupervisorStarter =
      displayMsgs.length === 0 && conv.kind === "dm" && activeSupervisor && !activeStep;

    const virtualItems = virtualizer.getVirtualItems();

    return (
      <div className="msg-scroll chat-dot-bg" ref={scrollRef} onScroll={onScroll}>
        <div ref={headerRef} className="msg-timeline-header" data-testid="msg-timeline-header">
          {loadingMore && (
            <>
              <div className="msg-sys">加载历史…</div>
              <Skeleton rows={2} />
            </>
          )}
          {!hasMore && msgs.length > 0 && <div className="msg-sys">— 没有更多了 —</div>}
        </div>

        {showSupervisorStarter ? (
          (() => {
            const starterProjects = starterSummary?.projects ?? [];
            const starterIdentities = starterSummary?.identities ?? [];
            const primaryProj = starterProjects[0]?.name || "<项目名>";
            const coderName =
              starterIdentities.find((x) => x.mode === "write")?.name || "Coder";
            const reviewerName =
              starterIdentities.find((x) => x.mode === "read")?.name || "Reviewer";
            return (
              <div className="sup-empty-starter" data-testid="supervisor-empty-starter">
                <div className="sup-empty-starter-head">
                  <div className="avatar sm sup-avatar">
                    <CpuIcon size={16} />
                  </div>
                  <div>
                    <div className="sup-empty-starter-title">{activeSupervisor.display_name}</div>
                    <div className="sup-empty-starter-sub">
                      @{activeSupervisor.username} · 宿主 @{activeSupervisor.host_name}
                      {activeSupervisor.host_online ? " · 在线" : " · 离线"}
                    </div>
                  </div>
                </div>
                {(starterProjects.length > 0 || starterIdentities.length > 0) && (
                  <div className="sup-empty-starter-chips">
                    {starterProjects.slice(0, 6).map((p) => (
                      <span key={p.id} className="acp-chip" title={p.description || undefined}>
                        项目: {p.name}
                      </span>
                    ))}
                    {starterIdentities.slice(0, 6).map((it) => (
                      <span key={it.id} className="acp-chip" title={it.description || undefined}>
                        {it.name}（{it.mode === "write" ? "读写" : "只读"}）
                      </span>
                    ))}
                  </div>
                )}
                <div className="sup-empty-starter-prompts">
                  <button
                    type="button"
                    className="sup-starter-btn"
                    onClick={() =>
                      onApplyStarterPrompt(
                        `请在 ${primaryProj} 项目中让 ${coderName} 实现一个小功能并补充单元测试，完成后让 ${reviewerName} 做只读 code review 并给出总结。`,
                      )
                    }
                  >
                    <strong>开发 + Review 闭环</strong>
                    <span>
                      派发 {coderName} 实现并由 {reviewerName} 审查
                    </span>
                  </button>
                  <button
                    type="button"
                    className="sup-starter-btn"
                    onClick={() =>
                      onApplyStarterPrompt(
                        `请让 ${reviewerName} 对 ${primaryProj} 当前未提交改动做只读 code review，重点检查边界条件、回归风险与测试覆盖。`,
                      )
                    }
                  >
                    <strong>只读 Code Review</strong>
                    <span>检查 {primaryProj} 的 diff 与边界缺陷</span>
                  </button>
                  <button
                    type="button"
                    className="sup-starter-btn"
                    onClick={() =>
                      onApplyStarterPrompt(
                        `请帮我梳理 ${primaryProj} 的目录结构、核心入口和本地启动/测试命令。`,
                      )
                    }
                  >
                    <strong>熟悉项目结构</strong>
                    <span>快速定位入口文件与验证命令</span>
                  </button>
                </div>
              </div>
            );
          })()
        ) : (
          <div
            ref={listRef}
            className="msg-virtual-list"
            data-testid="msg-virtual-list"
            style={{
              height: `${totalSize}px`,
              width: "100%",
              position: "relative",
            }}
          >
            {virtualItems.map((vItem) => {
              const i = vItem.index;
              const m = displayMsgs[i];
              if (!m) return null;
              const mine = isOwnMessage(m, meId);
              const isSupervisorSender = supervisorSenderIds.has(m.sender_id);
              const isSupervisorMsg =
                !mine && (isSupervisorSender || (m.subagent_refs?.length ?? 0) > 0);
              const visibleSubagentRefs =
                !isTombstone(m) && m.subagent_refs?.length
                  ? m.subagent_refs.filter((r) => latestRefIndex.get(r.run_id) === i)
                  : [];
              const prev = displayMsgs[i - 1];
              const grouped = inBubbleGroup(m, prev);
              const showTime =
                !prev ||
                new Date(m.created_at).getTime() - new Date(prev.created_at).getTime() > 300000;
              const msSelected = msMode && !!ms?.ids.has(m.id);

              return (
                <div
                  key={vItem.key}
                  data-index={i}
                  ref={virtualizer.measureElement}
                  style={{
                    position: "absolute",
                    top: 0,
                    left: 0,
                    width: "100%",
                    transform: `translateY(${vItem.start - scrollMargin}px)`,
                    display: "flow-root",
                  }}
                >
                  <MessageRow
                    m={m}
                    conv={conv}
                    meId={meId}
                    readonly={readonly}
                    grouped={grouped}
                    showTime={showTime}
                    msMode={msMode}
                    msSelected={msSelected}
                    isFlashing={flashId === m.id}
                    isEmojiPickOpen={emojiPick === m.id}
                    isPinned={pinnedIds.has(m.id)}
                    isPollBusy={!!pollBusy[m.id]}
                    visitId={visitId}
                    isVisitActive={isVisitActive}
                    isSupervisorMsg={isSupervisorMsg}
                    isSupervisorSender={isSupervisorSender}
                    visibleSubagentRefs={visibleSubagentRefs}
                    liveSubagentRuns={subagentRuns}
                    reeditEntry={isTombstone(m) ? freshReeditMap.get(m.id) : undefined}
                    recalledUrl={m.attachment ? reuseUrls[m.attachment.id] : undefined}
                    members={members}
                    activeSupervisor={activeSupervisor}
                    activeSupervisorHost={activeSupervisorHost}
                    getMenuCtx={getMenuCtx}
                    onToggleMs={onToggleMs}
                    onBubblePointerDown={onBubblePointerDown}
                    onBubblePointerUp={onBubblePointerUp}
                    onBubbleClick={onBubbleClick}
                    onMsgContextMenu={onMsgContextMenu}
                    onStartReply={onStartReply}
                    onCopy={onCopy}
                    onForward={onForward}
                    onOpenMenu={onOpenMenu}
                    onOpenSheet={onOpenSheet}
                    onSetEmojiPick={onSetEmojiPick}
                    onToggleReaction={onToggleReaction}
                    onStartEdit={onStartEdit}
                    onRecall={onRecall}
                    onPin={onPin}
                    onFavorite={onFavorite}
                    onReedit={onReedit}
                    onJumpPreview={handleJumpPreview}
                    onOpenPreview={onOpenPreview}
                    onOpenRecord={onOpenRecord}
                    onResolveApproval={onResolveApproval}
                    onOpenSupDrawer={onOpenSupDrawer}
                    onSetPollBusy={handleSetPollBusy}
                    onSetMutErr={onSetMutErr}
                  />
                </div>
              );
            })}
          </div>
        )}

        {localApprovals.map((appr) => (
          <div key={`local-appr-${appr.id}`} className="sup-local-appr-wrap">
            <ApprovalInlineBar
              approval={appr}
              canOperate={
                isLocalAcpHost(
                  appr.host_id ?? activeSupervisor?.host_id ?? activeSupervisorHost?.id,
                ) || hostRoleRank(activeSupervisor?.my_role) >= 2
              }
              onResolve={onResolveApproval}
              onOpenSubagent={(runId, approval) =>
                onOpenSupDrawer({
                  open: true,
                  tab: "subagents",
                  runId,
                  hostId:
                    approval.host_id ??
                    activeSupervisor?.host_id ??
                    activeSupervisorHost?.id ??
                    null,
                  fallbackApproval: approval,
                })
              }
            />
          </div>
        ))}

        {activeStep &&
          (() => {
            const lastMsg = msgs[msgs.length - 1];
            const detailText = (activeStep.detail ?? "").trim();
            const lastContent = lastMsg && !isTombstone(lastMsg) ? lastMsg.content : "";
            const dupInBubble = Boolean(
              (activeStep.is_error || activeStep.phase === "error") &&
                lastContent.includes("主管执行失败") &&
                (!detailText || lastContent.includes(detailText)),
            );
            const canCancelBrain = Boolean(
              activeSupervisor &&
                (isLocalAcpHost(activeSupervisor.host_id ?? activeSupervisorHost?.id) ||
                  (activeSupervisor.host_online && hostRoleRank(activeSupervisor.my_role) >= 2)),
            );
            return (
              <SupervisorStepBar
                supervisorName={
                  activeSupervisor?.display_name ??
                  (conv.kind === "dm" ? conv.peer?.display_name : undefined) ??
                  "机器主管"
                }
                activity={activeStep}
                compactError={dupInBubble}
                cancelling={cancellingBrain}
                onCancel={
                  canCancelBrain
                    ? () => onCancelBrainRun(conv.id, activeStep.run_id)
                    : undefined
                }
                onOpenBrain={() => onOpenSupDrawer({ open: true, tab: "brain", runId: null })}
                onDismissError={() => setState((cur) => clearSupervisorActivity(cur, conv.id))}
              />
            );
          })()}

        {typingFresh && <div className="msg-sys">{typing.user.display_name} 正在输入…</div>}
      </div>
    );
  }),
);

export default MessageTimeline;
