import type { StateCreator } from "zustand";
import type { DraftEntry } from "../drafts";
import type {
  ConversationPref,
  ConversationView,
  MessageView,
  PersonalAgentMessageStatusView,
} from "../types";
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
const messageRecency = new Set<string>();

export function touchMessageRecency(convId: string): void {
  messageRecency.delete(convId);
  messageRecency.add(convId);
}

export function resetMessageRecency(): void {
  messageRecency.clear();
}

function isClientMessage(m: MessageView): boolean {
  return m.id.startsWith("client:");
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

  // 1. Trim per-conversation lists for non-active conversations.
  for (const id of Object.keys(messages)) {
    if (id === activeConv) continue;
    const list = messages[id];
    if (!list || list.length <= maxPerConv) continue;
    let toDrop = list.length - maxPerConv;
    const trimmed = list.filter((m) => isClientMessage(m) || toDrop <= 0 || (toDrop--, false));
    if (trimmed.length === list.length) continue;
    if (nextMessages === messages) nextMessages = { ...messages };
    nextMessages[id] = trimmed;
    if (!nextHasMore[id]) {
      if (nextHasMore === hasMore) nextHasMore = { ...hasMore };
      nextHasMore[id] = true;
    }
  }

  // 2. Evict least-recently-used non-active conversations (without client: bubbles) if over maxConvs.
  const currentKeys = Object.keys(nextMessages);
  if (currentKeys.length > maxConvs) {
    for (const id of currentKeys) messageRecency.add(id);
    let overflow = currentKeys.length - maxConvs;
    for (const id of messageRecency) {
      if (!overflow) break;
      const list = nextMessages[id];
      if (!list) {
        messageRecency.delete(id);
        continue;
      }
      if (id === activeConv || list.some(isClientMessage)) continue;
      if (nextMessages === messages) nextMessages = { ...messages };
      delete nextMessages[id];
      messageRecency.delete(id);
      if (id in nextHasMore) {
        if (nextHasMore === hasMore) nextHasMore = { ...hasMore };
        delete nextHasMore[id];
      }
      if (id in nextHistoryLoaded) {
        if (nextHistoryLoaded === historyLoaded) nextHistoryLoaded = { ...historyLoaded };
        delete nextHistoryLoaded[id];
      }
      overflow--;
    }
  }

  return {
    messages: nextMessages,
    hasMore: nextHasMore,
    historyLoaded: nextHistoryLoaded,
    changed: nextMessages !== messages,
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
export function mergePersonalAgentTaskStatus(
  inc: PersonalAgentMessageStatusView,
  live: PersonalAgentMessageStatusView,
): PersonalAgentMessageStatusView {
  const term = ["completed", "failed", "canceled", "superseded"];
  const lc = term.includes(inc.status) && !term.includes(live.status) ? inc : live;
  const sameOp = !live.operation_id || !inc.operation_id || live.operation_id === inc.operation_id;
  const out: PersonalAgentMessageStatusView = {
    ...inc,
    ...lc,
    operation_id: lc.operation_id ?? inc.operation_id ?? null,
    event_id: lc.event_id ?? (sameOp ? inc.event_id ?? null : null),
    approval_id: lc.approval_pending ? (lc.approval_id ?? (sameOp ? inc.approval_id ?? null : null)) : null,
    artifact_count: Math.max(live.artifact_count, inc.artifact_count),
  };
  for (const k of "task_id link_source task_kind executor has_detail has_instruction has_result approval_callback_supported".split(" ")) {
    (out as unknown as Record<string, unknown>)[k] =
      (inc as unknown as Record<string, unknown>)[k] || (live as unknown as Record<string, unknown>)[k];
  }
  return out;
}

export function selectMessage(local: MessageView, incoming: MessageView): MessageView {
  const delta = (incoming.edit_version ?? 0) - (local.edit_version ?? 0);
  if (delta < 0) return local;
  const ip = incoming.reply_to_preview;
  const lp = local.reply_to_preview;
  const m: MessageView =
    delta > 0
      ? { ...incoming }
      : {
          ...local,
          reply_to_preview: ip === undefined || (ip && lp?.deleted && !ip.deleted) ? lp : ip,
        };
  if (!delta) {
    if (incoming.subagent_refs !== undefined) m.subagent_refs = incoming.subagent_refs;
    if (incoming.supervisor_approval !== undefined) m.supervisor_approval = incoming.supervisor_approval;
    if (incoming.client_msg_id !== undefined) m.client_msg_id = incoming.client_msg_id;
    if (local.poll && incoming.poll?.expired) m.poll = { ...local.poll, expired: true };
  }
  if (!isClientMessage(incoming)) {
    const del = incoming.deleted_at;
    const ir = incoming.personal_agent_retry_input_id;
    const lr = local.personal_agent_retry_input_id;
    if (del || (!delta && !ir)) delete m.personal_agent_retry_input_id;
    else if (delta ? ir === undefined && lr : ir) m.personal_agent_retry_input_id = (delta ? lr : ir)!;
    const it = incoming.personal_agent_task;
    const lt = local.personal_agent_task;
    if (del || incoming.attachment?.recalled || it === null) delete m.personal_agent_task;
    else if (it || lt) m.personal_agent_task = it && lt ? mergePersonalAgentTaskStatus(lt, it) : (it ?? lt)!;
  }
  return m;
}

export function replyPreview(m: MessageView) {
  const a = m.attachment;
  const k = m.kind;
  return {
    message_id: m.id,
    seq: m.seq,
    sender_name: m.sender_name,
    excerpt: m.deleted_at
      ? ""
      : k === "chat_record"
        ? recordLabel(m)
        : a
          ? k === "image"
            ? "[图片]"
            : k === "audio" || a.duration_ms != null
              ? "[语音]"
              : `[文件] ${a.file_name}`
          : Array.from(m.content).slice(0, 120).join(""),
    kind: k,
    deleted: !!m.deleted_at,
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

export function compareMessages(a: MessageView, b: MessageView): number {
  const aOpt = isClientMessage(a);
  const bOpt = isClientMessage(b);
  if (aOpt !== bOpt) return aOpt ? 1 : -1;
  const ao = a.localOrder;
  const bo = b.localOrder;
  return (
    (aOpt
      ? (ao != null && bo != null ? ao - bo : ao != null ? 1 : bo != null ? -1 : 0) ||
        Date.parse(a.created_at) - Date.parse(b.created_at)
      : 0) ||
    a.seq - b.seq ||
    a.id.localeCompare(b.id)
  );
}

export function upsertMessage(list: MessageView[], m: MessageView): MessageView[] {
  const idx = list.findIndex((x) => x.id === m.id);
  if (idx < 0) return [...list, m].sort(compareMessages);
  const selected = selectMessage(list[idx], m);
  if (selected === list[idx]) return list;
  const next = [...list];
  next[idx] = selected;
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
  return !!p && (p.mute_forever || (!!p.muted_until && Date.parse(p.muted_until) > Date.now()));
}

function selectPreference(
  local: ConversationView["preference"],
  incoming: ConversationView["preference"],
): ConversationView["preference"] {
  const lu = local?.updated_at;
  const iu = incoming?.updated_at;
  return lu ? (!iu || Date.parse(iu) < Date.parse(lu) ? local : incoming) : (incoming ?? local);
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
    const ap = a.preference?.pinned_at;
    const bp = b.preference?.pinned_at;
    return (
      (ap || bp ? (!ap ? 1 : !bp ? -1 : bp.localeCompare(ap)) : 0) ||
      act(b).localeCompare(act(a)) ||
      a.id.localeCompare(b.id)
    );
  });
}

/** 目录刷新和实时消息可能交错。本地 seq 更新的预览留下来，远端没有的会话以远端为准（退群会消失）。 */
export function mergeConversationLists(
  local: ConversationView[],
  remote: ConversationView[],
): ConversationView[] {
  const localById = new Map(local.map((c) => [c.id, c]));
  return sortConversations(
    remote.map((rc) => {
      const lc = localById.get(rc.id);
      if (!lc) return rc;
      const preference = selectPreference(lc.preference, rc.preference);
      const lm = lc.last_message;
      if (!lm) return { ...rc, preference };
      if (lm.seq > (rc.last_message?.seq ?? 0)) {
        return {
          ...rc,
          preference,
          last_message: lm,
          last_seq: Math.max(lc.last_seq, rc.last_seq),
          unread_count: lc.unread_count,
          has_mention: lc.has_mention || rc.has_mention,
        };
      }
      return { ...rc, preference, last_message: selectLast(lm, rc.last_message) };
    }),
  );
}

export function dropOptimistic(
  s: Pick<ChatState, "messages">,
  convId: string,
  clientMsgId: string,
): Partial<ChatState> {
  return {
    messages: {
      ...s.messages,
      [convId]: (s.messages[convId] ?? []).filter((m) => m.id !== `client:${clientMsgId}`),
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
