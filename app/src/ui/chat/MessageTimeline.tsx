import { forwardRef, memo, Suspense, useCallback, useEffect, useImperativeHandle, useMemo, useRef, useState } from "react";
import { getServer } from "../../api";
import { isLocalAcpHost } from "../../acpHost";
import { reeditFresh, type ReeditEntry } from "../../reedit";
import {
  clearSupervisorActivity,
  isOwnMessage,
  isPersonalAgentActiveDm,
  isPersonalAgentDm,
  personalAgentAccountKeyOf,
  replyPreview,
  resolveEffectiveHostRole,
  selectPersonalAgent,
  shallowEqual,
  setState,
  useAppSelector,
} from "../../store";
import type {
  AcpHost,
  ApprovalDecision,
  AttachmentView,
  BrainRunDetailView,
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
import { LazyErrorBoundary, retryableLazy } from "../LazyErrorBoundary";
import {
  matchBrainRunsToMessages,
  replyDisplaysFinalText,
  resolveLiveRunSupervisor,
} from "../supervisor/supervisorSteps";
import { isSupervisorUser } from "../supervisor/supervisorMeta";
import MessageRow from "./MessageRow";
import { stopActiveAudio } from "./AudioBubble";
import { inBubbleGroup } from "./bubbleGroup";
import type { SupDrawerState, TimelineHandle } from "./chatTypes";
import { isTombstone, type MenuCtx, type MenuItem } from "./msgMenu";
import type { MultiSelect } from "./multiSelect";
import { useChatPagination } from "./useChatPagination";
import { useTimelineScroll } from "./useTimelineScroll";
import { bindStyles } from "../../styles/cx";
import styles from "./ChatView.module.css";

const cx = bindStyles(styles);

const EMPTY_MSGS: MessageView[] = [];
const EMPTY_REPLIES: never[] = [];
const EMPTY_APPROVALS: SupervisorApprovalView[] = [];
const EMPTY_RUNS: BrainRunDetailView[] = [];
const EMPTY_SUPERVISORS: SupervisorView[] = [];
let nextTimelineVisitId = 0;

const SupervisorStepBar = retryableLazy(() => import("../supervisor/SupervisorStepBar"));

export interface MessageTimelineProps {
  conv: ConversationView;
  readonly: boolean;
  members: MemberView[];
  activeSupervisor: SupervisorView | null;
  activeSupervisorHost: AcpHost | null;
  starterSummary?: SupervisorSummaryView | null;
  ms: MultiSelect | null;
  msMode: boolean;
  emojiPick: string | null;
  pinnedIds: ReadonlySet<string>;
  reedits: ReeditEntry[];
  reuseUrls: Record<string, string>;
  cancellingBrain: boolean;
  activeConvHasSupervisor?: boolean;
  convSupervisors?: SupervisorView[];
  mergedBrainRuns?: BrainRunDetailView[];
  brainRunsLoading?: boolean;
  onRefreshBrainRuns?: () => void;
  onBrainRunExpandedChange?: (expanded: boolean, runId: string) => void;
  getMenuCtx: () => MenuCtx;
  itemsFor: (m: MessageView) => MenuItem[];
  onToggleMs: (m: MessageView) => void;
  onBubblePointerDown: (e: React.PointerEvent) => void;
  onBubblePointerUp: (e: React.PointerEvent) => void;
  onBubbleClick: (m: MessageView, e: React.MouseEvent) => void;
  onMsgContextMenu: (m: MessageView, e: React.MouseEvent) => void;
  onStartReply: (m: MessageView) => void;
  onAskSupervisor?: (m: MessageView) => void;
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
  onCancelBrainRun: (convId: string, runId?: string, targetBotId?: string | null) => void;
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
      starterSummary,
      ms,
      msMode,
      emojiPick,
      pinnedIds,
      reedits,
      reuseUrls,
      cancellingBrain,
      activeConvHasSupervisor = false,
      convSupervisors = EMPTY_SUPERVISORS,
      mergedBrainRuns = EMPTY_RUNS,
      brainRunsLoading = false,
      onRefreshBrainRuns,
      onBrainRunExpandedChange,
      getMenuCtx,
      itemsFor,
      onToggleMs,
      onBubblePointerDown,
      onBubblePointerUp,
      onBubbleClick,
      onMsgContextMenu,
      onStartReply,
      onAskSupervisor,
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
      onCancelBrainRun,
      onOpenSupDrawer,
      onApplyStarterPrompt,
      onSetMutErr,
    },
    ref,
  ) {
    const meId = useAppSelector((s) => s.me?.id);
    const paAccountKey = personalAgentAccountKeyOf(getServer(), meId);
    const personalAgent = useAppSelector((s) => selectPersonalAgent(s, paAccountKey));
    const isPaDm = isPersonalAgentDm(personalAgent, conv.id);
    const allowPaRetry = personalAgent == null || isPersonalAgentActiveDm(personalAgent, conv.id);
    const msgs = useAppSelector((s) => s.messages[conv.id] ?? EMPTY_MSGS);
    const hasMore = useAppSelector((s) => s.hasMore[conv.id] ?? false);
    const pendingReplies = useAppSelector((s) => s.localPendingReplies[conv.id] ?? EMPTY_REPLIES);
    const localApprovals = useAppSelector((s) => s.localApprovals[conv.id] ?? EMPTY_APPROVALS);
    const activeStep = useAppSelector((s) => s.supervisorActivity[conv.id]);
    const brainEvents = useAppSelector((s) => s.brainEvents);
    const stepTrails = useAppSelector((s) => s.supervisorStepTrails);
    const acpHosts = useAppSelector((s) => s.acpHosts);
    const typing = useAppSelector((s) => s.typing[conv.id]);
    const allSupervisors = useAppSelector((s) => s.supervisors);
    const subagentRuns = useAppSelector((s) => s.subagentRuns);

    const [pollBusy, setPollBusy] = useState<Record<string, boolean>>({});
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

    const matchedRuns = useMemo(
      () => matchBrainRunsToMessages(
        activeConvHasSupervisor ? mergedBrainRuns : EMPTY_RUNS,
        displayMsgs,
        supervisorSenderIds,
        activeStep?.run_id,
      ),
      [activeConvHasSupervisor, mergedBrainRuns, displayMsgs, supervisorSenderIds, activeStep?.run_id],
    );
    const supervisorDisplayName = activeSupervisor?.display_name ??
      (conv.kind === "dm" ? conv.peer?.display_name : undefined) ?? "机器主管";
    const activeRun = activeStep
      ? mergedBrainRuns.find((r) => r.id === activeStep.run_id) ?? null : null;
    const liveSupervisor = useAppSelector((s) => resolveLiveRunSupervisor({
      activity: activeStep,
      activeRun,
      convSupervisors,
      allSupervisors,
      acpHosts,
      members,
      fallbackSupervisor: activeSupervisor,
      fallbackHostId: activeSupervisorHost?.id,
      fallbackDisplayName: supervisorDisplayName,
      isLocalHost: isLocalAcpHost,
      resolveRole: (hostId, sup) => resolveEffectiveHostRole(s, hostId, sup),
    }), shallowEqual);
    const renderSettled = (runs: BrainRunDetailView[] | undefined, inline: boolean, reply?: MessageView) =>
      (!runs?.length || (inline && msMode)) ? null : runs.map((run) => {
        const name = allSupervisors.find((s) => s.bot_user_id === run.supervisor_bot_id)?.display_name ??
          members.find((m) => m.user.id === run.supervisor_bot_id)?.user.display_name ??
          supervisorDisplayName;
        return (
          <LazyErrorBoundary
            key={run.id}
            label="主管状态栏" inline interactive={!msMode}
            inlineFallback={
              <div className="muted" style={{ fontSize: 12, padding: "4px 12px" }} data-testid="supervisor-step-fallback">
                {name} · 执行记录暂不可用
              </div>
            }
          >
            <Suspense fallback={null}>
              <SupervisorStepBar
                supervisorName={name}
                run={run}
                events={run.events}
                liveTrail={stepTrails[run.id]}
                inline={inline}
                hasReplyMessage={replyDisplaysFinalText(reply, run.final_text)}
                loadingSteps={brainRunsLoading && !run.events?.length}
                onExpand={onRefreshBrainRuns}
                onExpandedChange={onBrainRunExpandedChange}
              />
            </Suspense>
          </LazyErrorBoundary>
        );
      });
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

    const paOpIndex = useMemo(() => {
      const replyOpKeys = new Set<string>();
      const eventReplyOpKeys = new Set<string>();
      if (!isPaDm) return { replyOpKeys, eventReplyOpKeys };
      for (const msgItem of displayMsgs) {
        if (isTombstone(msgItem) || msgItem.forwarded_from) continue;
        const t = msgItem.personal_agent_task;
        if (!t) continue;
        const key = `${t.task_id}:${t.operation_id ?? ""}`;
        if (
          t.link_source === "operation_reply" ||
          t.link_source === "event_reply" ||
          t.link_source === "task_reply"
        ) {
          replyOpKeys.add(key);
        }
        if (t.link_source === "event_reply") {
          eventReplyOpKeys.add(key);
        }
      }
      return { replyOpKeys, eventReplyOpKeys };
    }, [isPaDm, displayMsgs]);

    const { loadingMore, loadMore, fetchRangeForJump } = useChatPagination(conv.id, conv.last_seq);

    const bottomStickKey = `${matchedRuns.trailing.length}:${activeStep?.ts ?? ""}:${activeStep?.phase ?? ""}:${activeStep?.label ?? ""}:${activeStep?.is_error ? 1 : 0}:${localApprovals.length}:${typing?.ts ?? ""}`;

    const {
      scrollRef,
      headerRef,
      listRef,
      virtualizer,
      measureRow,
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
      <div className={cx("msg-scroll chat-dot-bg")} data-testid="msg-scroll" ref={scrollRef} onScroll={onScroll}>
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
              <div className={cx("sup-empty-starter")} data-testid="supervisor-empty-starter">
                <div className={cx("sup-empty-starter-head")}>
                  <div className="avatar sm sup-avatar">
                    <CpuIcon size={16} />
                  </div>
                  <div>
                    <div className={cx("sup-empty-starter-title")}>{activeSupervisor.display_name}</div>
                    <div className={cx("sup-empty-starter-sub")}>
                      @{activeSupervisor.username} · 宿主 @{activeSupervisor.host_name}
                      {activeSupervisor.host_online ? " · 在线" : " · 离线"}
                    </div>
                  </div>
                </div>
                {(starterProjects.length > 0 || starterIdentities.length > 0) && (
                  <div className={cx("sup-empty-starter-chips")}>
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
                <div className={cx("sup-empty-starter-prompts")}>
                  <button
                    type="button"
                    className={cx("sup-starter-btn")}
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
                    className={cx("sup-starter-btn")}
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
                    className={cx("sup-starter-btn")}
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
              const isSupervisorMsg = !mine && isSupervisorSender;
              const prev = displayMsgs[i - 1];
              const grouped = inBubbleGroup(m, prev);
              const showTime =
                !prev ||
                new Date(m.created_at).getTime() - new Date(prev.created_at).getTime() > 300000;
              const msSelected = msMode && !!ms?.ids.has(m.id);
              const paTask =
                isPaDm && !isTombstone(m) && !m.forwarded_from ? m.personal_agent_task : null;
              const paOpKey = paTask ? `${paTask.task_id}:${paTask.operation_id ?? ""}` : "";
              const suppressPaTaskCard =
                !paTask ||
                paTask.link_source === "artifact_message" ||
                ((paTask.link_source === "operation_source" ||
                  paTask.link_source === "task_source") &&
                  paOpIndex.replyOpKeys.has(paOpKey));
              const hasSiblingPaEventReply = Boolean(
                paTask &&
                  paTask.link_source === "operation_reply" &&
                  paOpIndex.eventReplyOpKeys.has(paOpKey),
              );

              return (
                <div
                  key={vItem.key}
                  data-index={i}
                  ref={measureRow}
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
                    beforeMessage={renderSettled(matchedRuns.beforeMessage[m.id], true, m)}
                    afterMessage={renderSettled(matchedRuns.afterMessage[m.id], true)}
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
                    isPersonalAgentDm={isPaDm}
                    isPersonalAgentActiveDm={allowPaRetry}
                    suppressPaTaskCard={suppressPaTaskCard}
                    hasSiblingPaEventReply={hasSiblingPaEventReply}
                    reeditEntry={isTombstone(m) ? freshReeditMap.get(m.id) : undefined}
                    recalledUrl={m.attachment ? reuseUrls[m.attachment.id] : undefined}
                    members={members}
                    activeSupervisor={activeSupervisor}
                    activeSupervisorHost={activeSupervisorHost}
                    getMenuCtx={getMenuCtx}
                    itemsFor={itemsFor}
                    onToggleMs={onToggleMs}
                    onBubblePointerDown={onBubblePointerDown}
                    onBubblePointerUp={onBubblePointerUp}
                    onBubbleClick={onBubbleClick}
                    onMsgContextMenu={onMsgContextMenu}
                    onStartReply={onStartReply}
                    onAskSupervisor={onAskSupervisor}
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
                    onOpenSupDrawer={onOpenSupDrawer}
                    onSetPollBusy={handleSetPollBusy}
                    onSetMutErr={onSetMutErr}
                  />
                </div>
              );
            })}
          </div>
        )}

        {renderSettled(matchedRuns.trailing, false)}
        {activeConvHasSupervisor && activeStep && (() => {
          const lastMsg = msgs[msgs.length - 1];
          const detailText = (activeStep.detail ?? "").trim();
          const lastContent = lastMsg && !isTombstone(lastMsg) ? lastMsg.content : "";
          const dupInBubble = Boolean(
            (activeStep.is_error || activeStep.phase === "error") &&
              lastContent.includes("主管执行失败") && (!detailText || lastContent.includes(detailText)),
          );

          return (
            <LazyErrorBoundary
              label="主管状态栏" inline interactive={!msMode}
              inlineFallback={
                <div className="muted" style={{ fontSize: 12, padding: "4px 12px" }} data-testid="supervisor-step-fallback">
                  {activeStep.label || "主管处理中…"}
                  {detailText ? "：" + detailText : ""}
                </div>
              }
            >
              <Suspense fallback={null}>
                <SupervisorStepBar
                  supervisorName={liveSupervisor.displayName}
                  activity={activeStep}
                  run={activeRun}
                  events={activeRun?.events ?? brainEvents[activeStep.run_id]}
                  liveTrail={stepTrails[activeStep.run_id]}
                  compactError={dupInBubble}
                  loadingSteps={brainRunsLoading}
                  cancelling={cancellingBrain}
                  onCancel={liveSupervisor.canCancel
                    ? () => onCancelBrainRun(conv.id, activeStep.run_id, liveSupervisor.botUserId)
                    : undefined}
                  onDismissError={() => setState((cur) => clearSupervisorActivity(cur, conv.id))}
                  onExpand={onRefreshBrainRuns}
                  onExpandedChange={onBrainRunExpandedChange}
                />
              </Suspense>
            </LazyErrorBoundary>
          );
        })()}

        {typingFresh && <div className="msg-sys">{typing.user.display_name} 正在输入…</div>}
      </div>
    );
  }),
);

export default MessageTimeline;
