import { aiContextChips } from "./aiComposer";
import { lazy, memo, Suspense, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { copyPlainText } from "../../clipboard";
import type { ReeditEntry } from "../../reedit";
import RichText, { openExternal } from "../../richText";
import { isOwnMessage, shallowEqual, useAppSelector } from "../../store";
import type {
  AcpHost,
  ApprovalDecision,
  AttachmentView,
  ConversationView,
  MemberView,
  MessageView,
  ReplyPreview,
  SubagentRefView,
  SubagentRunView,
  SupervisorApprovalView,
  SupervisorView,
} from "../../types";
import { discardSend, retryOutboxBatch, retrySend } from "../../ws";
import {
  cancelPersonalAgentBatch,
  openPersonalAgentModelSettings,
  retryPersonalAgentFailedInput,
} from "./personalAgentChat";
import Avatar from "../Avatar";
import { ChunkErrorBoundary } from "../ChunkErrorBoundary";
import { LazyErrorBoundary, retryableLazy } from "../LazyErrorBoundary";
import { CpuIcon } from "../icons";
import { isSupervisorUser } from "../supervisor/supervisorMeta";
import AttachmentImage from "./AttachmentImage";
import AudioBubble from "./AudioBubble";
import { ChatRecordCard } from "./ChatRecordView";
import PollCard from "./PollCard";
import {
  QUICK_EMOJI,
  fmtSize,
  imgDim,
  kindLabel,
  showText,
  withinEditWindow,
  type SupDrawerState,
} from "./chatTypes";
import { FEATURE_HOVER_TOOLBAR } from "./features";
import { parseMeetingUrl } from "./meeting";
import {
  canRecall,
  isPending,
  isTombstone,
  quoteBodyText,
  tombstoneText,
  type MenuCtx,
  type MenuItem,
} from "./msgMenu";
import { multiSelectLabel, selectable } from "./multiSelect";
import { parseSystemPayload, systemBarText } from "./systemMessage";
import { bindStyles } from "../../styles/cx";
import styles from "./ChatView.module.css";

const cx = bindStyles(styles);

const AcpMarkdown = lazy(() =>
  import("../acp/AcpMarkdown").then((m) => ({ default: m.AcpMarkdown })),
);
const PersonalAgentTaskBlock = retryableLazy(() => import("./PersonalAgentTaskBlock"));

export interface MessageRowProps {
  m: MessageView;
  conv: ConversationView;
  meId?: string;
  readonly: boolean;
  grouped: boolean;
  showTime: boolean;
  beforeMessage?: ReactNode;
  afterMessage?: ReactNode;
  msMode: boolean;
  msSelected: boolean;
  isFlashing: boolean;
  isEmojiPickOpen: boolean;
  isPinned: boolean;
  isPollBusy: boolean;
  visitId?: number;
  isVisitActive?: (id: number) => boolean;
  isSupervisorMsg: boolean;
  isSupervisorSender: boolean;
  isPersonalAgentDm?: boolean;
  isPersonalAgentActiveDm?: boolean;
  suppressPaTaskCard?: boolean;
  hasSiblingPaEventReply?: boolean;
  reeditEntry?: ReeditEntry;
  recalledUrl?: string;
  members: MemberView[];
  activeSupervisor: SupervisorView | null;
  activeSupervisorHost: AcpHost | null;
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
  onJumpPreview: (p: ReplyPreview) => void;
  onOpenPreview: (att: AttachmentView, m?: MessageView) => void;
  onOpenRecord: (m: MessageView) => void;
  onOpenSupDrawer: (state: SupDrawerState) => void;
  onSetPollBusy: (msgId: string, busy: boolean) => void;
  onSetMutErr: (err: string | null) => void;
}

const EMPTY_PENDING: Record<string, boolean> = {};

const MessageRow = memo(function MessageRow({
  m,
  conv,
  meId,
  readonly,
  grouped,
  showTime,
  beforeMessage,
  afterMessage,
  msMode,
  msSelected,
  isFlashing,
  isEmojiPickOpen,
  isPinned,
  isPollBusy,
  visitId,
  isVisitActive,
  isSupervisorMsg,
  isSupervisorSender,
  isPersonalAgentDm,
  isPersonalAgentActiveDm = false,
  suppressPaTaskCard = false,
  hasSiblingPaEventReply = false,
  reeditEntry,
  recalledUrl,
  members,
  activeSupervisor,
  activeSupervisorHost,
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
  onJumpPreview,
  onOpenPreview,
  onOpenRecord,
  onOpenSupDrawer,
  onSetPollBusy,
  onSetMutErr,
}: MessageRowProps) {
  const trackReactions = (m.reactions?.length ?? 0) > 0 || isEmojiPickOpen;
  const msgReactionPending = useAppSelector(
    (s) => {
      if (!trackReactions) return EMPTY_PENDING;
      const prefix = `${m.id}:`;
      let out: Record<string, boolean> | null = null;
      for (const [k, v] of Object.entries(s.reactionPending)) {
        if (v && k.startsWith(prefix)) {
          if (!out) out = {};
          out[k.slice(prefix.length)] = true;
        }
      }
      return out ?? EMPTY_PENDING;
    },
    shallowEqual,
  );

  const [paRetrying, setPaRetrying] = useState(false);
  const [paRetryErr, setPaRetryErr] = useState<string | null>(null);
  const paRetryBusyRef = useRef(false);
  const [batchCancelling, setBatchCancelling] = useState(false);
  const [batchCancelErr, setBatchCancelErr] = useState<string | null>(null);
  const batchCancelBusyRef = useRef(false);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    if (!m.personal_agent_retry_input_id) {
      paRetryBusyRef.current = false;
      setPaRetrying(false);
      setPaRetryErr(null);
    }
  }, [m.id, m.personal_agent_retry_input_id]);

  const handlePaRetry = async (inputId: string) => {
    if (paRetryBusyRef.current) return;
    paRetryBusyRef.current = true;
    setPaRetrying(true);
    setPaRetryErr(null);
    try {
      const res = await retryPersonalAgentFailedInput(conv.id, m.id, inputId);
      if (mountedRef.current && !res.ok && !res.skipped && res.message) {
        setPaRetryErr(res.message);
      }
    } finally {
      paRetryBusyRef.current = false;
      if (mountedRef.current) setPaRetrying(false);
    }
  };

  const handleCancelBatch = async (batchId: string) => {
    if (batchCancelBusyRef.current) return;
    batchCancelBusyRef.current = true;
    setBatchCancelling(true);
    setBatchCancelErr(null);
    try {
      const res = await cancelPersonalAgentBatch(conv.id, batchId);
      if (mountedRef.current && res.status === "error") {
        setBatchCancelErr(res.message);
      }
    } finally {
      batchCancelBusyRef.current = false;
      if (mountedRef.current) setBatchCancelling(false);
    }
  };

  const mentionNames = useMemo<false | ReadonlySet<string>>(() => {
    if (m.forwarded_from || !m.mentions.length) return false;
    return new Set(
      members
        .filter(({ user }) => m.mentions.includes(user.id))
        .map(({ user }) => user.username),
    );
  }, [m.forwarded_from, m.mentions, members]);

  // UI3：系统消息居中灰条（无头像/气泡/菜单）
  if (m.kind === "system" && !isTombstone(m)) {
    const code = parseSystemPayload(m.content)?.code;
    return (
      <div>
        {showTime && <div className="msg-sys">{new Date(m.created_at).toLocaleString()}</div>}
        {beforeMessage}
        <div className={cx("system-bar")} data-testid="system-bar" data-code={code ?? ""}>
          {systemBarText(m.content)}
        </div>
        {afterMessage}
      </div>
    );
  }

  const mine = isOwnMessage(m, meId);
  const pending = m.id.startsWith("client:");
  const pendingId = isPending(m);
  const msgTimeText = new Date(m.created_at).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  const msgBodyId = `msg-row-body-${m.id.replace(/\s+/g, "-")}`;

  const canEditMsg =
    !pendingId && !m.deleted_at && mine && m.kind === "text" && withinEditWindow(m);
  const canActMsg = !pendingId && !m.deleted_at && !readonly && m.kind !== "system";
  const canForwardMsg =
    !pendingId && !m.deleted_at && m.kind !== "poll" && m.kind !== "system";
  const canPinMsg = canActMsg;
  const showPaTask =
    !pending &&
    !isTombstone(m) &&
    !m.forwarded_from &&
    (isPersonalAgentDm ?? isPersonalAgentActiveDm) &&
    Boolean(m.personal_agent_task) &&
    !suppressPaTaskCard;

  return (
    <div>
      {showTime && <div className="msg-sys">{new Date(m.created_at).toLocaleString()}</div>}
      {beforeMessage}
      {/* MF2 多选：整行任意位置点击切换勾选——捕获阶段拦掉内层所有动作
          （卡片/⋯/链接/附件预览/语音播放），只剩勾选切换；原生复选框自行处理 onChange */}
      <div
        className={cx(`ms-wrap${msMode ? " on" : ""}${msSelected ? " sel" : ""}`)}
        onClickCapture={
          msMode
            ? (e) => {
                if (e.target instanceof HTMLInputElement && e.target.hasAttribute("data-message-select")) return;
                e.preventDefault();
                e.stopPropagation();
                onToggleMs(m);
              }
            : undefined
        }
      >
        {msMode && (
          <span className={cx("ms-col")}>
            <input
              type="checkbox"
              className={cx("ms-checkbox")}
              data-testid="ms-checkbox"
              data-message-select=""
              checked={msSelected}
              disabled={!selectable(m)}
              onChange={() => onToggleMs(m)}
              aria-label={multiSelectLabel(m, msgTimeText)}
              aria-describedby={msgBodyId}
            />
          </span>
        )}
        <div
          className={cx(`msg-row ${mine ? "mine" : ""} ${grouped ? "grouped" : ""} ${msSelected ? "ms-sel" : ""} ${pending ? "is-entering" : ""}`)}
          data-mid={m.id}
          data-grouped={grouped ? "1" : "0"}
        >
          {!mine &&
            (grouped ? (
              <div className={cx("msg-avatar-spacer")} aria-hidden />
            ) : (conv.kind === "dm" && isSupervisorUser(conv.peer)) || isSupervisorSender ? (
              <div className="avatar sm sup-avatar" title={m.sender_name}>
                <CpuIcon size={15} />
              </div>
            ) : (
              <Avatar
                userId={m.sender_id}
                name={m.sender_name}
                avatarVersion={m.sender_avatar_version}
                hasAvatar={m.sender_has_avatar}
                size="sm"
              />
            ))}
          <div
            id={msgBodyId}
            className={cx("msg-body")}
            onPointerDown={onBubblePointerDown}
            onPointerUp={onBubblePointerUp}
            onClick={(e) => onBubbleClick(m, e)}
            onContextMenu={(e) => onMsgContextMenu(m, e)}
          >
            {!mine && conv.kind === "group" && !grouped && (
              <div className={cx("msg-sender")}>{m.sender_name}</div>
            )}
            <div className={cx("bubble-wrap")}>
              {/* UI6：悬停显示时间 + 回复/复制/转发/更多 */}
              {!msMode &&
                !FEATURE_HOVER_TOOLBAR &&
                !isTombstone(m) &&
                m.kind !== "supervisor_approval" && (
                  <div className={cx("msg-actions")} data-testid="msg-hover-actions">
                    {canActMsg && (
                      <button type="button" title="回复" aria-label="回复" onClick={() => onStartReply(m)}>
                        ↩
                      </button>
                    )}
                    <button
                      type="button"
                      title="复制"
                      aria-label="复制"
                      onClick={() => onCopy(m)}
                    >
                      复制
                    </button>
                    {canForwardMsg && (
                      <button
                        type="button"
                        title="转发"
                        aria-label="转发"
                        onClick={() => onForward(m)}
                      >
                        ➦
                      </button>
                    )}
                    {canActMsg && onAskSupervisor && (
                      <button
                        type="button"
                        className={cx("ask-sup-btn")}
                        data-testid="hover-ask-supervisor"
                        title="问主管"
                        aria-label="问主管"
                        onClick={() => onAskSupervisor(m)}
                      >
                        问主管
                      </button>
                    )}
                    {itemsFor(m).length > 0 && (
                      <button
                        type="button"
                        title="更多"
                        aria-label="更多"
                        onClick={(e) => {
                          const rect = e.currentTarget.getBoundingClientRect();
                          const fromKey = e.clientX === 0 && e.clientY === 0;
                          onOpenMenu(m, fromKey ? rect.left : e.clientX, fromKey ? rect.bottom : e.clientY);
                        }}
                      >
                        ···
                      </button>
                    )}
                  </div>
                )}
              <div className={cx("msg-time")} data-testid="msg-hover-time">
                {msgTimeText}
              </div>
              {/* MM2：悬停工具栏已下线（FEATURE_HOVER_TOOLBAR），代码保留 */}
              {!msMode && FEATURE_HOVER_TOOLBAR && (canActMsg || canForwardMsg || canPinMsg) && (
                <div className={cx(`msg-actions ${isEmojiPickOpen ? "open" : ""}`)}>
                  {isEmojiPickOpen && canActMsg ? (
                    <>
                      {QUICK_EMOJI.map((e) => (
                        <button
                          key={e}
                          className={cx("rx-pick")}
                          disabled={!!msgReactionPending[e]}
                          onClick={() => {
                            onSetEmojiPick(null);
                            onToggleReaction(m, e);
                          }}
                        >
                          {e}
                        </button>
                      ))}
                      <button
                        className={cx("rx-pick")}
                        title="收起"
                        onClick={() => onSetEmojiPick(null)}
                      >
                        ✕
                      </button>
                    </>
                  ) : (
                    <>
                      {canActMsg && (
                        <>
                          <button
                            title="表情"
                            aria-label="表情"
                            onClick={() => onSetEmojiPick(m.id)}
                          >
                            😊
                          </button>
                          <button
                            title="回复"
                            aria-label="回复"
                            onClick={() => onStartReply(m)}
                          >
                            ↩
                          </button>
                          {canEditMsg && (
                            <button
                              title="编辑"
                              aria-label="编辑"
                              onClick={() => onStartEdit(m)}
                            >
                              ✏️
                            </button>
                          )}
                          {canRecall(m, getMenuCtx()) && (
                            <button
                              title="撤回"
                              aria-label="撤回"
                              onClick={() => onRecall(m)}
                            >
                              🗑
                            </button>
                          )}
                        </>
                      )}
                      {canPinMsg && (
                        <button
                          title={isPinned ? "取消置顶" : "置顶"}
                          aria-label={isPinned ? "取消置顶" : "置顶"}
                          onClick={() => onPin(m)}
                        >
                          📌
                        </button>
                      )}
                      {canForwardMsg && (
                        <>
                          <button
                            title="转发"
                            aria-label="转发"
                            onClick={() => onForward(m)}
                          >
                            ➦
                          </button>
                          <button
                            title="收藏"
                            aria-label="收藏"
                            onClick={() => onFavorite(m)}
                          >
                            ⭐
                          </button>
                        </>
                      )}
                    </>
                  )}
                </div>
              )}
              {isTombstone(m) ? (
                <div
                  className={cx(`bubble deleted ${isFlashing ? "flash" : ""}`)}
                  data-testid="msg-tombstone"
                >
                  {tombstoneText(m, { meId, convType: conv.kind })}
                  {!msMode && reeditEntry && (
                    <button
                      type="button"
                      className={cx("reedit-link")}
                      data-testid="msg-reedit"
                      onClick={() => onReedit(reeditEntry)}
                    >
                      重新编辑
                    </button>
                  )}
                </div>
              ) : (
                <div
                  className={cx(`bubble ${pending ? "pending" : ""} ${
                    m.attachment &&
                    m.kind === "image" &&
                    !showText(m) &&
                    !m.forwarded_from &&
                    !m.reply_to_preview &&
                    !m.reply_to_id &&
                    !m.edited_at &&
                    !(m.local_sync_status && m.local_sync_status !== "synced") &&
                    !showPaTask &&
                    aiContextChips(m.ai_context).length === 0
                      ? "is-media"
                      : ""
                  } ${
                    m.kind === "supervisor_approval" && m.supervisor_approval
                      ? "is-approval"
                      : ""
                  } ${
                    isSupervisorMsg && !m.forwarded_from && m.kind === "text"
                      ? "is-supervisor-md"
                      : ""
                  } ${m.mentions.includes(meId ?? "") ? "mentioned" : ""} ${
                    isFlashing ? "flash" : ""
                  }`)}
                >
                  {m.forwarded_from && (
                    <div className={cx("fwd-from")}>转发自 {m.forwarded_from}</div>
                  )}
                  {(m.reply_to_preview || m.reply_to_id) && (() => {
                    const quote = (<>
                      <span className={cx("rq-name")}>
                        {m.reply_to_preview?.sender_name || "回复"}
                      </span>
                      <span className={cx("rq-text")}>
                        {quoteBodyText(m.reply_to_preview, {
                          forwarded: !!m.forwarded_from,
                          kindFallback: m.reply_to_preview
                            ? kindLabel(m.reply_to_preview.kind)
                            : undefined,
                        })}
                      </span>
                    </>);
                    return msMode ? <div className={cx("reply-quote")}>{quote}</div> : (
                      <button
                        type="button"
                        className={cx("reply-quote")}
                        onClick={() => m.reply_to_preview && onJumpPreview(m.reply_to_preview)}
                      >{quote}</button>
                    );
                  })()}
                  {m.attachment &&
                    m.kind === "image" &&
                    (() => {
                      const att = m.attachment;
                      const style = imgDim(att);
                      return (
                        <AttachmentImage
                          className={cx("msg-img")}
                          attachment={att}
                          recalledUrl={recalledUrl}
                          style={style}
                          data-own-action
                          onClick={msMode ? undefined : () => onOpenPreview(att, m)}
                          fallback={
                            <div className={cx("msg-img-ph")} style={style} aria-label={att.file_name}>
                              🖼
                            </div>
                          }
                        />
                      );
                    })()}
                  {m.attachment && m.kind === "audio" && (
                    <AudioBubble att={m.attachment} recalledUrl={recalledUrl} persistOnUnmount interactive={!msMode} />
                  )}
                  {m.attachment && m.kind === "file" && (() => {
                    const att = m.attachment;
                    const body = (<>
                      <span className={cx("file-ic")}>📄</span>
                      <span className={cx("file-meta")}>
                        <b>{att.file_name}</b>
                        <i>{fmtSize(att.size)}</i>
                      </span>
                    </>);
                    return att.recalled || msMode ? (
                      <div className={cx("msg-file")} data-own-action>{body}</div>
                    ) : (
                      <button
                        type="button"
                        className={cx("msg-file")}
                        data-own-action
                        onClick={() => onOpenPreview(att, m)}
                      >{body}</button>
                    );
                  })()}
                  {m.kind === "chat_record" ? (
                    <ChatRecordCard
                      m={m}
                      onOpen={() => onOpenRecord(m)}
                      onMore={() => onOpenSheet(m)}
                      interactive={!msMode}
                    />
                  ) : m.kind === "meeting" ? (
                    <div className={cx("meeting-card")} data-testid="meeting-card">
                      <div className={cx("meeting-card-title")}>视频会议</div>
                      <div className={cx("meeting-card-link")} title={m.content}>
                        {parseMeetingUrl(m.content) ?? m.content}
                      </div>
                      {!msMode && <div className={cx("meeting-card-actions")}>
                        <button
                          type="button"
                          className="primary"
                          data-testid="meeting-join"
                          onClick={() => {
                            const u = parseMeetingUrl(m.content);
                            if (u) openExternal(u);
                          }}
                        >
                          加入
                        </button>
                        <button
                          type="button"
                          data-testid="meeting-copy"
                          onClick={() => void copyPlainText(m.content)}
                        >
                          复制链接
                        </button>
                      </div>}
                    </div>
                  ) : m.kind === "supervisor_approval" ? (
                    <span className="muted" style={{ fontSize: 12 }}>[历史审批记录]</span>
                  ) : m.kind === "poll" && m.poll ? (
                    <PollCard
                      m={m}
                      conv={conv}
                      members={members}
                      busy={isPollBusy}
                      setBusy={(v) => onSetPollBusy(m.id, v)}
                      onErr={onSetMutErr}
                      interactive={!msMode}
                      visitId={visitId}
                      isVisitActive={isVisitActive}
                    />
                  ) : (
                    showText(m) &&
                    (isSupervisorMsg && !m.forwarded_from && m.mentions.length === 0 ? (
                      <ChunkErrorBoundary fallback={<RichText text={m.content} interactive={!msMode} />}>
                        <Suspense fallback={<RichText text={m.content} interactive={!msMode} />}>
                          <AcpMarkdown text={m.content} variant="supervisor" interactive={!msMode} />
                        </Suspense>
                      </ChunkErrorBoundary>
                    ) : (
                      <RichText text={m.content} mentions={mentionNames} interactive={!msMode} />
                    ))
                  )}
                  {m.edited_at && <span className={cx("edited-mark")}>（已编辑）</span>}
                  {(() => {
                    const chips = aiContextChips(m.ai_context);
                    if (chips.length === 0) return null;
                    return (
                      <div className={cx("msg-ai-chips")} data-testid="msg-ai-chips">
                        {chips.map((c) => (
                          <span key={c} className={cx("msg-ai-chip")}>
                            {c}
                          </span>
                        ))}
                      </div>
                    );
                  })()}
                  {showPaTask && m.personal_agent_task && (
                    <LazyErrorBoundary
                      label="任务状态"
                      inline
                      interactive={!msMode}
                      inlineFallback={null}
                    >
                      <Suspense fallback={null}>
                        <PersonalAgentTaskBlock
                          m={m}
                          convId={conv.id}
                          task={m.personal_agent_task}
                          interactive={!msMode}
                          hasSiblingEventReply={hasSiblingPaEventReply}
                          onOpenPreview={onOpenPreview}
                        />
                      </Suspense>
                    </LazyErrorBoundary>
                  )}
                  {m.local_sync_status && m.local_sync_status !== "synced" && (
                    <span
                      className={`sup-local-tag is-${m.local_sync_status}`}
                      title={
                        m.local_sync_status === "local_only"
                          ? m.local_only_reason || "原消息已丢弃或同步被拒绝，仅保存在本机"
                          : "离线本机生成，联网回声确认后将自动同步"
                      }
                    >
                      {m.local_sync_status === "local_only" ? "仅本机" : "待同步"}
                    </span>
                  )}
                </div>
              )}
              {(m.reactions?.length ?? 0) > 0 && (
                <div className={cx("reactions")}>
                  {m.reactions!.map((r) => msMode ? (
                    <span key={r.emoji} className={cx(`rx-chip ${r.reacted_by_me ? "me" : ""}`)}>
                      {r.emoji}
                      <span className={cx("rx-count")}>{r.count}</span>
                    </span>
                  ) : (
                    <button
                      type="button"
                      key={r.emoji}
                      className={cx(`rx-chip ${r.reacted_by_me ? "me" : ""}`)}
                      disabled={!!msgReactionPending[r.emoji]}
                      title={r.reacted_by_me ? "取消表态" : "表态"}
                      onClick={() => onToggleReaction(m, r.emoji)}
                    >
                      {r.emoji}
                      <span className={cx("rx-count")}>{r.count}</span>
                    </button>
                  ))}
                </div>
              )}
              {pending && !m.send_error && (
                <div className={cx("msg-sending")} aria-live="polite">
                  <span className={cx("msg-sending-spinner")} aria-hidden="true" />
                  <span>发送中</span>
                </div>
              )}
              {pending && m.send_error && (
                <div className={cx("send-fail")} data-testid={m.ai_context?.batch ? "batch-send-fail" : undefined}>
                  <span>
                    {m.ai_context?.batch
                      ? `第 ${m.ai_context.batch.index + 1}/${m.ai_context.batch.count} 项发送失败：${m.send_error}`
                      : `发送失败：${m.send_error}`}
                  </span>
                  {!msMode &&
                    (m.ai_context?.batch ? (
                      <>
                        <button
                          type="button"
                          disabled={batchCancelling}
                          onClick={() => {
                            setBatchCancelErr(null);
                            retryOutboxBatch(m.ai_context!.batch!.id);
                          }}
                        >
                          重试
                        </button>
                        <button
                          type="button"
                          disabled={batchCancelling}
                          onClick={() => void handleCancelBatch(m.ai_context!.batch!.id)}
                        >
                          {batchCancelling ? "取消中…" : "取消本批"}
                        </button>
                      </>
                    ) : (
                      <>
                        <button
                          type="button"
                          onClick={() => retrySend(m.id.slice("client:".length))}
                        >
                          重试
                        </button>
                        <button
                          type="button"
                          onClick={() => discardSend(m.id.slice("client:".length))}
                        >
                          删除
                        </button>
                      </>
                    ))}
                  {batchCancelErr && <span className={cx("pa-inline-err")}>{batchCancelErr}</span>}
                </div>
              )}
              {!pending &&
                !isTombstone(m) &&
                !msMode &&
                isPersonalAgentActiveDm &&
                m.personal_agent_retry_input_id && (
                  <div className={cx("pa-retry-bar")} data-testid="pa-retry-bar">
                    <button
                      type="button"
                      className={cx("pa-retry-btn")}
                      disabled={paRetrying}
                      onClick={() => void handlePaRetry(m.personal_agent_retry_input_id!)}
                    >
                      {paRetrying ? "重试中…" : "重试"}
                    </button>
                    <button
                      type="button"
                      className={cx("pa-switch-model-btn")}
                      disabled={paRetrying}
                      onClick={openPersonalAgentModelSettings}
                    >
                      切换模型
                    </button>
                    {paRetryErr && <span className={cx("pa-inline-err")}>{paRetryErr}</span>}
                  </div>
                )}
            </div>
          </div>
        </div>
      </div>
      {afterMessage}
    </div>
  );
});

export default MessageRow;
