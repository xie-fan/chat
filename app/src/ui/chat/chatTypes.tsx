import type React from "react";
import { ApiError } from "../../api";
import { newClientId } from "../../clientId";
import type { DraftReuse } from "../../drafts";
import type {
  AttachmentView,
  MessageView,
  SubagentRefView,
  SupervisorApprovalView,
} from "../../types";
import { imageBubbleSize } from "../mediaFormat";
import {
  CopyIcon,
  CpuIcon,
  DownloadIcon,
  EditIcon,
  EmojiIcon,
  EyeIcon,
  ForwardIcon,
  MultiSelectIcon,
  PinIcon,
  RecallIcon,
  ReplyIcon,
  StarIcon,
} from "../icons";
import { EDIT_WINDOW_MS, type MenuAction } from "./msgMenu";

export type EditSubmission = {
  id: string;
  content: string;
  expectedVersion: number;
  clientOpId: string;
};

export interface SupDrawerState {
  open: boolean;
  tab: "subagents" | "delegations";
  runId: string | null;
  hostId?: string | null;
  fallbackRef?: SubagentRefView | null;
  fallbackApproval?: SupervisorApprovalView | null;
}

export interface PreviewState {
  localFile?: File;
  att: AttachmentView;
  m: MessageView | null;
  /** MF2：从聊天记录查看页打开的附件（工具栏恰为 下载/转发/关闭） */
  rec?: { outerId: string; attachmentId: string };
}

export type StagedPreviewState =
  | { kind: "pending"; file: File; id: string }
  | { kind: "reuse"; reuse: DraftReuse };

export interface FwdBatchState {
  mode: "separate" | "merged";
  ids: string[];
}

export interface FwdRecordState {
  outerId: string;
  attachmentId: string;
  fileName: string;
}

export interface MsgMenuState {
  x: number;
  y: number;
  m: MessageView;
}

export interface SheetState {
  m: MessageView;
}

export interface TimelineHandle {
  scrollToBottom: () => void;
  jumpToMessage: (id: string, seq: number) => void;
}

export interface ComposerHandle {
  focus: () => void;
  getTextarea: () => HTMLTextAreaElement | null;
  addPending: (list: Iterable<File>) => void;
  startEdit: (m: MessageView) => void;
  askSupervisorAbout: (m: MessageView) => void;
  applyReeditText: (text: string) => Promise<void>;
  applyStarterPrompt: (prompt: string) => void;
  clearPendingUploads: () => void;
}

/** 快捷 emoji 表态集合 */
export const QUICK_EMOJI = ["👍", "❤️", "😂", "😮", "😢", "🙏", "🎉", "🔥"];

export function fmtSize(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

/** 附件消息的 content 是服务端占位文本时不再重复渲染 */
export function showText(m: MessageView): boolean {
  if (m.kind === "meeting" || m.kind === "system") return false;
  if (m.kind === "supervisor_approval" && m.supervisor_approval) return false;
  if (!m.attachment) return true;
  return (
    m.content !== "[图片]" &&
    m.content !== "[语音]" &&
    m.content !== `[文件] ${m.attachment.file_name}`
  );
}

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

export function prepareEditSubmission(
  previous: EditSubmission | null,
  id: string,
  text: string,
  expectedVersion: number,
): EditSubmission {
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

/** 回复预览里非文本 kind 的占位摘要 */
export function kindLabel(kind: string): string {
  if (kind === "image") return "[图片]";
  if (kind === "file") return "[文件]";
  if (kind === "audio") return "[语音]";
  if (kind === "poll") return "[投票]";
  if (kind === "chat_record") return "[聊天记录]";
  if (kind === "supervisor_approval") return "[权限审批]";
  return "";
}

/** 编辑窗口 15 分钟（客户端只用于隐藏入口，服务端按库时间强制判定） */
export function withinEditWindow(m: MessageView): boolean {
  return Date.now() - new Date(m.created_at).getTime() < EDIT_WINDOW_MS;
}

/** MM2：菜单动作 → 图标（右键菜单、动作面板、预览工具栏共用） */
export function menuIcon(action: MenuAction) {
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
export function imgDim(att: AttachmentView): React.CSSProperties | undefined {
  if (att.width == null || att.height == null) return undefined;
  const d = imageBubbleSize(att.width, att.height);
  if (d.width === 0) return undefined;
  return { width: d.width, height: "auto", aspectRatio: `${att.width} / ${att.height}` };
}
