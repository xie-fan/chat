import {
  forwardRef,
  memo,
  useCallback,
  useEffect,
  useImperativeHandle,
  useMemo,
  useRef,
  useState,
} from "react";
import { files, getServer, msgs as msgsApi, serverScope, session } from "../../api";
import { newClientId } from "../../clientId";
import { hostBridge, type StagedAttachmentPayload } from "../../hostBridge";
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
import {
  clearDraftAiSentRefs,
  commitDraft,
  getDraft,
  getState,
  isPersonalAgentActiveDm,
  patchDraftAi,
  personalAgentAccountKeyOf,
  selectPersonalAgent,
  setDraft,
  setDraftReuse,
  setState,
  stageDraftText,
  upsertMessage,
  useAppSelector,
} from "../../store";
import type { AiContext, AttachmentView, ConversationView, MemberView, MessageView, SupervisorSummaryView } from "../../types";
import { sendChat, sendTyping } from "../../ws";
import { confirmDialog } from "../Modal";
import { useMobileLayout } from "../useMobileViewport";
import {
  ChevronDownIcon,
  CodeIcon,
  ImageIcon,
  PaperclipIcon,
  PollIcon,
  SlidersIcon,
  SmileIcon,
} from "../icons";
import VoiceRecorder from "./VoiceRecorder";
import { holdWebview } from "../../nativeCore";
import { recordLabel } from "./chatRecord";
import {
  editRejected,
  fmtSize,
  kindLabel,
  ownsEditResult,
  prepareEditSubmission,
  uploadPendingAttachments,
  type ComposerHandle,
  type EditSubmission,
} from "./chatTypes";
import { isSupervisorUser } from "../supervisor/supervisorMeta";
import { orderedSelectedIds, type MultiSelect } from "./multiSelect";
import {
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

import { msgDeletedText } from "./msgMenu";
import { planComposeSend } from "./personalAgentChat";
import { bindStyles } from "../../styles/cx";
import styles from "./ChatView.module.css";

const cx = bindStyles(styles);

async function fileToBase64(file: File): Promise<string> {
  const bytes = new Uint8Array(await file.arrayBuffer());
  let binary = "";
  for (let i = 0; i < bytes.length; i += 0x8000) {
    binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  }
  return btoa(binary);
}

const COMPOSER_EMOJIS = [
  "😀", "😄", "😂", "🥰", "😎", "🤔", "😮", "😭",
  "👍", "👏", "🙏", "🎉", "🔥", "❤️", "✨", "🚀",
  "👀", "✅", "❌", "⚠️", "💡", "💻", "📦", "🐛",
];

export interface ChatComposerProps {
  conv: ConversationView;
  readonly: boolean;
  isLocalSupDm: boolean;
  members: MemberView[];
  msMode: boolean;
  ms: MultiSelect | null;
  activeConvHasSupervisor: boolean;
  activeSupervisorTarget: { bot_user_id: string; username: string } | null;
  starterSummary: SupervisorSummaryView | null;
  isActiveSupervisorLocal: boolean;
  onShowHint: (hint: string) => void;
  onRestoreSelection: (ms: MultiSelect | null) => void;
  msSelectedCount: number;
  reuse?: DraftReuse;
  reuseUrls: Record<string, string>;
  emojiPickOpen: boolean;
  mutBusy: boolean;
  mutErr: string | null;
  viewOwnerRef: React.MutableRefObject<object | null>;
  onSetMutBusy: (busy: boolean) => void;
  onSetMutErr: (err: string | null) => void;
  onClearEmojiPick: () => void;
  onOpenPoll: () => void;
  onOpenPendingFilePreview: (file: File, index: number) => void;
  onOpenReusePreview: (chip: DraftReuse) => void;
  onClearStagedPreviewForFile: (file: File) => void;
  onClearStagedPreviewForFiles: (files: File[]) => void;
  onClearStagedPreviewForReuse: (attachmentId: string) => void;
  onOpenBatchForward: (mode: "separate" | "merged") => void;
  onExitMultiSelect: () => void;
  onScrollToBottom: () => void;
}

const ChatComposer = memo(
  forwardRef<ComposerHandle, ChatComposerProps>(function ChatComposer(
    {
      conv,
      readonly,
      isLocalSupDm,
      members,
      msMode,
      ms,
      activeConvHasSupervisor,
      activeSupervisorTarget,
      starterSummary,
      isActiveSupervisorLocal,
      onShowHint: showHint,
      onRestoreSelection: setMs,
      msSelectedCount,
      reuse,
      reuseUrls,
      emojiPickOpen,
      mutBusy,
      mutErr,
      viewOwnerRef,
      onSetMutBusy,
      onSetMutErr,
      onClearEmojiPick,
      onOpenPoll,
      onOpenPendingFilePreview,
      onOpenReusePreview,
      onClearStagedPreviewForFile,
      onClearStagedPreviewForFiles,
      onClearStagedPreviewForReuse,
      onOpenBatchForward,
      onExitMultiSelect,
      onScrollToBottom,
    },
    ref,
  ) {
    const meId = useAppSelector((s) => s.me?.id);
    const paAccountKey = personalAgentAccountKeyOf(getServer(), meId);
    const personalAgent = useAppSelector((s) => selectPersonalAgent(s, paAccountKey));
    const isPaActiveDm = isPersonalAgentActiveDm(personalAgent, conv.id);
    const allSupervisors = useAppSelector((s) => s.supervisors);
    const modelProfiles = useAppSelector((s) => s.modelProfiles);
    const localAgents = useAppSelector((s) => s.localAgents);
    const replyingTo = useAppSelector((s) => s.replyingTo);
    const editingMessage = useAppSelector((s) => s.editingMessage);

    // 输入框初值取当前会话草稿（含未广播的活跃输入缓冲）
    const [text, setText] = useState(() => getDraft(conv.id)?.text ?? "");
    const textRef = useRef(text);
    textRef.current = text;

    const [ac, setAc] = useState<{ start: number; prefix: string } | null>(null);
    const [showEmoji, setShowEmoji] = useState(false);
    const [showCode, setShowCode] = useState(false);
    const [codeLang, setCodeLang] = useState("ts");
    const [codeBody, setCodeBody] = useState("");
    const [pendingFiles, setPendingFiles] = useState<File[]>([]);
    const [sending, setSending] = useState(false);
    useEffect(() => {
      if (sending || mutBusy || pendingFiles.length || showCode) return holdWebview();
    }, [sending, mutBusy, pendingFiles.length, showCode]);
    const [sendErr, setSendErr] = useState<string | null>(null);
    const [aiStripOpen, setAiStripOpen] = useState(false);
    const isMobile = useMobileLayout();

    const fileInput = useRef<HTMLInputElement>(null);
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

    const lastTypingSent = useRef(0);
    const draftBeforeEdit = useRef("");
    const prevConv = useRef<string | null>(conv.id);
    const pendingUploaded = useRef(new Map<File, AttachmentView>());
    const pendingUploadKeys = useRef(new Map<File, string>());
    const mutation = useRef<object | null>(null);
    const editSubmission = useRef<EditSubmission | null>(null);
    const draftRevision = useRef(0);

    const gen = session();

    const restoreDraftReplyForConv = useCallback((convId: string): MessageView | null => {
      const savedReply = getDraft(convId)?.ai?.reply_to;
      return savedReply ? resolveDraftReplyTarget(savedReply, getState().messages[convId] ?? []) : null;
    }, []);
    const clearReplyTarget = () => {
      setState({ replyingTo: null });
      patchDraftAi(conv.id, { reply_to: undefined });
    };

    // 内联 AI 上下文条状态（随会话草稿持久化，切换会话自动保存/恢复）
    const [aiProjectId, setAiProjectId] = useState(() =>
      (getDraft(conv.id)?.ai?.project_id ?? ""),
    );
    const [aiIdentityId, setAiIdentityId] = useState(() =>
      (getDraft(conv.id)?.ai?.identity_id ?? ""),
    );
    const [aiModelOverride, setAiModelOverride] = useState(() =>
      (getDraft(conv.id)?.ai?.model_override ?? ""),
    );
    const [aiThinkingLevel, setAiThinkingLevel] = useState(() =>
      (getDraft(conv.id)?.ai?.thinking_level ?? ""),
    );
    const [aiPermissionPolicy, setAiPermissionPolicy] = useState<
      "" | "ask" | "auto_read" | "allow_all"
    >(() =>
      (getDraft(conv.id)?.ai?.permission_policy ?? ""),
    );
    const [aiRefMsgs, setAiRefMsgs] = useState<DraftAiRefMsg[]>(() =>
      (getDraft(conv.id)?.ai?.referenced_messages ?? []),
    );
    const [pendingAiAction, setPendingAiAction] = useState<DraftAiPendingAction | null>(() =>
      (getDraft(conv.id)?.ai?.pending_action ?? null),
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
    const tplScope = { scope: serverScope(), userId: meId };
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
      setTemplates(loadPromptTemplates({ scope: serverScope(), userId: meId }));
    }, [meId, gen]);

    // 切换会话时从草稿恢复结构化 AI 选择（项目/身份/模型/思考/权限/引用消息）
    useEffect(() => {
      const saved = getDraft(conv.id)?.ai;
      const restored = restoreDraftReplyForConv(conv.id);
      if (restored) setState({ replyingTo: restored });
      taSelectionRef.current = null;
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
    }, [conv.id, gen, restoreDraftReplyForConv]);


    const uploadSession = useRef(gen);
    const sendInFlight = useRef<object | null>(null);

    const clearPendingUploads = useCallback(() => {
      // 不用新账号的凭据清理旧账号的上传，也不让旧请求写入新会话的重试缓存。
      if (uploadSession.current === session()) {
        void Promise.allSettled(
          [...pendingUploaded.current.values()].map((attachment) =>
            files.removeUnsent(attachment.id),
          ),
        );
      }
      uploadSession.current = session();
      pendingUploaded.current = new Map();
      pendingUploadKeys.current = new Map();
      sendInFlight.current = null;
      setSending(false);
      setPendingFiles([]);
    }, []);

    // 会话切换：把旧会话活跃草稿同步进 store，重置 composer 局部态，装载新会话草稿
    useEffect(() => {
      const oldConvId = prevConv.current;
      const sessionChanged = uploadSession.current !== gen;
      if (oldConvId != null && (oldConvId !== conv.id || sessionChanged)) {
        if (!sessionChanged) {
          setDraft(oldConvId, getState().editingMessage ? draftBeforeEdit.current : textRef.current);
        }
        draftBeforeEdit.current = "";
        clearPendingUploads();
        setAc(null);
        setSendErr(null);
        setShowEmoji(false);
        setShowCode(false);
        setAiStripOpen(false);
        mutation.current = null;
        draftRevision.current++;
        setState({ replyingTo: restoreDraftReplyForConv(conv.id), editingMessage: null });
        setText(getDraft(conv.id)?.text ?? "");
      }
      prevConv.current = conv.id;
    }, [conv.id, gen, clearPendingUploads, restoreDraftReplyForConv]);

    // 卸载时若存在未提交的活跃草稿，同步到 store
    useEffect(() => {
      return () => {
        if (prevConv.current) {
          commitDraft(prevConv.current);
        }
      };
    }, []);

    // MM2：复用发送被拒 → ws.ts 把文字退回草稿后发事件，这里把 composer 文本同步回来
    useEffect(() => {
      const onRestore = (e: Event) => {
        const { convId } = (e as CustomEvent<{ convId: string }>).detail;
        if (conv.id === convId) {
          setText(getDraft(convId)?.text ?? "");
        }
      };
      window.addEventListener("chat:composer-restore", onRestore);
      return () => window.removeEventListener("chat:composer-restore", onRestore);
    }, [conv.id]);

    const addPending = useCallback((list: Iterable<File>) => {
      const picked = Array.from(list);
      if (picked.length > 0) setPendingFiles((p) => [...p, ...picked]);
    }, []);

    const focusComposer = useCallback(() => {
      const target = taRef.current;
      if (!target) return;
      const owner = viewOwnerRef.current;
      target.focus();
      // A native dialog might still make the composer inert until its close commits.
      if (document.activeElement !== target) {
        requestAnimationFrame(() => {
          if (taRef.current === target && target.isConnected && viewOwnerRef.current === owner) {
            target.focus();
          }
        });
      }
    }, [viewOwnerRef]);

    const startEdit = useCallback(
      (m: MessageView) => {
        draftRevision.current++;
        draftBeforeEdit.current = textRef.current;
        setState({ editingMessage: m, replyingTo: null });
        setText(m.content);
        onSetMutErr(null);
        focusComposer();
      },
      [focusComposer, onSetMutErr],
    );

    const cancelEdit = useCallback(() => {
      draftRevision.current++;
      setState({ editingMessage: null, replyingTo: restoreDraftReplyForConv(conv.id) });
      setText(draftBeforeEdit.current);
      draftBeforeEdit.current = "";
      onSetMutErr(null);
    }, [onSetMutErr, conv.id, restoreDraftReplyForConv]);

    const applyReeditText = useCallback(
      async (entryText: string) => {
        if (!entryText) return;
        let next = textRef.current;
        if (next) {
          next = (await confirmDialog("替换当前输入？"))
            ? entryText
            : `${next}\n${entryText}`;
        } else {
          next = entryText;
        }
        setText(next);
        setDraft(conv.id, next);
        taRef.current?.focus();
      },
      [conv.id],
    );

    const applyStarterPrompt = useCallback(
      (prompt: string) => {
        setText(prompt);
        setDraft(conv.id, prompt);
        window.requestAnimationFrame(() => taRef.current?.focus());
      },
      [conv.id],
    );

    const isCurrentOwner = useCallback(
      (token: object | null) =>
        token != null &&
        token === viewOwnerRef.current &&
        gen === session() &&
        getState().activeConv === conv.id,
      [conv.id, gen, viewOwnerRef],
    );

    const submitEdit = async () => {
      const em = editingMessage;
      const t = text.trim();
      const token = viewOwnerRef.current;
      const rev = draftRevision.current;
      if (!em || !t || mutBusy || mutation.current != null || !isCurrentOwner(token)) return;
      let payload: EditSubmission;
      try {
        payload = prepareEditSubmission(editSubmission.current, em.id, t, em.edit_version ?? 0);
      } catch (e) {
        onSetMutErr(e instanceof Error ? e.message : "编辑失败");
        return;
      }
      editSubmission.current = payload;
      mutation.current = token;
      onSetMutBusy(true);
      onSetMutErr(null);
      const mine = () =>
        ownsEditResult(
          { token, rev, messageId: em.id, convId: conv.id, gen },
          {
            owner: viewOwnerRef.current,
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
        if (!isCurrentOwner(token)) return;
        const own = mine();
        setState((st) => ({
          messages: {
            ...st.messages,
            [conv.id]: upsertMessage(st.messages[conv.id] ?? [], updated),
          },
          ...(own ? { editingMessage: null, replyingTo: restoreDraftReplyForConv(conv.id) } : {}),
        }));
        if (own) {
          editSubmission.current = null;
          setText(draftBeforeEdit.current);
          draftBeforeEdit.current = "";
        }
      } catch (e) {
        if (!mine()) return;
        if (editRejected(e)) editSubmission.current = null;
        onSetMutErr(e instanceof Error ? e.message : "编辑失败");
      } finally {
        if (mutation.current === token) mutation.current = null;
        if (isCurrentOwner(token)) onSetMutBusy(false);
      }
    };

    const aiProjects = starterSummary?.projects ?? [];
    const aiIdentities = starterSummary?.identities ?? [];
    const aiModelOptions = Array.from(
      new Set([
        ...aiIdentities.map((it) => it.model).filter(Boolean),
        ...aiIdentities.flatMap((it) => (it.profiles ?? []).map((p) => p.model).filter(Boolean)),
        ...(isActiveSupervisorLocal
          ? [
              ...modelProfiles.map((p) => p.model).filter(Boolean),
              ...localAgents.map((a) => a.default_model ?? "").filter(Boolean),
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
      const savedReply = getDraft(conv.id)?.ai?.reply_to;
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
      for (const sup of allSupervisors) {
        if (memberIds.has(sup.bot_user_id)) add(sup.username);
      }
      if (activeSupervisorTarget?.username) add(activeSupervisorTarget.username);
      const savedReplyUser = getDraft(conv.id)?.ai?.reply_to?.sender_username;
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
        members.some((mem) => mem.user.id === m.sender_id &&
          (isSupervisorUser(mem.user) || allSupervisors.some((sup) => sup.bot_user_id === m.sender_id)));
      const targetSupUsername = supIsAuthor
        ? m.sender_username || activeSupervisorTarget?.username
        : activeSupervisorTarget?.username;
      const wasEditing = Boolean(getState().editingMessage);
      const base = wasEditing ? draftBeforeEdit.current : text;
      const groupMentionUsername = conv.kind === "group" ? targetSupUsername : undefined;
      const prevAutoMention =
        conv.kind === "group"
          ? getDraftAutoMention(getDraft(conv.id)?.ai, base)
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
      const msgs = getState().messages[conv.id] ?? [];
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
          ? getDraftAutoMention(getDraft(conv.id)?.ai, base)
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
      const items = filterPendingAiItems(pendingAiAction.items, getState().messages[conv.id] ?? [], {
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
          ? getDraftAutoMention(getDraft(conv.id)?.ai, text)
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
      const validItems = filterPendingAiItems(pendingAiAction.items, getState().messages[conv.id] ?? [], { forMultiSelect: true });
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
      if (!editingMessage) setDraft(conv.id, next, editRange);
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
        if (!editingMessage) setDraft(conv.id, cleaned);
        setSlash(null);
        setAiStripOpen(true);
        window.requestAnimationFrame(() => aiProjectRef.current?.focus());
        return;
      }
      if (item.action === "focus_model") {
        const cleaned = (text.slice(0, range.start) + text.slice(range.end)).trimStart();
        setText(cleaned);
        if (!editingMessage) setDraft(conv.id, cleaned);
        setSlash(null);
        setAiStripOpen(true);
        window.requestAnimationFrame(() => aiModelRef.current?.focus());
        return;
      }
      if (item.template) {
        insertTemplatePrompt(item.template, range);
      }
    };

    useImperativeHandle(
      ref,
      () => ({
        focus: focusComposer,
        getTextarea: () => taRef.current,
        addPending,
        startEdit,
        askSupervisorAbout,
        applyReeditText,
        applyStarterPrompt,
        clearPendingUploads,
      }),
      [focusComposer, addPending, startEdit, askSupervisorAbout, applyReeditText, applyStarterPrompt, clearPendingUploads],
    );

    const send = async () => {
      const t = text.trim();
      const owner = viewOwnerRef.current;
      if (readonly || sending || sendInFlight.current || mutBusy || !isCurrentOwner(owner)) return;
      if (editingMessage) {
        await submitEdit();
        return;
      }
      const chip = reuse && !reuse.expired ? reuse : undefined;
      if (!t && pendingFiles.length === 0 && !chip) return;
      const localOffline = isLocalSupDm && !getState().wsReady;
      if (localOffline && chip) {
        setSendErr("复用撤回附件需联网后发送");
        return;
      }
      const rt0 = replyingTo;
      const aiCtx = buildCurrentAiContext();
      const sendPlan = chip
        ? null
        : planComposeSend({
            isPersonalAgentActiveDm: isPaActiveDm,
            fileCount: pendingFiles.length,
            text: t,
            replyTo: rt0 ?? undefined,
            aiContext: aiCtx,
          });
      if (sendPlan && !sendPlan.ok) {
        setSendErr(sendPlan.error);
        return;
      }
      const attempt = {};
      sendInFlight.current = attempt;
      setSending(true);
      setSendErr(null);
      const sentText = text;
      const sentFiles = pendingFiles;
      const sentRefIds = aiRefMsgs.map((m) => m.id);
      const savedReplyAtSend = getDraft(conv.id)?.ai?.reply_to;
      const sentReply: SentAiReplyRef | undefined =
        rt0 && savedReplyAtSend && savedReplyAtSend.id === rt0.id
          ? { id: savedReplyAtSend.id, selection_id: savedReplyAtSend.selection_id }
          : undefined;
      const clearSentComposerContext = () => {
        const clearReply = shouldClearReplyAfterSend({
          convId: conv.id,
          sentReplyingTo: rt0,
          sentReply,
          curReplyingTo: getState().replyingTo,
          curSavedReply: getDraft(conv.id)?.ai?.reply_to,
        });
        clearDraftAiSentRefs(conv.id, sentRefIds, sentReply);
        if (clearReply) setState({ replyingTo: null });
        setSlash(null);
        setMentionConflictPrompt(null);
        setAiRefMsgs((cur) => unsentRefMsgs(cur, sentRefIds));
      };
      const still = () => sendInFlight.current === attempt && isCurrentOwner(owner);
      const assertCurrent = () => {
        if (!still()) throw new Error("会话已切换，附件未发送");
      };
      try {
        if (chip) {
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
          if (still()) {
            setText("");
            setAc(null);
            onClearStagedPreviewForReuse(chip.attachment_id);
            onScrollToBottom();
          }
          clearSentComposerContext();
          return;
        }
        const uploaded = pendingUploaded.current;
        const uploadKeys = pendingUploadKeys.current;
        const entries: {
          att: AttachmentView;
          local?: { file: File; staged: StagedAttachmentPayload };
        }[] = [];
        if (localOffline && sentFiles.length) {
          // 先暂存整批；还在线下时立即唤醒本机主管，重连后由 outbox 上传。
          for (const file of sentFiles) {
            assertCurrent();
            const dataBase64 = await fileToBase64(file);
            assertCurrent();
            const staged = await hostBridge.stageLocalAttachment({
              fileName: file.name || "attachment",
              mime: file.type || "application/octet-stream",
              dataBase64,
            });
            entries.push({
              att: {
                id: `local:${newClientId()}`,
                file_name: staged.file_name,
                mime: staged.mime,
                size: staged.size,
                duration_ms: staged.duration_ms ?? null,
                width: staged.width ?? null,
                height: staged.height ?? null,
              },
              local: { file, staged },
            });
          }
        } else {
          const atts = await uploadPendingAttachments(sentFiles, uploaded, uploadKeys, async (file, clientUploadId) => {
            assertCurrent();
            const att = await files.upload(conv.id, file, { clientUploadId });
            if (!still()) {
              if (gen === session()) await Promise.allSettled([files.removeUnsent(att.id)]);
              throw new Error("会话已切换，附件未发送");
            }
            return att;
          });
          entries.push(...atts.map((att) => ({ att })));
        }
        assertCurrent();
        const rt = rt0 ?? undefined;
        const planItems = sendPlan?.ok ? sendPlan.items : [];
        entries.forEach(({ att, local }, i) => {
          const planned = planItems[i];
          const itemContent = planned ? planned.content : i === entries.length - 1 ? t : "";
          const itemReply = planned ? planned.replyTo : i === entries.length - 1 ? rt : undefined;
          const itemAiCtx = planned ? planned.aiContext : i === entries.length - 1 ? aiCtx : undefined;
          const options = itemAiCtx !== undefined ? { ...local, aiContext: itemAiCtx } : local;
          if (options) sendChat(conv.id, itemContent, att, itemReply, false, options);
          else sendChat(conv.id, itemContent, att, itemReply);
        });
        for (const file of sentFiles) {
          uploaded.delete(file);
          uploadKeys.delete(file);
        }
        if (entries.length === 0 && t) sendChat(conv.id, t, undefined, rt, false, { aiContext: aiCtx });
        const curDraftText = getDraft(conv.id)?.text ?? "";
        setDraft(conv.id, unsentText(curDraftText, sentText));
        clearSentComposerContext();
        if (still()) {
          setText((cur) => unsentText(cur, sentText));
          setPendingFiles((p) => p.filter((f) => !sentFiles.includes(f)));
          onClearStagedPreviewForFiles(sentFiles);
          setAc(null);
          onScrollToBottom();
        }
      } catch (err) {
        if (still()) setSendErr(err instanceof Error ? err.message : "发送失败");
      } finally {
        if (sendInFlight.current === attempt) {
          sendInFlight.current = null;
          setSending(false);
        }
      }
    };

    const acItems = useMemo<MemberView[]>(
      () =>
        ac
          ? members
              .filter(
                (x) =>
                  x.user.id !== meId &&
                  (x.user.username.toLowerCase().startsWith(ac.prefix.toLowerCase()) ||
                    x.user.display_name.toLowerCase().includes(ac.prefix.toLowerCase())),
              )
              .slice(0, 8)
          : [],
      [ac, members, meId],
    );

    const pickAc = (item: MemberView) => {
      if (!ac) return;
      const caret = taRef.current?.selectionStart ?? text.length;
      const inserted = `@${item.user.username} `;
      const next = text.slice(0, ac.start) + inserted + text.slice(caret);
      setText(next);
      if (!editingMessage) {
        stageDraftText(conv.id, next, {
          start: ac.start,
          oldEnd: caret,
          newEnd: ac.start + inserted.length,
        });
      }
      setAc(null);
      taRef.current?.focus();
    };

    const onFile = (e: React.ChangeEvent<HTMLInputElement>) => {
      const picked = Array.from(e.target.files ?? []);
      e.target.value = "";
      if (!picked.length || readonly) return;
      addPending(picked);
    };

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
      if (!editingMessage) stageDraftText(conv.id, v, editRange);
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

    if (msMode) {
      return (
        <footer className={cx("ms-bar")} data-testid="ms-bar">
          <span className={cx("ms-count")}>已选 {msSelectedCount} 条</span>
          <span className={cx("ms-actions")}>
            {activeConvHasSupervisor && (
              <button
                type="button"
                className="primary"
                data-testid="ms-summarize-ai"
                disabled={msSelectedCount === 0}
                onClick={summarizeSelectedWithAi}
              >
                AI 总结
              </button>
            )}
            <button
              type="button"
              data-testid="ms-forward-separate"
              disabled={msSelectedCount === 0}
              onClick={() => onOpenBatchForward("separate")}
            >
              逐条转发
            </button>
            <button
              type="button"
              data-testid="ms-forward-merged"
              disabled={msSelectedCount === 0}
              onClick={() => onOpenBatchForward("merged")}
            >
              合并转发
            </button>
            <button type="button" data-testid="ms-cancel" onClick={onExitMultiSelect}>
              取消
            </button>
          </span>
        </footer>
      );
    }

    return (
      <footer className={cx("composer")}>
        {readonly ? (
          <div className={cx("readonly-hint")}>对方已不是你的好友，会话只读</div>
        ) : (
          <>
            <input ref={fileInput} type="file" hidden multiple onChange={onFile} />
            <input ref={imgInput} type="file" accept="image/*" hidden multiple onChange={onFile} />
            {showEmoji && (
              <div className={cx("composer-popover")} onClick={(e) => e.stopPropagation()}>
                <div className={cx("emoji-grid")}>
                  {COMPOSER_EMOJIS.map((em) => (
                    <button
                      key={em}
                      type="button"
                      className={cx("emoji-btn")}
                      onClick={() => {
                        onInput(text + em);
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
              <div className={cx("composer-popover code-popover")} onClick={(e) => e.stopPropagation()}>
                <div className="row between" style={{ alignItems: "center" }}>
                  <b style={{ fontSize: 13 }}>插入代码片段</b>
                  <select
                    value={codeLang}
                    onChange={(e) => setCodeLang(e.target.value)}
                    style={{ width: "auto" }}
                  >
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
                  <button
                    type="button"
                    className="btn-ghost"
                    onClick={() => setShowCode(false)}
                  >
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
            {replyingTo && (
              <div className={cx("composer-banner")}>
                <span className={cx("cb-label")}>回复 {replyingTo.sender_name}</span>
                <span className={cx("cb-text")}>
                  {replyingTo.deleted_at
                    ? msgDeletedText(replyingTo)
                    : replyingTo.kind === "chat_record"
                      ? recordLabel(replyingTo)
                      : replyingTo.kind === "supervisor_approval"
                        ? replyingTo.supervisor_approval
                          ? `[权限审批] ${replyingTo.supervisor_approval.tool_title}`
                          : "[权限审批]"
                        : replyingTo.attachment
                          ? kindLabel(replyingTo.kind)
                          : replyingTo.content.slice(0, 60)}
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
            {editingMessage && (
              <div className={cx("composer-banner editing")}>
                <span className={cx("cb-label")}>正在编辑消息</span>
                <span className={cx("cb-text")}>{editingMessage.content.slice(0, 60)}</span>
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
            {reuse && (
              <div
                className={cx(`reuse-chip ${reuse.expired ? "expired" : "clickable"}`)}
                data-testid="reuse-chip"
                onClick={reuse.expired ? undefined : () => onOpenReusePreview(reuse)}
              >
                {reuse.expired ? (
                  <>
                    <span className={cx("rc-ic")}>📎</span>
                    <span className={cx("rc-name")} title={reuse.file_name}>
                      {reuse.file_name}
                    </span>
                    <span className={cx("rc-expired")}>附件已过期</span>
                  </>
                ) : (
                  <button
                    type="button"
                    className={cx("reuse-chip-main")}
                    title={`点击预览：${reuse.file_name}`}
                    onClick={(e) => {
                      e.stopPropagation();
                      onOpenReusePreview(reuse);
                    }}
                  >
                    {reuse.kind === "image" && reuseUrls[reuse.attachment_id] ? (
                      <img className={cx("rc-thumb")} src={reuseUrls[reuse.attachment_id]} alt="" />
                    ) : (
                      <span className={cx("rc-ic")}>📎</span>
                    )}
                    <span className={cx("rc-name")} title={reuse.file_name}>
                      {reuse.file_name}
                    </span>
                  </button>
                )}
                <button
                  type="button"
                  className={cx("rc-x")}
                  aria-label="移除附件"
                  onClick={(e) => {
                    e.stopPropagation();
                    setDraftReuse(conv.id, null);
                    onClearStagedPreviewForReuse(reuse.attachment_id);
                  }}
                >
                  ✕
                </button>
              </div>
            )}
            {acItems.length > 0 && (
              <div className={cx("ac-list")}>
                {acItems.map((item) => (
                  <div
                    key={item.user.id}
                    className={cx("ac-item")}
                    onMouseDown={(e) => {
                      e.preventDefault();
                      pickAc(item);
                    }}
                  >
                    <span className={cx("ac-name")}>@{item.user.username}</span>
                    <span className={cx("ac-disp")}>{item.user.display_name}</span>
                  </div>
                ))}
              </div>
            )}
            {pendingFiles.length > 0 && (
              <div className={cx("pending-files")}>
                {isPaActiveDm && pendingFiles.length > 1 && (
                  <span className={cx("pf-batch-tag")} data-testid="pa-batch-tag">
                    同组 {pendingFiles.length} 项
                  </span>
                )}
                {pendingFiles.map((f, i) => (
                  <span
                    key={i}
                    className={cx("pf-chip clickable")}
                    data-testid="pending-file-chip"
                    onClick={() => onOpenPendingFilePreview(f, i)}
                  >
                    <button
                      type="button"
                      className={cx("pf-chip-main")}
                      title={`点击预览：${f.name}`}
                      onClick={(e) => {
                        e.stopPropagation();
                        onOpenPendingFilePreview(f, i);
                      }}
                    >
                      <span>{f.type.startsWith("image/") ? "🖼" : "📄"}</span>
                      <span className={cx("pf-name")}>{f.name}</span>
                      <i>{fmtSize(f.size)}</i>
                    </button>
                    <button
                      type="button"
                      className={cx("pf-chip-x")}
                      aria-label={`移除待发文件 ${f.name}`}
                      onClick={(e) => {
                        e.stopPropagation();
                        const attachment = pendingUploaded.current.get(f);
                        pendingUploaded.current.delete(f);
                        pendingUploadKeys.current.delete(f);
                        if (attachment) void files.removeUnsent(attachment.id).catch(() => {});
                        setPendingFiles((p) => p.filter((_, j) => j !== i));
                        onClearStagedPreviewForFile(f);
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
                className={cx("composer-popover slash-palette")}
                data-testid="slash-palette"
                onClick={(e) => e.stopPropagation()}
              >
                <div className={cx("slash-palette-head")}>
                  <div className={cx("slash-tabs")} role="tablist">
                    <button
                      type="button"
                      role="tab"
                      aria-selected={slashTab === "templates"}
                      className={cx(`slash-tab ${slashTab === "templates" ? "active" : ""}`)}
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
                      className={cx(`slash-tab ${slashTab === "commands" ? "active" : ""}`)}
                      onClick={() => {
                        setSlashTab("commands");
                        setSlashIdx(0);
                      }}
                    >
                      快捷指令
                    </button>
                  </div>
                  <span className={cx("slash-hint")}>↑↓ 选择 · Enter 确认</span>
                </div>
                <div className={cx("slash-list")}>
                  {slashItems.length === 0 ? (
                    <div className={cx("slash-empty")}>无匹配指令或模板</div>
                  ) : (
                    slashItems.map((item, idx) => (
                      <button
                        key={item.id}
                        type="button"
                        className={cx(`slash-item ${idx === slashIdx ? "active" : ""}`)}
                        data-testid={`slash-item-${item.id}`}
                        onMouseEnter={() => setSlashIdx(idx)}
                        onMouseDown={(e) => {
                          e.preventDefault();
                          applySlashItem(item);
                        }}
                      >
                        <span className={cx("slash-item-main")}>
                          <strong className={cx("slash-cmd")}>{item.command}</strong>
                          <span className={cx("slash-sep")}>·</span>
                          <span className={cx("slash-title")}>{item.title}</span>
                          {item.description && (
                            <span className={cx("slash-desc")}>({item.description})</span>
                          )}
                        </span>
                        {idx === slashIdx && <span className={cx("slash-enter")}>Enter</span>}
                      </button>
                    ))
                  )}
                </div>
              </div>
            )}
            {activeConvHasSupervisor && showTemplates && (
              <div
                className={cx("composer-popover template-popover")}
                data-testid="template-popover"
                onClick={(e) => e.stopPropagation()}
              >
                <div className={cx("tpl-head")}>
                  <strong>常用指令与模板库</strong>
                  <div className={cx("tpl-head-actions")}>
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
                  <div className={cx("tpl-form")} data-testid="tpl-editor-form">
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
                    <div className={cx("tpl-form-actions")}>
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
                  <div className={cx("tpl-list")}>
                    {templates.map((tpl) => (
                      <div key={tpl.id} className={cx("tpl-row")}>
                        <button
                          type="button"
                          className={cx("tpl-pick")}
                          onClick={() => insertTemplatePrompt(tpl)}
                        >
                          <div className={cx("tpl-pick-top")}>
                            {tpl.command && <span className={cx("tpl-cmd")}>/{tpl.command}</span>}
                            <strong>{tpl.title}</strong>
                          </div>
                          <span className={cx("tpl-desc")}>{tpl.description || tpl.body}</span>
                        </button>
                        <div className={cx("tpl-row-ops")}>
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
              !editingMessage && (() => {
                const liveConflicts = findConflictingSupervisorMentions(
                  text,
                  mentionConflictPrompt.targetUsername,
                  getGroupSupervisorUsernames(),
                );
                if (liveConflicts.length === 0) return null;
                return (
                  <div className={cx("ai-conflict-bar")} data-testid="ai-mention-conflict-bar">
                    <span className={cx("ai-conflict-text")}>
                      草稿中仍包含其他主管提及 {liveConflicts.map((u) => `@${u}`).join("、")}（将同时唤醒多位主管，当前目标 @{mentionConflictPrompt.targetUsername}）
                    </span>
                    <span className={cx("ai-pending-actions")}>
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
            {activeConvHasSupervisor && pendingAiAction && !editingMessage && (() => {
              const pendingPlan = planPendingAiAction(
                pendingAiAction,
                text,
                MAX_CHAT_MESSAGE_CHARS,
                conv.kind === "group"
                  ? getDraftAutoMention(getDraft(conv.id)?.ai, text)
                  : undefined,
              );
              const isBatch = pendingAiAction.kind === "summarize_selected";
              return (
                <div className={cx("ai-pending-bar")} data-testid="ai-pending-bar">
                  <span className={cx("ai-ref-text")}>
                    {pendingPlan.mentionOmittedForLimit
                      ? isBatch
                        ? `待「AI 总结」已保留 ${pendingAiAction.items.length} 条消息 · 还需删减 ${pendingPlan.charsNeeded} 字以添加 @${pendingAiAction.mention_username}`
                        : `待「问主管」已保留目标消息 · 还需删减 ${pendingPlan.charsNeeded} 字以添加 @${pendingAiAction.mention_username}`
                      : isBatch
                        ? `已保留 ${pendingAiAction.items.length} 条待总结消息，现可添加 @${pendingAiAction.mention_username}`
                        : `已保留目标消息，现可添加 @${pendingAiAction.mention_username}`}
                  </span>
                  <span className={cx("ai-pending-actions")}>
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
              <div className={cx("ai-ref-bar")} data-testid="ai-ref-bar">
                <span className={cx("ai-ref-text")}>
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
            {sendErr && <div className={cx("pf-err")}>{sendErr}</div>}
            <div className={cx("composer-box")}>
              {activeConvHasSupervisor && (() => {
                const summaryParts: string[] = [];
                if (selectedAiProject?.name) summaryParts.push(selectedAiProject.name);
                if (selectedAiIdentity?.name) summaryParts.push(selectedAiIdentity.name);
                if (aiModelOverride.trim()) summaryParts.push(aiModelOverride.trim());
                const thinkingOpt = THINKING_OPTIONS.find((o) => o.value === aiThinkingLevel);
                if (aiThinkingLevel && thinkingOpt) summaryParts.push(`思考:${thinkingOpt.label}`);
                const permOpt = PERMISSION_OPTIONS.find((o) => o.value === aiPermissionPolicy);
                if (aiPermissionPolicy && permOpt) summaryParts.push(permOpt.label);
                const summaryText =
                  summaryParts.length > 0 ? summaryParts.join(" · ") : "自动项目 · 默认模型";
                const overrideCount = summaryParts.length;
                return (
                  <div className={cx("ai-context-strip")} data-testid="ai-context-strip">
                    <button
                      type="button"
                      className={cx("ai-ctx-toggle")}
                      aria-expanded={aiStripOpen}
                      data-testid="ai-ctx-toggle"
                      onClick={() => setAiStripOpen((v) => !v)}
                    >
                      <SlidersIcon />
                      <span className={cx("ai-ctx-summary")}>{summaryText}</span>
                      {overrideCount > 0 && (
                        <span className={cx("ai-ctx-badge")}>{overrideCount}</span>
                      )}
                      <span className={cx(`ai-ctx-caret ${aiStripOpen ? "open" : ""}`)}>
                        <ChevronDownIcon size={14} />
                      </span>
                    </button>
                    <div
                      className={cx("ai-ctx-pills")}
                      data-expanded={aiStripOpen ? "true" : "false"}
                    >
                      <label className={cx("ai-ctx-pill")}>
                        <span className={cx("ai-ctx-label")}>项目:</span>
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
                      <label className={cx("ai-ctx-pill")}>
                        <span className={cx("ai-ctx-label")}>身份:</span>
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
                      <label className={cx("ai-ctx-pill")}>
                        <span className={cx("ai-ctx-label")}>模型:</span>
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
                      <label className={cx("ai-ctx-pill")}>
                        <span className={cx("ai-ctx-label")}>思考:</span>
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
                      <label className={cx("ai-ctx-pill")}>
                        <span className={cx("ai-ctx-label")}>权限:</span>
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
                  </div>
                );
              })()}
              <textarea
                ref={taRef}
                value={text}
                placeholder={
                  isMobile
                    ? activeConvHasSupervisor
                      ? "发消息，或输入 / 快捷指令"
                      : "发消息…"
                    : activeConvHasSupervisor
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
                onBlur={() => {
                  if (!editingMessage) commitDraft(conv.id);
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
                      void send();
                    }
                  }
                  if (e.key === "Escape") {
                    if (slash) setSlash(null);
                    else if (showTemplates) {
                      setShowTemplates(false);
                      setEditingTpl(null);
                    } else if (ac) setAc(null);
                    else if (emojiPickOpen) onClearEmojiPick();
                    else if (editingMessage) cancelEdit();
                    else if (replyingTo) clearReplyTarget();
                  }
                }}
                rows={isMobile ? 2 : 3}
              />
              <div className={cx("composer-tools")}>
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
                  replyTo={editingMessage ? null : replyingTo}
                  captureReplyRef={(targetConvId, replyMsg) => {
                    const sr = getDraft(targetConvId)?.ai?.reply_to;
                    return sr && sr.id === replyMsg.id
                      ? { id: sr.id, selection_id: sr.selection_id }
                      : undefined;
                  }}
                  onSent={(sentConvId, sentReplyMsg, sentReplyRef) => {
                    if (sentReplyMsg) {
                      const clearReply = shouldClearReplyAfterSend({
                        convId: sentConvId,
                        sentReplyingTo: sentReplyMsg,
                        sentReply: sentReplyRef,
                        curReplyingTo: getState().replyingTo,
                        curSavedReply: getDraft(sentConvId)?.ai?.reply_to,
                      });
                      if (sentReplyRef) clearDraftAiSentRefs(sentConvId, [], sentReplyRef);
                      if (clearReply) setState({ replyingTo: null });
                    }
                    if (sentConvId === conv.id) onScrollToBottom();
                  }}
                  onError={onSetMutErr}
                />
                {conv.kind === "group" && (
                  <button
                    className="icon-btn"
                    title="发起投票"
                    aria-label="发起投票"
                    onClick={onOpenPoll}
                  >
                    <PollIcon />
                  </button>
                )}
                {activeConvHasSupervisor && (
                  <button
                    type="button"
                    className={cx(`icon-btn composer-tpl-btn ${showTemplates ? "active" : ""}`)}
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
                  className={cx("primary send-btn")}
                  onClick={() => void send()}
                  disabled={
                    sending ||
                    mutBusy ||
                    (!text.trim() && pendingFiles.length === 0 && !(reuse && !reuse.expired))
                  }
                >
                  {editingMessage
                    ? mutBusy
                      ? "保存中…"
                      : "保存"
                    : sending
                      ? "发送中…"
                      : "发送"}
                </button>
              </div>
            </div>
          </>
        )}
      </footer>
    );
  }),
);

export default ChatComposer;
