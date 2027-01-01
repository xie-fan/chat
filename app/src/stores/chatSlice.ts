import type { StateCreator } from "zustand";
import type { DraftEntry } from "../drafts";
import type { ConversationPref, ConversationView, MessageView } from "../types";
import { recordLabel } from "../ui/chat/chatRecord";

/** Bounded eviction caps for cached messages. */
export const MAX_MESSAGE_CONVS = 50;
export const MAX_MESSAGES_PER_CONV = 500;

export interface ChatState {
  conversations: ConversationView[];
  /** conv_id -> 按 seq 升序的消息（含乐观未确认消息，pending 用 client: 前缀 id） */
  messages: Record<string, MessageView[]>;
  hasMore: Record<string, boolean>;
  /** conv_id -> 初始历史页是否已加载（P1-11：实时缓存非空也不能跳过历史拉取） */
  historyLoaded: Record<string, boolean>;
  activeConv: string | null;
  /** composer 引用卡片：正在回复的目标消息（null=普通发送） */
  replyingTo: MessageView | null;
  /** composer 编辑态：正在编辑的消息（expected_version 取其当前 edit_version） */
  editingMessage: MessageView | null;
  /** `${messageId}:${emoji}` -> 提交中（reaction 按钮 busy 态） */
  reactionPending: Record<string, boolean>;
  /** conv_id -> 输入框草稿（V2 P1-3；持久化到 localStorage，按用户隔离。MM2 起含复用附件 chip） */
  drafts: Record<string, DraftEntry>;
  /** 全局搜索跳转目标（V2 P3-1）：打开会话后由 ChatView 消费并清空 */
  pendingJump: { convId: string; messageId: string; seq: number } | null;
}

export const initialChatState = (): ChatState => ({
  conversations: [],
  messages: {},
  hasMore: {},
  historyLoaded: {},
  activeConv: null,
  replyingTo: null,
  editingMessage: null,
  reactionPending: {},
  drafts: {},
  pendingJump: null,
});

export function createChatSlice<S extends ChatState>(): StateCreator<S, [], [], ChatState> {
  return () => initialChatState();
}

// Recency order of conversation IDs in `messages` (most-recently touched at the end).
const messageRecency: string[] = [];

export function touchMessageRecency(convId: string): void {
  const idx = messageRecency.indexOf(convId);
  if (idx >= 0) messageRecency.splice(idx, 1);
  messageRecency.push(convId);
}

export function resetMessageRecency(): void {
  messageRecency.length = 0;
}

function isClientMessage(m: MessageView): boolean {
  return m.id.startsWith("client:");
}

function hasClientMessage(list: MessageView[] | undefined): boolean {
  return !!list && list.some(isClientMessage);
}

/**
 * Enforce deterministic eviction bounds on `messages`:
 * - Active conversation messages are always preserved (never trimmed or evicted).
 * - Non-active conversations are capped at `maxPerConv` latest messages, while always
 *   preserving pending/failed `client:` outbox bubbles and setting `hasMore[id] = true`
 *   whenever older server messages are trimmed so history remains reachable via pagination.
 * - Total conversation entries are capped at `maxConvs` by evicting least-recently-used
 *   non-active conversations that have no pending/failed `client:` bubbles (and pruning
 *   their `hasMore`/`historyLoaded` flags).
 */
export function enforceMessageCaps(
  messages: Record<string, MessageView[]>,
  activeConv: string | null,
  hasMore: Record<string, boolean>,
  historyLoaded: Record<string, boolean>,
  opts?: { maxConvs?: number; maxPerConv?: number },
): {
  messages: Record<string, MessageView[]>;
  hasMore: Record<string, boolean>;
  historyLoaded: Record<string, boolean>;
  changed: boolean;
} {
  const maxConvs = opts?.maxConvs ?? MAX_MESSAGE_CONVS;
  const maxPerConv = opts?.maxPerConv ?? MAX_MESSAGES_PER_CONV;

  let nextMessages = messages;
  let nextHasMore = hasMore;
  let nextHistoryLoaded = historyLoaded;
  let changed = false;

  const keys = Object.keys(messages);
  // 1. Trim per-conversation lists for non-active conversations.
  for (const id of keys) {
    if (id === activeConv) continue;
    const list = messages[id];
    if (list && list.length > maxPerConv) {
      const clientMsgs = list.filter(isClientMessage);
      let trimmed: MessageView[];
      let trimmedServerCount: number;
      if (clientMsgs.length === 0) {
        trimmed = list.slice(-maxPerConv);
        trimmedServerCount = list.length - trimmed.length;
      } else {
        const serverMsgs = list.filter((m) => !isClientMessage(m));
        const serverBudget = Math.max(0, maxPerConv - clientMsgs.length);
        const keptServer = serverBudget > 0 ? serverMsgs.slice(-serverBudget) : [];
        trimmedServerCount = serverMsgs.length - keptServer.length;
        if (trimmedServerCount === 0) continue;
        const keptSet = new Set<MessageView>([...keptServer, ...clientMsgs]);
        trimmed = list.filter((m) => keptSet.has(m));
      }
      if (nextMessages === messages) nextMessages = { ...messages };
      nextMessages[id] = trimmed;
      if (trimmedServerCount > 0 && nextHasMore[id] !== true) {
        if (nextHasMore === hasMore) nextHasMore = { ...hasMore };
        nextHasMore[id] = true;
      }
      changed = true;
    }
  }

  // 2. Evict least-recently-used non-active conversations (without client: bubbles) if over maxConvs.
  const currentKeys = Object.keys(nextMessages);
  if (currentKeys.length > maxConvs) {
    // Sync recency list with current keys.
    const keySet = new Set(currentKeys);
    for (let i = messageRecency.length - 1; i >= 0; i--) {
      if (!keySet.has(messageRecency[i])) messageRecency.splice(i, 1);
    }
    for (const id of currentKeys) {
      if (!messageRecency.includes(id)) messageRecency.push(id);
    }

    let overflow = currentKeys.length - maxConvs;
    for (let i = 0; i < messageRecency.length && overflow > 0; i++) {
      const id = messageRecency[i];
      if (id === activeConv) continue;
      if (hasClientMessage(nextMessages[id])) continue;
      if (id in nextMessages) {
        if (nextMessages === messages) nextMessages = { ...messages };
        delete nextMessages[id];
        if (id in nextHasMore) {
          if (nextHasMore === hasMore) nextHasMore = { ...hasMore };
          delete nextHasMore[id];
        }
        if (id in nextHistoryLoaded) {
          if (nextHistoryLoaded === historyLoaded) nextHistoryLoaded = { ...historyLoaded };
          delete nextHistoryLoaded[id];
        }
        overflow--;
        changed = true;
      }
    }
    // Remove evicted IDs from recency tracker.
    for (let i = messageRecency.length - 1; i >= 0; i--) {
      if (!(messageRecency[i] in nextMessages)) messageRecency.splice(i, 1);
    }
  }

  return {
    messages: nextMessages,
    hasMore: nextHasMore,
    historyLoaded: nextHistoryLoaded,
    changed,
  };
}

// ---------- 聊天领域纯函数 ----------

export function convTitle(c: ConversationView, _meId?: string): string {
  if (c.kind === "group") return c.name ?? `群聊(${c.member_count})`;
  // V2 P2-4：self 会话 name 恒 NULL、peer 恒空，标题固定
  if (c.kind === "self") return "文件传输助手";
  return c.peer?.display_name ?? c.name ?? "会话";
}

/** 「这条消息是不是我发的」：气泡在右、不计未读、不通知、可编辑。 */
export function isOwnMessage(m: MessageView, meId?: string | null): boolean {
  return !!meId && m.sender_id === meId;
}

export function convAvatarText(c: ConversationView): string {
  const t = convTitle(c);
  return (t[0] ?? "?").toUpperCase();
}

/**
 * 消息按 seq 插入（乐观消息 client:xxx 排最后），去重。
 * 统一 id+version 合并规则：incoming.edit_version（缺省按 0）低于缓存版本时丢弃，
 * 保证迟到的旧生命周期事件不覆盖较新的编辑/删除/reaction 状态。
 */
function mergeReplyPreview(
  local: MessageView["reply_to_preview"],
  incoming: MessageView["reply_to_preview"],
): MessageView["reply_to_preview"] {
  if (incoming === undefined) return local;
  if (incoming === null) return null;
  if (local?.deleted && !incoming.deleted) return local;
  return incoming;
}

export function selectMessage(local: MessageView, incoming: MessageView): MessageView {
  const delta = (incoming.edit_version ?? 0) - (local.edit_version ?? 0);
  if (delta < 0) return local;
  if (delta > 0) return incoming;
  const merged: MessageView = {
    ...local,
    reply_to_preview: mergeReplyPreview(local.reply_to_preview, incoming.reply_to_preview),
    ...(incoming.subagent_refs !== undefined ? { subagent_refs: incoming.subagent_refs } : {}),
    ...(incoming.supervisor_approval !== undefined
      ? { supervisor_approval: incoming.supervisor_approval }
      : {}),
    ...(incoming.client_msg_id !== undefined ? { client_msg_id: incoming.client_msg_id } : {}),
    ...(local.poll && incoming.poll?.expired ? { poll: { ...local.poll, expired: true } } : {}),
  };
  if (!incoming.id.startsWith("client:")) {
    if (incoming.personal_agent_retry_input_id) {
      merged.personal_agent_retry_input_id = incoming.personal_agent_retry_input_id;
    } else if ("personal_agent_retry_input_id" in merged) {
      delete merged.personal_agent_retry_input_id;
    }
    if (incoming.deleted_at || incoming.attachment?.recalled || incoming.personal_agent_task === null) {
      delete merged.personal_agent_task;
    } else if (incoming.personal_agent_task) {
      merged.personal_agent_task = incoming.personal_agent_task;
    }
  }
  return merged;
}

export function replyPreview(m: MessageView) {
  return {
    message_id: m.id,
    seq: m.seq,
    sender_name: m.sender_name,
    // MF2：回复聊天记录引用「[聊天记录] {title}」首行（与服务端 preview 同口径），不带逐行摘要
    excerpt: m.deleted_at
      ? ""
      : m.kind === "chat_record"
        ? recordLabel(m)
        : m.attachment
          ? m.kind === "image"
            ? "[图片]"
            : m.kind === "audio" || m.attachment.duration_ms != null
              ? "[语音]"
              : `[文件] ${m.attachment.file_name}`
          : Array.from(m.content).slice(0, 120).join(""),
    kind: m.kind,
    deleted: !!m.deleted_at,
    // MM2：撤回者名随预览走，引用块据此区分「原消息已撤回/已删除」
    recalled_by_name: m.recalled_by_name ?? null,
  };
}

export function selectLast(
  local: MessageView | null,
  incoming: MessageView | null,
): MessageView | null {
  if (!local) return incoming;
  if (!incoming) return local;
  if (local.id === incoming.id) return selectMessage(local, incoming);
  return incoming.seq > local.seq ? incoming : local;
}

function isOptimisticMessage(m: MessageView): boolean {
  return m.id.startsWith("client:");
}

/**
 * Partitioned message ordering:
 * - Confirmed messages sort first by ascending `seq` (tie-broken by `id`).
 * - Optimistic (`client:*`) messages sort after confirmed messages by ascending
 *   persisted `localOrder` (falling back to `created_at` / `seq` / `id` for legacy items).
 */
export function compareMessages(a: MessageView, b: MessageView): number {
  const aOpt = isOptimisticMessage(a);
  const bOpt = isOptimisticMessage(b);
  if (aOpt !== bOpt) return aOpt ? 1 : -1;
  if (!aOpt) {
    return a.seq - b.seq || a.id.localeCompare(b.id);
  }
  const aOrder = a.localOrder;
  const bOrder = b.localOrder;
  if (aOrder != null && bOrder != null && aOrder !== bOrder) {
    return aOrder - bOrder;
  }
  if (aOrder != null && bOrder == null) return 1;
  if (aOrder == null && bOrder != null) return -1;
  const timeDiff = Date.parse(a.created_at) - Date.parse(b.created_at);
  if (!Number.isNaN(timeDiff) && timeDiff !== 0) return timeDiff;
  return a.seq - b.seq || a.id.localeCompare(b.id);
}

export function upsertMessage(list: MessageView[], m: MessageView): MessageView[] {
  const idx = list.findIndex((x) => x.id === m.id);
  if (idx >= 0) {
    const selected = selectMessage(list[idx], m);
    if (selected === list[idx]) return list;
    const next = [...list];
    next[idx] = selected;
    return next;
  }
  const next = [...list, m];
  next.sort(compareMessages);
  return next;
}

/**
 * 从 after 起向后逐页拉，直到拉到 stop 前一条或没有更多。
 * 跳转到缓存之外的旧消息时用它补齐到缓存最早一条：缓存必须连续（hasMore/loadMore 只看最小 seq）。
 */
export async function fetchForward(
  page: (after: number) => Promise<{ messages: MessageView[]; has_more: boolean }>,
  after: number,
  stop: number,
): Promise<MessageView[]> {
  const out: MessageView[] = [];
  for (;;) {
    const p = await page(after);
    out.push(...p.messages);
    const last = p.messages[p.messages.length - 1];
    if (!p.has_more || !last || last.seq >= stop - 1) return out;
    after = last.seq;
  }
}

export function prependMessages(list: MessageView[], older: MessageView[]): MessageView[] {
  const seen = new Set(list.map((m) => m.id));
  return [...older.filter((m) => !seen.has(m.id)), ...list];
}

// ---------- 会话偏好 ----------

export function isPinned(c: ConversationView): boolean {
  return !!c.preference?.pinned_at;
}

export function isArchived(c: ConversationView): boolean {
  return !!c.preference?.archived_at;
}

/** 静音是否生效：永久静音或未过期的定时静音（过期时间按本地时钟判断） */
export function isMuted(c: ConversationView): boolean {
  const p = c.preference;
  if (!p) return false;
  if (p.mute_forever) return true;
  return !!p.muted_until && Date.parse(p.muted_until) > Date.now();
}

function selectPreference(
  local: ConversationView["preference"],
  incoming: ConversationView["preference"],
): ConversationView["preference"] {
  if (!local?.updated_at) return incoming ?? local;
  if (!incoming?.updated_at) return local;
  return Date.parse(incoming.updated_at) < Date.parse(local.updated_at) ? local : incoming;
}

/** 偏好变更合并入口（preference_updated 帧 / PUT 响应共用）：更新字段并重排列表 */
export function applyPrefUpdate(
  s: Pick<ChatState, "conversations">,
  conversationId: string,
  preference: ConversationPref,
): Partial<ChatState> {
  if (!s.conversations.some((c) => c.id === conversationId)) return {};
  return {
    conversations: sortConversations(
      s.conversations.map((c) =>
        c.id === conversationId
          ? { ...c, preference: selectPreference(c.preference, preference) }
          : c,
      ),
    ),
  };
}

/** 置顶优先：置顶块内按 pinned_at DESC，其余按原活动时间 DESC，id 兜底保序 */
export function sortConversations(list: ConversationView[]): ConversationView[] {
  const act = (c: ConversationView) => c.last_message?.created_at ?? c.created_at;
  return [...list].sort((a, b) => {
    const ap = a.preference?.pinned_at ?? null;
    const bp = b.preference?.pinned_at ?? null;
    if (ap == null && bp != null) return 1;
    if (ap != null && bp == null) return -1;
    if (ap != null && bp != null && ap !== bp) return bp.localeCompare(ap);
    return act(b).localeCompare(act(a)) || a.id.localeCompare(b.id);
  });
}

/** 目录刷新和实时消息可能交错。本地 seq 更新的预览留下来，远端没有的会话以远端为准（退群会消失）。 */
export function mergeConversationLists(
  local: ConversationView[],
  remote: ConversationView[],
): ConversationView[] {
  const localById = new Map(local.map((c) => [c.id, c]));
  const merged = remote.map((rc) => {
    const lc = localById.get(rc.id);
    if (!lc) return rc;
    rc = { ...rc, preference: selectPreference(lc.preference, rc.preference) };
    if (!lc.last_message) return rc;
    if (lc.last_message.seq > (rc.last_message?.seq ?? 0)) {
      return {
        ...rc,
        last_message: lc.last_message,
        last_seq: Math.max(lc.last_seq, rc.last_seq),
        unread_count: lc.unread_count,
        has_mention: lc.has_mention || rc.has_mention,
      };
    }
    return { ...rc, last_message: selectLast(lc.last_message, rc.last_message) };
  });
  return sortConversations(merged);
}

export function dropOptimistic(
  s: Pick<ChatState, "messages">,
  convId: string,
  clientMsgId: string,
): Partial<ChatState> {
  const id = `client:${clientMsgId}`;
  return {
    messages: {
      ...s.messages,
      [convId]: (s.messages[convId] ?? []).filter((m) => m.id !== id),
    },
  };
}

/** ack 到达：用服务端消息替换乐观副本（message 回显可能先于 ack，需按 id 去重） */
export function resolveAck(
  list: MessageView[],
  clientMsgId: string | null,
  real: MessageView,
): MessageView[] {
  return upsertMessage(
    list.filter((m) => m.id !== `client:${clientMsgId}`),
    real,
  );
}
