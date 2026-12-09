import { loadSession, serverScope } from "./api";
import { writeDrafts, type DraftEntry, type DraftReuse } from "./drafts";
import type { HostBridgeEvent } from "./hostBridge";
import { cacheKey, getRecent, touchRecent, writeLocalCache } from "./localCache";
import type {
  HostGrantView,
  MessageView,
  SupervisorApprovalView,
  SupervisorView,
} from "./types";

import {
  acpStore,
  applyAcpBootstrap,
  applyAcpOnlyEvent,
  mergeSessionTurns,
  pendingAcpApprovalsCount,
  useAcpStore,
  type AcpState,
} from "./stores/acpStore";
import {
  absorbAvatarUsers,
  activeToastTimerCount,
  authShellStore,
  clearToastTimers,
  dismissToast,
  mergeAvatar,
  noteAvatarMiss,
  pushToast,
  senderAvatar,
  updateToast,
  useAuthShellStore,
  type AppTab,
  type AuthShellState,
  type AvatarInfo,
  type Toast,
} from "./stores/authShellStore";
import {
  applyPrefUpdate,
  chatStore,
  convAvatarText,
  convTitle,
  dropOptimistic,
  enforceMessageCaps,
  fetchForward,
  isArchived,
  isMuted,
  isOwnMessage,
  isPinned,
  MAX_MESSAGE_CONVS,
  MAX_MESSAGES_PER_CONV,
  mergeConversationLists,
  prependMessages,
  replyPreview,
  resolveAck,
  selectLast,
  selectMessage,
  sortConversations,
  upsertMessage,
  useChatStore,
  type ChatState,
} from "./stores/chatStore";
import {
  contactsStore,
  isReadonlyDm,
  useContactsStore,
  type ContactsState,
} from "./stores/contactsStore";
import { shallowEqual } from "./stores/createStore";
import {
  clearTypingForConv,
  presenceStore,
  usePresenceStore,
  type PresenceState,
} from "./stores/presenceStore";
import {
  applySubagentStreamEvent,
  applySupervisorActivity,
  clearSupervisorActivity,
  enforceTurnMapCap,
  MAX_DIRECT_TURN_SESSIONS,
  MAX_SUBAGENT_TURN_RUNS,
  MAX_TURNS_PER_DIRECT_SESSION,
  MAX_TURNS_PER_SUBAGENT,
  supervisorStore,
  upsertById,
  upsertSupervisor,
  useSupervisorStore,
  type SupervisorState,
} from "./stores/supervisorStore";

// Re-export domain stores, hooks, primitives, and domain helpers.
export {
  // Primitive
  shallowEqual,
  // Six domain stores & hooks
  authShellStore,
  useAuthShellStore,
  chatStore,
  useChatStore,
  presenceStore,
  usePresenceStore,
  contactsStore,
  useContactsStore,
  acpStore,
  useAcpStore,
  supervisorStore,
  useSupervisorStore,
  // Auth / shell / avatar / toast helpers
  absorbAvatarUsers,
  mergeAvatar,
  senderAvatar,
  noteAvatarMiss,
  pushToast,
  updateToast,
  dismissToast,
  clearToastTimers,
  activeToastTimerCount,
  // Chat helpers & cap constants
  convTitle,
  isOwnMessage,
  convAvatarText,
  replyPreview,
  upsertMessage,
  fetchForward,
  prependMessages,
  isPinned,
  isArchived,
  isMuted,
  applyPrefUpdate,
  sortConversations,
  mergeConversationLists,
  dropOptimistic,
  resolveAck,
  enforceMessageCaps,
  MAX_MESSAGE_CONVS,
  MAX_MESSAGES_PER_CONV,
  // Presence helpers
  clearTypingForConv,
  // Contacts helpers
  isReadonlyDm,
  // ACP helpers
  pendingAcpApprovalsCount,
  applyAcpBootstrap,
  mergeSessionTurns,
  // Supervisor helpers & cap constants
  applySupervisorActivity,
  clearSupervisorActivity,
  applySubagentStreamEvent,
  enforceTurnMapCap,
  MAX_SUBAGENT_TURN_RUNS,
  MAX_TURNS_PER_SUBAGENT,
  MAX_DIRECT_TURN_SESSIONS,
  MAX_TURNS_PER_DIRECT_SESSION,
};

export type {
  AppTab,
  AuthShellState,
  AvatarInfo,
  Toast,
  ChatState,
  PresenceState,
  ContactsState,
  AcpState,
  SupervisorState,
};

/** Composite state shape assembled from the six domain stores (used by pure reducers and tests). */
export type AppState = AuthShellState &
  ChatState &
  PresenceState &
  ContactsState &
  AcpState &
  SupervisorState;

// ---------- Key ownership routing (no monolithic state or listener set) ----------

const AUTH_SHELL_KEYS = new Set<keyof AuthShellState>([
  "me",
  "wsReady",
  "tab",
  "toasts",
  "avatars",
]);

const CHAT_KEYS = new Set<keyof ChatState>([
  "conversations",
  "messages",
  "hasMore",
  "historyLoaded",
  "activeConv",
  "replyingTo",
  "editingMessage",
  "reactionPending",
  "drafts",
  "pendingJump",
]);

const PRESENCE_KEYS = new Set<keyof PresenceState>(["online", "typing"]);

const CONTACTS_KEYS = new Set<keyof ContactsState>(["friends", "friendsLoaded", "requests"]);

const ACP_KEYS = new Set<keyof AcpState>([
  "acpSettings",
  "acpHosts",
  "acpAgents",
  "acpWorkspaces",
  "acpSessions",
  "acpLoaded",
  "acpActivity",
  "activeAcpHostId",
  "activeAcpWorkspaceId",
  "activeAcpSessionId",
  "acpTurnsLoaded",
]);

const SUPERVISOR_KEYS = new Set<keyof SupervisorState>([
  "supervisors",
  "hostGrants",
  "localAgents",
  "modelProfiles",
  "subagentIdentities",
  "localProjects",
  "scanRoots",
  "subagentRuns",
  "subagentTurns",
  "brainRuns",
  "brainEvents",
  "supervisorActivity",
  "localPendingReplies",
  "localApprovals",
  "directSessions",
  "directTurns",
]);

/** Assemble a read-only composite snapshot across all six domain stores. */
export function getState(): AppState {
  return {
    ...authShellStore.getState(),
    ...chatStore.getState(),
    ...presenceStore.getState(),
    ...contactsStore.getState(),
    ...acpStore.getState(),
    ...supervisorStore.getState(),
  };
}

/** Route a partial patch strictly to the owning domain store(s). */
export function setState(patch: Partial<AppState> | ((s: AppState) => Partial<AppState>)): void {
  const p = typeof patch === "function" ? patch(getState()) : patch;
  if (!p || typeof p !== "object") return;
  const keys = Object.keys(p) as Array<keyof AppState>;
  if (keys.length === 0) return;

  const authPatch: Partial<AuthShellState> = {};
  const chatPatch: Partial<ChatState> = {};
  const presencePatch: Partial<PresenceState> = {};
  const contactsPatch: Partial<ContactsState> = {};
  const acpPatch: Partial<AcpState> = {};
  const supervisorPatch: Partial<SupervisorState> = {};

  let hasAuth = false;
  let hasChat = false;
  let hasPresence = false;
  let hasContacts = false;
  let hasAcp = false;
  let hasSupervisor = false;

  for (const k of keys) {
    if (AUTH_SHELL_KEYS.has(k as keyof AuthShellState)) {
      (authPatch as Record<string, unknown>)[k] = p[k];
      hasAuth = true;
    } else if (CHAT_KEYS.has(k as keyof ChatState)) {
      (chatPatch as Record<string, unknown>)[k] = p[k];
      hasChat = true;
    } else if (PRESENCE_KEYS.has(k as keyof PresenceState)) {
      (presencePatch as Record<string, unknown>)[k] = p[k];
      hasPresence = true;
    } else if (CONTACTS_KEYS.has(k as keyof ContactsState)) {
      (contactsPatch as Record<string, unknown>)[k] = p[k];
      hasContacts = true;
    } else if (ACP_KEYS.has(k as keyof AcpState)) {
      (acpPatch as Record<string, unknown>)[k] = p[k];
      hasAcp = true;
    } else if (SUPERVISOR_KEYS.has(k as keyof SupervisorState)) {
      (supervisorPatch as Record<string, unknown>)[k] = p[k];
      hasSupervisor = true;
    }
  }

  if (hasAuth) authShellStore.setState(authPatch);
  if (hasChat) chatStore.setState(chatPatch);
  if (hasPresence) presenceStore.setState(presencePatch);
  if (hasContacts) contactsStore.setState(contactsPatch);
  if (hasAcp) acpStore.setState(acpPatch);
  if (hasSupervisor) supervisorStore.setState(supervisorPatch);
}

// ---------- 本地快照（T1：离线启动回放用） ----------

let cacheTimer: ReturnType<typeof setTimeout> | null = null;
let suppressCachePersist = false;

export function cancelCachePersist() {
  if (cacheTimer != null) {
    clearTimeout(cacheTimer);
    cacheTimer = null;
  }
}

export function scheduleCachePersist() {
  if (suppressCachePersist) return;
  if (cacheTimer != null) clearTimeout(cacheTimer);
  cacheTimer = setTimeout(() => {
    cacheTimer = null;
    const me = authShellStore.getState().me;
    // 凭据已清（登出/被踢/换号）就不得再写：防抖窗口里清过的快照不能被救活
    if (!me || typeof localStorage === "undefined" || loadSession()?.user.id !== me.id) return;
    const { conversations, messages } = chatStore.getState();
    const { friends } = contactsStore.getState();
    // 已打开过的会话排前（touchRecent 顺序），仅被别的路径加载过消息的排后——丢消息时也先丢后者
    const recent = getRecent().filter((id) => messages[id]?.length);
    const ids = [...recent, ...Object.keys(messages).filter((id) => !recent.includes(id))];
    writeLocalCache(localStorage, cacheKey(serverScope(), me.id), {
      conversations,
      friends,
      recent: ids,
      messages: Object.fromEntries(ids.map((id) => [id, messages[id]])),
    });
  }, 500);
}

// Subscribe only to cache-relevant slices across authShellStore, chatStore, and contactsStore.
let lastPersistedMe = authShellStore.getState().me;
authShellStore.subscribe(() => {
  const me = authShellStore.getState().me;
  if (me !== lastPersistedMe) {
    lastPersistedMe = me;
    scheduleCachePersist();
  }
});

let lastPersistedConvs = chatStore.getState().conversations;
let lastPersistedMsgs = chatStore.getState().messages;
let lastPersistedActiveConv = chatStore.getState().activeConv;
chatStore.subscribe(() => {
  const { conversations, messages, activeConv } = chatStore.getState();
  let dirty = false;
  if (activeConv !== lastPersistedActiveConv) {
    lastPersistedActiveConv = activeConv;
    if (activeConv) touchRecent(activeConv);
    dirty = true;
  }
  if (conversations !== lastPersistedConvs) {
    lastPersistedConvs = conversations;
    dirty = true;
  }
  if (messages !== lastPersistedMsgs) {
    lastPersistedMsgs = messages;
    dirty = true;
  }
  if (dirty) scheduleCachePersist();
});

let lastPersistedFriends = contactsStore.getState().friends;
contactsStore.subscribe(() => {
  const friends = contactsStore.getState().friends;
  if (friends !== lastPersistedFriends) {
    lastPersistedFriends = friends;
    scheduleCachePersist();
  }
});

// ---------- 会话草稿（V2 P1-3） ----------

let draftTimer: ReturnType<typeof setTimeout> | null = null;

function cancelDraftTimer() {
  if (draftTimer != null) {
    clearTimeout(draftTimer);
    draftTimer = null;
  }
}

/** 草稿表更新统一入口：chatStore 立即生效 + localStorage 防抖 300ms 落盘 */
export function updateDrafts(
  fn: (d: Record<string, DraftEntry>) => Record<string, DraftEntry>,
) {
  chatStore.setState((s) => ({ drafts: fn(s.drafts) }));
  if (draftTimer != null) clearTimeout(draftTimer);
  draftTimer = setTimeout(flushDrafts, 300);
}

/** 更新某会话草稿文本；空串清文本但保留复用附件 chip（MM2：清文字不摘 chip） */
export function setDraft(convId: string, text: string) {
  updateDrafts((d) => {
    const next = { ...d };
    const cur = next[convId];
    if (text) next[convId] = { text, ...(cur?.reuse ? { reuse: cur.reuse } : {}) };
    else if (cur?.reuse) next[convId] = { text: "", reuse: cur.reuse };
    else delete next[convId];
    return next;
  });
}

/** 挂上/摘掉某会话的「复用附件」chip；chip 独立存在（文字可为空） */
export function setDraftReuse(convId: string, reuse: DraftReuse | null) {
  updateDrafts((d) => {
    const next = { ...d };
    const cur = next[convId] ?? { text: "" };
    if (reuse) next[convId] = { ...cur, reuse };
    else if (cur.text) next[convId] = { text: cur.text };
    else delete next[convId];
    return next;
  });
}

/** 立即把当前草稿表落盘（pagehide 时调用，堵住防抖窗口丢草稿） */
export function flushDrafts() {
  cancelDraftTimer();
  const me = authShellStore.getState().me;
  const drafts = chatStore.getState().drafts;
  if (me && typeof localStorage !== "undefined") {
    writeDrafts(localStorage, serverScope(), me.id, drafts);
  }
}

/**
 * 原子重置所有六个领域 store，取消在途缓存/草稿/toast 定时器。
 * 返回空对象以兼容旧调用 `setState(resetSessionState())`。
 */
export function resetSessionState(): Partial<AppState> {
  suppressCachePersist = true;
  try {
    cancelCachePersist();
    cancelDraftTimer();
    clearToastTimers();
    authShellStore.reset();
    chatStore.reset();
    presenceStore.reset();
    contactsStore.reset();
    acpStore.reset();
    supervisorStore.reset();
    lastPersistedMe = authShellStore.getState().me;
    lastPersistedConvs = chatStore.getState().conversations;
    lastPersistedMsgs = chatStore.getState().messages;
    lastPersistedActiveConv = chatStore.getState().activeConv;
    lastPersistedFriends = contactsStore.getState().friends;
  } finally {
    suppressCachePersist = false;
  }
  return {};
}

// ---------- 跨领域纯函数 & 协调器动作 ----------

/** 这个会话此刻是否正打开在会话页上 */
export function isViewing(
  s: Pick<ChatState, "activeConv"> & Pick<AuthShellState, "tab">,
  id: string,
): boolean {
  return s.activeConv === id && s.tab === "chats";
}

export function isViewingConv(id: string): boolean {
  return chatStore.getState().activeConv === id && authShellStore.getState().tab === "chats";
}

/**
 * 新消息是否触发应用内提示：非本人所发、非当前打开的会话；
 * 静音会话抑制提示，但 @本人 可突破静音（§8.3）。
 */
export function shouldNotify(
  s: Pick<AuthShellState, "me" | "tab"> & Pick<ChatState, "activeConv" | "conversations">,
  m: MessageView,
): boolean {
  if (s.me == null || isOwnMessage(m, s.me.id)) return false;
  if (isViewing(s, m.conversation_id)) return false;
  const conv = s.conversations.find((c) => c.id === m.conversation_id);
  if (conv && isMuted(conv) && !m.mentions.includes(s.me.id)) return false;
  return true;
}

/** 重连批量刷新：回包按同一 id+version 规则合并；last_message 引用同 id 时换新 */
export function applyRefreshed(
  s: Pick<ChatState, "messages" | "conversations" | "replyingTo"> &
    Pick<SupervisorState, "localPendingReplies" | "localApprovals">,
  convId: string,
  incoming: MessageView[],
): Partial<AppState> {
  if (incoming.length === 0) return {};
  const cached = s.messages[convId] ?? [];
  const byId = new Map(cached.map((m) => [m.id, m]));
  const merge = (m: MessageView) => {
    const old = byId.get(m.id);
    byId.set(m.id, old ? selectMessage(old, m) : m);
  };
  for (const c of s.conversations) {
    if (c.id === convId && c.last_message) merge(c.last_message);
  }
  incoming.filter((m) => m.conversation_id === convId).forEach(merge);
  const withReply = (m: MessageView): MessageView => {
    const source = m.reply_to_id && byId.get(m.reply_to_id);
    return source && !m.deleted_at && !(m.reply_to_preview?.deleted && !source.deleted_at)
      ? { ...m, reply_to_preview: replyPreview(source) }
      : m;
  };
  const ids = new Set([
    ...cached.map((m) => m.id),
    ...incoming.filter((m) => m.conversation_id === convId).map((m) => m.id),
  ]);
  const list = [...ids].map((id) => withReply(byId.get(id)!)).sort((a, b) => a.seq - b.seq);
  // 服务端消息回显到达后，清除对应的本机待补传回复与重复审批条目（零重复气泡）
  const convIncoming = incoming.filter(
    (m) => m.conversation_id === convId && !m.id.startsWith("client:"),
  );
  let localPendingReplies = s.localPendingReplies;
  const curPending = s.localPendingReplies[convId];
  if (curPending?.length && convIncoming.length) {
    const seenIds = new Set(convIncoming.map((m) => m.id));
    const seenClientIds = new Set(convIncoming.map((m) => m.client_msg_id).filter(Boolean));
    const filtered = curPending.filter(
      (r) =>
        !(r.server_msg_id && seenIds.has(r.server_msg_id)) &&
        !seenClientIds.has(r.reply_client_msg_id),
    );
    if (filtered.length !== curPending.length) {
      localPendingReplies = { ...s.localPendingReplies, [convId]: filtered };
    }
  }
  let localApprovals = s.localApprovals;
  const curAppr = s.localApprovals[convId];
  if (curAppr?.length && convIncoming.length) {
    const syncedApprIds = new Set(
      convIncoming
        .map((m) => m.supervisor_approval?.id)
        .filter((id): id is string => Boolean(id)),
    );
    if (syncedApprIds.size > 0) {
      const filtered = curAppr.filter(
        (a) =>
          !syncedApprIds.has(a.id) &&
          !(a.server_approval_id && syncedApprIds.has(a.server_approval_id)),
      );
      if (filtered.length !== curAppr.length) {
        localApprovals = { ...s.localApprovals, [convId]: filtered };
      }
    }
  }
  return {
    messages: { ...s.messages, [convId]: list },
    ...(localPendingReplies !== s.localPendingReplies ? { localPendingReplies } : {}),
    ...(localApprovals !== s.localApprovals ? { localApprovals } : {}),
    conversations: s.conversations.map((c) =>
      c.id === convId && c.last_message
        ? { ...c, last_message: withReply(byId.get(c.last_message.id)!) }
        : c,
    ),
    replyingTo:
      s.replyingTo?.conversation_id === convId
        ? withReply(byId.get(s.replyingTo.id) ?? s.replyingTo)
        : s.replyingTo,
  };
}

export function applyRefreshedToStores(convId: string, incoming: MessageView[]): void {
  if (incoming.length === 0) return;
  const chat = chatStore.getState();
  const sup = supervisorStore.getState();
  const patch = applyRefreshed(
    {
      messages: chat.messages,
      conversations: chat.conversations,
      replyingTo: chat.replyingTo,
      localPendingReplies: sup.localPendingReplies,
      localApprovals: sup.localApprovals,
    },
    convId,
    incoming,
  );
  chatStore.setState({
    ...(patch.messages !== undefined ? { messages: patch.messages } : {}),
    ...(patch.conversations !== undefined ? { conversations: patch.conversations } : {}),
    ...(patch.replyingTo !== undefined ? { replyingTo: patch.replyingTo } : {}),
  });
  if (patch.localPendingReplies !== undefined || patch.localApprovals !== undefined) {
    supervisorStore.setState({
      ...(patch.localPendingReplies !== undefined
        ? { localPendingReplies: patch.localPendingReplies }
        : {}),
      ...(patch.localApprovals !== undefined ? { localApprovals: patch.localApprovals } : {}),
    });
  }
}

/** 生命周期广播（编辑/删除/reaction）唯一合并入口 */
export function applyUpdatedMessage(
  s: Pick<ChatState, "messages" | "conversations" | "replyingTo"> &
    Pick<SupervisorState, "localPendingReplies" | "localApprovals">,
  m: MessageView,
): Partial<AppState> {
  return applyRefreshed(s, m.conversation_id, [m]);
}

export function applyUpdatedMessageToStores(m: MessageView): void {
  applyRefreshedToStores(m.conversation_id, [m]);
}

/**
 * 实时消息。同一 id 再投递一次不重复加未读。
 * foreground=false（窗口在后台）时打开着的会话也照常计未读，回到前台再补报已读。
 */
export function applyLiveMessage(
  s: Pick<AuthShellState, "me" | "tab"> &
    Pick<ChatState, "activeConv" | "conversations" | "messages" | "replyingTo"> &
    Pick<PresenceState, "typing"> &
    Pick<SupervisorState, "localPendingReplies" | "localApprovals">,
  m: MessageView,
  foreground = true,
): Partial<AppState> {
  const list = s.messages[m.conversation_id] ?? [];
  const exists =
    list.some((x) => x.id === m.id) || s.conversations.some((c) => c.last_message?.id === m.id);
  const refreshed = applyRefreshed(s, m.conversation_id, [m]);
  const isActive = isViewing(s, m.conversation_id) && foreground;
  const mine = isOwnMessage(m, s.me?.id);
  const { [m.conversation_id]: _typing, ...typing } = s.typing;
  return {
    ...refreshed,
    conversations: sortConversations(
      (refreshed.conversations ?? s.conversations).map((c) =>
        c.id === m.conversation_id
          ? {
              ...c,
              last_message: selectLast(
                c.last_message,
                refreshed.messages?.[m.conversation_id].find((x) => x.id === m.id) ?? m,
              ),
              last_seq: Math.max(c.last_seq, m.seq),
              unread_count: exists || mine || isActive ? c.unread_count : c.unread_count + 1,
              has_mention:
                c.has_mention ||
                (!exists && !mine && !isActive && s.me != null && m.mentions.includes(s.me.id)),
            }
          : c,
      ),
    ),
    typing,
  };
}

export function applyLiveMessageToStores(m: MessageView, foreground = true): void {
  const auth = authShellStore.getState();
  const chat = chatStore.getState();
  const presence = presenceStore.getState();
  const sup = supervisorStore.getState();
  const patch = applyLiveMessage(
    {
      me: auth.me,
      tab: auth.tab,
      activeConv: chat.activeConv,
      conversations: chat.conversations,
      messages: chat.messages,
      replyingTo: chat.replyingTo,
      typing: presence.typing,
      localPendingReplies: sup.localPendingReplies,
      localApprovals: sup.localApprovals,
    },
    m,
    foreground,
  );
  chatStore.setState({
    ...(patch.messages !== undefined ? { messages: patch.messages } : {}),
    ...(patch.conversations !== undefined ? { conversations: patch.conversations } : {}),
    ...(patch.replyingTo !== undefined ? { replyingTo: patch.replyingTo } : {}),
  });
  if (m.conversation_id in presence.typing && patch.typing !== undefined) {
    presenceStore.setState({ typing: patch.typing });
  }
  if (patch.localPendingReplies !== undefined || patch.localApprovals !== undefined) {
    supervisorStore.setState({
      ...(patch.localPendingReplies !== undefined
        ? { localPendingReplies: patch.localPendingReplies }
        : {}),
      ...(patch.localApprovals !== undefined ? { localApprovals: patch.localApprovals } : {}),
    });
  }
}

/** 断线补齐。未读以目录刷新为准，这里只补线程和更新的预览。 */
export function applySyncMessages(
  s: Pick<ChatState, "conversations" | "messages" | "replyingTo"> &
    Pick<PresenceState, "typing"> &
    Pick<SupervisorState, "localPendingReplies" | "localApprovals">,
  conversationId: string,
  incoming: MessageView[],
): Partial<AppState> {
  if (incoming.length === 0) return {};
  const refreshed = applyRefreshed(s, conversationId, incoming);
  const { [conversationId]: _typing, ...typing } = s.typing;
  return {
    ...refreshed,
    typing,
    conversations: sortConversations(
      (refreshed.conversations ?? s.conversations).map((c) => {
        if (c.id !== conversationId) return c;
        let last = c.last_message;
        let lastSeq = c.last_seq;
        for (const m of refreshed.messages?.[conversationId] ?? incoming) {
          if (m.id.startsWith("client:")) continue;
          last = selectLast(last, m);
          if (m.seq > lastSeq) lastSeq = m.seq;
        }
        return { ...c, last_message: last, last_seq: lastSeq };
      }),
    ),
  };
}

export function applySyncMessagesToStores(
  conversationId: string,
  incoming: MessageView[],
  resolveAckArgs?: { clientMsgId: string | null; real: MessageView },
): void {
  if (incoming.length === 0) return;
  const chat = chatStore.getState();
  const presence = presenceStore.getState();
  const sup = supervisorStore.getState();
  const patch = applySyncMessages(
    {
      conversations: chat.conversations,
      messages: chat.messages,
      replyingTo: chat.replyingTo,
      typing: presence.typing,
      localPendingReplies: sup.localPendingReplies,
      localApprovals: sup.localApprovals,
    },
    conversationId,
    incoming,
  );
  let messages = patch.messages;
  if (resolveAckArgs && messages) {
    messages = {
      ...messages,
      [conversationId]: resolveAck(
        messages[conversationId] ?? [],
        resolveAckArgs.clientMsgId,
        resolveAckArgs.real,
      ),
    };
  }
  chatStore.setState({
    ...(messages !== undefined ? { messages } : {}),
    ...(patch.conversations !== undefined ? { conversations: patch.conversations } : {}),
    ...(patch.replyingTo !== undefined ? { replyingTo: patch.replyingTo } : {}),
  });
  if (conversationId in presence.typing && patch.typing !== undefined) {
    presenceStore.setState({ typing: patch.typing });
  }
  if (patch.localPendingReplies !== undefined || patch.localApprovals !== undefined) {
    supervisorStore.setState({
      ...(patch.localPendingReplies !== undefined
        ? { localPendingReplies: patch.localPendingReplies }
        : {}),
      ...(patch.localApprovals !== undefined ? { localApprovals: patch.localApprovals } : {}),
    });
  }
}

/** 会话不再可访问（refresh 403/404）：丢弃本地消息缓存与滚动状态 */
export function dropConversationCache(
  s: Pick<ChatState, "messages" | "hasMore" | "historyLoaded"> & Pick<PresenceState, "typing">,
  convId: string,
): Partial<AppState> {
  const messages = { ...s.messages };
  delete messages[convId];
  const hasMore = { ...s.hasMore };
  delete hasMore[convId];
  const historyLoaded = { ...s.historyLoaded };
  delete historyLoaded[convId];
  const typing = { ...s.typing };
  delete typing[convId];
  return { messages, hasMore, historyLoaded, typing };
}

export function dropConversationCacheToStores(convId: string): void {
  chatStore.setState((s) => {
    const messages = { ...s.messages };
    delete messages[convId];
    const hasMore = { ...s.hasMore };
    delete hasMore[convId];
    const historyLoaded = { ...s.historyLoaded };
    delete historyLoaded[convId];
    return { messages, hasMore, historyLoaded };
  });
  clearTypingForConv(convId);
}

/**
 * 退群/解散后的本地收口：列表摘掉该会话，正在看它则切走，本地消息缓存一并丢弃。
 * 不能再回拉 detail——已非成员只会 403，会把整次刷新拖垮。
 */
export function applyGroupLeft(
  s: Pick<
    ChatState,
    "messages" | "hasMore" | "historyLoaded" | "conversations" | "activeConv" | "pendingJump"
  > &
    Pick<PresenceState, "typing">,
  convId: string,
): Partial<AppState> {
  return {
    ...dropConversationCache(s, convId),
    conversations: s.conversations.filter((c) => c.id !== convId),
    ...(s.activeConv === convId ? { activeConv: null } : {}),
    ...(s.pendingJump?.convId === convId ? { pendingJump: null } : {}),
  };
}

export function applyGroupLeftToStores(convId: string): void {
  chatStore.setState((s) => {
    const messages = { ...s.messages };
    delete messages[convId];
    const hasMore = { ...s.hasMore };
    delete hasMore[convId];
    const historyLoaded = { ...s.historyLoaded };
    delete historyLoaded[convId];
    return {
      messages,
      hasMore,
      historyLoaded,
      conversations: s.conversations.filter((c) => c.id !== convId),
      ...(s.activeConv === convId ? { activeConv: null } : {}),
      ...(s.pendingJump?.convId === convId ? { pendingJump: null } : {}),
    };
  });
  clearTypingForConv(convId);
}

export function applyApprovalUpdated(
  s: Pick<ChatState, "messages" | "conversations"> &
    Pick<SupervisorState, "localApprovals" | "subagentRuns">,
  convId: string,
  messageId: string | null | undefined,
  approval: SupervisorApprovalView,
): Partial<AppState> {
  const matchMsg = (m: MessageView) =>
    Boolean(
      (messageId && m.id === messageId) ||
        m.supervisor_approval?.id === approval.id ||
        m.supervisor_approval?.server_approval_id === approval.id ||
        (approval.server_approval_id &&
          m.supervisor_approval?.id === approval.server_approval_id),
    );
  const list = s.messages[convId];
  const messages = list?.some(matchMsg)
    ? {
        ...s.messages,
        [convId]: list.map((m) => (matchMsg(m) ? { ...m, supervisor_approval: approval } : m)),
      }
    : s.messages;
  const conversations = s.conversations.some(
    (c) => c.id === convId && c.last_message && matchMsg(c.last_message),
  )
    ? s.conversations.map((c) =>
        c.id === convId && c.last_message && matchMsg(c.last_message)
          ? { ...c, last_message: { ...c.last_message, supervisor_approval: approval } }
          : c,
      )
    : s.conversations;
  const curLocal = s.localApprovals[convId];
  const localApprovals = curLocal?.some(
    (a) => a.id === approval.id || a.server_approval_id === approval.id,
  )
    ? {
        ...s.localApprovals,
        [convId]: curLocal.map((a) =>
          a.id === approval.id || a.server_approval_id === approval.id
            ? { ...a, ...approval }
            : a,
        ),
      }
    : s.localApprovals;
  // 审批状态变更后同步更新对应 subagentRun 的 waiting_approval ↔ running，避免远端 UI 角标滞留
  let subagentRuns = s.subagentRuns;
  const runId = approval.subagent_run_id;
  if (runId) {
    const target = s.subagentRuns.find((r) => r.id === runId);
    if (target) {
      if (
        approval.status === "pending" &&
        (target.status === "running" || target.status === "pending")
      ) {
        subagentRuns = s.subagentRuns.map((r) =>
          r.id === runId ? { ...r, status: "waiting_approval" } : r,
        );
      } else if (approval.status !== "pending" && target.status === "waiting_approval") {
        const nextMsgs = messages[convId] ?? [];
        const nextLocal = localApprovals[convId] ?? [];
        const hasOtherPending =
          nextMsgs.some(
            (m) =>
              m.supervisor_approval &&
              m.supervisor_approval.subagent_run_id === runId &&
              m.supervisor_approval.status === "pending",
          ) || nextLocal.some((a) => a.subagent_run_id === runId && a.status === "pending");
        if (!hasOtherPending) {
          subagentRuns = s.subagentRuns.map((r) =>
            r.id === runId ? { ...r, status: "running" } : r,
          );
        }
      }
    }
  }
  return {
    ...(messages !== s.messages ? { messages } : {}),
    ...(conversations !== s.conversations ? { conversations } : {}),
    ...(localApprovals !== s.localApprovals ? { localApprovals } : {}),
    ...(subagentRuns !== s.subagentRuns ? { subagentRuns } : {}),
  };
}

export function applyApprovalUpdatedToStores(
  convId: string,
  messageId: string | null | undefined,
  approval: SupervisorApprovalView,
): void {
  const chat = chatStore.getState();
  const sup = supervisorStore.getState();
  const patch = applyApprovalUpdated(
    {
      messages: chat.messages,
      conversations: chat.conversations,
      localApprovals: sup.localApprovals,
      subagentRuns: sup.subagentRuns,
    },
    convId,
    messageId,
    approval,
  );
  if (patch.messages !== undefined || patch.conversations !== undefined) {
    chatStore.setState({
      ...(patch.messages !== undefined ? { messages: patch.messages } : {}),
      ...(patch.conversations !== undefined ? { conversations: patch.conversations } : {}),
    });
  }
  if (patch.localApprovals !== undefined || patch.subagentRuns !== undefined) {
    supervisorStore.setState({
      ...(patch.localApprovals !== undefined ? { localApprovals: patch.localApprovals } : {}),
      ...(patch.subagentRuns !== undefined ? { subagentRuns: patch.subagentRuns } : {}),
    });
  }
}

export function applyLocalHostEvent(s: AppState, ev: HostBridgeEvent): Partial<AppState> {
  switch (ev.type) {
    case "host_status": {
      if (!ev.host_id) return {};
      const acpHosts = s.acpHosts.map((h) =>
        h.id === ev.host_id ? { ...h, online: ev.online } : h,
      );
      const supervisors = s.supervisors.map((sup) =>
        sup.host_id === ev.host_id ? { ...sup, host_online: ev.online } : sup,
      );
      return { acpHosts, supervisors };
    }
    case "supervisor_step":
      return applySupervisorActivity(s, ev);
    case "supervisor_local_reply": {
      const convId = ev.conversation_id;
      const serverMsgs = s.messages[convId] ?? [];
      if (
        serverMsgs.some(
          (m) =>
            !m.id.startsWith("client:") &&
            ((ev.reply_client_msg_id && m.client_msg_id === ev.reply_client_msg_id) ||
              (ev.server_msg_id && m.id === ev.server_msg_id)),
        )
      ) {
        return {};
      }
      const prev = s.localPendingReplies[convId] ?? [];
      const idx = prev.findIndex(
        (r) => r.id === ev.id || r.reply_client_msg_id === ev.reply_client_msg_id,
      );
      const nextList = idx >= 0 ? prev.map((r, i) => (i === idx ? ev : r)) : [...prev, ev];
      const act = s.supervisorActivity[convId];
      const clearAct = act && !act.is_error ? clearSupervisorActivity(s, convId) : {};
      return {
        ...clearAct,
        localPendingReplies: { ...s.localPendingReplies, [convId]: nextList },
      };
    }
    case "reply_status_updated": {
      const convId = ev.conversation_id;
      const prev = s.localPendingReplies[convId];
      if (!prev?.length) return {};
      const serverMsgs = s.messages[convId] ?? [];
      const echoed =
        ev.status === "synced" &&
        serverMsgs.some(
          (m) =>
            !m.id.startsWith("client:") &&
            ((ev.server_msg_id && m.id === ev.server_msg_id) ||
              m.client_msg_id === ev.reply_client_msg_id),
        );
      const nextList = echoed
        ? prev.filter((r) => r.id !== ev.id && r.reply_client_msg_id !== ev.reply_client_msg_id)
        : prev.map((r) =>
            r.id === ev.id || r.reply_client_msg_id === ev.reply_client_msg_id
              ? {
                  ...r,
                  status: ev.status,
                  server_msg_id: ev.server_msg_id ?? r.server_msg_id,
                  error_text: ev.error_text ?? r.error_text,
                }
              : r,
          );
      return {
        localPendingReplies: { ...s.localPendingReplies, [convId]: nextList },
      };
    }
    case "message_id_bound": {
      const convId = ev.conversation_id;
      const prev = s.localPendingReplies[convId];
      if (!prev?.length) return {};
      const nextList = prev.map((r) =>
        r.source_client_msg_id === ev.client_msg_id
          ? { ...r, reply_to_server_msg_id: ev.server_msg_id }
          : r,
      );
      return {
        localPendingReplies: { ...s.localPendingReplies, [convId]: nextList },
      };
    }
    case "subagent_upserted":
      return { subagentRuns: upsertById(s.subagentRuns, ev.run, false) };
    case "subagent_turn": {
      const nextTurns = upsertById(s.subagentTurns[ev.run_id] ?? [], ev.turn)
        .sort((a, b) => a.seq - b.seq)
        .slice(-MAX_TURNS_PER_SUBAGENT);
      return {
        subagentTurns: enforceTurnMapCap(
          { ...s.subagentTurns, [ev.run_id]: nextTurns },
          MAX_SUBAGENT_TURN_RUNS,
          MAX_TURNS_PER_SUBAGENT,
        ),
      };
    }
    case "brain_run_upserted":
      return { brainRuns: upsertById(s.brainRuns, ev.run, false) };
    case "brain_event": {
      const cur = s.brainEvents[ev.run_id] ?? [];
      if (cur.some((e) => e.id === ev.event.id && e.seq === ev.event.seq)) return {};
      const next = [...cur, ev.event].sort((a, b) => a.seq - b.seq).slice(-400);
      return { brainEvents: { ...s.brainEvents, [ev.run_id]: next } };
    }
    case "approval_created":
    case "approval_updated": {
      const convId = ev.conversation_id;
      const appr = ev.approval;
      const serverHas = (s.messages[convId] ?? []).some(
        (m) =>
          m.supervisor_approval &&
          (m.supervisor_approval.id === appr.id ||
            (appr.server_approval_id && m.supervisor_approval.id === appr.server_approval_id)),
      );
      const updatedMsgs = applyApprovalUpdated(s, convId, appr.message_id, appr);
      if (serverHas) return updatedMsgs;
      const prev = s.localApprovals[convId] ?? [];
      const idx = prev.findIndex(
        (a) =>
          a.id === appr.id ||
          (appr.server_approval_id && a.server_approval_id === appr.server_approval_id),
      );
      const nextList =
        idx >= 0 ? prev.map((a, i) => (i === idx ? { ...a, ...appr } : a)) : [...prev, appr];
      return {
        ...updatedMsgs,
        localApprovals: { ...s.localApprovals, [convId]: nextList },
      };
    }
    case "direct_session_upserted":
      return { directSessions: upsertById(s.directSessions, ev.session, false) };
    case "direct_turn": {
      const nextTurns = upsertById(s.directTurns[ev.session_id] ?? [], ev.turn)
        .sort((a, b) => a.seq - b.seq)
        .slice(-MAX_TURNS_PER_DIRECT_SESSION);
      return {
        directTurns: enforceTurnMapCap(
          { ...s.directTurns, [ev.session_id]: nextTurns },
          MAX_DIRECT_TURN_SESSIONS,
          MAX_TURNS_PER_DIRECT_SESSION,
        ),
      };
    }
    default:
      return {};
  }
}

export function applyLocalHostEventToStores(ev: HostBridgeEvent): void {
  switch (ev.type) {
    case "host_status": {
      if (!ev.host_id) return;
      acpStore.setState((s) =>
        s.acpHosts.some((h) => h.id === ev.host_id && h.online !== ev.online)
          ? {
              acpHosts: s.acpHosts.map((h) =>
                h.id === ev.host_id ? { ...h, online: ev.online } : h,
              ),
            }
          : {},
      );
      supervisorStore.setState((s) =>
        s.supervisors.some((sup) => sup.host_id === ev.host_id && sup.host_online !== ev.online)
          ? {
              supervisors: s.supervisors.map((sup) =>
                sup.host_id === ev.host_id ? { ...sup, host_online: ev.online } : sup,
              ),
            }
          : {},
      );
      return;
    }
    case "supervisor_step":
      supervisorStore.setState((s) => applySupervisorActivity(s, ev));
      return;
    case "supervisor_local_reply":
    case "reply_status_updated":
    case "message_id_bound":
    case "subagent_upserted":
    case "subagent_turn":
    case "brain_run_upserted":
    case "brain_event":
    case "direct_session_upserted":
    case "direct_turn": {
      const patch = applyLocalHostEvent(getState(), ev);
      // These events only mutate supervisorStore keys.
      const supPatch: Partial<SupervisorState> = {};
      let hasSup = false;
      for (const k of Object.keys(patch) as Array<keyof SupervisorState>) {
        if (SUPERVISOR_KEYS.has(k)) {
          (supPatch as Record<string, unknown>)[k] = patch[k];
          hasSup = true;
        }
      }
      if (hasSup) supervisorStore.setState(supPatch);
      return;
    }
    case "approval_created":
    case "approval_updated": {
      const patch = applyLocalHostEvent(getState(), ev);
      if (patch.messages !== undefined || patch.conversations !== undefined) {
        chatStore.setState({
          ...(patch.messages !== undefined ? { messages: patch.messages } : {}),
          ...(patch.conversations !== undefined ? { conversations: patch.conversations } : {}),
        });
      }
      if (patch.localApprovals !== undefined || patch.subagentRuns !== undefined) {
        supervisorStore.setState({
          ...(patch.localApprovals !== undefined ? { localApprovals: patch.localApprovals } : {}),
          ...(patch.subagentRuns !== undefined ? { subagentRuns: patch.subagentRuns } : {}),
        });
      }
      return;
    }
    default:
      return;
  }
}

export function applyAcpEvent(s: AppState, event: string, raw: unknown): Partial<AppState> {
  const data = (raw ?? {}) as Record<string, unknown>;
  switch (event) {
    case "host_grants_updated": {
      const hostId = String(data.host_id ?? "");
      const grants = data.grants as HostGrantView[] | undefined;
      if (!hostId || !Array.isArray(grants)) return {};
      return {
        hostGrants: { ...s.hostGrants, [hostId]: grants },
      };
    }
    case "supervisor_upserted": {
      const sup = data.supervisor as SupervisorView | undefined;
      if (!sup?.bot_user_id) return {};
      const supervisors = upsertSupervisor(s.supervisors ?? [], sup);
      const acpHosts = s.acpHosts.map((h) =>
        h.id === sup.host_id
          ? {
              ...h,
              supervisor: {
                bot_user_id: sup.bot_user_id,
                username: sup.username,
                display_name: sup.display_name,
                driver_kind: sup.driver_kind,
                disabled: Boolean(sup.disabled_at),
              },
            }
          : h,
      );
      return { supervisors, acpHosts };
    }
    case "supervisor_deleted": {
      const botUserId = String(data.bot_user_id ?? "");
      const hostId = String(data.host_id ?? "");
      const supervisors = (s.supervisors ?? []).filter((x) => x.bot_user_id !== botUserId);
      const acpHosts = s.acpHosts.map((h) =>
        (hostId && h.id === hostId) || h.supervisor?.bot_user_id === botUserId
          ? { ...h, supervisor: null }
          : h,
      );
      return { supervisors, acpHosts };
    }
    default:
      return applyAcpOnlyEvent(s, event, data);
  }
}

export function applyAcpEventToStores(event: string, raw: unknown): void {
  const data = (raw ?? {}) as Record<string, unknown>;
  switch (event) {
    case "host_grants_updated": {
      const hostId = String(data.host_id ?? "");
      const grants = data.grants as HostGrantView[] | undefined;
      if (!hostId || !Array.isArray(grants)) return;
      supervisorStore.setState((s) => ({
        hostGrants: { ...s.hostGrants, [hostId]: grants },
      }));
      return;
    }
    case "supervisor_upserted": {
      const sup = data.supervisor as SupervisorView | undefined;
      if (!sup?.bot_user_id) return;
      supervisorStore.setState((s) => ({
        supervisors: upsertSupervisor(s.supervisors ?? [], sup),
      }));
      acpStore.setState((s) =>
        s.acpHosts.some((h) => h.id === sup.host_id)
          ? {
              acpHosts: s.acpHosts.map((h) =>
                h.id === sup.host_id
                  ? {
                      ...h,
                      supervisor: {
                        bot_user_id: sup.bot_user_id,
                        username: sup.username,
                        display_name: sup.display_name,
                        driver_kind: sup.driver_kind,
                        disabled: Boolean(sup.disabled_at),
                      },
                    }
                  : h,
              ),
            }
          : {},
      );
      return;
    }
    case "supervisor_deleted": {
      const botUserId = String(data.bot_user_id ?? "");
      const hostId = String(data.host_id ?? "");
      supervisorStore.setState((s) => ({
        supervisors: (s.supervisors ?? []).filter((x) => x.bot_user_id !== botUserId),
      }));
      acpStore.setState((s) =>
        s.acpHosts.some(
          (h) => (hostId && h.id === hostId) || h.supervisor?.bot_user_id === botUserId,
        )
          ? {
              acpHosts: s.acpHosts.map((h) =>
                (hostId && h.id === hostId) || h.supervisor?.bot_user_id === botUserId
                  ? { ...h, supervisor: null }
                  : h,
              ),
            }
          : {},
      );
      return;
    }
    default:
      acpStore.setState((s) => applyAcpOnlyEvent(s, event, data));
      return;
  }
}
