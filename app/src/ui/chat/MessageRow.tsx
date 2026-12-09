import { memo, useMemo } from "react";
import { isLocalAcpHost } from "../../acpHost";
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
import { discardSend, retrySend } from "../../ws";
import Avatar from "../Avatar";
import { AcpMarkdown } from "../acp/AcpMarkdown";
import { CpuIcon } from "../icons";
import ApprovalInlineBar from "../supervisor/ApprovalInlineBar";
import SubagentRefPills from "../supervisor/SubagentRefPills";
import { hostRoleRank, isSupervisorUser } from "../supervisor/supervisorMeta";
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
  isTombstone,
  quoteBodyText,
  tombstoneText,
  type MenuCtx,
} from "./msgMenu";
import { selectable } from "./multiSelect";
import { parseSystemPayload, systemBarText } from "./systemMessage";

export interface MessageRowProps {
  m: MessageView;
  conv: ConversationView;
  meId?: string;
  readonly: boolean;
  grouped: boolean;
  showTime: boolean;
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
  visibleSubagentRefs: SubagentRefView[];
  liveSubagentRuns: SubagentRunView[];
  reeditEntry?: ReeditEntry;
  recalledUrl?: string;
  members: MemberView[];
  activeSupervisor: SupervisorView | null;
  activeSupervisorHost: AcpHost | null;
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
  onJumpPreview: (p: ReplyPreview) => void;
  onOpenPreview: (att: AttachmentView, m?: MessageView) => void;
  onOpenRecord: (m: MessageView) => void;
  onResolveApproval: (approval: SupervisorApprovalView, decision: ApprovalDecision) => Promise<void>;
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
  visibleSubagentRefs,
  liveSubagentRuns,
  reeditEntry,
  recalledUrl,
  members,
  activeSupervisor,
  activeSupervisorHost,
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
  onJumpPreview,
  onOpenPreview,
  onOpenRecord,
  onResolveApproval,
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
        <div className="system-bar" data-testid="system-bar" data-code={code ?? ""}>
          {systemBarText(m.content)}
        </div>
      </div>
    );
  }

  const mine = isOwnMessage(m, meId);
  const pending = m.id.startsWith("client:");

  const canEditMsg =
    !pending && !m.deleted_at && mine && m.kind === "text" && withinEditWindow(m);
  const canActMsg = !pending && !m.deleted_at && !readonly && m.kind !== "system";
  const canForwardMsg =
    !pending && !m.deleted_at && m.kind !== "poll" && m.kind !== "system";
  const canPinMsg = canActMsg;

  return (
    <div>
      {showTime && <div className="msg-sys">{new Date(m.created_at).toLocaleString()}</div>}
      {/* MF2 多选：整行任意位置点击切换勾选——捕获阶段拦掉内层所有动作
          （卡片/⋯/链接/附件预览/语音播放），只剩勾选切换。日期分隔条在行外不带勾选 */}
      <div
        className={`ms-wrap${msMode ? " on" : ""}${msSelected ? " sel" : ""}`}
        onClickCapture={
          msMode
            ? (e) => {
                e.preventDefault();
                e.stopPropagation();
                onToggleMs(m);
              }
            : undefined
        }
      >
        {msMode && (
          <span className="ms-col">
            <input
              type="checkbox"
              className="ms-checkbox"
              data-testid="ms-checkbox"
              checked={msSelected}
              disabled={!selectable(m)}
              readOnly
              tabIndex={-1}
              aria-label="选择此消息"
            />
          </span>
        )}
        <div
          className={`msg-row ${mine ? "mine" : ""} ${grouped ? "grouped" : ""} ${msSelected ? "ms-sel" : ""}`}
          data-mid={m.id}
          data-grouped={grouped ? "1" : "0"}
        >
          {!mine &&
            (grouped ? (
              <div className="msg-avatar-spacer" aria-hidden />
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
            className="msg-body"
            onPointerDown={onBubblePointerDown}
            onPointerUp={onBubblePointerUp}
            onClick={(e) => onBubbleClick(m, e)}
            onContextMenu={(e) => onMsgContextMenu(m, e)}
          >
            {!mine && conv.kind === "group" && !grouped && (
              <div className="msg-sender">{m.sender_name}</div>
            )}
            <div className="bubble-wrap">
              {/* UI6：悬停显示时间 + 回复/复制/转发/更多 */}
              {!FEATURE_HOVER_TOOLBAR &&
                !isTombstone(m) &&
                m.kind !== "supervisor_approval" && (
                  <div className="msg-actions" data-testid="msg-hover-actions">
                    <button
                      type="button"
                      title="回复"
                      aria-label="回复"
                      onClick={() => onStartReply(m)}
                    >
                      ↩
                    </button>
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
                    <button
                      type="button"
                      title="更多"
                      aria-label="更多"
                      onClick={(e) => onOpenMenu(m, e.clientX, e.clientY)}
                    >
                      ···
                    </button>
                  </div>
                )}
              <div className="msg-time" data-testid="msg-hover-time">
                {new Date(m.created_at).toLocaleTimeString([], {
                  hour: "2-digit",
                  minute: "2-digit",
                })}
              </div>
              {/* MM2：悬停工具栏已下线（FEATURE_HOVER_TOOLBAR），代码保留 */}
              {FEATURE_HOVER_TOOLBAR && (canActMsg || canForwardMsg || canPinMsg) && (
                <div className={`msg-actions ${isEmojiPickOpen ? "open" : ""}`}>
                  {isEmojiPickOpen && canActMsg ? (
                    <>
                      {QUICK_EMOJI.map((e) => (
                        <button
                          key={e}
                          className="rx-pick"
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
                        className="rx-pick"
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
                  className={`bubble deleted ${isFlashing ? "flash" : ""}`}
                  data-testid="msg-tombstone"
                >
                  {tombstoneText(m, { meId, convType: conv.kind })}
                  {reeditEntry && (
                    <button
                      type="button"
                      className="reedit-link"
                      data-testid="msg-reedit"
                      onClick={() => onReedit(reeditEntry)}
                    >
                      重新编辑
                    </button>
                  )}
                </div>
              ) : (
                <div
                  className={`bubble ${pending ? "pending" : ""} ${
                    m.kind === "supervisor_approval" && m.supervisor_approval
                      ? "is-approval"
                      : ""
                  } ${
                    isSupervisorMsg && !m.forwarded_from && m.kind === "text"
                      ? "is-supervisor-md"
                      : ""
                  } ${m.mentions.includes(meId ?? "") ? "mentioned" : ""} ${
                    isFlashing ? "flash" : ""
                  }`}
                >
                  {m.forwarded_from && (
                    <div className="fwd-from">转发自 {m.forwarded_from}</div>
                  )}
                  {(m.reply_to_preview || m.reply_to_id) && (
                    <button
                      type="button"
                      className="reply-quote"
                      onClick={() => m.reply_to_preview && onJumpPreview(m.reply_to_preview)}
                    >
                      <span className="rq-name">
                        {m.reply_to_preview?.sender_name || "回复"}
                      </span>
                      <span className="rq-text">
                        {quoteBodyText(m.reply_to_preview, {
                          forwarded: !!m.forwarded_from,
                          kindFallback: m.reply_to_preview
                            ? kindLabel(m.reply_to_preview.kind)
                            : undefined,
                        })}
                      </span>
                    </button>
                  )}
                  {m.attachment &&
                    m.kind === "image" &&
                    (() => {
                      const att = m.attachment;
                      const style = imgDim(att);
                      return (
                        <AttachmentImage
                          className="msg-img"
                          attachment={att}
                          recalledUrl={recalledUrl}
                          style={style}
                          data-own-action
                          onClick={() => onOpenPreview(att, m)}
                          fallback={
                            <div className="msg-img-ph" style={style} aria-label={att.file_name}>
                              🖼
                            </div>
                          }
                        />
                      );
                    })()}
                  {m.attachment && m.kind === "audio" && (
                    <AudioBubble att={m.attachment} recalledUrl={recalledUrl} persistOnUnmount />
                  )}
                  {m.attachment && m.kind === "file" && (
                    <div
                      className="msg-file"
                      data-own-action
                      onClick={
                        m.attachment.recalled
                          ? undefined
                          : () => onOpenPreview(m.attachment!, m)
                      }
                    >
                      <span className="file-ic">📄</span>
                      <span className="file-meta">
                        <b>{m.attachment.file_name}</b>
                        <i>{fmtSize(m.attachment.size)}</i>
                      </span>
                    </div>
                  )}
                  {m.kind === "chat_record" ? (
                    <ChatRecordCard
                      m={m}
                      onOpen={() => onOpenRecord(m)}
                      onMore={() => onOpenSheet(m)}
                    />
                  ) : m.kind === "meeting" ? (
                    <div className="meeting-card" data-testid="meeting-card">
                      <div className="meeting-card-title">视频会议</div>
                      <div className="meeting-card-link" title={m.content}>
                        {parseMeetingUrl(m.content) ?? m.content}
                      </div>
                      <div className="meeting-card-actions">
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
                      </div>
                    </div>
                  ) : m.kind === "supervisor_approval" && m.supervisor_approval ? (
                    <ApprovalInlineBar
                      approval={m.supervisor_approval}
                      canOperate={
                        isLocalAcpHost(
                          m.supervisor_approval.host_id ??
                            activeSupervisor?.host_id ??
                            activeSupervisorHost?.id,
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
                  ) : m.kind === "poll" && m.poll ? (
                    <PollCard
                      m={m}
                      conv={conv}
                      members={members}
                      busy={isPollBusy}
                      setBusy={(v) => onSetPollBusy(m.id, v)}
                      onErr={onSetMutErr}
                      visitId={visitId}
                      isVisitActive={isVisitActive}
                    />
                  ) : (
                    showText(m) &&
                    (isSupervisorMsg && !m.forwarded_from && m.mentions.length === 0 ? (
                      <AcpMarkdown text={m.content} />
                    ) : (
                      <RichText text={m.content} mentions={mentionNames} />
                    ))
                  )}
                  {m.edited_at && <span className="edited-mark">（已编辑）</span>}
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
              {visibleSubagentRefs.length > 0 && (
                <SubagentRefPills
                  refs={visibleSubagentRefs}
                  liveRuns={liveSubagentRuns}
                  onOpenSubagent={(ref) =>
                    onOpenSupDrawer({
                      open: true,
                      tab: "subagents",
                      runId: ref.run_id,
                      hostId: ref.host_id,
                      fallbackRef: ref,
                    })
                  }
                />
              )}
              {(m.reactions?.length ?? 0) > 0 && (
                <div className="reactions">
                  {m.reactions!.map((r) => (
                    <button
                      key={r.emoji}
                      className={`rx-chip ${r.reacted_by_me ? "me" : ""}`}
                      disabled={!!msgReactionPending[r.emoji]}
                      title={r.reacted_by_me ? "取消表态" : "表态"}
                      onClick={() => onToggleReaction(m, r.emoji)}
                    >
                      {r.emoji}
                      <span className="rx-count">{r.count}</span>
                    </button>
                  ))}
                </div>
              )}
              {pending && m.send_error && (
                <div className="send-fail">
                  <span>发送失败：{m.send_error}</span>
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
                </div>
              )}
            </div>
          </div>
        </div>
      </div>
    </div>
  );
});

export default MessageRow;
