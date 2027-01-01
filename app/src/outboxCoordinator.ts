import { newClientId } from "./clientId";
import { nativeDesktop, nativeHoldBatch, nativeQueue } from "./nativeCore";
import type { AiContext, AttachmentView, MessageView } from "./types";

export type OutboxStatus = "queued" | "sending" | "backoff" | "failed";

export interface Outgoing {
  convId: string;
  clientMsgId: string;
  content: string;
  attachment?: AttachmentView;
  /** MM2：true 时发 reuse_attachment_id（撤回重编辑的附件复用），而不是 attachment_id */
  reuse?: boolean;
  replyToId?: string;
  /** 可选结构化 AI 执行上下文（持久化并在首次发送及重启后重试时透传） */
  aiContext?: AiContext | null;
  /** UI4：kind=meeting 时服务端落 Meeting Card */
  kind?: string;
  /** 乐观消息原样存：刷新/重启后照它放回列表 */
  optimistic: MessageView;
  stagedLocalPath?: string;
  stagedFileName?: string;
  stagedMime?: string;
  stagedSize?: number;
  clientUploadId?: string;
  localAttachmentId?: string;
  /** 持久化单调本地排序序号 */
  localOrder: number;
  /** 已尝试发送次数（持久化） */
  attemptCount: number;
  /** 状态机当前阶段 */
  status: OutboxStatus;
  /** 最近一次发送结果未知（如在途断线/重启/超时），重连后需用原 client_msg_id 幂等确认 */
  unconfirmed?: boolean;
  /** 失败原因（status === "failed" 时展示，等用户重试或删除） */
  error?: string;
  /** 运行态字段（不持久化） */
  requestId?: string;
  sentOn?: WebSocket;
  sentAt?: number;
  nextRetryAt?: number;
  unknownProbeCount?: number;
}

export interface OutboxEnqueueInput {
  convId: string;
  clientMsgId: string;
  content: string;
  attachment?: AttachmentView;
  reuse?: boolean;
  replyToId?: string;
  aiContext?: AiContext | null;
  kind?: string;
  optimistic: MessageView;
  stagedLocalPath?: string;
  stagedFileName?: string;
  stagedMime?: string;
  stagedSize?: number;
  clientUploadId?: string;
  localAttachmentId?: string;
}

export interface OutboxCoordinatorDeps {
  isOpen: () => boolean;
  currentSocket: () => WebSocket | null;
  sendFrame: (frame: Record<string, unknown>) => void;
  newRequestId?: () => string;
  onRestoreMessages: (items: Outgoing[]) => void;
  onItemError: (item: Outgoing, error: string | undefined) => void;
  onReuseFailed: (item: Outgoing) => void;
  onItemFailed?: (item: Outgoing) => void;
  onRemoved?: (item: Outgoing) => void;
  prepareAttachment?: (item: Outgoing) => void;
  ackTimeoutMs?: number;
  ackWatchdogMs?: number;
  maxRetryAttempts?: number;
  baseBackoffMs?: number;
  maxBackoffMs?: number;
}

export const ACK_TIMEOUT_MS = 10_000;
export const ACK_WATCHDOG_MS = 3_000;
export const MAX_RETRY_ATTEMPTS = 5;
export const OUTBOX_BASE_BACKOFF_MS = 1_000;
export const OUTBOX_MAX_BACKOFF_MS = 16_000;

export const SEND_ERROR_TEXT: Record<string, string> = {
  bad_message: "内容不合法（1–4000 字）",
  forbidden: "没有权限",
  not_friends: "对方已不是你的好友",
  bad_attachment: "附件无效",
  attachment_expired: "附件已过期",
  not_found: "会话不存在",
  bad_request: "内容不合法（1–4000 字）",
  bad_frame: "客户端版本过旧",
};

export const PERMANENT_SEND_ERRORS = new Set([
  "bad_message",
  "forbidden",
  "not_friends",
  "bad_attachment",
  "attachment_expired",
  "not_found",
  "bad_request",
  "bad_frame",
  "conflict",
]);

const CONFLICT_ERROR_TEXT: Record<string, string> = {
  "batch already cancelled": "本批已取消",
  "batch already completed": "本批已处理",
  "personal agent is disabled": "个人 Agent 已停用",
  "duplicate batch index": "批次项重复",
  "batch count mismatch": "批次数量不匹配",
  "batch belongs to another conversation": "批次不属于当前会话",
};

/** MM2：复用发送被服务端拒收时按这些码走「退回草稿 + chip 过期」路径 */
export const REUSE_FAIL_CODES = new Set([
  "attachment_expired",
  "forbidden",
  "bad_request",
]);

/**
 * Outbox state machine (`queued`, `sending`, `backoff`, `failed`) with persisted
 * `attemptCount` and `localOrder`, exponential backoff, retry cap, and complete
 * decoupling from `reconnectNow()`.
 */
export class OutboxCoordinator {
  private readonly deps: OutboxCoordinatorDeps;
  private readonly newRequestId: () => string;
  private readonly ackTimeoutMs: number;
  private readonly ackWatchdogMs: number;
  private readonly maxRetryAttempts: number;
  private readonly baseBackoffMs: number;
  private readonly maxBackoffMs: number;

  private readonly items: Outgoing[] = [];
  private readonly requestToClientMsgId = new Map<string, string>();
  private readonly backoffTimers = new Map<string, ReturnType<typeof setTimeout>>();
  private readonly heldBatches = new Set<string>();
  private watchdogTimer: ReturnType<typeof setTimeout> | null = null;
  private storageKey = "";
  private orderKey = "";
  private lastLocalOrder = 0;
  private stopped = true;

  constructor(deps: OutboxCoordinatorDeps) {
    this.deps = deps;
    this.newRequestId = deps.newRequestId ?? newClientId;
    this.ackTimeoutMs = deps.ackTimeoutMs ?? ACK_TIMEOUT_MS;
    this.ackWatchdogMs = deps.ackWatchdogMs ?? ACK_WATCHDOG_MS;
    this.maxRetryAttempts = deps.maxRetryAttempts ?? MAX_RETRY_ATTEMPTS;
    this.baseBackoffMs = deps.baseBackoffMs ?? OUTBOX_BASE_BACKOFF_MS;
    this.maxBackoffMs = deps.maxBackoffMs ?? OUTBOX_MAX_BACKOFF_MS;
  }

  getItems(): readonly Outgoing[] {
    return this.items;
  }

  find(clientMsgId: string): Outgoing | undefined {
    return this.items.find((x) => x.clientMsgId === clientMsgId);
  }

  hasPending(clientMsgId: string, convId?: string): boolean {
    return this.items.some(
      (item) =>
        item.clientMsgId === clientMsgId &&
        (convId == null || item.convId === convId),
    );
  }

  nextLocalOrder(): number {
    this.lastLocalOrder += 1;
    this.saveOrderCounter();
    return this.lastLocalOrder;
  }

  /**
   * Restore persisted outbox entries for the current account, migrating legacy
   * entries that predate `localOrder`, `attemptCount`, or `status`.
   */
  restore(storageKey: string, orderKey: string, nativeItems?: Outgoing[]) {
    this.clearTimers();
    this.stopped = false;
    this.storageKey = storageKey;
    this.orderKey = orderKey;
    this.items.length = 0;
    this.requestToClientMsgId.clear();

    let storedOrder = 0;
    try {
      const parsed = Number(localStorage.getItem(orderKey) || "0");
      if (Number.isFinite(parsed) && parsed > 0) storedOrder = Math.floor(parsed);
    } catch {}
    this.lastLocalOrder = storedOrder;

    let migrated = false;
    try {
      const saved: unknown = nativeItems ?? JSON.parse(localStorage.getItem(storageKey) || "[]");
      if (Array.isArray(saved)) {
        for (const raw of saved) {
          if (!raw || typeof raw !== "object") continue;
          const x = raw as Partial<Outgoing>;
          if (!x.clientMsgId || !x.optimistic || !x.convId) continue;

          let localOrder: number;
          if (typeof x.localOrder === "number" && Number.isFinite(x.localOrder) && x.localOrder > 0) {
            localOrder = Math.floor(x.localOrder);
            if (localOrder > this.lastLocalOrder) this.lastLocalOrder = localOrder;
          } else {
            this.lastLocalOrder += 1;
            localOrder = this.lastLocalOrder;
            migrated = true;
          }

          const attemptCount =
            typeof x.attemptCount === "number" && Number.isFinite(x.attemptCount) && x.attemptCount >= 0
              ? Math.floor(x.attemptCount)
              : (migrated = true, 0);

          const wasInFlight = x.status === "sending" || Boolean(x.unconfirmed);
          let status: OutboxStatus;
          let error = x.error;
          let unconfirmed: boolean | undefined;
          if (error || x.status === "failed") {
            status = "failed";
            error = error ?? "发送失败，请重试";
          } else if (!nativeItems && attemptCount >= this.maxRetryAttempts && !wasInFlight) {
            status = "failed";
            error = "发送失败，请重试";
            migrated = true;
          } else {
            status = "queued";
            if (wasInFlight) unconfirmed = true;
            if (x.status !== "queued") migrated = true;
          }

          const optimistic: MessageView = {
            ...x.optimistic,
            localOrder,
            send_error: status === "failed" ? error : undefined,
          };

          this.items.push({
            convId: x.convId,
            clientMsgId: x.clientMsgId,
            content: x.content ?? "",
            attachment: x.attachment,
            reuse: x.reuse,
            replyToId: x.replyToId,
            aiContext: x.aiContext ?? undefined,
            kind: x.kind,
            stagedLocalPath: x.stagedLocalPath,
            stagedFileName: x.stagedFileName,
            stagedMime: x.stagedMime,
            stagedSize: x.stagedSize,
            clientUploadId: x.clientUploadId,
            localAttachmentId: x.localAttachmentId,
            optimistic,
            localOrder,
            attemptCount,
            status,
            unconfirmed,
            error: status === "failed" ? error : undefined,
          });
        }
      }
    } catch {}

    if (migrated || this.lastLocalOrder > storedOrder) {
      this.saveOrderCounter();
      this.save();
    }

    if (this.items.length > 0) {
      this.deps.onRestoreMessages(this.items);
    }
    if (!nativeDesktop) this.scheduleWatchdog();
  }

  /** Windows 由 Rust 持久化和投递。此列表仅供乐观气泡、文件预览与手动重试。 */
  private persistNative(item: Outgoing) {
    void nativeQueue(item.clientMsgId, item).catch(() => {
      if (this.items.includes(item)) this.failItem(item, "无法保存待发消息，请重试");
    });
  }

  nativeFailure(id: string, message: string, reuse: boolean) {
    const item = this.find(id);
    if (!item) return;
    if (reuse) {
      this.take(id);
      this.deps.onReuseFailed(item);
      return;
    }
    item.attemptCount = Math.max(item.attemptCount, 1);
    this.failItem(item, message);
  }

  enqueue(input: OutboxEnqueueInput): Outgoing {
    const localOrder = this.nextLocalOrder();
    const optimistic: MessageView = {
      ...input.optimistic,
      seq: 0,
      localOrder,
    };
    const item: Outgoing = {
      convId: input.convId,
      clientMsgId: input.clientMsgId,
      content: input.content,
      attachment: input.attachment,
      reuse: input.reuse,
      replyToId: input.replyToId,
      aiContext: input.aiContext ?? undefined,
      kind: input.kind,
      stagedLocalPath: input.stagedLocalPath,
      stagedFileName: input.stagedFileName,
      stagedMime: input.stagedMime,
      stagedSize: input.stagedSize,
      clientUploadId: input.clientUploadId,
      localAttachmentId: input.localAttachmentId,
      optimistic,
      localOrder,
      attemptCount: 0,
      status: "queued",
    };
    this.items.push(item);
    if (nativeDesktop) this.persistNative(item);
    this.save();
    return item;
  }

  flush() {
    if (nativeDesktop) {
      if (!this.deps.isOpen()) return;
      const busy = new Set<string>();
      for (const item of this.items) {
        if (item.status === "failed" || !item.stagedLocalPath || busy.has(item.convId)) continue;
        const batchId = item.aiContext?.batch?.id;
        if (batchId && this.heldBatches.has(batchId)) continue;
        busy.add(item.convId);
        this.deps.prepareAttachment?.(item);
      }
      return;
    }
    const sock = this.deps.currentSocket();
    if (!this.deps.isOpen() || !sock) return;
    const now = Date.now();

    const waitingForAttachment = new Set<string>();
    for (const item of [...this.items]) {
      if (waitingForAttachment.has(item.convId)) continue;
      if (item.status === "failed" || item.status === "sending") continue;
      const batchId = item.aiContext?.batch?.id;
      if (batchId && this.heldBatches.has(batchId)) continue;
      if (item.status === "backoff") {
        if (item.nextRetryAt != null && now < item.nextRetryAt) continue;
        this.clearBackoffTimer(item.clientMsgId);
        item.status = "queued";
        item.nextRetryAt = undefined;
      }
      if (item.attemptCount >= this.maxRetryAttempts && !item.unconfirmed) {
        this.failItem(item, item.error ?? "发送失败，请重试");
        continue;
      }

      if (item.stagedLocalPath) {
        waitingForAttachment.add(item.convId);
        this.deps.prepareAttachment?.(item);
        continue;
      }
      const requestId = this.newRequestId();
      item.status = "sending";
      if (item.attemptCount < this.maxRetryAttempts) {
        item.attemptCount += 1;
      }
      item.unconfirmed = true;
      item.requestId = requestId;
      item.sentOn = sock;
      item.sentAt = now;
      item.nextRetryAt = undefined;
      this.requestToClientMsgId.set(requestId, item.clientMsgId);
      this.save();

      this.deps.sendFrame({
        type: "send_message",
        conversation_id: item.convId,
        client_msg_id: item.clientMsgId,
        request_id: requestId,
        content: item.content,
        ...(item.reuse
          ? { reuse_attachment_id: item.attachment?.id }
          : { attachment_id: item.attachment?.id }),
        reply_to_id: item.replyToId,
        ...(item.aiContext ? { ai_context: item.aiContext } : {}),
        ...(item.kind ? { kind: item.kind } : {}),
      });
    }
  }

  resolve(clientMsgId: string | null, requestId?: string | null): Outgoing | undefined {
    let targetId = clientMsgId ?? undefined;
    if (!targetId && requestId) {
      targetId = this.requestToClientMsgId.get(requestId);
    }
    if (requestId) {
      this.requestToClientMsgId.delete(requestId);
    }
    if (!targetId) return undefined;
    return this.take(targetId);
  }

  handleError(frame: {
    code: string;
    message: string;
    client_msg_id?: string | null;
    request_id?: string | null;
  }): boolean {
    let clientMsgId: string | undefined;
    if (frame.request_id) {
      clientMsgId = this.requestToClientMsgId.get(frame.request_id);
    }
    if (!clientMsgId && frame.client_msg_id) {
      clientMsgId = frame.client_msg_id;
    }
    if (!clientMsgId) return false;

    const item = this.items.find((x) => x.clientMsgId === clientMsgId);
    if (!item) {
      if (frame.request_id) this.requestToClientMsgId.delete(frame.request_id);
      return false;
    }

    // Ignore stale error frames from a superseded attempt
    if (frame.request_id && item.requestId && frame.request_id !== item.requestId) {
      this.requestToClientMsgId.delete(frame.request_id);
      return true;
    }

    if (item.requestId) this.requestToClientMsgId.delete(item.requestId);
    if (frame.request_id) this.requestToClientMsgId.delete(frame.request_id);
    // Explicit server error frame means the outcome is definite, not unknown.
    item.unconfirmed = undefined;
    item.unknownProbeCount = undefined;

    if (item.reuse && REUSE_FAIL_CODES.has(frame.code)) {
      this.take(item.clientMsgId);
      this.deps.onReuseFailed(item);
      return true;
    }

    if (PERMANENT_SEND_ERRORS.has(frame.code)) {
      this.failItem(
        item,
        frame.code === "conflict"
          ? CONFLICT_ERROR_TEXT[frame.message] ?? (frame.message || "发送冲突")
          : SEND_ERROR_TEXT[frame.code] ?? frame.message,
      );
      return true;
    }

    // Non-permanent error (e.g. "internal"): back off and cap at failed without reconnecting
    this.handleTransientFailure(item, frame.message || "发送失败，请重试", false);
    return true;
  }

  /**
   * Check for timed-out `sending` items and transition them to `backoff` or `failed`
   * without ever triggering a WebSocket reconnect.
   */
  checkTimeouts() {
    const sock = this.deps.currentSocket();
    if (!this.deps.isOpen() || !sock) return;
    const now = Date.now();
    for (const item of [...this.items]) {
      if (
        item.status === "sending" &&
        item.sentOn === sock &&
        item.sentAt != null &&
        now - item.sentAt >= this.ackTimeoutMs
      ) {
        if (item.requestId) this.requestToClientMsgId.delete(item.requestId);
        this.handleTransientFailure(item, "发送超时，请重试", true);
      }
    }
  }

  /**
   * Called when the WebSocket closes: items that were `sending` on the closed
   * socket return to `queued` with `unconfirmed = true` so the next connection
   * replays them idempotently with the same `client_msg_id`; items in `backoff`
   * keep their backoff deadline and items in `failed` remain failed.
   */
  onSocketClosed() {
    let changed = false;
    for (const item of this.items) {
      if (item.status === "sending") {
        if (item.requestId) this.requestToClientMsgId.delete(item.requestId);
        item.status = "queued";
        item.unconfirmed = true;
        item.unknownProbeCount = undefined;
        item.sentOn = undefined;
        item.sentAt = undefined;
        item.requestId = undefined;
        changed = true;
      }
    }
    if (changed) this.save();
  }

  persistAttachmentUpdate(item: Outgoing) {
    if (!this.items.includes(item)) return;
    if (nativeDesktop) this.persistNative(item);
    this.save();
  }

  failAttachment(item: Outgoing, error: string) {
    if (!this.items.includes(item)) return;
    this.failItem(item, error);
    if (nativeDesktop) this.persistNative(item);
  }

  private resetForRetry(item: Outgoing) {
    this.clearBackoffTimer(item.clientMsgId);
    if (item.requestId) this.requestToClientMsgId.delete(item.requestId);
    item.attemptCount = 0;
    item.status = "queued";
    item.unconfirmed = item.unknownProbeCount = item.error = item.sentOn = item.sentAt = item.requestId = item.nextRetryAt = undefined;
    item.optimistic = { ...item.optimistic, send_error: undefined };
    if (nativeDesktop) this.persistNative(item);
    this.deps.onItemError(item, undefined);
  }

  /** Manual user retry on a failed bubble: resets attemptCount and re-queues with same client_msg_id. */
  retrySend(clientMsgId: string) {
    const item = this.items.find((x) => x.clientMsgId === clientMsgId);
    if (!item) return;
    this.resetForRetry(item);
    this.save();
    this.flush();
  }

  /** Manual user discard on a failed bubble. */
  discardSend(clientMsgId: string): Outgoing | undefined {
    if (nativeDesktop) void nativeQueue(clientMsgId).catch(console.error);
    return this.take(clientMsgId);
  }

  getBatchItems(batchId: string): Outgoing[] {
    return this.items.filter((x) => x.aiContext?.batch?.id === batchId);
  }

  holdBatch(batchId: string, hold: boolean) {
    if (hold) {
      this.heldBatches.add(batchId);
      if (nativeDesktop) void nativeHoldBatch(batchId, true).catch(console.error);
    } else if (this.heldBatches.delete(batchId)) {
      if (nativeDesktop) void nativeHoldBatch(batchId, false).catch(console.error);
      this.flush();
    }
  }

  /** Retry all failed items in a batch, preserving each item's clientMsgId and batch metadata. */
  retryBatch(batchId: string): Outgoing[] {
    const failed = this.items.filter(
      (x) => x.aiContext?.batch?.id === batchId && x.status === "failed",
    );
    if (!failed.length) return [];
    failed.forEach((item) => this.resetForRetry(item));
    this.save();
    this.flush();
    return failed;
  }

  /** Remove all remaining local unsent items of a cancelled/completed batch without affecting other batches. */
  discardBatch(batchId: string): Outgoing[] {
    const wasHeld = this.heldBatches.delete(batchId);
    const removed = this.getBatchItems(batchId)
      .map((x) => this.discardSend(x.clientMsgId))
      .filter((x): x is Outgoing => Boolean(x));
    if (wasHeld && nativeDesktop) void nativeHoldBatch(batchId, false).catch(console.error);
    return removed;
  }

  /** Clear in-memory state and timers on logout / stopWs (preserves localStorage for next login). */
  stop() {
    this.stopped = true;
    this.clearTimers();
    this.items.length = 0;
    this.requestToClientMsgId.clear();
    this.heldBatches.clear();
    this.storageKey = "";
    this.orderKey = "";
  }

  private handleTransientFailure(item: Outgoing, reason: string, unknownOutcome: boolean) {
    item.sentOn = undefined;
    item.sentAt = undefined;
    item.requestId = undefined;

    if (item.attemptCount >= this.maxRetryAttempts) {
      if (unknownOutcome && (item.unknownProbeCount ?? 0) < 1) {
        item.unknownProbeCount = (item.unknownProbeCount ?? 0) + 1;
        item.unconfirmed = true;
      } else {
        this.failItem(item, reason);
        return;
      }
    } else if (!unknownOutcome) {
      item.unconfirmed = undefined;
    }

    const delay = Math.min(
      this.maxBackoffMs,
      this.baseBackoffMs * 2 ** Math.max(0, item.attemptCount - 1),
    );
    item.status = "backoff";
    item.nextRetryAt = Date.now() + delay;
    this.save();

    this.clearBackoffTimer(item.clientMsgId);
    const timer = setTimeout(() => {
      this.backoffTimers.delete(item.clientMsgId);
      if (this.stopped) return;
      if (!this.items.includes(item) || item.status !== "backoff") return;
      item.status = "queued";
      item.nextRetryAt = undefined;
      this.flush();
    }, delay);
    this.backoffTimers.set(item.clientMsgId, timer);
  }

  private failItem(item: Outgoing, reason: string) {
    this.clearBackoffTimer(item.clientMsgId);
    if (item.requestId) this.requestToClientMsgId.delete(item.requestId);
    item.status = "failed";
    item.unconfirmed = undefined;
    item.unknownProbeCount = undefined;
    item.error = reason;
    item.sentOn = undefined;
    item.sentAt = undefined;
    item.requestId = undefined;
    item.nextRetryAt = undefined;
    item.optimistic = { ...item.optimistic, send_error: reason };
    this.save();
    this.deps.onItemError(item, reason);
    this.deps.onItemFailed?.(item);
  }

  private take(clientMsgId: string): Outgoing | undefined {
    const i = this.items.findIndex((item) => item.clientMsgId === clientMsgId);
    if (i < 0) return undefined;
    const [item] = this.items.splice(i, 1);
    this.clearBackoffTimer(clientMsgId);
    if (item.requestId) this.requestToClientMsgId.delete(item.requestId);
    this.save();
    this.deps.onRemoved?.(item);
    return item;
  }

  private scheduleWatchdog() {
    if (this.stopped || this.watchdogTimer != null) return;
    this.watchdogTimer = setTimeout(() => {
      this.watchdogTimer = null;
      if (this.stopped) return;
      this.checkTimeouts();
      this.scheduleWatchdog();
    }, this.ackWatchdogMs);
  }

  private clearBackoffTimer(clientMsgId: string) {
    const timer = this.backoffTimers.get(clientMsgId);
    if (timer != null) {
      clearTimeout(timer);
      this.backoffTimers.delete(clientMsgId);
    }
  }

  private clearTimers() {
    if (this.watchdogTimer != null) {
      clearTimeout(this.watchdogTimer);
      this.watchdogTimer = null;
    }
    for (const timer of this.backoffTimers.values()) {
      clearTimeout(timer);
    }
    this.backoffTimers.clear();
  }

  private saveOrderCounter() {
    if (!this.orderKey) return;
    try {
      localStorage.setItem(this.orderKey, String(this.lastLocalOrder));
    } catch {}
  }

  private save() {
    if (nativeDesktop || !this.storageKey) return;
    try {
      if (this.items.length === 0) {
        localStorage.removeItem(this.storageKey);
      } else {
        const serialized = this.items.map(
          ({
            sentOn: _so,
            sentAt: _sa,
            requestId: _rid,
            nextRetryAt: _nr,
            unknownProbeCount: _up,
            ...persisted
          }) => persisted,
        );
        localStorage.setItem(this.storageKey, JSON.stringify(serialized));
      }
    } catch {}
  }
}
