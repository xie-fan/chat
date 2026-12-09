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
import { files, msgs as msgsApi, session } from "../../api";
import { unsentText, type DraftReuse } from "../../drafts";
import {
  commitDraft,
  getDraft,
  getState,
  setDraft,
  setDraftReuse,
  setState,
  stageDraftText,
  upsertMessage,
  useAppSelector,
} from "../../store";
import type { AttachmentView, ConversationView, MemberView, MessageView } from "../../types";
import { sendChat, sendTyping } from "../../ws";
import { confirmDialog } from "../Modal";
import {
  CodeIcon,
  ImageIcon,
  PaperclipIcon,
  PollIcon,
  SmileIcon,
} from "../icons";
import VoiceRecorder from "./VoiceRecorder";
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
import { msgDeletedText } from "./msgMenu";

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
    const wsReady = useAppSelector((s) => s.wsReady);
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
    const [sendErr, setSendErr] = useState<string | null>(null);

    const fileInput = useRef<HTMLInputElement>(null);
    const imgInput = useRef<HTMLInputElement>(null);
    const taRef = useRef<HTMLTextAreaElement>(null);
    const lastTypingSent = useRef(0);
    const draftBeforeEdit = useRef("");
    const prevConv = useRef<string | null>(conv.id);
    const pendingUploaded = useRef(new Map<File, AttachmentView>());
    const pendingUploadKeys = useRef(new Map<File, string>());
    const mutation = useRef<object | null>(null);
    const editSubmission = useRef<EditSubmission | null>(null);
    const draftRevision = useRef(0);

    const gen = session();

    const clearPendingUploads = useCallback(() => {
      void Promise.allSettled(
        [...pendingUploaded.current.values()].map((attachment) =>
          files.removeUnsent(attachment.id),
        ),
      );
      pendingUploaded.current.clear();
      pendingUploadKeys.current.clear();
      setPendingFiles([]);
    }, []);

    // 会话切换：把旧会话活跃草稿同步进 store，重置 composer 局部态，装载新会话草稿
    useEffect(() => {
      const oldConvId = prevConv.current;
      if (oldConvId != null && oldConvId !== conv.id) {
        setDraft(oldConvId, getState().editingMessage ? draftBeforeEdit.current : textRef.current);
        draftBeforeEdit.current = "";
        clearPendingUploads();
        setAc(null);
        setSendErr(null);
        setShowEmoji(false);
        setShowCode(false);
        mutation.current = null;
        draftRevision.current++;
        setState({ replyingTo: null, editingMessage: null });
        setText(getDraft(conv.id)?.text ?? "");
      }
      prevConv.current = conv.id;
    }, [conv.id, clearPendingUploads]);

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

    const startEdit = useCallback(
      (m: MessageView) => {
        draftRevision.current++;
        draftBeforeEdit.current = textRef.current;
        setState({ editingMessage: m, replyingTo: null });
        setText(m.content);
        onSetMutErr(null);
        taRef.current?.focus();
      },
      [onSetMutErr],
    );

    const cancelEdit = useCallback(() => {
      draftRevision.current++;
      setState({ editingMessage: null });
      setText(draftBeforeEdit.current);
      draftBeforeEdit.current = "";
      onSetMutErr(null);
    }, [onSetMutErr]);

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

    useImperativeHandle(
      ref,
      () => ({
        focus: () => taRef.current?.focus(),
        getTextarea: () => taRef.current,
        addPending,
        startEdit,
        applyReeditText,
        applyStarterPrompt,
        clearPendingUploads,
      }),
      [addPending, startEdit, applyReeditText, applyStarterPrompt, clearPendingUploads],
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
          ...(own ? { editingMessage: null } : {}),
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

    const send = async () => {
      const t = text.trim();
      if (readonly || sending || mutBusy) return;
      if (editingMessage) {
        await submitEdit();
        return;
      }
      const chip = reuse && !reuse.expired ? reuse : undefined;
      if (!t && pendingFiles.length === 0 && !chip) return;
      if (isLocalSupDm && !wsReady && (pendingFiles.length > 0 || chip)) {
        setSendErr("离线本机主管私聊仅支持纯文本消息，附件请联网后发送");
        return;
      }
      setSending(true);
      setSendErr(null);
      const sentText = text;
      const sentFiles = pendingFiles;
      const rt0 = replyingTo;
      const still = () => gen === session() && getState().activeConv === conv.id;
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
          sendChat(conv.id, t, attView, rt0 ?? undefined, true);
          setDraft(conv.id, "");
          if (still()) {
            setText("");
            setAc(null);
            onClearStagedPreviewForReuse(chip.attachment_id);
            onScrollToBottom();
          }
          if (getState().replyingTo === rt0) setState({ replyingTo: null });
          return;
        }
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
          ),
        );
        for (const file of sentFiles) {
          pendingUploaded.current.delete(file);
          pendingUploadKeys.current.delete(file);
        }
        if (atts.length === 0 && t) sendChat(conv.id, t, undefined, rt);
        const curDraftText = getDraft(conv.id)?.text ?? "";
        setDraft(conv.id, unsentText(curDraftText, sentText));
        if (getState().replyingTo === rt0) setState({ replyingTo: null });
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
        setSending(false);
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
      const next = text.slice(0, ac.start) + "@" + item.user.username + " " + text.slice(caret);
      setText(next);
      if (!editingMessage) stageDraftText(conv.id, next);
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

    const onInput = (v: string) => {
      setText(v);
      // 活跃输入仅写入非广播草稿缓冲（300ms 防抖落盘），零全局 setState 广播
      if (!editingMessage) stageDraftText(conv.id, v);
      const caret = taRef.current?.selectionStart ?? v.length;
      const mm = /(^|[\s\n])@([A-Za-z0-9_]*)$/.exec(v.slice(0, caret));
      setAc(
        conv.kind === "group" && mm ? { start: caret - mm[2].length - 1, prefix: mm[2] } : null,
      );
      const now = Date.now();
      if (conv.kind !== "self" && now - lastTypingSent.current > 2500) {
        lastTypingSent.current = now;
        sendTyping(conv.id);
      }
    };

    if (msMode) {
      return (
        <footer className="ms-bar" data-testid="ms-bar">
          <span className="ms-count">已选 {msSelectedCount} 条</span>
          <span className="ms-actions">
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
                  {COMPOSER_EMOJIS.map((em) => (
                    <button
                      key={em}
                      type="button"
                      className="emoji-btn"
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
              <div className="composer-popover code-popover" onClick={(e) => e.stopPropagation()}>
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
              <div className="composer-banner">
                <span className="cb-label">回复 {replyingTo.sender_name}</span>
                <span className="cb-text">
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
                  onClick={() => setState({ replyingTo: null })}
                >
                  ✕
                </button>
              </div>
            )}
            {editingMessage && (
              <div className="composer-banner editing">
                <span className="cb-label">正在编辑消息</span>
                <span className="cb-text">{editingMessage.content.slice(0, 60)}</span>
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
                className={`reuse-chip ${reuse.expired ? "expired" : "clickable"}`}
                data-testid="reuse-chip"
                onClick={reuse.expired ? undefined : () => onOpenReusePreview(reuse)}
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
                      onOpenReusePreview(reuse);
                    }}
                  >
                    {reuse.kind === "image" && reuseUrls[reuse.attachment_id] ? (
                      <img className="rc-thumb" src={reuseUrls[reuse.attachment_id]} alt="" />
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
                    onClearStagedPreviewForReuse(reuse.attachment_id);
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
                    onClick={() => onOpenPendingFilePreview(f, i)}
                  >
                    <button
                      type="button"
                      className="pf-chip-main"
                      title={`点击预览：${f.name}`}
                      onClick={(e) => {
                        e.stopPropagation();
                        onOpenPendingFilePreview(f, i);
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
                        onClearStagedPreviewForFile(f);
                      }}
                    >
                      ✕
                    </button>
                  </span>
                ))}
              </div>
            )}
            {sendErr && <div className="pf-err">{sendErr}</div>}
            <div className="composer-box">
              <textarea
                ref={taRef}
                value={text}
                placeholder="输入消息，Enter 发送，Shift+Enter 换行"
                onChange={(e) => onInput(e.target.value)}
                onBlur={() => {
                  if (!editingMessage) commitDraft(conv.id);
                }}
                onPaste={onPaste}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && !e.shiftKey) {
                    e.preventDefault();
                    if (acItems.length > 0) {
                      pickAc(acItems[0]);
                    } else {
                      void send();
                    }
                  }
                  if (e.key === "Escape") {
                    if (ac) setAc(null);
                    else if (emojiPickOpen) onClearEmojiPick();
                    else if (editingMessage) cancelEdit();
                    else if (replyingTo) setState({ replyingTo: null });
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
                <button
                  className="primary send-btn"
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
