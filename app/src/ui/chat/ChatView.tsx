import { newClientId } from "../../clientId";
import { useEffect, useRef, useState } from "react";
import { ApiError, convs, files, msgs as msgsApi, serverInfo, serverScope, serverSupportsRecall, session, supervisors } from "../../api";
import {
  applyApprovalUpdated,
  applyLiveMessage,
  applyUpdatedMessage,
  clearDraftAiSentRefs,
  clearSupervisorActivity,
  convAvatarText,
  convTitle,
  getState,
  fetchForward,
  isOwnMessage,
  isReadonlyDm,
  patchDraftAi,
  prependMessages,
  pushToast,
  replyPreview,
  setDraft,
  setDraftReuse,
  setState,
  upsertMessage,
  useApp,
} from "../../store";
import { isLocalAcpHost, isLocalSupervisorDm } from "../../acpHost";
import { hostBridge } from "../../hostBridge";
import { copyPlainText } from "../../clipboard";
import { saveAttachment } from "../../download";
import {
  getDraftAutoMention,
  resolveTextEditRange,
  unsentRefMsgs,
  unsentText,
  type DraftAiPatch,
  type DraftAiPendingAction,
  type DraftAiRefMsg,
  type DraftAiReplyTarget,
  type DraftReuse,
  type DraftTextEditRange,
  type SentAiReplyRef,
} from "../../drafts";
import { isLinuxDesktop, isManagedFileDrag, listenForNativeDrops, readNativeDropFile, takeNativeDropLink } from "../../fileDrop";
import {
  REEDIT_WINDOW_MS,
  patchReedit,
  readReedits,
  reeditFresh,
  removeReedit,
  saveReedit,
  type ReeditEntry,
} from "../../reedit";
import type {
  AiContext,
  ApprovalDecision,
  AttachmentView,
  ChatRecord,
  ConversationView,
  MemberView,
  MessageView,
  SupervisorSummaryView,
  PinEntry,
  ReplyPreview,
  SubagentRefView,
  SupervisorApprovalView,
} from "../../types";
import { discardSend, retrySend, sendChat,
  sendMeeting, sendTyping } from "../../ws";
import { confirmDialog } from "../Modal";
import RichText from "../../richText";
import { AcpMarkdown } from "../acp/AcpMarkdown";
import AnnouncementBar from "./AnnouncementBar";
import AttachmentImage from "./AttachmentImage";
import AudioBubble from "./AudioBubble";
import CtxMenu from "./CtxMenu";
import ForwardModal from "./ForwardModal";
import GroupInfo from "./GroupInfo";
import { meetingUrl, parseMeetingUrl } from "./meeting";
import { openExternal } from "../../richText";
import { parseSystemPayload, systemBarText } from "./systemMessage";
import PinnedBar from "./PinnedBar";
import NewPollModal from "./NewPollModal";
import PollCard from "./PollCard";
import ChatRecordView, { ChatRecordCard, type RecordViewState } from "./ChatRecordView";
import { imageBubbleSize } from "../mediaFormat";
import FilePreview, { type FilePreviewTarget } from "../FilePreview";
import EmptyState from "../EmptyState";
import Skeleton from "../Skeleton";
import Avatar from "../Avatar";
import VoiceRecorder from "./VoiceRecorder";
import { FEATURE_HOVER_TOOLBAR } from "./features";
import { inBubbleGroup } from "./bubbleGroup";
import { pushBackLayer, resetBackLayers } from "./backStack";
import { recordLabel } from "./chatRecord";
import {
  enterMultiSelect,
  orderedSelectedIds,
  pruneSelection,
  selectable,
  toggleSelect,
  type MultiSelect,
} from "./multiSelect";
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
import {
  canRecall,
  EDIT_WINDOW_MS,
  copyTextFor,
  escClose,
  isGhostClick,
  isTombstone,
  menuItems,
  msgDeletedText,
  quoteBodyText,
  reeditTextFor,
  shouldOpenMenuOnClick,
  shouldOpenMenuOnContextMenu,
  tombstoneText,
  type MenuAction,
  type MenuCtx,
  type MenuItem,
  type OverlayOpen,
} from "./msgMenu";

/**
 * Upload attachments in order while retaining successful results in the map.
 * If a later upload fails, a retry can reuse the earlier attachment IDs.
 */
export async function uploadPendingAttachments(
  filesToUpload: File[],
  uploaded: Map<File, AttachmentView>,
  uploadKeys: Map<File, string>,
  upload: (file: File, clientUploadId: string) => Promise<AttachmentView>,
): Promise<AttachmentView[]> {
  const result: AttachmentView[] = [];
  for (const file of filesToUpload) {
    const existing = uploaded.get(file);
    const key = uploadKeys.get(file) ?? newClientId();
    uploadKeys.set(file, key);
    const attachment = existing ?? (await upload(file, key));
    if (!existing) uploaded.set(file, attachment);
    result.push(attachment);
  }
  return result;
}
import {
  CopyIcon,
  DownloadIcon,
  EditIcon,
  EmojiIcon,
  EyeIcon,
  ForwardIcon,
  MultiSelectIcon,
  PaperclipIcon,
  PinIcon,
  PollIcon,
  RecallIcon,
  ReplyIcon,
  StarIcon,
  BotIcon,
  CodeIcon,
  CpuIcon,
  FolderSyncIcon,
  GearIcon,
  ImageIcon,
  SearchIcon,
  SmileIcon,
  VideoIcon,
} from "../icons";
import ApprovalInlineBar from "../supervisor/ApprovalInlineBar";
import SubagentDrawer from "../supervisor/SubagentDrawer";
import SubagentRefPills from "../supervisor/SubagentRefPills";
import SupervisorConfigModal from "../supervisor/SupervisorConfigModal";
import SupervisorStepBar from "../supervisor/SupervisorStepBar";
import {
  hostRoleRank,
  isSubagentActive,
  isSupervisorUser,
} from "../supervisor/supervisorMeta";
import {
  aiContextChips,
  capReferencedMessages,
  cleanAiContext,
  deletePromptTemplate,
  extractMentionPrefix,
  extractSlashQuery,
  filterPendingAiItems,
  filterSlashItems,
  loadPromptTemplates,
  MAX_AI_REFERENCED_MESSAGES,
  MAX_CHAT_MESSAGE_CHARS,
  PERMISSION_OPTIONS,
  findConflictingSupervisorMentions,
  planAskSupervisorDraft,
  planPendingAiAction,
  planSummarizeSelectedDraft,
  removeExactMentions,
  renderTemplateBody,
  resolveDraftReplyTarget,
  resolveSlashReplacementRange,
  shouldClearReplyAfterSend,
  shouldClearSavedAiReplyForTarget,
  stripAutoMention,
  THINKING_OPTIONS,
  toDraftAiReplyTarget,
  upsertPromptTemplate,
  type PromptTemplate,
  type SlashCommandItem,
  type SupervisorReplyTargetRef,
} from "./aiComposer";

function fmtSize(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

/** 附件消息的 content 是服务端占位文本时不再重复渲染 */
function showText(m: MessageView): boolean {
  if (m.kind === "meeting" || m.kind === "system") return false;
  if (m.kind === "supervisor_approval" && m.supervisor_approval) return false;
  if (!m.attachment) return true;
  return (
    m.content !== "[图片]" &&
    m.content !== "[语音]" &&
    m.content !== `[文件] ${m.attachment.file_name}`
  );
}

/** 正在拉取初始历史页的会话（避免 StrictMode 双挂载/快速切换重复请求） */
const historyInflight = new Set<string>();

type EditSubmission = { id: string; content: string; expectedVersion: number; clientOpId: string };
export function prepareEditSubmission(previous: EditSubmission | null, id: string, text: string, expectedVersion: number): EditSubmission {
  const content = text.trim();
  if (!content || Array.from(content).length > 4000) throw new Error("消息需 1–4000 字");
  if (previous?.id === id && previous.content === content) return previous;
  return { id, content, expectedVersion, clientOpId: newClientId() };
}

/** 编辑结果归属：仅当组件 owner、编辑代次、目标消息、会话与账号代次全部未变时才收尾编辑态 */
export function ownsEditResult(
  submitted: { token: object | null; rev: number; messageId: string; convId: string; gen: number },
  live: { owner: object | null; rev: number; editingId: string | null; activeConv: string | null; gen: number },
): boolean {
  return (
    submitted.token != null &&
    submitted.token === live.owner &&
    submitted.rev === live.rev &&
    live.editingId === submitted.messageId &&
    submitted.gen === live.gen &&
    live.activeConv === submitted.convId
  );
}

/** 服务端明确拒绝的编辑结果：下一次提交必须是新 op；其余错误按“结果未确认”保留原 clientOpId 供幂等重试 */
export function editRejected(e: unknown): boolean {
  return e instanceof ApiError && [400, 403, 404, 409, 422].includes(e.status);
}

/** 快捷 emoji 表态集合 */
const QUICK_EMOJI = ["👍", "❤️", "😂", "😮", "😢", "🙏", "🎉", "🔥"];

/** 回复预览里非文本 kind 的占位摘要 */
function kindLabel(kind: string): string {
  if (kind === "image") return "[图片]";
  if (kind === "file") return "[文件]";
  if (kind === "audio") return "[语音]";
  if (kind === "poll") return "[投票]";
  if (kind === "chat_record") return "[聊天记录]";
  if (kind === "supervisor_approval") return "[权限审批]";
  return "";
}

/** 编辑窗口 15 分钟（客户端只用于隐藏入口，服务端按库时间强制判定） */
function withinEditWindow(m: MessageView): boolean {
  return Date.now() - new Date(m.created_at).getTime() < EDIT_WINDOW_MS;
}

/** MM2：菜单动作 → 图标（右键菜单、动作面板、预览工具栏共用） */
function menuIcon(action: MenuAction) {
  switch (action) {
    case "preview":
      return <EyeIcon />;
    case "reply":
      return <ReplyIcon />;
    case "copy":
      return <CopyIcon />;
    case "forward":
      return <ForwardIcon />;
    case "ask_supervisor":
      return <CpuIcon size={15} />;
    case "download":
      return <DownloadIcon />;
    case "multi":
      return <MultiSelectIcon />;
    case "recall":
      return <RecallIcon />;
    case "reaction":
      return <EmojiIcon />;
    case "edit":
      return <EditIcon />;
    case "pin":
      return <PinIcon />;
    case "favorite":
      return <StarIcon />;
  }
}

/** 图片气泡占位尺寸（V2 P2-1）：按原始宽高比预留，加载前不跳版；无尺寸回退 CSS 上限 */
function imgDim(att: AttachmentView): React.CSSProperties | undefined {
  if (att.width == null || att.height == null) return undefined;
  const d = imageBubbleSize(att.width, att.height);
  if (d.width === 0) return undefined;
  return { width: d.width, height: "auto", aspectRatio: `${att.width} / ${att.height}` };
}

export default function ChatView() {
  const s = useApp();
  // 输入框初值取当前会话草稿（组件重挂时不再闪空）
  const [text, setText] = useState(() => {
    const st = getState();
    return st.activeConv ? (st.drafts[st.activeConv]?.text ?? "") : "";
  });
  const [showInfo, setShowInfo] = useState(false);
  const [supDrawer, setSupDrawer] = useState<{
    open: boolean;
    tab: "subagents" | "brain" | "delegations";
    runId: string | null;
    hostId?: string | null;
    fallbackRef?: SubagentRefView | null;
    fallbackApproval?: SupervisorApprovalView | null;
  }>({
    open: false,
    tab: "subagents",
    runId: null,
  });
  const [showSupConfig, setShowSupConfig] = useState(false);
  const [loadingMore, setLoadingMore] = useState(false);
  const scrollRef = useRef<HTMLDivElement>(null);
  const stickBottom = useRef(true);
  const lastTypingSent = useRef(0);
  const fileInput = useRef<HTMLInputElement>(null);
  const chatView = useRef<HTMLElement>(null);
  const imgInput = useRef<HTMLInputElement>(null);
  const taRef = useRef<HTMLTextAreaElement>(null);
  const taSelectionRef = useRef<{ start: number; end: number } | null>(null);
  const syncTextareaSelection = (el?: HTMLTextAreaElement | null) => {
    const target = el ?? taRef.current;
    if (!target) return;
    taSelectionRef.current = {
      start: target.selectionStart ?? 0,
      end: target.selectionEnd ?? 0,
    };
  };
  const [showEmoji, setShowEmoji] = useState(false);
  const [showCode, setShowCode] = useState(false);
  const [codeLang, setCodeLang] = useState("ts");
  const [codeBody, setCodeBody] = useState("");
  const draftBeforeEdit = useRef(""); // 编辑态接管 composer 前的草稿
  const prevConv = useRef<string | null>(null); // 上一次渲染的会话（草稿归属判定）
  const [members, setMembers] = useState<MemberView[]>([]);
  const [ac, setAc] = useState<{ start: number; prefix: string } | null>(null);
  const [showSearch, setShowSearch] = useState(false);
  const [searchQ, setSearchQ] = useState("");
  const [searchRes, setSearchRes] = useState<MessageView[] | null>(null);
  const [flashId, setFlashId] = useState<string | null>(null);
  const [preview, setPreview] = useState<{
    att: AttachmentView;
    m: MessageView | null;
    /** MF2：从聊天记录查看页打开的附件（工具栏恰为 下载/转发/关闭） */
    rec?: { outerId: string; attachmentId: string };
  } | null>(null);
  const [stagedPreview, setStagedPreview] = useState<
    | { kind: "pending"; file: File; id: string }
    | { kind: "reuse"; reuse: DraftReuse }
    | null
  >(null);
  const [previewSeq, setPreviewSeq] = useState(0);
  const [previewCollapsed, setPreviewCollapsed] = useState(false);
  const [pendingFiles, setPendingFiles] = useState<File[]>([]);
  const pendingUploaded = useRef(new Map<File, AttachmentView>());
  const pendingUploadKeys = useRef(new Map<File, string>());
  const [sending, setSending] = useState(false);
  // 生命周期：emoji 选择器展开的消息 id、消息右键菜单、触屏动作面板、mutation 错误/忙碌
  const [emojiPick, setEmojiPick] = useState<string | null>(null);
  const [msgMenu, setMsgMenu] = useState<{ x: number; y: number; m: MessageView } | null>(null);
  const [sheet, setSheet] = useState<{ m: MessageView } | null>(null);
  // MM2：撤回后「重新编辑」暂存条目；复用附件 chip 的缩略图 objectURL
  // （按撤回附件 id 建表：chip 与复用发送的在飞乐观气泡共用，谁都不用了才回收）
  const [reedits, setReedits] = useState<ReeditEntry[]>([]);
  const [reuseUrls, setReuseUrls] = useState<Record<string, string>>({});
  const reuseUrlsRef = useRef<Record<string, string>>({});
  reuseUrlsRef.current = reuseUrls;
  // 轻量操作反馈（已复制/撤回提示等），自动消失
  const [hint, setHint] = useState<string | null>(null);
  const hintTimer = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    setSupDrawer({ open: false, tab: "subagents", runId: null });
    setShowSupConfig(false);
  }, [s.activeConv]);

  const activeConvObj = s.conversations.find((c) => c.id === s.activeConv) ?? null;
  const activeSupervisor = activeConvObj
    ? activeConvObj.kind === "dm" && activeConvObj.peer
      ? s.supervisors.find((x) => x.bot_user_id === activeConvObj.peer!.id) ?? null
      : members
          .map((m) => s.supervisors.find((x) => x.bot_user_id === m.user.id))
          .find((x): x is NonNullable<typeof x> => Boolean(x)) ?? null
    : null;
  const activeSupervisorHost = activeSupervisor
    ? s.acpHosts.find((h) => h.id === activeSupervisor.host_id) ?? null
    : activeConvObj?.kind === "dm" && activeConvObj.peer
      ? s.acpHosts.find((h) => h.supervisor?.bot_user_id === activeConvObj.peer!.id) ?? null
      : null;
  const isLocalSupDm = Boolean(activeConvObj && isLocalSupervisorDm(activeConvObj.id));
  const activeSupervisorTarget: { bot_user_id: string; username: string } | null = activeSupervisor
    ? { bot_user_id: activeSupervisor.bot_user_id, username: activeSupervisor.username }
    : activeConvObj?.kind === "dm" && activeConvObj.peer && isSupervisorUser(activeConvObj.peer)
      ? { bot_user_id: activeConvObj.peer.id, username: activeConvObj.peer.username }
      : (() => {
          const supMember = members.find((m) => isSupervisorUser(m.user))?.user;
          return supMember ? { bot_user_id: supMember.id, username: supMember.username } : null;
        })();
  const activeConvHasSupervisor = Boolean(
    activeConvObj &&
      (activeSupervisor ||
        (activeConvObj.kind === "dm" && isSupervisorUser(activeConvObj.peer)) ||
        members.some((m) => isSupervisorUser(m.user)) ||
        (s.messages[activeConvObj.id] ?? []).some(
          (m) => m.kind === "supervisor_approval" || (m.subagent_refs?.length ?? 0) > 0,
        )),
  );

  // 打开包含主管的会话时，刷新一次可见子代理摘要（本机走 SQLite IPC，远端在线走 RPC）
  useEffect(() => {
    if (!activeConvObj || !activeConvHasSupervisor) return;
    let alive = true;
    const hostId = activeSupervisor?.host_id ?? activeSupervisorHost?.id ?? null;
    if (hostId && isLocalAcpHost(hostId)) {
      void Promise.all([
        hostBridge.listSubagents(activeConvObj.id, 60).catch(() => []),
        hostBridge.listPendingReplies(activeConvObj.id).catch(() => []),
        hostBridge.listPendingApprovals(activeConvObj.id).catch(() => []),
      ]).then(([runs, replies, approvals]) => {
        if (!alive) return;
        setState((cur) => {
          const byId = new Map(cur.subagentRuns.map((r) => [r.id, r]));
          for (const r of runs) byId.set(r.id, r);
          const serverMsgs = cur.messages[activeConvObj.id] ?? [];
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
          return {
            subagentRuns: Array.from(byId.values()).sort(
              (a, b) => Date.parse(b.updated_at) - Date.parse(a.updated_at),
            ),
            localPendingReplies: { ...cur.localPendingReplies, [activeConvObj.id]: unsynced },
            localApprovals: { ...cur.localApprovals, [activeConvObj.id]: localOnlyApprs },
          };
        });
      });
    } else if (activeSupervisor && activeSupervisor.host_online) {
      void supervisors
        .listSubagents(activeSupervisor.bot_user_id, {
          conversationId: activeConvObj.id,
          limit: 40,
        })
        .then((res) => {
          if (!alive || !res.runs?.length) return;
          setState((cur) => {
            const byId = new Map(cur.subagentRuns.map((r) => [r.id, r]));
            for (const r of res.runs) byId.set(r.id, r);
            return {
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
  }, [activeConvObj?.id, activeConvHasSupervisor, activeSupervisor?.bot_user_id, activeSupervisor?.host_online, activeSupervisorHost?.id]);

  const handleResolveApproval = async (
    approval: SupervisorApprovalView,
    decision: ApprovalDecision,
  ) => {
    const serverId = approval.server_approval_id ?? (approval.host_id ? approval.id : null);
    const localHost = isLocalAcpHost(approval.host_id ?? activeSupervisor?.host_id ?? activeSupervisorHost?.id);
    if (s.wsReady && serverId && !serverId.startsWith("local:")) {
      try {
        const updated = await supervisors.resolveApproval(serverId, decision);
        setState((cur) =>
          applyApprovalUpdated(cur, approval.conversation_id, approval.message_id, updated),
        );
        return;
      } catch (e) {
        if (e instanceof ApiError && e.status === 409) {
          setHint("该审批已被其他端处理");
          return;
        }
        if (!localHost) throw e;
      }
    }
    if (localHost) {
      const updated = await hostBridge.resolveApprovalLocal({
        approvalId: approval.id,
        decision,
        decidedByName: s.me?.display_name,
      });
      setState((cur) =>
        applyApprovalUpdated(cur, approval.conversation_id, approval.message_id, updated),
      );
      return;
    }
    throw new Error("当前离线且非本机宿主，无法提交审批");
  };

  const [cancellingBrain, setCancellingBrain] = useState(false);
  // 按主管 bot_user_id 隔离项目与身份候选，切换主管/离线时不串数据
  const [starterSummaryBySup, setStarterSummaryBySup] = useState<
    Record<string, SupervisorSummaryView | null>
  >({});
  const activeSupervisorKey = activeSupervisor?.bot_user_id ?? null;
  const starterSummary = activeSupervisorKey ? (starterSummaryBySup[activeSupervisorKey] ?? null) : null;
  // 内联 AI 上下文条状态（随会话草稿持久化，切换会话自动保存/恢复）
  const [aiProjectId, setAiProjectId] = useState(() =>
    s.activeConv ? (getState().drafts[s.activeConv]?.ai?.project_id ?? "") : "",
  );
  const [aiIdentityId, setAiIdentityId] = useState(() =>
    s.activeConv ? (getState().drafts[s.activeConv]?.ai?.identity_id ?? "") : "",
  );
  const [aiModelOverride, setAiModelOverride] = useState(() =>
    s.activeConv ? (getState().drafts[s.activeConv]?.ai?.model_override ?? "") : "",
  );
  const [aiThinkingLevel, setAiThinkingLevel] = useState(() =>
    s.activeConv ? (getState().drafts[s.activeConv]?.ai?.thinking_level ?? "") : "",
  );
  const [aiPermissionPolicy, setAiPermissionPolicy] = useState<
    "" | "ask" | "auto_read" | "allow_all"
  >(() =>
    s.activeConv ? (getState().drafts[s.activeConv]?.ai?.permission_policy ?? "") : "",
  );
  const [aiRefMsgs, setAiRefMsgs] = useState<DraftAiRefMsg[]>(() =>
    s.activeConv ? (getState().drafts[s.activeConv]?.ai?.referenced_messages ?? []) : [],
  );
  const [pendingAiAction, setPendingAiAction] = useState<DraftAiPendingAction | null>(() =>
    s.activeConv ? (getState().drafts[s.activeConv]?.ai?.pending_action ?? null) : null,
  );
  // 群聊切换目标主管时，若草稿仍含手写的其他主管 @，显式提示用户选择保留或移除，绝不静默删改
  const [mentionConflictPrompt, setMentionConflictPrompt] = useState<{
    targetUsername: string;
    conflictingUsernames: string[];
  } | null>(null);
  // `/` 斜杠指令与模板库面板状态
  const [slash, setSlash] = useState<{ start: number; query: string } | null>(null);
  const [slashTab, setSlashTab] = useState<"templates" | "commands">("templates");
  const [slashIdx, setSlashIdx] = useState(0);
  const [showTemplates, setShowTemplates] = useState(false);
  const tplScope = { scope: serverScope(), userId: s.me?.id };
  const [templates, setTemplates] = useState<PromptTemplate[]>(() =>
    loadPromptTemplates({ scope: serverScope(), userId: getState().me?.id }),
  );
  const [editingTpl, setEditingTpl] = useState<{
    id?: string;
    title: string;
    command: string;
    description: string;
    body: string;
  } | null>(null);
  const aiProjectRef = useRef<HTMLSelectElement>(null);
  const aiModelRef = useRef<HTMLInputElement>(null);

  // 按服务器和账号隔离自定义模板：切换账号或服务器后重新加载
  useEffect(() => {
    setTemplates(loadPromptTemplates({ scope: serverScope(), userId: s.me?.id }));
  }, [s.me?.id]);

  // 切换会话时从草稿恢复结构化 AI 选择（项目/身份/模型/思考/权限/引用消息）
  useEffect(() => {
    const saved = s.activeConv ? getState().drafts[s.activeConv]?.ai : undefined;
    setAiProjectId(saved?.project_id ?? "");
    setAiIdentityId(saved?.identity_id ?? "");
    setAiModelOverride(saved?.model_override ?? "");
    setAiThinkingLevel(saved?.thinking_level ?? "");
    setAiPermissionPolicy(saved?.permission_policy ?? "");
    setAiRefMsgs(saved?.referenced_messages ?? []);
    setPendingAiAction(saved?.pending_action ?? null);
    setMentionConflictPrompt(null);
    setSlash(null);
    setShowTemplates(false);
    setEditingTpl(null);
  }, [s.activeConv]);

  useEffect(() => {
    setCancellingBrain(false);
  }, [activeConvObj?.id, activeConvObj ? s.supervisorActivity[activeConvObj.id]?.run_id : undefined]);

  useEffect(() => {
    if (!activeConvObj || !activeSupervisor) {
      return;
    }
    let cancelled = false;
    const supKey = activeSupervisor.bot_user_id;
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
          const agMap = new Map(s.localAgents.map((a) => [a.id, a]));
          setStarterSummaryBySup((cur) => ({
            ...cur,
            [supKey]: {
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
              agent_count: s.localAgents.length,
            },
          }));
        })
        .catch(() => {});
    } else if (activeSupervisor.host_online) {
      void supervisors
        .summary(activeSupervisor.bot_user_id)
        .then((sum) => {
          if (!cancelled) {
            setStarterSummaryBySup((cur) => ({ ...cur, [supKey]: sum }));
          }
        })
        .catch(() => {});
    } else {
      setStarterSummaryBySup((cur) => ({ ...cur, [supKey]: null }));
    }
    return () => {
      cancelled = true;
    };
  }, [
    activeConvObj?.id,
    activeConvObj?.kind,
    activeSupervisor?.bot_user_id,
    activeSupervisor?.host_id,
    activeSupervisor?.host_online,
    activeSupervisorHost?.id,
    s.localAgents,
    s.modelProfiles,
    s.subagentIdentities,
  ]);

  const handleCancelBrainRun = async (convId: string, runId?: string) => {
    if (cancellingBrain) return;
    setCancellingBrain(true);
    try {
      const localHost = isLocalAcpHost(activeSupervisor?.host_id ?? activeSupervisorHost?.id);
      if (localHost) {
        await hostBridge.cancelBrainRun({
          runId: runId ?? null,
          conversationId: convId,
          cancelSubagents: false,
          reason: "用户手动停止",
        });
      } else if (activeSupervisor) {
        await supervisors.cancelBrainRun(activeSupervisor.bot_user_id, {
          runId,
          conversationId: convId,
          cancelSubagents: false,
          reason: "用户手动停止",
        });
      }
      const runningSubs = s.subagentRuns.filter(
        (r) => r.conversation_id === convId && isSubagentActive(r.status),
      ).length;
      setHint(
        runningSubs > 0
          ? `已请求停止主管执行（仍有 ${runningSubs} 个子代理在运行，可在右侧「子代理」栏单独取消）`
          : "已请求停止主管执行",
      );
    } catch (e) {
      setMutErr(e instanceof Error ? e.message : "停止主管执行失败");
      setCancellingBrain(false);
    }
  };
  // 点按/右键手势追踪（触屏 tap → 动作面板；contextmenu 只对鼠标/笔放行）
  const tapStart = useRef<{ x: number; y: number; t: number; type: string } | null>(null);
  // pointerup 记下的完整手势，交给随后的 click 判定（开面板挪到 click 阶段——幽灵点击修复）
  const tapEnd = useRef<{ type: string; movedPx: number; pressMs: number } | null>(null);
  const lastPointer = useRef<{ type: string; ts: number }>({ type: "", ts: 0 });
  // 面板/菜单/预览的打开记录：仅触屏打开的浮层，GHOST_CLICK_MS 内到达的 click
  // 才按幽灵点击忽略；鼠标/笔打开的永不忽略（右键→快速点菜单项是正常操作）
  const sheetAt = useRef<OverlayOpen>({ at: 0, touch: false });
  const menuAt = useRef<OverlayOpen>({ at: 0, touch: false });
  const previewAt = useRef<OverlayOpen>({ at: 0, touch: false });
  const [mutErr, setMutErr] = useState<string | null>(null);
  // 发送（含上传附件）失败的服务端文案，显示在附件条处（V2 P2-1：413 配额提示走这里）
  const [sendErr, setSendErr] = useState<string | null>(null);
  const [mutBusy, setMutBusy] = useState(false);
  // 投票：创建弹窗开关 + 每条消息的操作 busy 态
  const [showPoll, setShowPoll] = useState(false);
  const [pollBusy, setPollBusy] = useState<Record<string, boolean>>({});
  // V2 P2-4 + MF2：转发弹窗——单条 / 多选批量 / 记录内附件条目（各自带幂等 op）
  const [fwdMsg, setFwdMsg] = useState<MessageView | null>(null);
  const [fwdBatch, setFwdBatch] = useState<{ mode: "separate" | "merged"; ids: string[] } | null>(null);
  const [fwdRecord, setFwdRecord] = useState<{ outerId: string; attachmentId: string; fileName: string } | null>(null);
  // MF2 多选模式（选中集只认服务端消息 id；作用域随 conv.id）
  const [ms, setMs] = useState<MultiSelect | null>(null);
  // MF2 聊天记录查看页（快照只活在组件 state；永不进全局 store/本地缓存/日志）
  const [recordView, setRecordView] = useState<RecordViewState | null>(null);
  // 批量/记录转发最近一次确认的载荷（网络错误后同 op 重试复用）
  const batchSub = useRef<BatchPayload | null>(null);
  const recSub = useRef<{ outerId: string; attachmentId: string; targets: string[]; op: string } | null>(null);
  // Esc/返回键层栈要读到最新 recordView（effect 闭包会滞后一次渲染）
  const rvRef = useRef<RecordViewState | null>(null);
  rvRef.current = recordView;
  const [pins, setPins] = useState<PinEntry[]>([]);
  const pinnedIds = new Set(pins.map((p) => p.message.id));
  const pinsRequest = useRef(0);
  const [meetingBase, setMeetingBase] = useState("");
  const gen = session();
  const viewOwner = useRef<object | null>(null);
  const mutation = useRef<object | null>(null);
  const editSubmission = useRef<EditSubmission | null>(null);
  const draftRevision = useRef(0);
  const jumpRequest = useRef(0);

  const conv = s.conversations.find((c) => c.id === s.activeConv) ?? null;
  const msgs = conv ? (s.messages[conv.id] ?? []) : [];
  const hasMore = conv ? (s.hasMore[conv.id] ?? false) : false;
  // MF2：多选态只在本会话生效；recordView 的最外层消息（撤回监听、附件转发的 outerId）
  const msMode = !!ms && !!conv && ms.convId === conv.id;
  const readonly = !!conv && isReadonlyDm(conv, s);
  const fileDropBlocked = !!(readonly || msMode || s.editingMessage);
  const recordDead = (outerId: string) => !!msgs.find((x) => x.id === outerId)?.deleted_at;
  const current = (token: object | null) => token != null && token === viewOwner.current && gen === session() && getState().activeConv === conv?.id;

  // 群聊拉成员列表（@补全用）
  useEffect(() => {
    const token = {};
    viewOwner.current = token;
    setMembers([]);
    if (conv?.kind === "group") {
      convs
        .detail(conv.id)
        .then((d) => { if (current(token)) setMembers(d.members); })
        .catch(() => { if (current(token)) setMembers([]); });
    }
    setAc(null);
    setShowSearch(false);
    setSearchRes(null);
    setFlashId(null);
    setEmojiPick(null);
    setMsgMenu(null);
    setSheet(null);
    setMutErr(null);
    // MF2：会话切换即退出多选并丢弃选中集；覆盖层（查看页/预览/转发弹窗）一并关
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
    // 待发附件属于旧会话，不能带到新会话里发出去。清掉未关联上传，避免旧会话切换后占配额。
    void Promise.allSettled(
      [...pendingUploaded.current.values()].map((attachment) => files.removeUnsent(attachment.id)),
    );
    pendingUploaded.current.clear();
    pendingUploadKeys.current.clear();
    setPendingFiles([]);
    setSendErr(null);
    // 切换会话：在途 mutation 回调失权（owner token 已换），忙碌态与编辑代次一并复位
    mutation.current = null;
    draftRevision.current++;
    setMutBusy(false);
    // V2 P1-3：旧会话草稿落库。编辑态中输入框是被编辑内容，真草稿在 draftBeforeEdit
    if (prevConv.current != null && prevConv.current !== conv?.id) {
      setDraft(prevConv.current, getState().editingMessage ? draftBeforeEdit.current : text);
      draftBeforeEdit.current = "";
    }
    prevConv.current = conv?.id ?? null;
    // 切换会话时退出编辑态，并从目标会话草稿恢复持久化的「回复主管」目标（避免超限依赖回复时切走丢失）
    const savedReply = conv ? getState().drafts[conv.id]?.ai?.reply_to : undefined;
    const restoredReply =
      conv && savedReply
        ? resolveDraftReplyTarget(savedReply, getState().messages[conv.id] ?? [])
        : null;
    setState({ replyingTo: restoredReply, editingMessage: null });
    setShowEmoji(false);
    setShowCode(false);
    setText(conv ? (getState().drafts[conv.id]?.text ?? "") : "");
  }, [conv?.id]);

  // 只认最后一次请求，换会话后旧会话的响应作废
  const loadPins = (convId: string) => {
    const req = ++pinsRequest.current;
    convs
      .pins(convId)
      .then((rows) => {
        if (req === pinsRequest.current) setPins(rows);
      })
      .catch(() => {
        if (req === pinsRequest.current) setPins([]);
      });
  };

  // 打开会话，以及收到 pins_updated 时，刷新置顶列表与菜单状态
  useEffect(() => {
    if (!conv) return;
    setPins([]);
    loadPins(conv.id);
    const onPins = (e: Event) => {
      if ((e as CustomEvent<string>).detail === conv.id) loadPins(conv.id);
    };
    window.addEventListener("chat:pins", onPins);
    return () => {
      pinsRequest.current++;
      window.removeEventListener("chat:pins", onPins);
    };
  }, [conv?.id]);

  // ===== MM2：重新编辑暂存 =====
  // 打开会话时装载本账号在本服务器的暂存；每 30s 扫一遍把超过 15 分钟的剔除；
  // 登出时清掉（servers.removeServerData 按 chat_reedit: 键前缀兜底）。
  useEffect(() => {
    const meId = getState().me?.id;
    const reload = () =>
      setReedits(meId ? readReedits(localStorage, serverScope(), meId) : []);
    reload();
    const tick = setInterval(reload, 30_000);
    const onLogout = () => {
      void Promise.allSettled(
        [...pendingUploaded.current.values()].map((attachment) => files.removeUnsent(attachment.id)),
      );
      pendingUploaded.current.clear();
      pendingUploadKeys.current.clear();
      setPendingFiles([]);
      setReedits([]);
      // MF2：登出/服务端切换丢弃多选与查看页；返回键层栈兜底清空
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
  }, [conv?.id]);

  // MM2：复用发送被拒 → ws.ts 把文字退回草稿后发事件，这里把 composer 文本同步回来
  useEffect(() => {
    const onRestore = (e: Event) => {
      const { convId } = (e as CustomEvent<{ convId: string }>).detail;
      if (conv?.id === convId) {
        setText(getState().drafts[convId]?.text ?? "");
      }
    };
    window.addEventListener("chat:composer-restore", onRestore);
    return () => window.removeEventListener("chat:composer-restore", onRestore);
  }, [conv?.id]);

  // MM2：消息变墓碑时关掉开着的菜单/面板/预览（预览开着则补一条提示）
  useEffect(() => {
    const becameTombstone = (id: string | null | undefined) =>
      !!id && !!msgs.find((m) => m.id === id && isTombstone(m));
    if (msgMenu && becameTombstone(msgMenu.m.id)) setMsgMenu(null);
    if (sheet && becameTombstone(sheet.m.id)) setSheet(null);
    if (preview?.m && becameTombstone(preview.m.id)) {
      setPreview(null);
      showHint("该消息已被撤回");
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [msgs]);

  // Esc 关闭触屏动作面板（MM2 fix3）：捕获阶段拦截，composer 的 Esc 不再连发；
  // 右键菜单同款逻辑在 CtxMenu 内部。
  useEffect(() => {
    if (!sheet) return;
    const onKey = (e: KeyboardEvent) => escClose(e, () => setSheet(null));
    document.addEventListener("keydown", onKey, true);
    return () => document.removeEventListener("keydown", onKey, true);
  }, [sheet]);

  // MM2：复用 chip 的缩略图走鉴权的 /recalled → objectURL，存进 reuseUrls 表。
  // 只取图片 kind：file 的 ?thumb=1 回退原件全文（白拉一个大 blob，chip 也用不上）。
  const reuse = conv ? s.drafts[conv.id]?.reuse : undefined;
  const reuseId = reuse?.attachment_id ?? null;
  useEffect(() => {
    if (!reuse || reuse.expired || !reuseId || reuse.kind !== "image" || !serverSupportsRecall()) {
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
        // 过期/被删：chip 标「附件已过期」，不再重试
        if (alive) setDraftReuse(conv!.id, { ...reuse, expired: true });
      });
    return () => {
      alive = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [reuseId, reuse?.expired]);

  // objectURL 回收：仅当「未过期 chip」与「引用它的在飞乐观气泡」都不存在时
  // 才 revoke（chip 可能在复用发送在途时被摘掉，URL 要给气泡续命到 ack/拒收）。
  // 组件卸载时无条件全收。
  useEffect(() => {
    const inUse = new Set<string>();
    for (const d of Object.values(s.drafts)) {
      if (d.reuse && !d.reuse.expired) inUse.add(d.reuse.attachment_id);
    }
    for (const list of Object.values(s.messages)) {
      for (const m of list) {
        const a = m.attachment;
        if (a?.recalled && m.id.startsWith("client:")) inUse.add(a.id);
      }
    }
    setReuseUrls((cur) => {
      const dead = Object.keys(cur).filter((id) => !inUse.has(id));
      if (dead.length === 0) return cur;
      for (const id of dead) URL.revokeObjectURL(cur[id]);
      const next = { ...cur };
      for (const id of dead) delete next[id];
      return next;
    });
  }, [s.drafts, s.messages]);
  useEffect(
    () => () => {
      for (const u of Object.values(reuseUrlsRef.current)) URL.revokeObjectURL(u);
    },
    [],
  );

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

  // 打开会话 → 拉历史（P1-11：每会话至少一次；实时缓存非空也要拉，按 id 合并不覆盖）
  useEffect(() => {
    if (!conv) return;
    setShowInfo(false);
    if (getState().historyLoaded[conv.id] || historyInflight.has(conv.id)) return;
    historyInflight.add(conv.id);
    convs
      .messages(conv.id, { limit: 50 })
      .then((p) =>
        setState((st) => {
          const merged = p.messages.reduce(
            (l, m) => upsertMessage(l, m),
            st.messages[conv.id] ?? [],
          );
          return {
            messages: { ...st.messages, [conv.id]: merged },
            hasMore: { ...st.hasMore, [conv.id]: (merged[0]?.seq ?? 1) > 1 },
            historyLoaded: { ...st.historyLoaded, [conv.id]: true },
          };
        }),
      )
      .catch(console.warn)
      .finally(() => historyInflight.delete(conv.id));
  }, [conv?.id]);

  // 新消息 / 主管步骤条 / 审批条 / 输入态出现时滚到底（若本来就在底部）
  const activeStep = conv ? s.supervisorActivity[conv.id] : undefined;
  const localApprovalCount = conv ? (s.localApprovals[conv.id]?.length ?? 0) : 0;
  const typingTs = conv ? s.typing[conv.id]?.ts : undefined;
  useEffect(() => {
    if (stickBottom.current && scrollRef.current) {
      scrollRef.current.scrollTop = scrollRef.current.scrollHeight;
    }
  }, [
    msgs.length,
    conv?.id,
    activeStep?.ts,
    activeStep?.phase,
    activeStep?.label,
    activeStep?.is_error,
    localApprovalCount,
    typingTs,
  ]);

  // V2 P3-1：消费全局搜索跳转 —— 会话打开后定位并闪烁目标消息，随后清空
  useEffect(() => {
    const pj = s.pendingJump;
    if (!pj || !conv || pj.convId !== conv.id) return;
    setState({ pendingJump: null });
    void jumpToRef(pj.messageId, pj.seq);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [s.pendingJump, conv?.id]);

  // ===== MF2：多选模式 / 批量转发 / 聊天记录查看页 =====

  // 选中集收编：消息列表变化（WS 撤回/删除）后把已变墓碑/消失的选中剔除；
  // 不在已加载窗口的 id 保留（可能分页还没拉到）
  useEffect(() => {
    setMs((cur) => (cur && conv && cur.convId === conv.id ? pruneSelection(cur, msgs) : cur));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [msgs, conv?.id]);

  // 记录查看页：打开时恰好一次 GET /record；外层消息被撤回 → 「聊天记录不可用」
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
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [recordView?.outerId, recordView?.loading]);

  // WS 撤回外层消息：查看页换成不可用；若正在看其中附件（preview.rec 同 outerId）先关掉
  useEffect(() => {
    if (recordView && recordDead(recordView.outerId)) {
      setRecordView((cur) => (cur ? { ...cur, loading: false, error: true } : cur));
      setPreview((cur) => (cur?.rec && cur.rec.outerId === recordView.outerId ? null : cur));
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [msgs, recordView]);

  // Android 返回键层栈（顺序由下往上：多选 → 记录查看 → 预览 → 转发弹窗）
  useEffect(() => (msMode ? pushBackLayer(() => setMs(null)) : undefined), [msMode]);
  useEffect(() => {
    if (!recordView) return;
    let unreg: (() => void) | undefined;
    const popOrClose = () => {
      const cur = rvRef.current;
      if (!cur) return;
      if (cur.levels.length > 1) {
        // 弹一层后查看页仍开着：本次 back 已消费注册项，重新占栈顶
        setRecordView({ ...cur, levels: cur.levels.slice(0, -1) });
        unreg = pushBackLayer(popOrClose);
      } else {
        setRecordView(null);
      }
    };
    unreg = pushBackLayer(popOrClose);
    return () => unreg?.();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [recordView != null]);
  const anyPreviewOpen = Boolean(preview || stagedPreview);
  const previewBlocksBack = anyPreviewOpen && !previewCollapsed;
  const closeAllPreview = () => {
    setPreview(null);
    setStagedPreview(null);
    setPreviewCollapsed(false);
  };
  useEffect(
    () => (previewBlocksBack ? pushBackLayer(closeAllPreview) : undefined),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [previewBlocksBack],
  );
  const fwdOpen = !!(fwdMsg || fwdBatch || fwdRecord);
  useEffect(
    () =>
      fwdOpen
        ? pushBackLayer(() => {
            setFwdMsg(null);
            setFwdBatch(null);
            setFwdRecord(null);
          })
        : undefined,
    [fwdOpen],
  );

  // Esc 编排（document 捕获阶段）：ForwardModal → 查看器/预览 → 记录查看页(逐层) → 多选。
  // 右键菜单/动作面板各自挂了捕获 Esc（escClose + stopPropagation），这里让路；
  // composer 的 Esc 在 textarea 目标阶段，捕获拦截后事件不下沉，不会连发。
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      if (msgMenu || sheet) return; // 浮层自己的 Esc 处理器负责
      const closeTop = fwdMsg || fwdBatch || fwdRecord
        ? () => {
            setFwdMsg(null);
            setFwdBatch(null);
            setFwdRecord(null);
          }
        : previewBlocksBack
          ? closeAllPreview
          : recordView
            ? () =>
                setRecordView((cur) =>
                  cur && cur.levels.length > 1
                    ? { ...cur, levels: cur.levels.slice(0, -1) }
                    : null,
                )
            : msMode
              ? () => setMs(null)
              : null;
      if (closeTop) escClose(e, closeTop);
    };
    document.addEventListener("keydown", onKey, true);
    return () => document.removeEventListener("keydown", onKey, true);
  });

  const addPending = (list: Iterable<File>) => {
    const picked = Array.from(list);
    setPendingFiles((p) => [...p, ...picked]);
  };

  useEffect(() => {
    if (!conv || !isLinuxDesktop()) return;
    let disposed = false;
    const stillActive = () => !disposed && gen === session() && getState().activeConv === conv.id;
    const subscription = listenForNativeDrops(async (paths, target) => {
      if (!stillActive()) return;
      if (!chatView.current?.contains(target)) return;
      const localPaths = paths.filter((path) => path.startsWith("/"));
      if (!localPaths.length) {
        const input = taRef.current;
        const path = paths.find((path) => /^https?:\/\//i.test(path));
        if (!path || !input || target !== input || input.disabled || input.readOnly) return;
        const link = await takeNativeDropLink(path).catch(() => null);
        if (!link || !stillActive() || input !== taRef.current || input.disabled || input.readOnly) return;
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
      if (picked.length) addPending(picked);
    });
    void subscription.catch(() => {});
    return () => {
      disposed = true;
      void subscription.then((unlisten) => unlisten()).catch(() => {});
    };
  }, [conv?.id, fileDropBlocked, gen]);

  if (!conv) {
    return (
      <main className="chat-view empty">
        <EmptyState title="选择一个会话开始聊天" detail="从左侧列表打开会话，或去联系人发起聊天" testId="chat-empty" />
      </main>
    );
  }

  const title = convTitle(conv, s.me?.id);
  const peerOnline = conv.kind === "dm" && conv.peer ? !!s.online[conv.peer.id] : false;
  const typing = s.typing[conv.id];
  const typingFresh = typing && Date.now() - typing.ts < 5000;

  // 生命周期入口可见性（服务端在锁内二次校验；这里只做 UI 层收敛）
  // —— 以下谓词服务已下线功能（feature flag 关闭），代码路径保留 ——
  const canEditMsg = (m: MessageView) =>
    !m.id.startsWith("client:") &&
    !m.deleted_at &&
    isOwnMessage(m, s.me?.id) &&
    m.kind === "text" &&
    withinEditWindow(m);
  const canActMsg = (m: MessageView) =>
    !m.id.startsWith("client:") && !m.deleted_at && !readonly && m.kind !== "system";
  // V2 P2-4 转发/收藏入口：非乐观消息、非墓碑、非投票。只读会话仍允许（
  // 成员读得到就能转出去；目标侧权限由服务端逐条判定）
  const canForwardMsg = (m: MessageView) =>
    !m.id.startsWith("client:") && !m.deleted_at && m.kind !== "poll" && m.kind !== "system";
  // 投票可置顶；已删除、乐观消息、只读会话不显示入口
  const canPinMsg = (m: MessageView) => canActMsg(m);

  // ===== MM2：菜单上下文 / 动作分发 =====

  const showHint = (t: string) => {
    setHint(t);
    if (hintTimer.current) clearTimeout(hintTimer.current);
    hintTimer.current = setTimeout(() => setHint(null), 1800);
  };

  const menuCtx = (): MenuCtx => ({
    meId: s.me?.id,
    myRole:
      conv.kind === "group" && conv.owner_id === s.me?.id ? "owner" : undefined,
    convType: conv.kind,
    now: Date.now(),
    readOnly: !!readonly,
    serverSupportsRecall: serverSupportsRecall(),
    hasSupervisor: activeConvHasSupervisor,
  });

  const itemsFor = (m: MessageView): MenuItem[] =>
    menuItems(m, { ...menuCtx(), pinned: pinnedIds.has(m.id) });

  const doCopy = async (m: MessageView) => {
    showHint((await copyPlainText(copyTextFor(m))) ? "已复制" : "复制失败");
  };

  const openMenu = (m: MessageView, x: number, y: number) => {
    if (itemsFor(m).length === 0) return; // 墓碑/乐观消息没有菜单
    setSheet(null);
    // contextmenu 已对 touch 源放行屏蔽，这里照常记录来源（恒为非 touch）
    menuAt.current = { at: Date.now(), touch: lastPointer.current.type === "touch" };
    setMsgMenu({ x, y, m });
  };

  const openSheet = (m: MessageView) => {
    if (itemsFor(m).length === 0) return;
    setMsgMenu(null);
    // 动作面板只由触屏点按打开（shouldOpenMenuOnClick 要求 pointerType==="touch"）
    sheetAt.current = { at: Date.now(), touch: true };
    setSheet({ m });
  };

  /**
   * 撤回（MM1 POST /recall；旧服务端自动退 DELETE）。
   * 我的消息：先留本地原文（re-edit 暂存），失败立刻删掉，不留没撤回成功的明文；
   * 成功后用响应里的 recalled_attachment_id 补记，给「复用附件」chip 用。
   */
  const doRecall = async (m: MessageView) => {
    setMsgMenu(null);
    setSheet(null);
    if (mutBusy) return;
    if (!(await confirmDialog("撤回这条消息？所有人将看到“消息已撤回”", { danger: true }))) return;
    const mine = m.sender_id === s.me?.id;
    const meId = s.me?.id;
    const canReedit =
      mine &&
      !!meId &&
      serverSupportsRecall() && // 旧服务端撤回=纯删除，没有 re-edit/复用
      (m.kind === "text" || !!m.attachment) &&
      m.kind !== "poll" &&
      m.kind !== "audio";
    if (canReedit && meId) {
      saveReedit(localStorage, serverScope(), meId, {
        conversation_id: conv.id,
        message_id: m.id,
        // 附件消息的 content 是服务端占位（[图片]/[文件] 名/[语音]），不是用户文本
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
      // 撤回没发生：不留原文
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
  };

  /** 「重新编辑」：原文回填 composer；带过附件则挂「复用附件」chip。用过即删。 */
  const reeditMsg = async (entry: ReeditEntry) => {
    const meId = s.me?.id;
    if (!meId) return;
    removeReedit(localStorage, serverScope(), meId, entry.message_id);
    setReedits(readReedits(localStorage, serverScope(), meId));
    if (entry.conversation_id !== conv.id) return;
    // 附件消息的暂存正文是 ""（占位非用户文本）：不动 composer，只恢复 chip
    if (entry.text) {
      let next = text;
      if (next) {
        next = (await confirmDialog("替换当前输入？"))
          ? entry.text
          : `${next}\n${entry.text}`;
      } else {
        next = entry.text;
      }
      setText(next);
      setDraft(conv.id, next);
    }
    // 附件原件还在 TTL 内 → chip；旧服务端没有 /recalled，chip 不出现
    const rid = entry.recalled_attachment_id;
    if (entry.attachment && rid && serverSupportsRecall()) {
      const chip: DraftReuse = {
        attachment_id: rid,
        file_name: entry.attachment.file_name,
        mime: entry.attachment.mime,
        size: entry.attachment.size,
        kind: entry.attachment.kind,
        conversation_id: conv.id,
      };
      setDraftReuse(conv.id, chip);
    }
    taRef.current?.focus();
  };

  // ---------- 手势：右键菜单（鼠标/笔）+ 触屏点按（动作面板） ----------
  const onBubblePointerDown = (e: React.PointerEvent) => {
    lastPointer.current = { type: e.pointerType ?? "", ts: Date.now() };
    tapStart.current = { x: e.clientX, y: e.clientY, t: Date.now(), type: e.pointerType ?? "" };
    tapEnd.current = null; // 新手势开始：作废上一条没等到 click 的记录
  };

  const onMsgContextMenu = (m: MessageView) => (e: React.MouseEvent) => {
    e.preventDefault();
    e.stopPropagation();
    if (msMode) return; // MF2：多选模式下不开菜单（点击已被行级捕获改成勾选切换）
    // Android WebView 长按也发 contextmenu；源指针是 touch 时让给系统文本选择
    if (!shouldOpenMenuOnContextMenu(lastPointer.current.type)) return;
    openMenu(m, e.clientX, e.clientY);
  };

  const onBubblePointerUp = (e: React.PointerEvent) => {
    const st = tapStart.current;
    tapStart.current = null;
    if (!st) return;
    // 只记手势，不开面板：随后到来的 click 才判定（pointerup 开面板会让
    // 兼容 click 落到刚渲染的面板项上，触发随机动作——Android WebView 幽灵点击）
    tapEnd.current = {
      type: st.type,
      movedPx: Math.hypot(e.clientX - st.x, e.clientY - st.y),
      pressMs: Date.now() - st.t,
    };
  };

  const onBubbleClick = (m: MessageView) => (e: React.MouseEvent) => {
    const tap = tapEnd.current;
    tapEnd.current = null;
    if (msMode) return; // MF2：多选模式点按只切勾选（行级捕获已做），不弹动作面板
    if (!tap || tap.type !== "touch") return; // 点按规则只对触摸生效；鼠标单击照旧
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
  };

  /** 菜单/面板/预览工具栏共用：按 action 分发到具体动作 */
  const runMenuAction = (m: MessageView, action: MenuAction) => {
    setMsgMenu(null);
    setSheet(null);
    switch (action) {
      case "preview":
        if (m.attachment) openPreview(m.attachment, m);
        break;
      case "reply":
        startReply(m);
        break;
      case "copy":
        void doCopy(m);
        break;
      case "forward":
        setFwdMsg(m);
        break;
      case "ask_supervisor":
        askSupervisorAbout(m);
        break;
      case "download":
        if (m.attachment) void saveAttachment(m.attachment);
        break;
      case "multi":
        onEnterMultiSelect(m); // MM3 占位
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
  };

  // ===== MF2：多选模式入口/切换 =====

  /** 消息菜单「多选」→ 进模式并预选该条（投票等不可选条目只进模式） */
  const onEnterMultiSelect = (m: MessageView) => {
    if (!conv) return;
    setMsgMenu(null);
    setSheet(null);
    setMs(enterMultiSelect(conv.id, m));
  };

  /** 多选模式：点行任意位置切换勾选（含卡片/⋯/链接——行级捕获已拦掉内层动作） */
  const toggleMs = (m: MessageView) => {
    const cur = ms;
    if (!cur || cur.convId !== conv.id) return;
    const r = toggleSelect(cur, m);
    if (r.toast) showHint(r.toast);
    setMs(r.next);
  };

  const exitMultiSelect = () => setMs(null);

  // ===== MF2：批量转发（forward-batch；旧服务端逐条兜底） =====

  const openBatchForward = (mode: "separate" | "merged") => {
    if (!msMode || !ms || ms.ids.size === 0) return;
    const ids = orderedSelectedIds(ms, msgs); // seq（气泡）序
    if (ids.length === 0) return;
    setFwdBatch({ mode, ids });
  };

  /** 弹窗确认 → 载荷（op 复用由 prepareBatchSubmission 按参数判同）→ 执行 */
  const submitBatchForward = async (mode: "separate" | "merged", ids: string[], targets: string[]) => {
    if (!conv) return;
    const p = prepareBatchSubmission(batchSub.current, conv.id, ids, targets, mode);
    batchSub.current = p;
    await runBatchForward(p);
  };

  const runBatchForward = async (p: BatchPayload): Promise<void> => {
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
      // MF2-C5：至少一个目标成功才退出多选；全败保留选中。
      // 已落定：清掉载荷，下一次「同样的选择再发一次」拿新 op（不命中服务端幂等去重）
      if (t.ok >= 1) {
        setMs(null);
        batchSub.current = null;
      }
    } catch (e) {
      if (isOldServerUnsupported(e)) {
        await runBatchFallback(p);
        batchSub.current = null; // 兜底路径已完结
      } else if (e instanceof ApiError) {
        // 整单拒绝（400 等：没有可转发/嵌套过深/太大/超上限）：服务端文案原样展示，保留选中
        pushToast({ title: "转发失败", text: e.message || "转发失败" });
        // 明确拒绝 → 下次提交是新 op；网络/5xx 未确认 → 保留 op 供重试
        if ([400, 403, 404, 409, 422].includes(e.status)) batchSub.current = null;
      } else {
        // 结果未确认（网络错误/超时无 HTTP 响应）：toast 重试按钮用同一 client_op_id 重发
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
  };

  /** 旧服务端兜底（MF2-C6）：merged 直接提示；separate 逐条单转（≤20 条、首个失败即止） */
  const runBatchFallback = async (p: BatchPayload) => {
    if (p.mode === "merged") {
      pushToast({ title: "转发", text: FALLBACK_MERGED_TOAST });
      return;
    }
    let sent = 0;
    for (const id of p.message_ids.slice(0, FALLBACK_SEPARATE_CAP)) {
      try {
        // 单转幂等键 fwd:{op}:{target} 不含源消息 id——每条必须新 op
        const r = await msgsApi.forward(id, p.targets, newClientId());
        const oks = r.results.filter((x) => x.ok && x.message);
        for (const x of oks) setState((st) => applyLiveMessage(st, x.message!));
        if (r.results.some((x) => x.ok)) sent++;
      } catch {
        break; // 首个 4xx/网络错误停手，不放大失败
      }
    }
    pushToast({ title: "转发", text: fallbackSeparateToast(sent, p.message_ids.length) });
    if (sent > 0) setMs(null);
  };

  // ===== MF2：记录内附件条目转发（POST /messages/{outerId}/forward + record_attachment_id） =====

  const submitRecordForward = async (outerId: string, attachmentId: string, targets: string[]) => {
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
  };

  const runRecordForward = async (p: { outerId: string; attachmentId: string; targets: string[]; op: string }) => {
    try {
      const resp = await msgsApi.forward(p.outerId, p.targets, p.op, {
        recordAttachmentId: p.attachmentId,
      });
      const oks = resp.results.filter((r) => r.ok && r.message);
      for (const r of oks) setState((st) => applyLiveMessage(st, r.message!));
      pushToast({ title: "转发", text: forwardRespToast(resp).text });
      if (oks.length > 0) recSub.current = null; // 同上：落定后下次同参换新 op
    } catch (e) {
      if (e instanceof ApiError) {
        // 400/404：服务端文案原样（附件不存在/记录不可用/参数错误）
        pushToast({ title: "转发失败", text: e.message || "转发失败" });
        recSub.current = null; // 明确拒绝 → 下次是新提交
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
  };

  // ===== MF2：聊天记录查看页 =====

  const openRecord = (m: MessageView) => {
    setMsgMenu(null);
    setSheet(null);
    setRecordView({ outerId: m.id, levels: [], loading: true, error: false });
  };

  const pushRecordLevel = (rec: ChatRecord) =>
    setRecordView((cur) =>
      cur ? { ...cur, levels: [...cur.levels, { title: rec.title, items: rec.items }] } : cur,
    );

  const popRecordLevel = () =>
    setRecordView((cur) =>
      cur && cur.levels.length > 1 ? { ...cur, levels: cur.levels.slice(0, -1) } : null,
    );

  /** 记录内附件 → 查看器/预览（带记录上下文：工具栏恰为 下载/转发/关闭） */
  const openRecordPreview = (att: AttachmentView) => {
    const outerId = rvRef.current?.outerId;
    if (!outerId) return;
    openPreview(att, undefined, { outerId, attachmentId: att.id });
  };

  const unpinMsg = async (messageId: string) => {
    await convs.unpin(conv.id, messageId);
    setPins((rows) => rows.filter((p) => p.message.id !== messageId));
  };

  const doPin = async (m: MessageView) => {
    setMsgMenu(null);
    setMutErr(null);
    const pinned = pinnedIds.has(m.id);
    try {
      if (pinned) await unpinMsg(m.id);
      else {
        await convs.pin(conv.id, m.id);
        loadPins(conv.id);
      }
    } catch (e) {
      setMutErr(e instanceof Error ? e.message : "置顶失败");
    }
  };

  const startMeeting = async () => {
    if (!meetingBase || readonly) return;
    if (!(await confirmDialog("发起视频会议？将在本会话发送一条会议卡片。", { okText: "发起" })))
      return;
    sendMeeting(conv.id, meetingUrl(meetingBase));
  };

  const onScroll = () => {
    const el = scrollRef.current;
    if (!el) return;
    stickBottom.current = el.scrollHeight - el.scrollTop - el.clientHeight < 60;
    if (el.scrollTop < 40 && hasMore && !loadingMore) loadMore();
  };

  const loadMore = async () => {
    if (!conv) return;
    const first = (getState().messages[conv.id] ?? [])[0];
    if (!first) return;
    setLoadingMore(true);
    try {
      const p = await convs.messages(conv.id, { before_seq: first.seq, limit: 50 });
      setState((st) => ({
        messages: {
          ...st.messages,
          [conv.id]: prependMessages(st.messages[conv.id] ?? [], p.messages),
        },
        hasMore: { ...st.hasMore, [conv.id]: p.has_more },
      }));
      // 保持视口不跳
      const el = scrollRef.current;
      if (el) requestAnimationFrame(() => (el.scrollTop += 1));
    } finally {
      setLoadingMore(false);
    }
  };

  // ---------- 生命周期动作 ----------

  const restoreDraftReplyForConv = (convId: string): MessageView | null => {
    const savedReply = getState().drafts[convId]?.ai?.reply_to;
    return savedReply
      ? resolveDraftReplyTarget(savedReply, getState().messages[convId] ?? [])
      : null;
  };

  const clearReplyTarget = () => {
    setState({ replyingTo: null });
    patchDraftAi(conv.id, { reply_to: undefined });
  };

  const startReply = (m: MessageView) => {
    setState({ replyingTo: m, editingMessage: null });
    patchDraftAi(conv.id, { reply_to: undefined });
    setMutErr(null);
    taRef.current?.focus();
  };

  const startEdit = (m: MessageView) => {
    draftRevision.current++; // 新编辑态：在途的旧编辑回调一律作废
    draftBeforeEdit.current = text; // 暂存草稿，取消/保存后还原
    setState({ editingMessage: m, replyingTo: null });
    setText(m.content);
    setMutErr(null);
    taRef.current?.focus();
  };

  const cancelEdit = () => {
    draftRevision.current++;
    setState({ editingMessage: null, replyingTo: restoreDraftReplyForConv(conv.id) });
    setText(draftBeforeEdit.current);
    draftBeforeEdit.current = "";
    setMutErr(null);
  };

  /** 编辑提交：REST + expected_version；结果未确认的重试复用同一 client_op_id 幂等回放，
   * 409 说明期间被别人（另一设备）改过。回调先判归属：取消/改编辑另一条/换会话或账号后不碰编辑态与草稿。 */
  const submitEdit = async () => {
    const em = s.editingMessage;
    const t = text.trim();
    const token = viewOwner.current;
    const rev = draftRevision.current;
    if (!em || !t || mutBusy || mutation.current != null || !current(token)) return;
    let payload: EditSubmission;
    try {
      payload = prepareEditSubmission(editSubmission.current, em.id, t, em.edit_version ?? 0);
    } catch (e) {
      setMutErr(e instanceof Error ? e.message : "编辑失败");
      return;
    }
    editSubmission.current = payload;
    mutation.current = token;
    setMutBusy(true);
    setMutErr(null);
    const mine = () =>
      ownsEditResult(
        { token, rev, messageId: em.id, convId: conv.id, gen },
        {
          owner: viewOwner.current,
          rev: draftRevision.current,
          editingId: getState().editingMessage?.id ?? null,
          activeConv: getState().activeConv,
          gen: session(),
        },
      );
    try {
      const updated = await msgsApi.edit(
        payload.id,
        payload.content,
        payload.expectedVersion,
        payload.clientOpId,
      );
      if (!current(token)) return;
      // 服务端确认（含幂等回放视图）按版本合并进列表；
      // 只有用户仍停留在本次编辑态时才退出编辑并还原草稿
      const own = mine();
      setState((st) => ({
        messages: {
          ...st.messages,
          [conv.id]: upsertMessage(st.messages[conv.id] ?? [], updated),
        },
        ...(own
          ? {
              editingMessage: null,
              replyingTo: restoreDraftReplyForConv(conv.id),
            }
          : {}),
      }));
      if (own) {
        editSubmission.current = null;
        setText(draftBeforeEdit.current);
        draftBeforeEdit.current = "";
      }
    } catch (e) {
      if (!mine()) return;
      if (editRejected(e)) editSubmission.current = null;
      setMutErr(e instanceof Error ? e.message : "编辑失败");
    } finally {
      if (mutation.current === token) mutation.current = null;
      if (current(token)) setMutBusy(false);
    }
  };

  /** 收藏（V2 P2-4）= 转发到本人文件传输助手；每次点击是新 op（重发即有意重复收藏）。
   * 服务端确认后立即并入 self 会话本地缓存；广播帧到达按 id 去重。 */
  const doFavorite = async (m: MessageView) => {
    setMsgMenu(null);
    const self = s.conversations.find((c) => c.kind === "self");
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
  };

  /** reaction 切换：已表态→取消，未表态→添加；服务端确认后更新 */
  const toggleReaction = async (m: MessageView, emoji: string) => {
    const key = `${m.id}:${emoji}`;
    if (s.reactionPending[key]) return;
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
  };

  const isActiveSupervisorLocal = Boolean(
    activeSupervisor && isLocalAcpHost(activeSupervisor.host_id ?? activeSupervisorHost?.id),
  );
  const aiProjects = starterSummary?.projects ?? [];
  const aiIdentities = starterSummary?.identities ?? [];
  const aiModelOptions = Array.from(
    new Set([
      ...aiIdentities.map((it) => it.model).filter(Boolean),
      ...aiIdentities.flatMap((it) => (it.profiles ?? []).map((p) => p.model).filter(Boolean)),
      ...(isActiveSupervisorLocal
        ? [
            ...s.modelProfiles.map((p) => p.model).filter(Boolean),
            ...s.localAgents.map((a) => a.default_model ?? "").filter(Boolean),
          ]
        : []),
    ]),
  );

  const selectedAiProject = aiProjects.find((p) => p.id === aiProjectId) ?? null;
  const selectedAiIdentity = aiIdentities.find((it) => it.id === aiIdentityId) ?? null;

  const syncAiDraft = (patch: {
    projectId?: string;
    identityId?: string;
    modelOverride?: string;
    thinkingLevel?: string;
    permissionPolicy?: "" | "ask" | "auto_read" | "allow_all";
    refMsgs?: DraftAiRefMsg[];
    replyTo?: DraftAiReplyTarget | null;
    pendingAction?: DraftAiPendingAction | null;
    autoMentionUsername?: string | null;
    autoMentionStart?: number | null;
  }) => {
    const nextPatch: DraftAiPatch = {};
    if ("projectId" in patch) nextPatch.project_id = patch.projectId?.trim() || undefined;
    if ("identityId" in patch) nextPatch.identity_id = patch.identityId?.trim() || undefined;
    if ("modelOverride" in patch) nextPatch.model_override = patch.modelOverride?.trim() || undefined;
    if ("thinkingLevel" in patch) nextPatch.thinking_level = patch.thinkingLevel?.trim() || undefined;
    if ("permissionPolicy" in patch) nextPatch.permission_policy = patch.permissionPolicy || undefined;
    if ("refMsgs" in patch) {
      nextPatch.referenced_messages = patch.refMsgs && patch.refMsgs.length > 0 ? patch.refMsgs : undefined;
    }
    if ("replyTo" in patch) {
      nextPatch.reply_to = patch.replyTo ?? undefined;
    }
    if ("pendingAction" in patch) {
      nextPatch.pending_action = patch.pendingAction ?? undefined;
    }
    if ("autoMentionUsername" in patch) {
      nextPatch.auto_mention_username = patch.autoMentionUsername?.trim() || undefined;
    }
    if ("autoMentionStart" in patch) {
      nextPatch.auto_mention_start =
        typeof patch.autoMentionStart === "number" ? patch.autoMentionStart : undefined;
    }
    patchDraftAi(conv.id, nextPatch);
  };

  const buildCurrentAiContext = (): AiContext | null => {
    if (!activeConvHasSupervisor) return null;
    return cleanAiContext({
      project_id: selectedAiProject?.id ?? (aiProjectId || undefined),
      project_name: selectedAiProject?.name ?? undefined,
      identity_id: selectedAiIdentity?.id ?? (aiIdentityId || undefined),
      identity_name: selectedAiIdentity?.name ?? undefined,
      model_override: aiModelOverride || undefined,
      thinking_level: aiThinkingLevel || undefined,
      permission_policy: aiPermissionPolicy || undefined,
      referenced_message_ids: aiRefMsgs.map((m) => m.id),
    });
  };

  const clearConflictingSavedAiReply = (
    newTarget: SupervisorReplyTargetRef | null | undefined,
  ): boolean => {
    const savedReply = getState().drafts[conv.id]?.ai?.reply_to;
    if (!shouldClearSavedAiReplyForTarget(savedReply, newTarget)) return false;
    if (getState().replyingTo?.id === savedReply!.id) {
      setState({ replyingTo: null });
    }
    return true;
  };

  const getGroupSupervisorUsernames = (): string[] => {
    if (conv.kind !== "group") return [];
    const out: string[] = [];
    const seen = new Set<string>();
    const add = (u?: string | null) => {
      const trimmed = u?.trim();
      if (trimmed && !seen.has(trimmed)) {
        seen.add(trimmed);
        out.push(trimmed);
      }
    };
    const memberIds = new Set<string>();
    for (const mem of members) {
      memberIds.add(mem.user.id);
      if (isSupervisorUser(mem.user)) add(mem.user.username);
    }
    for (const sup of s.supervisors) {
      if (memberIds.has(sup.bot_user_id)) add(sup.username);
    }
    if (activeSupervisorTarget?.username) add(activeSupervisorTarget.username);
    const savedReplyUser = getState().drafts[conv.id]?.ai?.reply_to?.sender_username;
    if (savedReplyUser) add(savedReplyUser);
    return out;
  };

  const syncHandwrittenMentionConflict = (
    targetUsername: string | undefined,
    conflicts: string[] | undefined,
  ) => {
    if (conv.kind === "group" && targetUsername && conflicts && conflicts.length > 0) {
      setMentionConflictPrompt({
        targetUsername,
        conflictingUsernames: conflicts,
      });
    } else {
      setMentionConflictPrompt(null);
    }
  };

  const removeConflictingHandwrittenMentions = (conflictingUsernames: string[]) => {
    const nextText = removeExactMentions(text, conflictingUsernames);
    setText(nextText);
    setDraft(conv.id, nextText);
    setMentionConflictPrompt(null);
    window.requestAnimationFrame(() => taRef.current?.focus());
  };

  const askSupervisorAbout = (m: MessageView) => {
    if (!activeConvHasSupervisor || readonly) return;
    const { items } = capReferencedMessages([m]);
    const refItems: DraftAiRefMsg[] = items.map((x) => ({
      id: x.id,
      sender_name: x.sender_name,
      content: x.content.slice(0, 400),
    }));
    const supIsAuthor =
      activeSupervisorTarget?.bot_user_id === m.sender_id ||
      members.some((mem) => mem.user.id === m.sender_id && isSupervisorUser(mem.user));
    const targetSupUsername = supIsAuthor
      ? m.sender_username || activeSupervisorTarget?.username
      : activeSupervisorTarget?.username;
    const wasEditing = Boolean(getState().editingMessage);
    const base = wasEditing ? draftBeforeEdit.current : text;
    const groupMentionUsername = conv.kind === "group" ? targetSupUsername : undefined;
    const prevAutoMention =
      conv.kind === "group"
        ? getDraftAutoMention(getState().drafts[conv.id]?.ai, base)
        : undefined;
    const groupSupUsernames = conv.kind === "group" ? getGroupSupervisorUsernames() : undefined;
    const planned = planAskSupervisorDraft(
      base,
      groupMentionUsername,
      MAX_CHAT_MESSAGE_CHARS,
      prevAutoMention,
      groupSupUsernames,
    );
    if (
      conv.kind === "group" &&
      !supIsAuthor &&
      planned.mentionOmittedForLimit &&
      groupMentionUsername
    ) {
      const pending: DraftAiPendingAction = {
        kind: "ask_supervisor",
        mention_username: groupMentionUsername,
        items: refItems,
      };
      setPendingAiAction(pending);
      syncAiDraft({ pendingAction: pending });
      if (wasEditing) {
        draftRevision.current++;
        draftBeforeEdit.current = "";
        setState({ editingMessage: null });
        setText(base);
        setDraft(conv.id, base);
      }
      showHint(
        `草稿接近 ${MAX_CHAT_MESSAGE_CHARS} 字上限，无法添加 @${groupMentionUsername} 唤醒主管，已保留目标消息，请先删减至少 ${planned.charsNeeded} 字后继续`,
      );
      setSlash(null);
      setShowTemplates(false);
      window.requestAnimationFrame(() => taRef.current?.focus());
      return;
    }
    setPendingAiAction(null);
    setAiRefMsgs(refItems);
    if (wasEditing) {
      draftRevision.current++;
      draftBeforeEdit.current = "";
    }
    setText(planned.text);
    setDraft(conv.id, planned.text);
    syncHandwrittenMentionConflict(groupMentionUsername, planned.conflictingHandwrittenMentions);
    if (conv.kind === "group" && supIsAuthor) {
      syncAiDraft({
        refMsgs: refItems,
        replyTo: toDraftAiReplyTarget(m),
        pendingAction: null,
        autoMentionUsername: planned.autoMentionUsername ?? null,
        autoMentionStart: planned.autoMentionStart ?? null,
      });
      setState({ replyingTo: m, editingMessage: null });
    } else {
      const clearSavedReply =
        conv.kind === "group" && clearConflictingSavedAiReply(activeSupervisorTarget);
      syncAiDraft({
        refMsgs: refItems,
        pendingAction: null,
        autoMentionUsername: planned.autoMentionUsername ?? null,
        autoMentionStart: planned.autoMentionStart ?? null,
        ...(clearSavedReply ? { replyTo: null } : {}),
      });
      if (wasEditing) {
        setState({ editingMessage: null });
      }
    }
    setSlash(null);
    setShowTemplates(false);
    window.requestAnimationFrame(() => taRef.current?.focus());
  };

  const summarizeSelectedWithAi = () => {
    if (!msMode || !ms || ms.ids.size === 0 || !activeConvHasSupervisor) return;
    const ids = orderedSelectedIds(ms, msgs);
    const byId = new Map(msgs.map((m) => [m.id, m]));
    const selectedMsgs = ids
      .map((id) => byId.get(id))
      .filter((x): x is MessageView => Boolean(x));
    const { items, capped } = capReferencedMessages(selectedMsgs, MAX_AI_REFERENCED_MESSAGES);
    if (items.length === 0) return;
    const refItems: DraftAiRefMsg[] = items.map((x) => ({
      id: x.id,
      sender_name: x.sender_name,
      content: x.content.slice(0, 400),
    }));
    const wasEditing = Boolean(getState().editingMessage);
    const base = wasEditing ? draftBeforeEdit.current : text;
    const groupMentionUsername =
      conv.kind === "group" ? activeSupervisorTarget?.username : undefined;
    const prevAutoMention =
      conv.kind === "group"
        ? getDraftAutoMention(getState().drafts[conv.id]?.ai, base)
        : undefined;
    const groupSupUsernames = conv.kind === "group" ? getGroupSupervisorUsernames() : undefined;
    const planned = planSummarizeSelectedDraft(
      base,
      items.length,
      groupMentionUsername,
      MAX_CHAT_MESSAGE_CHARS,
      prevAutoMention,
      groupSupUsernames,
    );
    setMs(null);
    if (wasEditing) {
      draftRevision.current++;
      draftBeforeEdit.current = "";
      setState({ editingMessage: null });
    }
    if (conv.kind === "group" && planned.mentionOmittedForLimit && groupMentionUsername) {
      const pending: DraftAiPendingAction = {
        kind: "summarize_selected",
        mention_username: groupMentionUsername,
        items: refItems,
        ...(capped ? { capped: true } : {}),
      };
      setPendingAiAction(pending);
      syncAiDraft({ pendingAction: pending });
      if (wasEditing) {
        setText(base);
        setDraft(conv.id, base);
      }
      showHint(
        `草稿接近 ${MAX_CHAT_MESSAGE_CHARS} 字上限，无法添加 @${groupMentionUsername} 唤醒主管，已保留 ${refItems.length} 条选中消息，删减至少 ${planned.charsNeeded} 字后可继续总结`,
      );
      setSlash(null);
      setShowTemplates(false);
      window.requestAnimationFrame(() => taRef.current?.focus());
      return;
    }
    setPendingAiAction(null);
    setAiRefMsgs(refItems);
    const clearSavedReply =
      conv.kind === "group" && clearConflictingSavedAiReply(activeSupervisorTarget);
    const preservedDraft = Boolean(
      (prevAutoMention && prevAutoMention.username !== groupMentionUsername
        ? stripAutoMention(base, prevAutoMention)
        : base
      ).trim(),
    );
    setText(planned.text);
    setDraft(conv.id, planned.text);
    syncHandwrittenMentionConflict(groupMentionUsername, planned.conflictingHandwrittenMentions);
    syncAiDraft({
      refMsgs: refItems,
      pendingAction: null,
      autoMentionUsername: planned.autoMentionUsername ?? null,
      autoMentionStart: planned.autoMentionStart ?? null,
      ...(clearSavedReply ? { replyTo: null } : {}),
    });
    if (preservedDraft) {
      showHint(
        capped
          ? `最多引用前 ${MAX_AI_REFERENCED_MESSAGES} 条消息，已附加引用并保留原草稿`
          : `已附加 ${items.length} 条引用消息并保留原草稿`,
      );
    } else if (capped) {
      showHint(`最多引用前 ${MAX_AI_REFERENCED_MESSAGES} 条消息以保护上下文长度`);
    }
    setSlash(null);
    setShowTemplates(false);
    window.requestAnimationFrame(() => taRef.current?.focus());
  };

  const applyPendingAiAction = () => {
    if (!pendingAiAction || !activeConvHasSupervisor || readonly) return;
    const items = filterPendingAiItems(pendingAiAction.items, msgs, {
      forMultiSelect: pendingAiAction.kind === "summarize_selected",
    });
    if (items.length === 0) {
      setPendingAiAction(null);
      syncAiDraft({ pendingAction: null });
      showHint(
        pendingAiAction.kind === "summarize_selected"
          ? "原选中的消息已撤回或不可用，已取消待处理的 AI 总结"
          : "原目标消息已撤回或不可用，已取消待处理的「问主管」",
      );
      return;
    }
    const effectivePending: DraftAiPendingAction =
      items.length === pendingAiAction.items.length
        ? pendingAiAction
        : { ...pendingAiAction, items };
    const prevAutoMention =
      conv.kind === "group"
        ? getDraftAutoMention(getState().drafts[conv.id]?.ai, text)
        : undefined;
    const groupSupUsernames = conv.kind === "group" ? getGroupSupervisorUsernames() : undefined;
    const planned = planPendingAiAction(
      effectivePending,
      text,
      MAX_CHAT_MESSAGE_CHARS,
      prevAutoMention,
      groupSupUsernames,
    );
    if (conv.kind === "group" && planned.mentionOmittedForLimit) {
      if (effectivePending !== pendingAiAction) {
        setPendingAiAction(effectivePending);
        syncAiDraft({ pendingAction: effectivePending });
      }
      showHint(
        `还需删减至少 ${planned.charsNeeded} 字才能添加 @${effectivePending.mention_username} 唤醒主管`,
      );
      window.requestAnimationFrame(() => taRef.current?.focus());
      return;
    }
    const preservedDraft = Boolean(
      (prevAutoMention && prevAutoMention.username !== effectivePending.mention_username
        ? stripAutoMention(text, prevAutoMention)
        : text
      ).trim(),
    );
    const targetUser = effectivePending.mention_username;
    const targetBotId =
      activeSupervisorTarget?.username.toLowerCase() === targetUser.toLowerCase()
        ? activeSupervisorTarget.bot_user_id
        : members.find((mem) => mem.user.username.toLowerCase() === targetUser.toLowerCase())?.user.id;
    const clearSavedReply =
      conv.kind === "group" &&
      clearConflictingSavedAiReply({ bot_user_id: targetBotId, username: targetUser });
    setAiRefMsgs(items);
    setPendingAiAction(null);
    setText(planned.text);
    setDraft(conv.id, planned.text);
    syncHandwrittenMentionConflict(targetUser, planned.conflictingHandwrittenMentions);
    syncAiDraft({
      refMsgs: items,
      pendingAction: null,
      autoMentionUsername: planned.autoMentionUsername ?? null,
      autoMentionStart: planned.autoMentionStart ?? null,
      ...(clearSavedReply ? { replyTo: null } : {}),
    });
    if (effectivePending.kind === "summarize_selected") {
      if (preservedDraft) {
        showHint(
          effectivePending.capped
            ? `最多引用前 ${MAX_AI_REFERENCED_MESSAGES} 条消息，已附加引用并保留原草稿`
            : `已附加 ${items.length} 条引用消息并保留原草稿`,
        );
      } else if (effectivePending.capped) {
        showHint(`最多引用前 ${MAX_AI_REFERENCED_MESSAGES} 条消息以保护上下文长度`);
      }
    }
    setSlash(null);
    setShowTemplates(false);
    window.requestAnimationFrame(() => taRef.current?.focus());
  };

  const restorePendingSelection = () => {
    if (!pendingAiAction || pendingAiAction.kind !== "summarize_selected") return;
    const validItems = filterPendingAiItems(pendingAiAction.items, msgs, { forMultiSelect: true });
    if (validItems.length === 0) {
      setPendingAiAction(null);
      syncAiDraft({ pendingAction: null });
      showHint("原选中的消息已撤回或不可选，已取消待处理的 AI 总结");
      return;
    }
    if (validItems.length !== pendingAiAction.items.length) {
      const updated: DraftAiPendingAction = { ...pendingAiAction, items: validItems };
      setPendingAiAction(updated);
      syncAiDraft({ pendingAction: updated });
    }
    setMs({
      convId: conv.id,
      ids: new Set(validItems.map((x) => x.id)),
    });
  };

  const cancelPendingAiAction = () => {
    setPendingAiAction(null);
    syncAiDraft({ pendingAction: null });
  };

  const insertTemplatePrompt = (tpl: PromptTemplate, replaceSlashRange?: { start: number; end: number }) => {
    const primaryProj = selectedAiProject?.name || aiProjects[0]?.name || "<项目名>";
    const coderName =
      selectedAiIdentity?.mode === "write"
        ? selectedAiIdentity.name
        : aiIdentities.find((x) => x.mode === "write")?.name || "Coder";
    const reviewerName =
      selectedAiIdentity?.mode === "read"
        ? selectedAiIdentity.name
        : aiIdentities.find((x) => x.mode === "read")?.name || "Reviewer";
    const rendered = renderTemplateBody(tpl.body, {
      project: primaryProj,
      coder: coderName,
      reviewer: reviewerName,
    });
    let nextPerm = aiPermissionPolicy;
    let nextIdentity = aiIdentityId;
    if (tpl.defaultPermission && !aiPermissionPolicy) {
      nextPerm = tpl.defaultPermission;
      setAiPermissionPolicy(nextPerm);
    }
    if (tpl.preferReadIdentity && !aiIdentityId) {
      const readId = aiIdentities.find((x) => x.mode === "read");
      if (readId) {
        nextIdentity = readId.id;
        setAiIdentityId(nextIdentity);
      }
    }
    if (nextPerm !== aiPermissionPolicy || nextIdentity !== aiIdentityId) {
      syncAiDraft({ permissionPolicy: nextPerm, identityId: nextIdentity });
    }
    const next = replaceSlashRange
      ? text.slice(0, replaceSlashRange.start) + rendered + text.slice(replaceSlashRange.end)
      : text.trim()
        ? `${text.trimEnd()}\n${rendered}`
        : rendered;
    const editRange: DraftTextEditRange | undefined = replaceSlashRange
      ? {
          start: replaceSlashRange.start,
          oldEnd: replaceSlashRange.end,
          newEnd: replaceSlashRange.start + rendered.length,
        }
      : text.trim()
        ? {
            start: text.trimEnd().length,
            oldEnd: text.length,
            newEnd: next.length,
          }
        : undefined;
    setText(next);
    if (!s.editingMessage) setDraft(conv.id, next, editRange);
    setSlash(null);
    setShowTemplates(false);
    window.requestAnimationFrame(() => taRef.current?.focus());
  };

  const slashItems: SlashCommandItem[] =
    activeConvHasSupervisor && slash
      ? filterSlashItems(slashTab, slash.query, templates)
      : [];

  const applySlashItem = (item: SlashCommandItem) => {
    const caret = taRef.current?.selectionStart ?? text.length;
    const range = resolveSlashReplacementRange(text, caret);
    if (!range) {
      setSlash(null);
      return;
    }
    if (item.action === "focus_project") {
      const cleaned = (text.slice(0, range.start) + text.slice(range.end)).trimStart();
      setText(cleaned);
      if (!s.editingMessage) setDraft(conv.id, cleaned);
      setSlash(null);
      window.requestAnimationFrame(() => aiProjectRef.current?.focus());
      return;
    }
    if (item.action === "focus_model") {
      const cleaned = (text.slice(0, range.start) + text.slice(range.end)).trimStart();
      setText(cleaned);
      if (!s.editingMessage) setDraft(conv.id, cleaned);
      setSlash(null);
      window.requestAnimationFrame(() => aiModelRef.current?.focus());
      return;
    }
    if (item.template) {
      insertTemplatePrompt(item.template, range);
    }
  };

  const send = async () => {
    const t = text.trim();
    if (readonly || sending || mutBusy) return;
    if (s.editingMessage) {
      await submitEdit();
      return;
    }
    // MM2：chip 还在但没过期 → 以 reuse_attachment_id 发出（文字随行）；
    // 已过期的 chip 不参与发送，也不自动重发。
    const chip = reuse && !reuse.expired ? reuse : undefined;
    if (!t && pendingFiles.length === 0 && !chip) return;
    if (isLocalSupDm && !s.wsReady && (pendingFiles.length > 0 || chip)) {
      setSendErr("离线本机主管私聊仅支持纯文本消息，附件请联网后发送");
      return;
    }
    setSending(true);
    setSendErr(null);
    // 上传期间用户可能继续输入、加附件、改 AI 选项或补引用、切会话：完成后只清本次发出的那部分
    const sentText = text;
    const sentFiles = pendingFiles;
    const sentRefIds = aiRefMsgs.map((m) => m.id);
    const rt0 = s.replyingTo;
    const savedReplyAtSend = getState().drafts[conv.id]?.ai?.reply_to;
    const sentReply: SentAiReplyRef | undefined =
      rt0 && savedReplyAtSend && savedReplyAtSend.id === rt0.id
        ? { id: savedReplyAtSend.id, selection_id: savedReplyAtSend.selection_id }
        : undefined;
    const aiCtx = buildCurrentAiContext();
  const still = () => gen === session() && getState().activeConv === conv.id;
    try {
      if (chip) {
        // 复用发送：附件来自撤回保留原件，本地没有 File 可直接上传
        const attView: AttachmentView = {
          id: chip.attachment_id,
          file_name: chip.file_name,
          mime: chip.mime,
          size: chip.size,
          duration_ms: null,
          width: null,
          height: null,
        };
        sendChat(conv.id, t, attView, rt0 ?? undefined, true, { aiContext: aiCtx });
        setDraft(conv.id, "");
        const clearReply = shouldClearReplyAfterSend({
          convId: conv.id,
          sentReplyingTo: rt0,
          sentReply,
          curReplyingTo: getState().replyingTo,
          curSavedReply: getState().drafts[conv.id]?.ai?.reply_to,
        });
        clearDraftAiSentRefs(conv.id, sentRefIds, sentReply);
        if (still()) {
          setText("");
          setAc(null);
          setSlash(null);
          setMentionConflictPrompt(null);
          setAiRefMsgs((cur) => unsentRefMsgs(cur, sentRefIds));
          setStagedPreview((cur) =>
            cur?.kind === "reuse" && cur.reuse.attachment_id === chip.attachment_id
              ? null
              : cur,
          );
          stickBottom.current = true;
        }
        if (clearReply) setState({ replyingTo: null });
        return;
      }
      // 先上传待发附件，文字随最后一个附件消息一起发
      const atts = await uploadPendingAttachments(
        sentFiles,
        pendingUploaded.current,
        pendingUploadKeys.current,
        (file, clientUploadId) => files.upload(conv.id, file, { clientUploadId }),
      );
      if (!still()) {
        if (gen === session()) {
          await Promise.allSettled(atts.map((att) => files.removeUnsent(att.id)));
        }
        throw new Error("会话已切换，附件未发送");
      }
      const rt = rt0 ?? undefined;
      atts.forEach((att, i) =>
        sendChat(
          conv.id,
          i === atts.length - 1 ? t : "",
          att,
          i === atts.length - 1 ? rt : undefined,
          false,
          i === atts.length - 1 ? { aiContext: aiCtx } : undefined,
        ),
      );
      // These files now belong to the message outbox. Keep only the key for uploads
      // that did not finish, so later retries can reuse those rows without retaining
      // already queued attachments in this component.
      for (const file of sentFiles) {
        pendingUploaded.current.delete(file);
        pendingUploadKeys.current.delete(file);
      }
      if (atts.length === 0 && t) sendChat(conv.id, t, undefined, rt, false, { aiContext: aiCtx });
      const draft = getState().drafts[conv.id]?.text ?? "";
      if (unsentText(draft, sentText) !== draft) setDraft(conv.id, unsentText(draft, sentText)); // 发送即清该会话草稿
      const clearReply = shouldClearReplyAfterSend({
        convId: conv.id,
        sentReplyingTo: rt0,
        sentReply,
        curReplyingTo: getState().replyingTo,
        curSavedReply: getState().drafts[conv.id]?.ai?.reply_to,
      });
      clearDraftAiSentRefs(conv.id, sentRefIds, sentReply);
      if (clearReply) setState({ replyingTo: null });
      if (still()) {
        setText((cur) => unsentText(cur, sentText));
        setPendingFiles((p) => p.filter((f) => !sentFiles.includes(f)));
        setStagedPreview((cur) =>
          cur?.kind === "pending" && sentFiles.includes(cur.file) ? null : cur,
        );
        setAc(null);
        setSlash(null);
        setMentionConflictPrompt(null);
        setAiRefMsgs((cur) => unsentRefMsgs(cur, sentRefIds));
        stickBottom.current = true;
      }
    } catch (err) {
      // 保留服务端文案（如 413 配额提示）；待发附件不清，便于重试
      if (still()) setSendErr(err instanceof Error ? err.message : "发送失败");
    } finally {
      setSending(false);
    }
  };

  // @补全：群成员（用户名前缀或昵称包含）
  const acItems: MemberView[] = ac
    ? members
        .filter(
          (x) =>
            x.user.id !== s.me?.id &&
            (x.user.username.toLowerCase().startsWith(ac.prefix.toLowerCase()) ||
              x.user.display_name.toLowerCase().includes(ac.prefix.toLowerCase())),
        )
        .slice(0, 8)
    : [];

  const pickAc = (item: MemberView) => {
    if (!ac) return;
    const caret = taRef.current?.selectionStart ?? text.length;
    const inserted = `@${item.user.username} `;
    const next = text.slice(0, ac.start) + inserted + text.slice(caret);
    setText(next);
    if (!s.editingMessage) {
      setDraft(conv.id, next, {
        start: ac.start,
        oldEnd: caret,
        newEnd: ac.start + inserted.length,
      });
    }
    setAc(null);
    taRef.current?.focus();
  };

  const doSearch = (q: string) => {
    setSearchQ(q);
    if (!q.trim()) {
      setSearchRes(null);
      return;
    }
    convs
      .search(conv.id, q.trim())
      .then(setSearchRes)
      .catch(() => setSearchRes([]));
  };

  // 跳到消息：目标不在本地时拉取以其为中心的窗口（回复预览/搜索结果共用）
  const jumpToRef = (id: string, seq: number) => {
    const token = ++jumpRequest.current;
    void jumpToMessage(id, seq, token);
  };

  const jumpToMessage = async (id: string, seq: number, token: number) => {
    setShowSearch(false);
    setFlashId(id);
    if (!(getState().messages[conv.id] ?? []).some((x) => x.id === id)) {
      try {
        // 补到缓存最早一条为止，不留断档；缓存为空时补到最新（随后的首屏历史与之重叠）
        const cached = (getState().messages[conv.id] ?? []).filter((x) => !x.id.startsWith("client:"));
        const stop = cached[0]?.seq ?? conv.last_seq + 1;
        const got = await fetchForward(
          (after) => convs.messages(conv.id, { after_seq: after, limit: 200 }),
          Math.max(0, seq - 25),
          stop,
        );
        if (token !== jumpRequest.current) return;
        // P1-11：按 id/seq 合并进现有窗口，不能整体替换（会丢弃实时/乐观消息）
        setState((st) => {
          const merged = got.reduce(
            (l, x) => upsertMessage(l, x),
            st.messages[conv.id] ?? [],
          );
          return {
            messages: { ...st.messages, [conv.id]: merged },
            hasMore: { ...st.hasMore, [conv.id]: (merged[0]?.seq ?? 1) > 1 },
          };
        });
      } catch (e) {
        console.warn(e);
      }
    }
    stickBottom.current = false;
    const scrollTo = () => {
      if (token !== jumpRequest.current) return;
      scrollRef.current
        ?.querySelector(`[data-mid="${id}"]`)
        ?.scrollIntoView({ block: "center" });
    };
    setTimeout(scrollTo, 60);
    setTimeout(scrollTo, 300);
    setTimeout(() => {
      if (token === jumpRequest.current) setFlashId(null);
    }, 2600);
  };

  const jump = (m: MessageView) => jumpToRef(m.id, m.seq);

  /** 回复预览点击 → 定位原消息（删除的墓碑仍可定位） */
  const jumpPreview = (p: ReplyPreview) => jumpToRef(p.message_id, p.seq);

  const openPreview = (att: AttachmentView, m?: MessageView, rec?: { outerId: string; attachmentId: string }) => {
    previewAt.current = { at: Date.now(), touch: lastPointer.current.type === "touch" };
    setStagedPreview(null);
    setPreview({ att, m: m ?? null, rec });
    setPreviewSeq((n) => n + 1);
  };

  const openPendingFilePreview = (file: File, index: number) => {
    previewAt.current = { at: Date.now(), touch: lastPointer.current.type === "touch" };
    setPreview(null);
    setStagedPreview({
      kind: "pending",
      file,
      id: `${file.name}:${file.size}:${file.lastModified}:${index}`,
    });
    setPreviewSeq((n) => n + 1);
  };

  const openReusePreview = (chip: DraftReuse) => {
    if (chip.expired) return;
    previewAt.current = { at: Date.now(), touch: lastPointer.current.type === "touch" };
    setPreview(null);
    setStagedPreview({ kind: "reuse", reuse: chip });
    setPreviewSeq((n) => n + 1);
  };

  const activePreviewTarget: FilePreviewTarget | null = preview
    ? {
        kind: "chat-attachment",
        key: `att:${preview.att.id}:${preview.rec?.outerId ?? ""}:${preview.att.recalled ? (reuseUrls[preview.att.id] ?? "pending") : "pub"}`,
        fileName: preview.att.file_name,
        mime: preview.att.mime,
        size: preview.att.size,
        ...(preview.att.recalled
          ? { url: reuseUrls[preview.att.id] }
          : { loadUrl: async () => (await files.access(preview.att.id)).url }),
      }
    : stagedPreview?.kind === "pending"
      ? {
          kind: "local-file",
          key: `pending:${stagedPreview.id}`,
          file: stagedPreview.file,
          badge: "待发送",
        }
      : stagedPreview?.kind === "reuse"
        ? {
            kind: "chat-attachment",
            key: `reuse:${stagedPreview.reuse.attachment_id}`,
            fileName: stagedPreview.reuse.file_name,
            mime: stagedPreview.reuse.mime,
            size: stagedPreview.reuse.size,
            badge: "待发送",
            loadBlob: async () => {
              const objUrl = await files.recalledUrl(stagedPreview.reuse.attachment_id);
              try {
                return await (await fetch(objUrl)).blob();
              } finally {
                URL.revokeObjectURL(objUrl);
              }
            },
          }
        : null;

  const onFile = (e: React.ChangeEvent<HTMLInputElement>) => {
    // files 是活的 FileList：必须先拷成数组再清 value，否则清空后列表跟着归零
    const picked = Array.from(e.target.files ?? []);
    e.target.value = "";
    if (!picked.length || readonly) return;
    addPending(picked);
  };

  // 外面复制的文件/截图直接粘贴进待发区
  const onPaste = (e: React.ClipboardEvent) => {
    const fl = e.clipboardData?.files;
    if (fl && fl.length > 0) {
      e.preventDefault();
      if (!readonly) addPending(fl);
    }
  };

  const onInput = (v: string, editRange?: DraftTextEditRange) => {
    setText(v);
    // V2 P1-3：编辑态下输入框是被编辑消息内容，不能当草稿存
    if (!s.editingMessage) setDraft(conv.id, v, editRange);
    // @补全：光标前最近的 @ 前缀（Unicode 感知，支持中文昵称），只在群里
    const caret = taRef.current?.selectionStart ?? v.length;
    const mention = conv.kind === "group" ? extractMentionPrefix(v, caret) : null;
    setAc(mention);
    // `/` 斜杠指令与模板库：仅在含机器主管的会话中触发
    if (activeConvHasSupervisor && !mention) {
      const sq = extractSlashQuery(v, caret);
      setSlash(sq);
      setSlashIdx(0);
    } else {
      setSlash(null);
    }
    const now = Date.now();
    // self 会话不广播 typing（服务端同样短路兜底）
    if (conv.kind !== "self" && now - lastTypingSent.current > 2500) {
      lastTypingSent.current = now;
      sendTyping(conv.id);
    }
  };

  return (
    <main
      ref={chatView}
      className="chat-view"
      onDragOverCapture={(e) => {
        if (!isManagedFileDrag(e)) return;
        e.preventDefault();
        e.dataTransfer.dropEffect = fileDropBlocked ? "none" : "copy";
      }}
      onDropCapture={(e) => {
        if (!e.dataTransfer.files.length || !isManagedFileDrag(e)) return;
        e.preventDefault();
        if (!fileDropBlocked) addPending(e.dataTransfer.files);
      }}
      // 全视图捕获 pointerType：lastPointer 供 contextmenu 来源判定与
      // openPreview 的幽灵点击豁免（触屏打开才豁免）使用，不限于气泡区域
      onPointerDownCapture={(e) => {
        lastPointer.current = { type: e.pointerType ?? "", ts: Date.now() };
      }}
    >
      <header className="chat-head">
        <button className="chat-back" aria-label="返回" onClick={() => setState({ activeConv: null })}>
          ‹
        </button>
        {conv.kind === "dm" && conv.peer && !conv.peer.is_bot ? (
          <Avatar
            size="sm"
            userId={conv.peer.id}
            name={conv.peer.display_name}
            avatarVersion={conv.peer.avatar_version}
            hasAvatar={conv.peer.has_avatar}
          >
            {peerOnline && <i className="online-dot" />}
          </Avatar>
        ) : conv.kind === "self" ? (
          <div className="avatar sm self-avatar">
            <FolderSyncIcon size={16} />
          </div>
        ) : conv.kind === "dm" && isSupervisorUser(conv.peer) ? (
          <div className="avatar sm sup-avatar">
            <CpuIcon size={16} />
            {peerOnline && <i className="online-dot" />}
          </div>
        ) : conv.kind === "dm" && conv.peer?.is_bot ? (
          <div className="avatar sm bot-avatar">
            <BotIcon />
          </div>
        ) : (
          <div className="avatar sm">{convAvatarText(conv)}</div>
        )}
        <div className="chat-head-main">
          <div className="chat-title">
            {title}
            {conv.kind === "dm" && isSupervisorUser(conv.peer) && (
              <span className="sup-inline-badge" style={{ marginLeft: 6 }}>
                主管
              </span>
            )}
          </div>
          <div className="chat-status">
            {conv.kind === "self"
              ? "在你的设备间同步消息与文件"
              : conv.kind === "dm"
                ? isSupervisorUser(conv.peer)
                  ? isLocalSupDm && !s.wsReady
                    ? "机器主管 · 本机离线直连（纯文本）"
                    : peerOnline || isLocalSupDm
                      ? isLocalSupDm
                        ? "机器主管 · 本机在线"
                        : "机器主管 · 在线"
                      : "机器主管 · 离线"
                  : conv.peer?.is_bot
                    ? "机器人"
                    : peerOnline
                      ? "在线"
                      : conv.peer?.last_seen_at
                        ? `最后在线 ${new Date(conv.peer.last_seen_at).toLocaleString()}`
                        : "离线"
                : `${conv.member_count} 名成员`}
          </div>
        </div>
        {(() => {
          const convRuns = s.subagentRuns.filter((r) => r.conversation_id === conv.id);
          const activeCnt = convRuns.filter((r) => isSubagentActive(r.status)).length;
          if (!activeConvHasSupervisor && convRuns.length === 0) return null;
          return (
            <>
              <button
                type="button"
                className="icon-btn chat-head-btn sup-head-btn"
                title="查看子代理与主管推理"
                data-testid="chat-subagents-btn"
                onClick={() =>
                  setSupDrawer({
                    open: true,
                    tab: convRuns.length > 0 ? "subagents" : "brain",
                    runId: null,
                  })
                }
              >
                <CpuIcon size={15} />
                <span>子代理</span>
                {activeCnt > 0 && <span className="sup-head-badge">{activeCnt}</span>}
              </button>
              {activeSupervisorHost && conv.kind === "dm" && (
                <button
                  type="button"
                  className="icon-btn chat-head-btn"
                  title="主管与子代理身份配置"
                  aria-label="主管与子代理身份配置"
                  data-testid="chat-supervisor-config-btn"
                  onClick={() => setShowSupConfig(true)}
                >
                  <GearIcon />
                </button>
              )}
            </>
          );
        })()}
        {meetingBase &&
          conv.kind !== "self" &&
          !readonly &&
          !(
            conv.kind === "dm" &&
            (conv.peer?.is_bot ||
              conv.peer?.account_kind === "bot" ||
              conv.peer?.account_kind === "supervisor" ||
              Boolean(activeSupervisor))
          ) && (
            <button
              type="button"
              className="icon-btn chat-head-btn chat-head-label-btn"
              title="发起会议"
              aria-label="发起会议"
              onClick={startMeeting}
            >
              <VideoIcon size={15} />
              <span>发起会议</span>
            </button>
          )}
        <button
          className="icon-btn chat-head-btn"
          title="搜索聊天记录"
          aria-label="搜索聊天记录"
          onClick={() => {
            setShowSearch(!showSearch);
            setSearchQ("");
            setSearchRes(null);
          }}
        >
          <SearchIcon size={16} />
        </button>
        <button
          className="icon-btn chat-head-btn"
          title={conv.kind === "group" ? "群聊信息" : "会话详情与文件"}
          aria-label={conv.kind === "group" ? "群聊信息" : "会话详情与文件"}
          onClick={() => setShowInfo(!showInfo)}
        >
          ⋯
        </button>
      </header>

      {conv.kind === "group" && (
        <AnnouncementBar
          key={conv.id}
          convId={conv.id}
          announcement={conv.announcement}
          canEdit={conv.owner_id === s.me?.id}
        />
      )}
      <PinnedBar
        convId={conv.id}
        pins={pins}
        readonly={!!readonly}
        onUnpin={unpinMsg}
        onJump={jumpToRef}
      />

      {showSearch && (
        <div className="search-panel">
          <input
            autoFocus
            placeholder="搜索聊天记录"
            value={searchQ}
            onChange={(e) => doSearch(e.target.value)}
          />
          <div className="search-res">
            {searchRes?.length === 0 && <div className="msg-sys">无结果</div>}
            {searchRes?.map((m) => (
              <div key={m.id} className="sr-item" onClick={() => jump(m)}>
                <span className="sr-sender">{m.sender_name}</span>
                <span className="sr-content">{m.content}</span>
                <span className="sr-time">
                  {new Date(m.created_at).toLocaleDateString()}
                </span>
              </div>
            ))}
          </div>
        </div>
      )}

      <div className="msg-scroll chat-dot-bg" ref={scrollRef} onScroll={onScroll}>
        {loadingMore && (<><div className="msg-sys">加载历史…</div><Skeleton rows={2} /></>)}
        {!hasMore && msgs.length > 0 && <div className="msg-sys">— 没有更多了 —</div>}
        {(() => {
          const pendingReplies = s.localPendingReplies[conv.id] ?? [];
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
          const displayMsgs = syntheticReplies.length > 0 ? [...msgs, ...syntheticReplies] : msgs;
          if (
            displayMsgs.length === 0 &&
            conv.kind === "dm" &&
            activeSupervisor &&
            !s.supervisorActivity[conv.id]
          ) {
            const starterProjects = starterSummary?.projects ?? [];
            const starterIdentities = starterSummary?.identities ?? [];
            const primaryProj = starterProjects[0]?.name || "<项目名>";
            const coderName =
              starterIdentities.find((x) => x.mode === "write")?.name || "Coder";
            const reviewerName =
              starterIdentities.find((x) => x.mode === "read")?.name || "Reviewer";
            const fillStarter = (prompt: string) => {
              setText(prompt);
              setDraft(conv.id, prompt);
              window.requestAnimationFrame(() => taRef.current?.focus());
            };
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
                      fillStarter(
                        `请在 ${primaryProj} 项目中让 ${coderName} 实现一个小功能并补充单元测试，完成后让 ${reviewerName} 做只读 code review 并给出总结。`,
                      )
                    }
                  >
                    <strong>开发 + Review 闭环</strong>
                    <span>派发 {coderName} 实现并由 {reviewerName} 审查</span>
                  </button>
                  <button
                    type="button"
                    className="sup-starter-btn"
                    onClick={() =>
                      fillStarter(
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
                      fillStarter(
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
          }
          const supervisorSenderIds = new Set<string>();
          for (const sup of s.supervisors) supervisorSenderIds.add(sup.bot_user_id);
          if (conv.kind === "dm" && isSupervisorUser(conv.peer)) {
            supervisorSenderIds.add(conv.peer!.id);
          }
          for (const mem of members) {
            if (isSupervisorUser(mem.user)) supervisorSenderIds.add(mem.user.id);
          }
          // 同一 run_id 若在多条连续主管消息（派发/追问/汇报）中重复出现，仅在最新一条下展示紧凑小标签。
          const latestRefIndex = new Map<string, number>();
          displayMsgs.forEach((msgItem, idx) => {
            if (isTombstone(msgItem) || !msgItem.subagent_refs?.length) return;
            for (const r of msgItem.subagent_refs) {
              latestRefIndex.set(r.run_id, idx);
            }
          });
          return displayMsgs.map((m, i) => {
          const mine = isOwnMessage(m, s.me?.id);
          const isSupervisorMsg =
            !mine &&
            (supervisorSenderIds.has(m.sender_id) || (m.subagent_refs?.length ?? 0) > 0);
          const visibleSubagentRefs =
            !isTombstone(m) && m.subagent_refs?.length
              ? m.subagent_refs.filter((r) => latestRefIndex.get(r.run_id) === i)
              : [];
          const pending = m.id.startsWith("client:");
          const prev = displayMsgs[i - 1];
          const grouped = inBubbleGroup(m, prev);
          const showTime =
            !prev || new Date(m.created_at).getTime() - new Date(prev.created_at).getTime() > 300000;
          const msSelected = msMode && ms!.ids.has(m.id);
          // UI3：系统消息居中灰条（无头像/气泡/菜单）
          if (m.kind === "system" && !isTombstone(m)) {
            const code = parseSystemPayload(m.content)?.code;
            return (
              <div key={m.id}>
                {showTime && (
                  <div className="msg-sys">{new Date(m.created_at).toLocaleString()}</div>
                )}
                <div
                  className="system-bar"
                  data-testid="system-bar"
                  data-code={code ?? ""}
                >
                  {systemBarText(m.content)}
                </div>
              </div>
            );
          }
          return (
            <div key={m.id}>
              {showTime && (
                <div className="msg-sys">{new Date(m.created_at).toLocaleString()}</div>
              )}
              {/* MF2 多选：整行任意位置点击切换勾选——捕获阶段拦掉内层所有动作
                  （卡片/⋯/链接/附件预览/语音播放），只剩勾选切换。日期分隔条在行外不带勾选 */}
              <div
                className={`ms-wrap${msMode ? " on" : ""}${msSelected ? " sel" : ""}`}
                onClickCapture={
                  msMode
                    ? (e) => {
                        e.preventDefault();
                        e.stopPropagation();
                        toggleMs(m);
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
                {!mine && (
                  grouped ? (
                    <div className="msg-avatar-spacer" aria-hidden />
                  ) : (conv.kind === "dm" && isSupervisorUser(conv.peer)) ||
                    s.supervisors.some((x) => x.bot_user_id === m.sender_id) ||
                    members.some(
                      (mm) => mm.user.id === m.sender_id && isSupervisorUser(mm.user),
                    ) ? (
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
                  )
                )}
                <div
                  className="msg-body"
                  onPointerDown={onBubblePointerDown}
                  onPointerUp={onBubblePointerUp}
                  onClick={onBubbleClick(m)}
                  onContextMenu={onMsgContextMenu(m)}
                >
                  {!mine && conv.kind === "group" && !grouped && (
                    <div className="msg-sender">{m.sender_name}</div>
                  )}
                  <div className="bubble-wrap">
                    {/* UI6：悬停显示时间 + 回复/复制/转发/更多（审批条内置复制与详情入口，不叠加浮动栏以免遮挡「审批」角标） */}
                    {!FEATURE_HOVER_TOOLBAR &&
                      !isTombstone(m) &&
                      m.kind !== "supervisor_approval" && (
                      <div className="msg-actions" data-testid="msg-hover-actions">
                        <button type="button" title="回复" aria-label="回复" onClick={() => startReply(m)}>↩</button>
                        <button type="button" title="复制" aria-label="复制" onClick={() => void doCopy(m)}>复制</button>
                        {canForwardMsg(m) && (
                          <button type="button" title="转发" aria-label="转发" onClick={() => setFwdMsg(m)}>➦</button>
                        )}
                        {activeConvHasSupervisor && canActMsg(m) && (
                          <button
                            type="button"
                            className="ask-sup-btn"
                            data-testid="hover-ask-supervisor"
                            title="问主管"
                            aria-label="问主管"
                            onClick={() => askSupervisorAbout(m)}
                          >
                            问主管
                          </button>
                        )}
                        <button
                          type="button"
                          title="更多"
                          aria-label="更多"
                          onClick={(e) => openMenu(m, e.clientX, e.clientY)}
                        >
                          ···
                        </button>
                      </div>
                    )}
                    <div className="msg-time" data-testid="msg-hover-time">
                      {new Date(m.created_at).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })}
                    </div>
                    {/* MM2：悬停工具栏已下线（FEATURE_HOVER_TOOLBAR），代码保留 */}
                    {FEATURE_HOVER_TOOLBAR && (canActMsg(m) || canForwardMsg(m) || canPinMsg(m)) && (
                      <div className={`msg-actions ${emojiPick === m.id ? "open" : ""}`}>
                        {emojiPick === m.id && canActMsg(m) ? (
                          <>
                            {QUICK_EMOJI.map((e) => (
                              <button
                                key={e}
                                className="rx-pick"
                                disabled={!!s.reactionPending[`${m.id}:${e}`]}
                                onClick={() => {
                                  setEmojiPick(null);
                                  void toggleReaction(m, e);
                                }}
                              >
                                {e}
                              </button>
                            ))}
                            <button
                              className="rx-pick"
                              title="收起"
                              onClick={() => setEmojiPick(null)}
                            >
                              ✕
                            </button>
                          </>
                        ) : (
                          <>
                            {canActMsg(m) && (
                              <>
                                <button
                                  title="表情"
                                  aria-label="表情"
                                  onClick={() => setEmojiPick(m.id)}
                                >
                                  😊
                                </button>
                                <button title="回复" aria-label="回复" onClick={() => startReply(m)}>
                                  ↩
                                </button>
                                {canEditMsg(m) && (
                                  <button
                                    title="编辑"
                                    aria-label="编辑"
                                    onClick={() => startEdit(m)}
                                  >
                                    ✏️
                                  </button>
                                )}
                                {canRecall(m, menuCtx()) && (
                                  <button
                                    title="撤回"
                                    aria-label="撤回"
                                    onClick={() => void doRecall(m)}
                                  >
                                    🗑
                                  </button>
                                )}
                              </>
                            )}
                            {canPinMsg(m) && (
                              <button
                                title={pinnedIds.has(m.id) ? "取消置顶" : "置顶"}
                                aria-label={pinnedIds.has(m.id) ? "取消置顶" : "置顶"}
                                onClick={() => void doPin(m)}
                              >
                                📌
                              </button>
                            )}
                            {canForwardMsg(m) && (
                              <>
                                <button
                                  title="转发"
                                  aria-label="转发"
                                  onClick={() => setFwdMsg(m)}
                                >
                                  ➦
                                </button>
                                <button
                                  title="收藏"
                                  aria-label="收藏"
                                  onClick={() => void doFavorite(m)}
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
                        className={`bubble deleted ${flashId === m.id ? "flash" : ""}`}
                        data-testid="msg-tombstone"
                      >
                        {tombstoneText(m, { meId: s.me?.id, convType: conv.kind })}
                        {(() => {
                          // MM2：本地留有原文且在 15 分钟窗口内 → 「重新编辑」
                          const entry = reedits.find(
                            (e) => e.message_id === m.id && reeditFresh(e),
                          );
                          return entry ? (
                            <button
                              type="button"
                              className="reedit-link"
                              data-testid="msg-reedit"
                              onClick={() => void reeditMsg(entry)}
                            >
                              重新编辑
                            </button>
                          ) : null;
                        })()}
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
                        } ${
                          m.mentions.includes(s.me?.id ?? "") ? "mentioned" : ""
                        } ${flashId === m.id ? "flash" : ""}`}
                      >
                        {m.forwarded_from && (
                          <div className="fwd-from">转发自 {m.forwarded_from}</div>
                        )}
                        {(m.reply_to_preview || m.reply_to_id) && (
                          <button
                            type="button"
                            className="reply-quote"
                            onClick={() => m.reply_to_preview && jumpPreview(m.reply_to_preview)}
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
                            if (!att) return null;
                            const style = imgDim(att);
                            return (
                              <AttachmentImage
                                className="msg-img"
                                attachment={att}
                                recalledUrl={reuseUrls[att.id]}
                                style={style}
                                data-own-action
                                onClick={() => openPreview(att, m)}
                                fallback={<div className="msg-img-ph" style={style} aria-label={att.file_name}>🖼</div>}
                              />
                            );
                          })()}
                        {m.attachment && m.kind === "audio" && (
                          <AudioBubble att={m.attachment} recalledUrl={reuseUrls[m.attachment.id]} />
                        )}
                        {m.attachment && m.kind === "file" && (
                          <div
                            className="msg-file"
                            data-own-action
                            // 复用在途的撤回件继续通过原草稿的预览入口查看
                            onClick={
                              m.attachment.recalled
                                ? undefined
                                : () => openPreview(m.attachment!, m)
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
                          // MF2 聊天记录卡片：点按/回车开查看页；⋯ 开动作面板（无长按菜单）
                          <ChatRecordCard
                            m={m}
                            onOpen={() => openRecord(m)}
                            onMore={() => openSheet(m)}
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
                            onResolve={handleResolveApproval}
                            onOpenSubagent={(runId, approval) =>
                              setSupDrawer({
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
                            busy={!!pollBusy[m.id]}
                            setBusy={(v) =>
                              setPollBusy((b) => ({ ...b, [m.id]: v }))
                            }
                            onErr={setMutErr}
                          />
                        ) : (
                          showText(m) &&
                            (isSupervisorMsg && !m.forwarded_from && m.mentions.length === 0 ? (
                              <AcpMarkdown text={m.content} />
                            ) : (
                              <RichText
                                text={m.content}
                                mentions={m.forwarded_from || !m.mentions.length ? false : new Set(
                                  members.filter(({ user }) => m.mentions.includes(user.id)).map(({ user }) => user.username),
                                )}
                              />
                            ))
                        )}
                        {m.edited_at && <span className="edited-mark">（已编辑）</span>}
                        {(() => {
                          const chips = aiContextChips(m.ai_context);
                          if (chips.length === 0) return null;
                          return (
                            <div className="msg-ai-chips" data-testid="msg-ai-chips">
                              {chips.map((c) => (
                                <span key={c} className="msg-ai-chip">
                                  {c}
                                </span>
                              ))}
                            </div>
                          );
                        })()}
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
                        liveRuns={s.subagentRuns}
                        onOpenSubagent={(ref) =>
                          setSupDrawer({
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
                            disabled={!!s.reactionPending[`${m.id}:${r.emoji}`]}
                            title={r.reacted_by_me ? "取消表态" : "表态"}
                            onClick={() => void toggleReaction(m, r.emoji)}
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
                        <button type="button" onClick={() => retrySend(m.id.slice("client:".length))}>
                          重试
                        </button>
                        <button type="button" onClick={() => discardSend(m.id.slice("client:".length))}>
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
        })()}
        {(s.localApprovals[conv.id] ?? []).map((appr) => (
          <div key={`local-appr-${appr.id}`} className="sup-local-appr-wrap">
            <ApprovalInlineBar
              approval={appr}
              canOperate={
                isLocalAcpHost(
                  appr.host_id ?? activeSupervisor?.host_id ?? activeSupervisorHost?.id,
                ) || hostRoleRank(activeSupervisor?.my_role) >= 2
              }
              onResolve={handleResolveApproval}
              onOpenSubagent={(runId, approval) =>
                setSupDrawer({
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
        {s.supervisorActivity[conv.id] && (() => {
          const act = s.supervisorActivity[conv.id];
          const lastMsg = msgs[msgs.length - 1];
          const detailText = (act.detail ?? "").trim();
          const lastContent = lastMsg && !isTombstone(lastMsg) ? lastMsg.content : "";
          const dupInBubble = Boolean(
            (act.is_error || act.phase === "error") &&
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
              activity={act}
              compactError={dupInBubble}
              cancelling={cancellingBrain}
              onCancel={
                canCancelBrain ? () => void handleCancelBrainRun(conv.id, act.run_id) : undefined
              }
              onOpenBrain={() => setSupDrawer({ open: true, tab: "brain", runId: null })}
              onDismissError={() => setState((cur) => clearSupervisorActivity(cur, conv.id))}
            />
          );
        })()}
        {typingFresh && <div className="msg-sys">{typing.user.display_name} 正在输入…</div>}
      </div>

      {msMode ? (
        // MF2 多选底栏：已选数 + 逐条/合并转发 + 取消（替代 composer；转发 0 条时禁用）
        <footer className="ms-bar" data-testid="ms-bar">
          <span className="ms-count">已选 {ms!.ids.size} 条</span>
          <span className="ms-actions">
            {activeConvHasSupervisor && (
              <button
                type="button"
                className="primary"
                data-testid="ms-summarize-ai"
                disabled={ms!.ids.size === 0}
                onClick={summarizeSelectedWithAi}
              >
                AI 总结
              </button>
            )}
            <button
              type="button"
              data-testid="ms-forward-separate"
              disabled={ms!.ids.size === 0}
              onClick={() => openBatchForward("separate")}
            >
              逐条转发
            </button>
            <button
              type="button"
              data-testid="ms-forward-merged"
              disabled={ms!.ids.size === 0}
              onClick={() => openBatchForward("merged")}
            >
              合并转发
            </button>
            <button type="button" data-testid="ms-cancel" onClick={exitMultiSelect}>
              取消
            </button>
          </span>
        </footer>
      ) : (
      <footer className="composer">
        {readonly ? (
          <div className="readonly-hint">对方已不是你的好友，会话只读</div>
        ) : (
          <>
            <input ref={fileInput} type="file" hidden multiple onChange={onFile} />
            <input ref={imgInput} type="file" accept="image/*" hidden multiple onChange={onFile} />
            {showEmoji && (
              <div className="composer-popover" onClick={(e) => e.stopPropagation()}>
                <div className="emoji-grid">
                  {[
                    "😀", "😄", "😂", "🥰", "😎", "🤔", "😮", "😭",
                    "👍", "👏", "🙏", "🎉", "🔥", "❤️", "✨", "🚀",
                    "👀", "✅", "❌", "⚠️", "💡", "💻", "📦", "🐛",
                  ].map((em) => (
                    <button
                      key={em}
                      type="button"
                      className="emoji-btn"
                      onClick={() => {
                        onInput(text + em, {
                          start: text.length,
                          oldEnd: text.length,
                          newEnd: text.length + em.length,
                        });
                        setShowEmoji(false);
                        taRef.current?.focus();
                      }}
                    >
                      {em}
                    </button>
                  ))}
                </div>
              </div>
            )}
            {showCode && (
              <div className="composer-popover code-popover" onClick={(e) => e.stopPropagation()}>
                <div className="row between" style={{ alignItems: "center" }}>
                  <b style={{ fontSize: 13 }}>插入代码片段</b>
                  <select value={codeLang} onChange={(e) => setCodeLang(e.target.value)} style={{ width: "auto" }}>
                    <option value="ts">TypeScript</option>
                    <option value="js">JavaScript</option>
                    <option value="py">Python</option>
                    <option value="rust">Rust</option>
                    <option value="bash">Bash</option>
                    <option value="sql">SQL</option>
                    <option value="json">JSON</option>
                  </select>
                </div>
                <textarea
                  rows={5}
                  placeholder="粘贴或输入代码…"
                  value={codeBody}
                  onChange={(e) => setCodeBody(e.target.value)}
                />
                <div className="row" style={{ justifyContent: "flex-end", gap: 8 }}>
                  <button type="button" className="btn-ghost" onClick={() => setShowCode(false)}>
                    取消
                  </button>
                  <button
                    type="button"
                    className="btn-accent"
                    disabled={!codeBody.trim()}
                    onClick={() => {
                      const block = `\`\`\`${codeLang}\n${codeBody.trimEnd()}\n\`\`\``;
                      onInput(text ? `${text.trimEnd()}\n${block}` : block);
                      setCodeBody("");
                      setShowCode(false);
                      taRef.current?.focus();
                    }}
                  >
                    插入到输入框
                  </button>
                </div>
              </div>
            )}
            {s.replyingTo && (
              <div className="composer-banner">
                <span className="cb-label">回复 {s.replyingTo.sender_name}</span>
                <span className="cb-text">
                  {s.replyingTo.deleted_at
                    ? msgDeletedText(s.replyingTo)
                    : s.replyingTo.kind === "chat_record"
                      ? recordLabel(s.replyingTo)
                      : s.replyingTo.kind === "supervisor_approval"
                        ? s.replyingTo.supervisor_approval
                          ? `[权限审批] ${s.replyingTo.supervisor_approval.tool_title}`
                          : "[权限审批]"
                        : s.replyingTo.attachment
                          ? kindLabel(s.replyingTo.kind)
                          : s.replyingTo.content.slice(0, 60)}
                </span>
                <button
                  className="icon-btn"
                  title="取消回复"
                  aria-label="取消回复"
                  onClick={clearReplyTarget}
                >
                  ✕
                </button>
              </div>
            )}
            {s.editingMessage && (
              <div className="composer-banner editing">
                <span className="cb-label">正在编辑消息</span>
                <span className="cb-text">{s.editingMessage.content.slice(0, 60)}</span>
                <button
                  className="icon-btn"
                  title="取消编辑"
                  aria-label="取消编辑"
                  onClick={cancelEdit}
                >
                  ✕
                </button>
              </div>
            )}
            {mutErr && <div className="mut-err">{mutErr}</div>}
            {/* MM2：撤回重编辑挂上的「复用附件」chip；✕ 或成功发送才摘（清文字不摘） */}
            {reuse && (
              <div
                className={`reuse-chip ${reuse.expired ? "expired" : "clickable"}`}
                data-testid="reuse-chip"
                onClick={reuse.expired ? undefined : () => openReusePreview(reuse)}
              >
                {reuse.expired ? (
                  <>
                    <span className="rc-ic">📎</span>
                    <span className="rc-name" title={reuse.file_name}>
                      {reuse.file_name}
                    </span>
                    <span className="rc-expired">附件已过期</span>
                  </>
                ) : (
                  <button
                    type="button"
                    className="reuse-chip-main"
                    title={`点击预览：${reuse.file_name}`}
                    onClick={(e) => {
                      e.stopPropagation();
                      openReusePreview(reuse);
                    }}
                  >
                    {reuse.kind === "image" && reuseUrls[reuse.attachment_id] ? (
                      <img
                        className="rc-thumb"
                        src={reuseUrls[reuse.attachment_id]}
                        alt=""
                      />
                    ) : (
                      <span className="rc-ic">📎</span>
                    )}
                    <span className="rc-name" title={reuse.file_name}>
                      {reuse.file_name}
                    </span>
                  </button>
                )}
                <button
                  type="button"
                  className="rc-x"
                  aria-label="移除附件"
                  onClick={(e) => {
                    e.stopPropagation();
                    setDraftReuse(conv.id, null);
                    setStagedPreview((cur) =>
                      cur?.kind === "reuse" && cur.reuse.attachment_id === reuse.attachment_id
                        ? null
                        : cur,
                    );
                  }}
                >
                  ✕
                </button>
              </div>
            )}
            {acItems.length > 0 && (
              <div className="ac-list">
                {acItems.map((item) => (
                  <div
                    key={item.user.id}
                    className="ac-item"
                    onMouseDown={(e) => {
                      e.preventDefault();
                      pickAc(item);
                    }}
                  >
                    <span className="ac-name">@{item.user.username}</span>
                    <span className="ac-disp">{item.user.display_name}</span>
                  </div>
                ))}
              </div>
            )}
            {pendingFiles.length > 0 && (
              <div className="pending-files">
                {pendingFiles.map((f, i) => (
                  <span
                    key={i}
                    className="pf-chip clickable"
                    data-testid="pending-file-chip"
                    onClick={() => openPendingFilePreview(f, i)}
                  >
                    <button
                      type="button"
                      className="pf-chip-main"
                      title={`点击预览：${f.name}`}
                      onClick={(e) => {
                        e.stopPropagation();
                        openPendingFilePreview(f, i);
                      }}
                    >
                      <span>{f.type.startsWith("image/") ? "🖼" : "📄"}</span>
                      <span className="pf-name">{f.name}</span>
                      <i>{fmtSize(f.size)}</i>
                    </button>
                    <button
                      type="button"
                      className="pf-chip-x"
                      aria-label={`移除待发文件 ${f.name}`}
                      onClick={(e) => {
                        e.stopPropagation();
                        const attachment = pendingUploaded.current.get(f);
                        pendingUploaded.current.delete(f);
                        pendingUploadKeys.current.delete(f);
                        if (attachment) void files.removeUnsent(attachment.id).catch(() => {});
                        setPendingFiles((p) => p.filter((_, j) => j !== i));
                        setStagedPreview((cur) =>
                          cur?.kind === "pending" && cur.file === f ? null : cur,
                        );
                      }}
                    >
                      ✕
                    </button>
                  </span>
                ))}
              </div>
            )}
            {activeConvHasSupervisor && slash && (
              <div
                className="composer-popover slash-palette"
                data-testid="slash-palette"
                onClick={(e) => e.stopPropagation()}
              >
                <div className="slash-palette-head">
                  <div className="slash-tabs" role="tablist">
                    <button
                      type="button"
                      role="tab"
                      aria-selected={slashTab === "templates"}
                      className={`slash-tab ${slashTab === "templates" ? "active" : ""}`}
                      onClick={() => {
                        setSlashTab("templates");
                        setSlashIdx(0);
                      }}
                    >
                      模板库
                    </button>
                    <button
                      type="button"
                      role="tab"
                      aria-selected={slashTab === "commands"}
                      className={`slash-tab ${slashTab === "commands" ? "active" : ""}`}
                      onClick={() => {
                        setSlashTab("commands");
                        setSlashIdx(0);
                      }}
                    >
                      快捷指令
                    </button>
                  </div>
                  <span className="slash-hint">↑↓ 选择 · Enter 确认</span>
                </div>
                <div className="slash-list">
                  {slashItems.length === 0 ? (
                    <div className="slash-empty">无匹配指令或模板</div>
                  ) : (
                    slashItems.map((item, idx) => (
                      <button
                        key={item.id}
                        type="button"
                        className={`slash-item ${idx === slashIdx ? "active" : ""}`}
                        data-testid={`slash-item-${item.id}`}
                        onMouseEnter={() => setSlashIdx(idx)}
                        onMouseDown={(e) => {
                          e.preventDefault();
                          applySlashItem(item);
                        }}
                      >
                        <span className="slash-item-main">
                          <strong className="slash-cmd">{item.command}</strong>
                          <span className="slash-sep">·</span>
                          <span className="slash-title">{item.title}</span>
                          {item.description && (
                            <span className="slash-desc">({item.description})</span>
                          )}
                        </span>
                        {idx === slashIdx && <span className="slash-enter">Enter</span>}
                      </button>
                    ))
                  )}
                </div>
              </div>
            )}
            {activeConvHasSupervisor && showTemplates && (
              <div
                className="composer-popover template-popover"
                data-testid="template-popover"
                onClick={(e) => e.stopPropagation()}
              >
                <div className="tpl-head">
                  <strong>常用指令与模板库</strong>
                  <div className="tpl-head-actions">
                    {!editingTpl && (
                      <button
                        type="button"
                        className="btn-xs"
                        data-testid="tpl-new-btn"
                        onClick={() =>
                          setEditingTpl({
                            title: "",
                            command: "",
                            description: "",
                            body: "",
                          })
                        }
                      >
                        + 新建模板
                      </button>
                    )}
                    <button
                      type="button"
                      className="icon-btn"
                      aria-label="关闭模板库"
                      onClick={() => {
                        setShowTemplates(false);
                        setEditingTpl(null);
                      }}
                    >
                      ✕
                    </button>
                  </div>
                </div>
                {editingTpl ? (
                  <div className="tpl-form" data-testid="tpl-editor-form">
                    <input
                      type="text"
                      placeholder="模板名称（如：安全审计）"
                      value={editingTpl.title}
                      onChange={(e) =>
                        setEditingTpl((cur) => (cur ? { ...cur, title: e.target.value } : cur))
                      }
                    />
                    <input
                      type="text"
                      placeholder="斜杠别名（可选，如：audit）"
                      value={editingTpl.command}
                      onChange={(e) =>
                        setEditingTpl((cur) => (cur ? { ...cur, command: e.target.value } : cur))
                      }
                    />
                    <input
                      type="text"
                      placeholder="简短说明（可选）"
                      value={editingTpl.description}
                      onChange={(e) =>
                        setEditingTpl((cur) =>
                          cur ? { ...cur, description: e.target.value } : cur,
                        )
                      }
                    />
                    <textarea
                      rows={3}
                      placeholder="提示词内容（支持 {{project}}、{{coder}}、{{reviewer}} 变量）"
                      value={editingTpl.body}
                      onChange={(e) =>
                        setEditingTpl((cur) => (cur ? { ...cur, body: e.target.value } : cur))
                      }
                    />
                    <div className="tpl-form-actions">
                      <button type="button" onClick={() => setEditingTpl(null)}>
                        取消
                      </button>
                      <button
                        type="button"
                        className="primary"
                        disabled={!editingTpl.title.trim() || !editingTpl.body.trim()}
                        onClick={() => {
                          setTemplates((cur) => upsertPromptTemplate(cur, editingTpl, tplScope));
                          setEditingTpl(null);
                        }}
                      >
                        保存模板
                      </button>
                    </div>
                  </div>
                ) : (
                  <div className="tpl-list">
                    {templates.map((tpl) => (
                      <div key={tpl.id} className="tpl-row">
                        <button
                          type="button"
                          className="tpl-pick"
                          onClick={() => insertTemplatePrompt(tpl)}
                        >
                          <div className="tpl-pick-top">
                            {tpl.command && <span className="tpl-cmd">/{tpl.command}</span>}
                            <strong>{tpl.title}</strong>
                          </div>
                          <span className="tpl-desc">{tpl.description || tpl.body}</span>
                        </button>
                        <div className="tpl-row-ops">
                          <button
                            type="button"
                            className="btn-xs"
                            title="编辑模板"
                            onClick={() =>
                              setEditingTpl({
                                id: tpl.id,
                                title: tpl.title,
                                command: tpl.command ?? "",
                                description: tpl.description,
                                body: tpl.body,
                              })
                            }
                          >
                            编辑
                          </button>
                          {!tpl.builtin && (
                            <button
                              type="button"
                              className="btn-xs danger"
                              title="删除模板"
                              onClick={() =>
                                setTemplates((cur) => deletePromptTemplate(cur, tpl.id, tplScope))
                              }
                            >
                              删
                            </button>
                          )}
                        </div>
                      </div>
                    ))}
                  </div>
                )}
              </div>
            )}
            {activeConvHasSupervisor &&
              conv.kind === "group" &&
              mentionConflictPrompt &&
              !s.editingMessage && (() => {
                const liveConflicts = findConflictingSupervisorMentions(
                  text,
                  mentionConflictPrompt.targetUsername,
                  getGroupSupervisorUsernames(),
                );
                if (liveConflicts.length === 0) return null;
                return (
                  <div className="ai-conflict-bar" data-testid="ai-mention-conflict-bar">
                    <span className="ai-conflict-text">
                      草稿中仍包含其他主管提及 {liveConflicts.map((u) => `@${u}`).join("、")}（将同时唤醒多位主管，当前目标 @{mentionConflictPrompt.targetUsername}）
                    </span>
                    <span className="ai-pending-actions">
                      <button
                        type="button"
                        className="btn-xs"
                        data-testid="ai-conflict-keep"
                        onClick={() => setMentionConflictPrompt(null)}
                      >
                        保留 @
                      </button>
                      <button
                        type="button"
                        className="btn-xs primary"
                        data-testid="ai-conflict-remove"
                        onClick={() => removeConflictingHandwrittenMentions(liveConflicts)}
                      >
                        移除冲突 @
                      </button>
                    </span>
                  </div>
                );
              })()}
            {activeConvHasSupervisor && pendingAiAction && !s.editingMessage && (() => {
              const pendingPlan = planPendingAiAction(
                pendingAiAction,
                text,
                MAX_CHAT_MESSAGE_CHARS,
                conv.kind === "group"
                  ? getDraftAutoMention(s.drafts[conv.id]?.ai, text)
                  : undefined,
              );
              const isBatch = pendingAiAction.kind === "summarize_selected";
              return (
                <div className="ai-pending-bar" data-testid="ai-pending-bar">
                  <span className="ai-ref-text">
                    {pendingPlan.mentionOmittedForLimit
                      ? isBatch
                        ? `待「AI 总结」已保留 ${pendingAiAction.items.length} 条消息 · 还需删减 ${pendingPlan.charsNeeded} 字以添加 @${pendingAiAction.mention_username}`
                        : `待「问主管」已保留目标消息 · 还需删减 ${pendingPlan.charsNeeded} 字以添加 @${pendingAiAction.mention_username}`
                      : isBatch
                        ? `已保留 ${pendingAiAction.items.length} 条待总结消息，现可添加 @${pendingAiAction.mention_username}`
                        : `已保留目标消息，现可添加 @${pendingAiAction.mention_username}`}
                  </span>
                  <span className="ai-pending-actions">
                    <button
                      type="button"
                      className="btn-xs primary"
                      data-testid="ai-pending-apply"
                      disabled={pendingPlan.mentionOmittedForLimit}
                      onClick={applyPendingAiAction}
                    >
                      {isBatch ? "继续 AI 总结" : "继续问主管"}
                    </button>
                    {isBatch && (
                      <button
                        type="button"
                        className="btn-xs"
                        data-testid="ai-pending-reselect"
                        onClick={restorePendingSelection}
                      >
                        返回多选
                      </button>
                    )}
                    <button
                      type="button"
                      className="icon-btn"
                      data-testid="ai-pending-cancel"
                      title="取消待处理操作"
                      aria-label="取消待处理操作"
                      onClick={cancelPendingAiAction}
                    >
                      ✕
                    </button>
                  </span>
                </div>
              );
            })()}
            {activeConvHasSupervisor && aiRefMsgs.length > 0 && (
              <div className="ai-ref-bar" data-testid="ai-ref-bar">
                <span className="ai-ref-text">
                  已附加 {aiRefMsgs.length} 条引用消息
                  {aiRefMsgs.length === 1
                    ? `（${aiRefMsgs[0].sender_name}: ${aiRefMsgs[0].content.slice(0, 36)}）`
                    : ""}
                </span>
                <button
                  type="button"
                  className="icon-btn"
                  aria-label="清除引用消息"
                  onClick={() => {
                    setAiRefMsgs([]);
                    syncAiDraft({ refMsgs: [] });
                  }}
                >
                  ✕
                </button>
              </div>
            )}
            {sendErr && <div className="pf-err">{sendErr}</div>}
            <div className="composer-box">
              {activeConvHasSupervisor && (
                <div className="ai-context-strip" data-testid="ai-context-strip">
                  <label className="ai-ctx-pill">
                    <span className="ai-ctx-label">项目:</span>
                    <select
                      ref={aiProjectRef}
                      aria-label="项目"
                      data-testid="ai-ctx-project"
                      value={aiProjectId}
                      onChange={(e) => {
                        setAiProjectId(e.target.value);
                        syncAiDraft({ projectId: e.target.value });
                      }}
                    >
                      <option value="">自动</option>
                      {aiProjects.map((p) => (
                        <option key={p.id} value={p.id}>
                          {p.name}
                        </option>
                      ))}
                    </select>
                  </label>
                  <label className="ai-ctx-pill">
                    <span className="ai-ctx-label">身份:</span>
                    <select
                      aria-label="身份"
                      data-testid="ai-ctx-identity"
                      value={aiIdentityId}
                      onChange={(e) => {
                        setAiIdentityId(e.target.value);
                        syncAiDraft({ identityId: e.target.value });
                      }}
                    >
                      <option value="">主管自动派发</option>
                      {aiIdentities.map((it) => (
                        <option key={it.id} value={it.id}>
                          {it.name} ({it.mode === "write" ? "读写" : "只读"})
                        </option>
                      ))}
                    </select>
                  </label>
                  <label className="ai-ctx-pill">
                    <span className="ai-ctx-label">模型:</span>
                    <input
                      ref={aiModelRef}
                      aria-label="模型覆写"
                      data-testid="ai-ctx-model"
                      list={`ai-models-${conv.id}`}
                      value={aiModelOverride}
                      onChange={(e) => {
                        setAiModelOverride(e.target.value);
                        syncAiDraft({ modelOverride: e.target.value });
                      }}
                      placeholder="默认"
                    />
                    <datalist id={`ai-models-${conv.id}`}>
                      {aiModelOptions.map((m) => (
                        <option key={m} value={m} />
                      ))}
                    </datalist>
                  </label>
                  <label className="ai-ctx-pill">
                    <span className="ai-ctx-label">思考:</span>
                    <select
                      aria-label="思考档位"
                      data-testid="ai-ctx-thinking"
                      value={aiThinkingLevel}
                      onChange={(e) => {
                        setAiThinkingLevel(e.target.value);
                        syncAiDraft({ thinkingLevel: e.target.value });
                      }}
                    >
                      {THINKING_OPTIONS.map((opt) => (
                        <option key={opt.value} value={opt.value}>
                          {opt.label}
                        </option>
                      ))}
                    </select>
                  </label>
                  <label className="ai-ctx-pill">
                    <span className="ai-ctx-label">权限:</span>
                    <select
                      aria-label="权限策略"
                      data-testid="ai-ctx-permission"
                      value={aiPermissionPolicy}
                      onChange={(e) => {
                        const v = e.target.value as "" | "ask" | "auto_read" | "allow_all";
                        setAiPermissionPolicy(v);
                        syncAiDraft({ permissionPolicy: v });
                      }}
                    >
                      {PERMISSION_OPTIONS.map((opt) => (
                        <option key={opt.value} value={opt.value}>
                          {opt.label}
                        </option>
                      ))}
                    </select>
                  </label>
                </div>
              )}
              <textarea
                ref={taRef}
                value={text}
                placeholder={
                  activeConvHasSupervisor
                    ? "输入消息或 / 唤起快捷指令，Enter 发送，Shift+Enter 换行"
                    : "输入消息，Enter 发送，Shift+Enter 换行"
                }
                onBeforeInput={(e) => syncTextareaSelection(e.currentTarget)}
                onFocus={(e) => syncTextareaSelection(e.currentTarget)}
                onMouseUp={(e) => syncTextareaSelection(e.currentTarget)}
                onKeyUp={(e) => syncTextareaSelection(e.currentTarget)}
                onChange={(e) => {
                  const nextVal = e.target.value;
                  const selStart = e.target.selectionStart;
                  const selEnd = e.target.selectionEnd;
                  const nextCaret =
                    typeof selStart === "number" && selStart === selEnd ? selStart : null;
                  const editRange = resolveTextEditRange(
                    text,
                    nextVal,
                    taSelectionRef.current,
                    nextCaret,
                  );
                  syncTextareaSelection(e.target);
                  onInput(nextVal, editRange);
                }}
                onPaste={onPaste}
                onSelect={(e) => {
                  syncTextareaSelection(e.currentTarget);
                  if (slash) {
                    const caret = e.currentTarget.selectionStart ?? text.length;
                    const sq = extractSlashQuery(text, caret);
                    setSlash(sq);
                    if (!sq) setSlashIdx(0);
                  }
                }}
                onKeyDown={(e) => {
                  if (activeConvHasSupervisor && slash && slashItems.length > 0) {
                    const curCaret = e.currentTarget.selectionStart ?? text.length;
                    const validSlash = resolveSlashReplacementRange(text, curCaret);
                    if (!validSlash) {
                      setSlash(null);
                    } else {
                      if (e.key === "ArrowDown") {
                        e.preventDefault();
                        setSlashIdx((i) => (i + 1) % slashItems.length);
                        return;
                      }
                      if (e.key === "ArrowUp") {
                        e.preventDefault();
                        setSlashIdx((i) => (i - 1 + slashItems.length) % slashItems.length);
                        return;
                      }
                      if ((e.key === "Enter" && !e.shiftKey) || e.key === "Tab") {
                        e.preventDefault();
                        applySlashItem(slashItems[slashIdx] ?? slashItems[0]);
                        return;
                      }
                    }
                  }
                  if (e.key === "Enter" && !e.shiftKey) {
                    e.preventDefault();
                    if (acItems.length > 0) {
                      pickAc(acItems[0]);
                    } else {
                      send();
                    }
                  }
                  if (e.key === "Escape") {
                    if (slash) setSlash(null);
                    else if (showTemplates) {
                      setShowTemplates(false);
                      setEditingTpl(null);
                    } else if (ac) setAc(null);
                    else if (emojiPick) setEmojiPick(null);
                    else if (s.editingMessage) cancelEdit();
                    else if (s.replyingTo) clearReplyTarget();
                  }
                }}
                rows={3}
              />
              <div className="composer-tools">
                <button
                  type="button"
                  className="icon-btn"
                  title="表情"
                  aria-label="表情"
                  onClick={() => {
                    setShowEmoji((v) => !v);
                    setShowCode(false);
                  }}
                >
                  <SmileIcon size={18} />
                </button>
                <button
                  type="button"
                  className="icon-btn"
                  title="发送图片"
                  aria-label="发送图片"
                  onClick={() => imgInput.current?.click()}
                >
                  <ImageIcon size={18} />
                </button>
                <button
                  type="button"
                  className="icon-btn"
                  title="发送文件（也可直接粘贴）"
                  aria-label="发送文件"
                  onClick={() => fileInput.current?.click()}
                >
                  <PaperclipIcon />
                </button>
                <button
                  type="button"
                  className="icon-btn"
                  title="插入代码片段"
                  aria-label="插入代码片段"
                  onClick={() => {
                    setShowCode((v) => !v);
                    setShowEmoji(false);
                  }}
                >
                  <CodeIcon size={18} />
                </button>
                <VoiceRecorder
                  convId={conv.id}
                  disabled={sending || mutBusy}
                  onError={setMutErr}
                />
                {conv.kind === "group" && (
                  <button
                    className="icon-btn"
                    title="发起投票"
                    aria-label="发起投票"
                    onClick={() => setShowPoll(true)}
                  >
                    <PollIcon />
                  </button>
                )}
                {activeConvHasSupervisor && (
                  <button
                    type="button"
                    className={`icon-btn composer-tpl-btn ${showTemplates ? "active" : ""}`}
                    data-testid="composer-template-btn"
                    title="模板库"
                    aria-label="模板库"
                    onClick={() => {
                      setShowTemplates((v) => !v);
                      setShowEmoji(false);
                      setShowCode(false);
                      setSlash(null);
                    }}
                  >
                    <svg
                      width="18"
                      height="18"
                      viewBox="0 0 24 24"
                      fill="none"
                      stroke="currentColor"
                      strokeWidth="1.9"
                      strokeLinecap="round"
                      strokeLinejoin="round"
                      aria-hidden="true"
                    >
                      <path d="M4 19.5A2.5 2.5 0 0 1 6.5 17H20" />
                      <path d="M6.5 2H20v20H6.5A2.5 2.5 0 0 1 4 19.5v-15A2.5 2.5 0 0 1 6.5 2z" />
                      <line x1="9" y1="7" x2="16" y2="7" />
                      <line x1="9" y1="11" x2="15" y2="11" />
                    </svg>
                  </button>
                )}
                <button
                  className="primary send-btn"
                  onClick={send}
                  disabled={
                    sending ||
                    mutBusy ||
                    (!text.trim() && pendingFiles.length === 0 && !(reuse && !reuse.expired))
                  }
                >
                  {s.editingMessage ? (mutBusy ? "保存中…" : "保存") : sending ? "发送中…" : "发送"}
                </button>
              </div>
            </div>
          </>
        )}
      </footer>
      )}
      {showInfo && (
        <>
          <button
            type="button"
            className="slide-mask"
            aria-label="关闭面板"
            data-testid="slide-mask"
            onClick={() => setShowInfo(false)}
          />
          <GroupInfo
            conv={conv}
            onClose={() => setShowInfo(false)}
            onPreview={openPreview}
          />
        </>
      )}
      {showPoll && conv.kind === "group" && (
        <NewPollModal convId={conv.id} onClose={() => setShowPoll(false)} />
      )}
      {fwdMsg && (
        <ForwardModal message={fwdMsg} onClose={() => setFwdMsg(null)} />
      )}
      {/* MF2 批量转发：确认后走 forward-batch（结果 toast + 旧服务端兜底在调用方） */}
      {fwdBatch && (
        <ForwardModal
          submit={{
            title: `${fwdBatch.mode === "merged" ? "合并转发" : "逐条转发"} ${fwdBatch.ids.length} 条消息`,
            run: (targets) => submitBatchForward(fwdBatch.mode, fwdBatch.ids, targets),
          }}
          onClose={() => setFwdBatch(null)}
        />
      )}
      {/* MF2 记录内附件条目转发：POST /messages/{outerId}/forward + record_attachment_id */}
      {fwdRecord && (
        <ForwardModal
          submit={{
            title: `转发附件 ${fwdRecord.fileName}`,
            run: (targets) => submitRecordForward(fwdRecord.outerId, fwdRecord.attachmentId, targets),
          }}
          onClose={() => setFwdRecord(null)}
        />
      )}
      {/* MF2 记录查看页（嵌套层下钻在组件 state；外层被撤回时显示不可用） */}
      {recordView && (
        <ChatRecordView
          view={{
            ...recordView,
            error: recordView.error || recordDead(recordView.outerId),
          }}
          onClose={() => setRecordView(null)}
          onPopLevel={popRecordLevel}
          onPushLevel={pushRecordLevel}
          onPreview={openRecordPreview}
        />
      )}

      {/* 附件预览 / 大图查看器（桌面端居中弹窗，移动端右侧可收起/展开覆盖层；支持已发/已收与待发文件） */}
      {activePreviewTarget && (
        <FilePreview
          variant="chat"
          target={activePreviewTarget}
          openSeq={previewSeq}
          onClose={closeAllPreview}
          shouldIgnoreClick={() => isGhostClick(previewAt.current)}
          onMobileCollapsedChange={setPreviewCollapsed}
          toolbarActions={
            preview ? (
              preview.rec ? (
                /* MF2-C8 记录上下文：恰为 下载 → 转发（关闭在右侧 pv-head 固定位置） */
                <>
                  <button
                    type="button"
                    className="pv-act"
                    data-testid="viewer-download"
                    onClick={() => {
                      if (!isGhostClick(previewAt.current)) void saveAttachment(preview.att);
                    }}
                  >
                    <DownloadIcon />
                    <span>下载</span>
                  </button>
                  <button
                    type="button"
                    className="pv-act"
                    data-testid="viewer-forward"
                    onClick={() => {
                      if (isGhostClick(previewAt.current)) return;
                      setFwdRecord({
                        outerId: preview.rec!.outerId,
                        attachmentId: preview.rec!.attachmentId,
                        fileName: preview.att.file_name,
                      });
                    }}
                  >
                    <ForwardIcon />
                    <span>转发</span>
                  </button>
                </>
              ) : (
                <>
                  {preview.m &&
                    itemsFor(preview.m)
                      .filter((it) => ["reply", "forward", "recall"].includes(it.action))
                      .map((it) => (
                        <button
                          key={it.action}
                          type="button"
                          className={`pv-act ${it.danger ? "danger" : ""}`}
                          data-testid={`viewer-${it.action}`}
                          title={it.label}
                          onClick={() => {
                            if (isGhostClick(previewAt.current)) return;
                            const m = preview.m!;
                            closeAllPreview();
                            runMenuAction(m, it.action);
                          }}
                        >
                          {menuIcon(it.action)}
                          <span>{it.label}</span>
                        </button>
                      ))}
                  {!preview.att.recalled && (
                    <button
                      type="button"
                      className="pv-act"
                      data-testid="viewer-download"
                      onClick={() => {
                        if (!isGhostClick(previewAt.current)) void saveAttachment(preview.att);
                      }}
                    >
                      <DownloadIcon />
                      <span>下载</span>
                    </button>
                  )}
                </>
              )
            ) : undefined
          }
        />
      )}

      {/* MM2：统一消息菜单（图标+文字）；附件不再有单独的右键菜单 */}
      {msgMenu && (
        <CtxMenu
          x={msgMenu.x}
          y={msgMenu.y}
          onClose={() => {
            if (!isGhostClick(menuAt.current)) setMsgMenu(null);
          }}
        >
          {itemsFor(msgMenu.m).map((it) => (
            <div
              key={it.action}
              className={`ctx-item ${it.danger ? "danger" : ""}`}
              data-testid={`msg-menu-${it.action}`}
              onClick={() => {
                if (!isGhostClick(menuAt.current)) runMenuAction(msgMenu.m, it.action);
              }}
            >
              {menuIcon(it.action)}
              <span>{it.label}</span>
            </div>
          ))}
        </CtxMenu>
      )}

      {/* MM2：触屏点按 → 底部动作面板（同一套菜单项 + 取消）。
          打开后 GHOST_CLICK_MS 内的 click 按幽灵点击忽略（Android WebView 兼容 click
          会落到刚打开的面板项/遮罩上）；面板仅由触屏点按打开 */}
      {sheet && (
        <div
          className="sheet-mask"
          data-testid="action-sheet"
          onClick={() => {
            if (!isGhostClick(sheetAt.current)) setSheet(null);
          }}
        >
          <div className="action-sheet" onClick={(e) => e.stopPropagation()}>
            {itemsFor(sheet.m).map((it) => (
              <button
                key={it.action}
                type="button"
                className={`sheet-item ${it.danger ? "danger" : ""}`}
                data-testid={`msg-menu-${it.action}`}
                onClick={() => {
                  if (!isGhostClick(sheetAt.current)) runMenuAction(sheet.m, it.action);
                }}
              >
                {menuIcon(it.action)}
                <span>{it.label}</span>
              </button>
            ))}
            <button
              type="button"
              className="sheet-item sheet-cancel"
              onClick={() => {
                if (!isGhostClick(sheetAt.current)) setSheet(null);
              }}
            >
              取消
            </button>
          </div>
        </div>
      )}

      {supDrawer.open && (
        <SubagentDrawer
          supervisor={activeSupervisor}
          conversationId={conv.id}
          hostId={
            supDrawer.hostId ??
            activeSupervisor?.host_id ??
            activeSupervisorHost?.id ??
            null
          }
          initialTab={supDrawer.tab}
          initialRunId={supDrawer.runId}
          initialFallbackRef={supDrawer.fallbackRef ?? null}
          initialFallbackApproval={supDrawer.fallbackApproval ?? null}
          onOpenConfig={
            activeSupervisorHost
              ? () => {
                  setSupDrawer({ open: false, tab: "subagents", runId: null });
                  setShowSupConfig(true);
                }
              : undefined
          }
          onClose={() => setSupDrawer({ open: false, tab: "subagents", runId: null })}
        />
      )}

      {showSupConfig && activeSupervisorHost && (
        <SupervisorConfigModal
          host={activeSupervisorHost}
          onClose={() => setShowSupConfig(false)}
        />
      )}

      {/* 轻量操作反馈 */}
      {hint && <div className="op-hint">{hint}</div>}
    </main>
  );
}
