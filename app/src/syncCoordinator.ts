import { newClientId } from "./clientId";
import type { MessageView } from "./types";

export type SyncPhase = "idle" | "inflight" | "http_fallback" | "backoff";

export interface ConvSyncState {
  phase: SyncPhase;
  requestId?: string;
  targetLastSeq?: number;
  deadlineAt?: number;
  backoffMs?: number;
}

interface InternalConvSyncState extends ConvSyncState {
  timer?: ReturnType<typeof setTimeout>;
}

export interface SyncCoordinatorDeps {
  isOpen: () => boolean;
  send: (frame: {
    type: "sync";
    conversation_id: string;
    last_seq: number;
    request_id: string;
  }) => void;
  fetchMessages: (
    convId: string,
    opts: { after_seq: number; limit: number },
  ) => Promise<{ messages: MessageView[]; has_more: boolean }>;
  onMessages: (convId: string, messages: MessageView[]) => void;
  newRequestId?: () => string;
  syncTimeoutMs?: number;
  httpPageLimit?: number;
  httpMaxPages?: number;
  httpContinuationDelayMs?: number;
  baseBackoffMs?: number;
  maxBackoffMs?: number;
}

export const DEFAULT_SYNC_TIMEOUT_MS = 10_000;
export const HTTP_FALLBACK_PAGE_LIMIT = 100;
export const HTTP_FALLBACK_MAX_PAGES = 5;
export const HTTP_FALLBACK_CONTINUATION_DELAY_MS = 100;
const DEFAULT_BASE_BACKOFF_MS = 1_000;
const DEFAULT_MAX_BACKOFF_MS = 30_000;

/** 缓存中已确认连续的最高 seq：从最小观测 seq 向上推进，遇到缺口即停（不含乐观消息）。 */
export function contiguousSeq(msgs: MessageView[]): number {
  const seqs = msgs
    .filter((m) => !m.id.startsWith("client:"))
    .map((m) => m.seq)
    .sort((a, b) => a - b);
  if (!seqs.length) return 0;
  let w = seqs[0];
  for (const seq of seqs) {
    if (seq > w + 1) break;
    if (seq > w) w = seq;
  }
  return w;
}

function isPermanentHttpError(err: unknown): boolean {
  if (!err || typeof err !== "object") return false;
  const status = (err as { status?: unknown }).status;
  return status === 403 || status === 404;
}

/**
 * Per-conversation sync coordinator managing `idle`, `inflight`, `http_fallback`,
 * and `backoff` states keyed by `request_id` and deadline.
 */
export class SyncCoordinator {
  private readonly deps: SyncCoordinatorDeps;
  private readonly newRequestId: () => string;
  private readonly syncTimeoutMs: number;
  private readonly httpPageLimit: number;
  private readonly httpMaxPages: number;
  private readonly httpContinuationDelayMs: number;
  private readonly baseBackoffMs: number;
  private readonly maxBackoffMs: number;

  private readonly watermarks = new Map<string, number>();
  private readonly states = new Map<string, InternalConvSyncState>();
  private readonly requestToConv = new Map<string, string>();
  private generation = 0;

  constructor(deps: SyncCoordinatorDeps) {
    this.deps = deps;
    this.newRequestId = deps.newRequestId ?? newClientId;
    this.syncTimeoutMs = deps.syncTimeoutMs ?? DEFAULT_SYNC_TIMEOUT_MS;
    this.httpPageLimit = deps.httpPageLimit ?? HTTP_FALLBACK_PAGE_LIMIT;
    this.httpMaxPages = deps.httpMaxPages ?? HTTP_FALLBACK_MAX_PAGES;
    this.httpContinuationDelayMs =
      deps.httpContinuationDelayMs ?? HTTP_FALLBACK_CONTINUATION_DELAY_MS;
    this.baseBackoffMs = deps.baseBackoffMs ?? DEFAULT_BASE_BACKOFF_MS;
    this.maxBackoffMs = deps.maxBackoffMs ?? DEFAULT_MAX_BACKOFF_MS;
  }

  getWatermark(convId: string): number | undefined {
    return this.watermarks.get(convId);
  }

  getState(convId: string): Readonly<ConvSyncState> | undefined {
    const s = this.states.get(convId);
    if (!s) return undefined;
    const { timer: _t, ...pub } = s;
    return pub;
  }

  trackedConversations(): string[] {
    return [...this.watermarks.keys()];
  }

  /**
   * Reconnect sync: clears stale inflight WS locks and syncs conversations that
   * have a confirmed watermark (> 0). Conversations with optimistic-only caches
   * (no watermark and contiguousSeq === 0) are skipped to avoid `last_seq: 0`
   * full-history sync storms.
   *
   * Returns the list of conversation IDs that have confirmed history and should
   * also run `refreshCachedMessages`.
   */
  syncOnOpen(
    convIds: Iterable<string>,
    getMessages: (convId: string) => MessageView[],
  ): string[] {
    this.clearStaleInflight();
    const synced: string[] = [];
    for (const conv of new Set([...convIds, ...this.watermarks.keys()])) {
      const existingWm = this.watermarks.get(conv);
      const last = existingWm ?? contiguousSeq(getMessages(conv));
      if (last <= 0) continue;
      this.watermarks.set(conv, last);
      const st = this.states.get(conv);
      if (st?.phase === "backoff") {
        this.clearTimer(st);
        st.phase = "idle";
      }
      this.requestSync(conv, last);
      synced.push(conv);
    }
    return synced;
  }

  /**
   * Track an incoming confirmed message seq:
   * - If no confirmed baseline exists yet (watermark 0), establish baseline at `seq`.
   * - If `seq <= watermark`, ignore.
   * - If `seq === watermark + 1`, advance watermark.
   * - If `seq > watermark + 1`, trigger a gap sync from `watermark`.
   */
  trackIncomingSeq(convId: string, seq: number, cachedMsgs: MessageView[]) {
    if (seq <= 0) return;
    let wm = this.watermarks.get(convId);
    if (wm === undefined) {
      wm = contiguousSeq(cachedMsgs);
      if (wm > 0) this.watermarks.set(convId, wm);
    }
    if (wm === 0) {
      this.watermarks.set(convId, seq);
      return;
    }
    if (seq <= wm) return;
    if (seq === wm + 1) {
      this.watermarks.set(convId, seq);
    } else {
      this.requestSync(convId, wm);
    }
  }

  /**
   * Request a WebSocket sync for `convId` starting after `lastSeq`.
   * Enforces per-conversation lock (`inflight` / `http_fallback` / `backoff`).
   */
  requestSync(convId: string, lastSeq: number): string | undefined {
    if (lastSeq <= 0) return undefined;
    const entry = this.ensureState(convId);
    if (
      entry.phase === "inflight" ||
      entry.phase === "http_fallback" ||
      entry.phase === "backoff"
    ) {
      return undefined;
    }
    if (!this.deps.isOpen()) return undefined;

    const requestId = this.newRequestId();
    const gen = this.generation;
    entry.phase = "inflight";
    entry.requestId = requestId;
    entry.targetLastSeq = lastSeq;
    entry.deadlineAt = Date.now() + this.syncTimeoutMs;
    this.requestToConv.set(requestId, convId);

    this.clearTimer(entry);
    entry.timer = setTimeout(() => {
      entry.timer = undefined;
      if (gen !== this.generation) return;
      if (entry.phase !== "inflight" || entry.requestId !== requestId) return;
      this.requestToConv.delete(requestId);
      const seq = entry.targetLastSeq ?? this.watermarks.get(convId) ?? lastSeq;
      entry.requestId = undefined;
      entry.deadlineAt = undefined;
      entry.targetLastSeq = undefined;
      entry.phase = "idle";
      void this.startHttpFallback(convId, seq);
    }, this.syncTimeoutMs);

    this.deps.send({
      type: "sync",
      conversation_id: convId,
      last_seq: lastSeq,
      request_id: requestId,
    });
    return requestId;
  }

  /** Handle an incoming `sync_messages` frame (correlated by `request_id` when present). */
  handleSyncMessages(frame: {
    conversation_id: string;
    request_id?: string | null;
    messages: MessageView[];
    has_more?: boolean;
  }): boolean {
    const convId = frame.conversation_id;
    const entry = this.states.get(convId);

    // Bind to an active inflight sync request before writing messages or watermarks,
    // so late/stale responses cannot resurrect forgotten or cleared conversations.
    if (frame.request_id) {
      const boundConv = this.requestToConv.get(frame.request_id);
      if (
        boundConv !== convId ||
        !entry ||
        entry.phase !== "inflight" ||
        entry.requestId !== frame.request_id
      ) {
        if (boundConv === convId) this.requestToConv.delete(frame.request_id);
        return false;
      }
      this.requestToConv.delete(frame.request_id);
    } else {
      if (!entry || entry.phase !== "inflight") {
        return false;
      }
      if (entry.requestId) this.requestToConv.delete(entry.requestId);
    }

    const gen = this.generation;
    this.clearTimer(entry);
    entry.phase = "idle";
    entry.requestId = undefined;
    entry.targetLastSeq = undefined;
    entry.deadlineAt = undefined;
    entry.backoffMs = undefined;

    this.deps.onMessages(convId, frame.messages);

    if (gen !== this.generation || this.states.get(convId) !== entry) {
      return true;
    }

    const lastMsg = frame.messages[frame.messages.length - 1];
    if (lastMsg) {
      this.watermarks.set(
        convId,
        Math.max(this.watermarks.get(convId) ?? 0, lastMsg.seq),
      );
    }

    if (frame.has_more && lastMsg) {
      this.requestSync(convId, lastMsg.seq);
    }
    return true;
  }

  /**
   * Handle an incoming `error` frame. Returns `true` if the error correlated
   * with an inflight sync request.
   */
  handleError(frame: {
    code: string;
    message: string;
    request_id?: string | null;
    conversation_id?: string | null;
  }): boolean {
    let convId: string | undefined;
    if (frame.request_id) {
      convId = this.requestToConv.get(frame.request_id);
    }
    if (!convId && !frame.request_id && frame.conversation_id) {
      const candidate = this.states.get(frame.conversation_id);
      if (candidate?.phase === "inflight") {
        convId = frame.conversation_id;
      }
    }
    if (!convId) return false;

    const entry = this.states.get(convId);
    if (!entry || entry.phase !== "inflight") {
      if (frame.request_id) this.requestToConv.delete(frame.request_id);
      return false;
    }

    if (entry.requestId) this.requestToConv.delete(entry.requestId);
    if (frame.request_id) this.requestToConv.delete(frame.request_id);
    this.clearTimer(entry);
    const lastSeq = entry.targetLastSeq ?? this.watermarks.get(convId) ?? 0;
    entry.requestId = undefined;
    entry.targetLastSeq = undefined;
    entry.deadlineAt = undefined;
    entry.phase = "idle";

    if (frame.code === "forbidden" || frame.code === "not_found") {
      return true;
    }

    if (lastSeq > 0) {
      void this.startHttpFallback(convId, lastSeq);
    }
    return true;
  }

  /**
   * Bounded HTTP gap-sync fallback using `convs.messages(convId, { after_seq, limit })`.
   * Caps page fetches per cycle to `httpMaxPages` to avoid memory spikes.
   */
  async startHttpFallback(convId: string, afterSeq: number): Promise<void> {
    if (afterSeq <= 0) return;
    const entry = this.ensureState(convId);
    if (entry.phase === "http_fallback") return;
    this.clearTimer(entry);
    if (entry.requestId) {
      this.requestToConv.delete(entry.requestId);
      entry.requestId = undefined;
    }
    entry.phase = "http_fallback";
    entry.targetLastSeq = afterSeq;
    entry.deadlineAt = undefined;

    const gen = this.generation;
    let cursor = afterSeq;
    let hasMore = false;

    try {
      for (let page = 0; page < this.httpMaxPages; page++) {
        const res = await this.deps.fetchMessages(convId, {
          after_seq: cursor,
          limit: this.httpPageLimit,
        });
        if (gen !== this.generation || this.states.get(convId) !== entry) {
          return;
        }
        let advanced = false;
        if (res.messages.length > 0) {
          this.deps.onMessages(convId, res.messages);
          const lastMsg = res.messages[res.messages.length - 1];
          if (lastMsg.seq > cursor) {
            cursor = lastMsg.seq;
            advanced = true;
          }
          this.watermarks.set(
            convId,
            Math.max(this.watermarks.get(convId) ?? 0, cursor),
          );
        }
        hasMore = Boolean(res.has_more && res.messages.length > 0 && advanced);
        if (!hasMore) {
          break;
        }
      }
      if (gen !== this.generation || this.states.get(convId) !== entry) return;
      entry.backoffMs = undefined;
      if (hasMore) {
        // Keep per-cycle cap of `httpMaxPages`, and schedule the next batch from `cursor`.
        entry.phase = "http_fallback";
        entry.targetLastSeq = cursor;
        this.clearTimer(entry);
        entry.timer = setTimeout(() => {
          entry.timer = undefined;
          if (gen !== this.generation || this.states.get(convId) !== entry) return;
          if (entry.phase !== "http_fallback") return;
          const resumeSeq = entry.targetLastSeq ?? this.watermarks.get(convId) ?? cursor;
          entry.phase = "idle";
          entry.targetLastSeq = undefined;
          void this.startHttpFallback(convId, resumeSeq);
        }, this.httpContinuationDelayMs);
        return;
      }
      entry.phase = "idle";
      entry.targetLastSeq = undefined;
    } catch (err) {
      if (gen !== this.generation || this.states.get(convId) !== entry) return;
      if (isPermanentHttpError(err)) {
        entry.phase = "idle";
        entry.targetLastSeq = undefined;
        entry.backoffMs = undefined;
        return;
      }
      const delay = Math.min(
        this.maxBackoffMs,
        entry.backoffMs ? entry.backoffMs * 2 : this.baseBackoffMs,
      );
      entry.backoffMs = delay;
      entry.phase = "backoff";
      entry.targetLastSeq = cursor;
      this.clearTimer(entry);
      entry.timer = setTimeout(() => {
        entry.timer = undefined;
        if (gen !== this.generation || this.states.get(convId) !== entry) return;
        if (entry.phase !== "backoff") return;
        entry.phase = "idle";
        const resumeSeq = entry.targetLastSeq ?? this.watermarks.get(convId) ?? cursor;
        entry.targetLastSeq = undefined;
        if (this.deps.isOpen()) {
          this.requestSync(convId, resumeSeq);
        } else {
          void this.startHttpFallback(convId, resumeSeq);
        }
      }, delay);
    }
  }

  /** Clear inflight WS requests when the socket closes; keep watermarks and HTTP fallback intact. */
  onSocketClosed() {
    this.clearStaleInflight();
  }

  /** Forget all sync state for a conversation (e.g. after leaving a group). */
  forget(convId: string) {
    const entry = this.states.get(convId);
    if (entry) {
      this.clearTimer(entry);
      if (entry.requestId) this.requestToConv.delete(entry.requestId);
      this.states.delete(convId);
    }
    this.watermarks.delete(convId);
  }

  /** Reset all state on logout / stopWs. */
  reset() {
    this.generation++;
    for (const entry of this.states.values()) {
      this.clearTimer(entry);
    }
    this.states.clear();
    this.watermarks.clear();
    this.requestToConv.clear();
  }

  private clearStaleInflight() {
    for (const entry of this.states.values()) {
      if (entry.phase === "inflight") {
        this.clearTimer(entry);
        if (entry.requestId) this.requestToConv.delete(entry.requestId);
        entry.phase = "idle";
        entry.requestId = undefined;
        entry.targetLastSeq = undefined;
        entry.deadlineAt = undefined;
      }
    }
  }

  private ensureState(convId: string): InternalConvSyncState {
    let entry = this.states.get(convId);
    if (!entry) {
      entry = { phase: "idle" };
      this.states.set(convId, entry);
    }
    return entry;
  }

  private clearTimer(entry: InternalConvSyncState) {
    if (entry.timer != null) {
      clearTimeout(entry.timer);
      entry.timer = undefined;
    }
  }
}
