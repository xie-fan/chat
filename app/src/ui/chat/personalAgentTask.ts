import { ApiError, msgs, personalAgentApi, session } from "../../api";
import { newClientId } from "../../clientId";
import { applyRefreshed, getState, setState } from "../../store";
import type {
  AttachmentView,
  MessageTaskDetailView,
  MessageView,
  OperateTaskResp,
  PersonalAgentMessageStatusView,
  TaskArtifactView,
  TaskAttachmentView,
} from "../../types";
import { refreshPersonalAgent } from "../../ws";

export type TaskStatusTone = "ok" | "warn" | "danger" | "muted" | "accent";

const TERMINAL_STATUSES = new Set(["completed", "failed", "canceled", "superseded"]);

export function isTerminalTaskStatus(status: string): boolean {
  return TERMINAL_STATUSES.has(status);
}

export function taskExecutorLabel(taskKind: string, executor: string): string {
  if (taskKind === "local_tool") {
    switch (executor) {
      case "list_dir":
        return "查看目录";
      case "read_file":
        return "读取文件";
      case "write_file":
        return "写入文件";
      case "run_command":
        return "执行命令";
      default:
        return "本机工具";
    }
  }
  switch (executor) {
    case "antigravity":
      return "Antigravity";
    case "codex":
      return "Codex";
    case "claude":
    case "claude_code":
      return "Claude Code";
    case "pi":
      return "Pi";
    case "deepseek":
    case "dsh":
      return "DeepSeek Harness";
    case "auto":
      return "自动选择";
    default:
      return executor || "外部入口";
  }
}

export function taskStatusMeta(
  status: string,
  opts?: {
    approvalPending?: boolean;
    cancelRequested?: boolean;
    queuedWhileOffline?: boolean;
    reconcileStatus?: string | null;
  },
): { label: string; tone: TaskStatusTone } {
  if (opts?.cancelRequested && !isTerminalTaskStatus(status)) {
    return { label: "取消中", tone: "muted" };
  }
  if (opts?.reconcileStatus === "pending" && !isTerminalTaskStatus(status)) {
    return { label: "正在核对", tone: "warn" };
  }
  switch (status) {
    case "queued":
      return {
        label: opts?.queuedWhileOffline ? "已排队 · 等待设备上线" : "已排队",
        tone: "warn",
      };
    case "waiting":
      return {
        label: opts?.approvalPending ? "待确认" : "等待中",
        tone: "warn",
      };
    case "running":
    case "progress":
      return { label: "处理中", tone: "accent" };
    case "completed":
      return { label: "已完成", tone: "ok" };
    case "failed":
      return { label: "执行异常", tone: "danger" };
    case "canceled":
      return { label: "已取消", tone: "muted" };
    case "superseded":
      return { label: "已有更新", tone: "muted" };
    case "reconciling":
      return { label: "正在核对", tone: "warn" };
    default:
      return { label: "处理中", tone: "muted" };
  }
}

export function approvalStatusLabel(status?: string | null): string {
  switch (status) {
    case "pending":
      return "待确认";
    case "approved":
      return "已允许";
    case "rejected":
      return "已拒绝";
    case "expired":
      return "已过期";
    default:
      return "已处理";
  }
}

export function disabledReasonText(
  reason?: string | null,
  executor?: string,
): string | null {
  switch (reason) {
    case "personal_agent_disabled":
      return "个人 Agent 已停用，请先在设置中启用";
    case "host_unauthorized":
      return "设备授权已失效，请前往本机设置重新授权";
    case "approval_callback_unsupported":
      return executor === "antigravity"
        ? "Antigravity 暂不支持聊天内回传审批，请前往桌面端原生界面处理"
        : "该入口不支持聊天内回传审批，请前往对应原生界面处理";
    case "native_ui_only":
      return executor === "antigravity"
        ? "该任务由 Antigravity 桌面端执行，请在原生界面查看或处理"
        : "该操作需前往对应原生界面处理";
    default:
      return null;
  }
}

export function textStatusInfo(
  textStatus: string,
  contentTruncated: boolean,
): { label: string; tone: TaskStatusTone } | null {
  if (textStatus === "summary_only") {
    return { label: "仅返回摘要（原生入口未提供完整正文）", tone: "muted" };
  }
  if (textStatus === "truncated" || contentTruncated) {
    return { label: "部分结果（原文过长已截断）", tone: "warn" };
  }
  return null;
}

export function shortSessionTag(id?: string | null): string | null {
  const s = (id ?? "").trim();
  if (!s) return null;
  return s.length > 14 ? `#${s.slice(0, 10)}…` : `#${s}`;
}

export function taskAttachmentToView(a: TaskAttachmentView): AttachmentView | null {
  if (!a.available) return null;
  const mime = a.mime || "application/octet-stream";
  return {
    id: a.attachment_id,
    file_name: a.file_name || "附件",
    mime,
    size: a.size ?? 0,
    width: null,
    height: null,
    has_thumb: mime.startsWith("image/"),
    duration_ms: null,
  };
}

export function taskArtifactToView(a: TaskArtifactView): AttachmentView | null {
  if (!a.available) return null;
  return {
    id: a.attachment_id,
    file_name: a.file_name || "产物附件",
    mime: a.mime || "application/octet-stream",
    size: a.size ?? 0,
    width: a.width ?? null,
    height: a.height ?? null,
    has_thumb: a.has_thumb,
    duration_ms: null,
  };
}

export interface OperationSpecRow {
  label: string;
  value: string;
  mono?: boolean;
  block?: boolean;
}

export function buildOperationSpecRows(detail: MessageTaskDetailView): OperationSpecRow[] {
  const op = detail.operation;
  if (!op || op.source_recalled) return [];
  const p = op.params ?? {};
  const rows: OperationSpecRow[] = [];
  const str = (key: string) =>
    typeof p[key] === "string" && (p[key] as string).length > 0 ? (p[key] as string) : null;
  const num = (key: string) =>
    typeof p[key] === "number" && Number.isFinite(p[key] as number) ? (p[key] as number) : null;

  if (detail.task_kind === "local_tool") {
    const path = str("path");
    const cwd = str("cwd");
    const cmd = str("command");
    const content = typeof p.content === "string" ? p.content : null;
    if (path) rows.push({ label: "目标路径", value: path, mono: true });
    if (cwd) rows.push({ label: "工作目录", value: cwd, mono: true });
    if (cmd) rows.push({ label: "执行命令", value: cmd, mono: true, block: true });
    if (content !== null) {
      rows.push({ label: "写入内容", value: content, mono: true, block: true });
    }
    const startLine = num("start_line");
    const endLine = num("end_line");
    if (startLine != null) {
      rows.push({
        label: "读取范围",
        value: endLine != null ? `第 ${startLine}–${endLine} 行` : `自第 ${startLine} 行起`,
      });
    }
    const timeoutSecs = num("timeout_secs");
    if (timeoutSecs != null) {
      rows.push({ label: "超时限制", value: `${timeoutSecs} 秒` });
    }
  }
  return rows;
}

// ---------- 按会话隔离的按需详情缓存 ----------

interface CachedDetail {
  detail: MessageTaskDetailView;
  stale: boolean;
  eventSeq: number;
}

interface InflightDetail {
  promise: Promise<MessageTaskDetailView>;
  eventSeq: number;
  invalidated: boolean;
}

let cacheSession = -1;
const detailCache = new Map<string, CachedDetail>();
const detailInflight = new Map<string, InflightDetail>();
const pendingClientOps = new Map<string, string>();
const inflightActions = new Map<string, TaskActionKind>();
const inflightOpActions = new Map<string, TaskActionKind>();
const inflightActionListeners = new Set<() => void>();

function notifyInflightTaskActions(): void {
  for (const cb of [...inflightActionListeners]) cb();
}

function clearInflightDetails(): void {
  for (const inflight of detailInflight.values()) inflight.invalidated = true;
  detailInflight.clear();
}

function ensureSessionScope(): number {
  const cur = session();
  if (cur !== cacheSession) {
    cacheSession = cur;
    detailCache.clear();
    clearInflightDetails();
    pendingClientOps.clear();
    const hadInflight = inflightActions.size > 0 || inflightOpActions.size > 0;
    inflightActions.clear();
    inflightOpActions.clear();
    if (hadInflight) notifyInflightTaskActions();
  }
  return cur;
}

export function resetPersonalAgentTaskCache(): void {
  cacheSession = -1;
  detailCache.clear();
  clearInflightDetails();
  pendingClientOps.clear();
  const hadInflight = inflightActions.size > 0 || inflightOpActions.size > 0;
  inflightActions.clear();
  inflightOpActions.clear();
  if (hadInflight) notifyInflightTaskActions();
}

export function subscribeInflightTaskActions(cb: () => void): () => void {
  inflightActionListeners.add(cb);
  return () => {
    inflightActionListeners.delete(cb);
  };
}

export function getInflightTaskAction(
  taskId: string,
  opId?: string | null,
  messageId?: string | null,
): TaskActionKind | null {
  ensureSessionScope();
  if (opId) {
    const opAct = inflightOpActions.get(`${taskId}:${opId}`);
    if (opAct) return opAct;
  }
  if (messageId) {
    const msgAct = inflightActions.get(`${taskId}:${messageId}`);
    if (msgAct) return msgAct;
  }
  return null;
}

export function getCachedMessageTaskDetail(messageId: string): MessageTaskDetailView | null {
  ensureSessionScope();
  return detailCache.get(messageId)?.detail ?? null;
}

export function invalidateMessageTaskDetails(messageIds?: readonly string[]): void {
  ensureSessionScope();
  if (!messageIds) {
    for (const entry of detailCache.values()) entry.stale = true;
    for (const inflight of detailInflight.values()) inflight.invalidated = true;
    return;
  }
  for (const id of messageIds) {
    const entry = detailCache.get(id);
    if (entry) entry.stale = true;
    const inflight = detailInflight.get(id);
    if (inflight) inflight.invalidated = true;
  }
}

export function purgeMessageTaskDetail(messageId: string): void {
  ensureSessionScope();
  detailCache.delete(messageId);
  const inflight = detailInflight.get(messageId);
  if (inflight) inflight.invalidated = true;
  detailInflight.delete(messageId);
}

export async function fetchMessageTaskDetail(
  messageId: string,
  opts?: { force?: boolean },
): Promise<MessageTaskDetailView> {
  const sess = ensureSessionScope();
  const curEventSeq = getState().personalAgentTaskEvent?.seq ?? 0;
  const cached = detailCache.get(messageId);
  if (!opts?.force && cached && !cached.stale && cached.eventSeq === curEventSeq) {
    return cached.detail;
  }
  const existing = detailInflight.get(messageId);
  if (
    existing &&
    !existing.invalidated &&
    (!opts?.force || existing.eventSeq === curEventSeq)
  ) {
    return existing.promise;
  }
  if (existing) {
    existing.invalidated = true;
  }

  const entry: InflightDetail = {
    promise: null as unknown as Promise<MessageTaskDetailView>,
    eventSeq: curEventSeq,
    invalidated: false,
  };
  entry.promise = personalAgentApi
    .messageDetail(messageId)
    .then((detail) => {
      if (sess === session() && detailInflight.get(messageId) === entry && !entry.invalidated) {
        detailCache.set(messageId, {
          detail,
          stale: false,
          eventSeq: getState().personalAgentTaskEvent?.seq ?? curEventSeq,
        });
      }
      return detail;
    })
    .catch((err) => {
      if (
        sess === session() &&
        detailInflight.get(messageId) === entry &&
        !entry.invalidated &&
        err instanceof ApiError &&
        err.status === 404
      ) {
        detailCache.delete(messageId);
      }
      throw err;
    })
    .finally(() => {
      if (detailInflight.get(messageId) === entry) {
        detailInflight.delete(messageId);
      }
    });
  detailInflight.set(messageId, entry);
  return entry.promise;
}

// ---------- 任务动作执行（精确目标 + 幂等重试 + 服务端事实为准） ----------

export type TaskActionKind = "cancel" | "approve" | "reject";

export interface TaskActionOutcome {
  ok: boolean;
  skipped?: boolean;
  retryable?: boolean;
  refreshDetail?: boolean;
  detail?: MessageTaskDetailView;
  resp?: OperateTaskResp;
  message?: string;
}

export function formatTaskActionError(err: unknown, action: TaskActionKind): string {
  if (err instanceof ApiError) {
    switch (err.code) {
      case "approval_already_decided":
        return "该审批已完成处理，正在同步最新状态";
      case "approval_not_pending":
      case "approval_mismatch":
        return "该审批已失效或状态已变更，正在同步最新状态";
      case "approval_callback_unsupported":
        return err.message || "该入口不支持聊天内回传审批，请前往对应原生界面处理";
      case "native_ui_only":
        return err.message || "该操作需前往对应原生界面处理";
      case "personal_agent_disabled":
        return "个人 Agent 已停用，请先在设置中启用";
      case "host_unauthorized":
      case "local_tools_disabled":
        return err.message || "本机授权已变更，请先检查本机设置";
      default:
        break;
    }
    if (err.status === 404) return "操作目标不存在或已失效，已同步最新状态";
    if (err.status === 409) return err.message || "任务状态已变更，已同步最新状态";
    if (err.status === 403) return err.message || "当前账号无权执行该操作";
    if (err.status === 0 || err.status >= 500) {
      return "网络连接异常，操作可能未送达，请重试";
    }
    return err.message || (action === "cancel" ? "取消失败，请稍后重试" : "审批提交失败，请稍后重试");
  }
  return "网络连接异常，操作可能未送达，请重试";
}

function patchMessageStatusFromResp(
  convId: string,
  messageId: string,
  targetOpId: string,
  resp: OperateTaskResp,
  action: TaskActionKind,
): void {
  const taskId = resp.task.id;
  const matches = (m: MessageView): boolean => {
    if (m.deleted_at || !m.personal_agent_task) return false;
    if (m.id === messageId) return true;
    const t = m.personal_agent_task;
    return (
      t.task_id === taskId &&
      (!t.operation_id ||
        t.operation_id === targetOpId ||
        t.operation_id === resp.operation.id)
    );
  };
  const invalidateIds = new Set<string>([messageId]);
  setState((cur) => {
    const patch = (m: MessageView): MessageView => {
      if (!matches(m)) return m;
      const t = m.personal_agent_task!;
      const nextStatus =
        action === "cancel"
          ? (t.operation_id
              ? resp.task.status === "canceled" ||
                (resp.operation.id === targetOpId && resp.operation.status === "canceled")
              : resp.task.status === "canceled")
            ? "canceled"
            : t.operation_id
              ? t.status
              : resp.task.status
          : resp.operation.status;
      const terminal = isTerminalTaskStatus(nextStatus);
      const pendingApproval = !terminal && nextStatus === "waiting" && t.approval_pending;
      return {
        ...m,
        personal_agent_task: {
          ...t,
          status: nextStatus,
          task_status: resp.task.status,
          cancel_requested: resp.task.cancel_requested,
          approval_pending: pendingApproval,
          approval_id: pendingApproval ? t.approval_id : null,
          can_approve: pendingApproval ? t.can_approve : false,
          can_reject: pendingApproval ? t.can_reject : false,
          can_cancel: terminal || resp.task.cancel_requested ? false : t.can_cancel,
        },
      };
    };
    const list = cur.messages[convId];
    let hasInList = false;
    if (list) {
      for (const m of list) {
        if (matches(m)) {
          hasInList = true;
          invalidateIds.add(m.id);
        }
      }
    }
    let hasInConv = false;
    for (const c of cur.conversations) {
      if (c.id === convId && c.last_message && matches(c.last_message)) {
        hasInConv = true;
        invalidateIds.add(c.last_message.id);
      }
    }
    if (!hasInList && !hasInConv) return {};
    return {
      ...(hasInList && list ? { messages: { ...cur.messages, [convId]: list.map(patch) } } : {}),
      ...(hasInConv
        ? {
            conversations: cur.conversations.map((c) =>
              c.id === convId && c.last_message ? { ...c, last_message: patch(c.last_message) } : c,
            ),
          }
        : {}),
    };
  });
  invalidateMessageTaskDetails(Array.from(invalidateIds));
}

function refreshSingleMessage(convId: string, messageId: string, sess: number): void {
  void msgs
    .refresh(convId, [messageId])
    .then((page) => {
      if (sess !== session() || !getState().messages[convId]) return;
      if (page.messages.length > 0) {
        setState((cur) => applyRefreshed(cur, convId, page.messages));
      }
    })
    .catch(() => {});
}

export async function executePersonalAgentTaskAction(params: {
  convId: string;
  messageId: string;
  taskId: string;
  action: TaskActionKind;
  statusView: PersonalAgentMessageStatusView;
  detail?: MessageTaskDetailView | null;
  reason?: string;
}): Promise<TaskActionOutcome> {
  const { convId, messageId, taskId, action, statusView, reason } = params;
  const sess = ensureSessionScope();
  const lockKey = `${taskId}:${messageId}`;
  if (inflightActions.has(lockKey)) return { ok: true, skipped: true };
  inflightActions.set(lockKey, action);
  notifyInflightTaskActions();

  let detail = params.detail ?? getCachedMessageTaskDetail(messageId);
  let opId: string | null = null;
  let approvalId: string | null = null;
  let opKey = "";
  let opLockKey = "";
  let acquiredOpLock = false;

  try {
    if (action === "cancel") {
      opId = detail?.actions.cancel_target_op_id ?? statusView.operation_id ?? null;
      if (!opId) {
        return {
          ok: false,
          retryable: false,
          message:
            disabledReasonText(detail?.actions.disabled_reason, statusView.executor) ??
            "该提醒来自原生界面，请前往对应原生界面处理",
        };
      }
    } else {
      opId = detail?.actions.approval_op_id ?? statusView.operation_id ?? null;
      approvalId = detail?.actions.approval_id ?? statusView.approval_id ?? null;
      if (!opId || !approvalId) {
        detail = await fetchMessageTaskDetail(messageId, { force: true });
        if (sess !== session()) return { ok: false, skipped: true };
        const allowed = action === "approve" ? detail.actions.can_approve : detail.actions.can_reject;
        if (!allowed) {
          refreshSingleMessage(convId, messageId, sess);
          return {
            ok: false,
            retryable: false,
            detail,
            message:
              disabledReasonText(detail.actions.disabled_reason, detail.executor) ??
              "该审批已处理或已失效",
          };
        }
        opId = detail.actions.approval_op_id ?? null;
        approvalId = detail.actions.approval_id ?? null;
        if (!opId || !approvalId) {
          return {
            ok: false,
            retryable: false,
            detail,
            message:
              disabledReasonText(detail.actions.disabled_reason, detail.executor) ??
              "该入口不支持聊天内回传审批，请前往对应原生界面处理",
          };
        }
      }
    }

    opLockKey = `${taskId}:${opId}`;
    if (inflightOpActions.has(opLockKey)) {
      return { ok: true, skipped: true };
    }
    inflightOpActions.set(opLockKey, action);
    acquiredOpLock = true;
    notifyInflightTaskActions();

    opKey = `${taskId}:${opId}:${action}`;
    let clientOpId = pendingClientOps.get(opKey);
    if (!clientOpId) {
      clientOpId = newClientId();
      pendingClientOps.set(opKey, clientOpId);
    }

    const resp = await personalAgentApi.taskAction(taskId, {
      action,
      operation_id: opId,
      ...(approvalId ? { approval_id: approvalId } : {}),
      client_op_id: clientOpId,
      ...(reason?.trim() ? { reason: reason.trim() } : {}),
    });
    if (sess !== session()) return { ok: false, skipped: true };

    pendingClientOps.delete(opKey);
    patchMessageStatusFromResp(convId, messageId, opId, resp, action);
    return { ok: true, resp };
  } catch (err) {
    if (sess !== session()) return { ok: false, skipped: true };
    const terminalReject =
      err instanceof ApiError &&
      err.status >= 400 &&
      err.status < 500 &&
      err.status !== 408 &&
      err.status !== 429;
    if (terminalReject) {
      if (opKey) pendingClientOps.delete(opKey);
      invalidateMessageTaskDetails([messageId]);
      if (err.code === "personal_agent_disabled") {
        void refreshPersonalAgent({ force: true }).catch(() => {});
      }
      refreshSingleMessage(convId, messageId, sess);
      return {
        ok: false,
        retryable: false,
        refreshDetail: true,
        message: formatTaskActionError(err, action),
      };
    }
    return {
      ok: false,
      retryable: true,
      message: formatTaskActionError(err, action),
    };
  } finally {
    let changed = false;
    if (acquiredOpLock && opLockKey && inflightOpActions.delete(opLockKey)) {
      changed = true;
    }
    if (inflightActions.delete(lockKey)) {
      changed = true;
    }
    if (changed) notifyInflightTaskActions();
  }
}
