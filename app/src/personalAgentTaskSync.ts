import { getServer, msgs, normalizeServerUrl, session } from "./api";
import {
  isAndroidNotifyShell,
  notifyEnabled,
  notifyPreview,
  notifySupport,
  setNotifyClaim,
  showSystemNotification,
  windowForeground,
} from "./notify";
import { accountIdOf } from "./servers";
import {
  applyRefreshed,
  convTitle,
  getState,
  isMuted,
  isViewing,
  paTimestamp,
  personalAgentAccountKeyOf,
  pushToast,
  selectPersonalAgent,
  setState,
} from "./store";
import { mergePersonalAgentTaskStatus } from "./stores/chatSlice";
import type {
  MessageView,
  PersonalAgentMessageStatusUpdate,
  WsOut,
} from "./types";
import { openConversationFromNotification, setPaTaskWsBridge, type PaTaskWsBridge } from "./ws";

const PA_TERMINAL = new Set(["completed", "failed", "canceled", "superseded"]);
const LS_SEEN_PREFIX = "chat_notify_seen:";
const SEEN_TTL_MS = 5 * 60_000;
const SEEN_MAX = 64;
const localSeen = new Set<string>();
const updatedAtByMsg = new Map<string, number>();
const wsSeqByMsg = new Map<string, number>();
const resolvedReminderMsgs = new Set<string>();
let wsSeq = 0;

function readSeen(storageKey: string, now: number): Array<[string, number]> {
  try {
    const raw = localStorage.getItem(storageKey);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed.filter(
      (x): x is [string, number] =>
        Array.isArray(x) &&
        typeof x[0] === "string" &&
        typeof x[1] === "number" &&
        now - x[1] < SEEN_TTL_MS,
    );
  } catch {
    return [];
  }
}

/** 跨标签页 + 本会话通知去重：返回 true 表示本次抢占成功，false 表示已提醒或已阅读。静默消息绝不调用。 */
export function claimNotificationKeys(accountKey: string | null, keys: string[]): boolean {
  const list = keys.filter(Boolean);
  if (!list.length) return true;
  const scoped = list.map((k) => `${accountKey ?? ""}|${k}`);
  if (scoped.some((k) => localSeen.has(k))) return false;
  const storageKey = accountKey ? LS_SEEN_PREFIX + accountKey : null;
  if (storageKey) {
    const now = Date.now();
    let seen = readSeen(storageKey, now);
    if (seen.some(([k]) => list.includes(k))) {
      for (const k of scoped) localSeen.add(k);
      return false;
    }
    for (const k of list) seen.push([k, now]);
    if (seen.length > SEEN_MAX) seen = seen.slice(-SEEN_MAX);
    try {
      localStorage.setItem(storageKey, JSON.stringify(seen));
    } catch {}
  }
  for (const k of scoped) {
    localSeen.add(k);
    if (localSeen.size > 512) {
      const oldest = localSeen.values().next().value;
      if (oldest !== undefined) localSeen.delete(oldest);
    }
  }
  return true;
}

export function markNotificationKeys(accountKey: string | null, keys: string[]): void {
  void claimNotificationKeys(accountKey, keys);
}

export function resetLocalNotifiedKeys(): void {
  localSeen.clear();
}

/** 个人 Agent 离开补提醒正文：严格遵循隐私预览策略（与服务端 push.rs / native_core/cache.rs 一致） */
export function reminderNotificationBody(summary: string, preview: boolean): string {
  const trimmed = summary.trim();
  if (!preview || !trimmed) return "有待审批任务需要你处理";
  return `待审批提醒：${Array.from(trimmed).slice(0, 120).join("")}`;
}

/**
 * 个人 Agent 任务增量更新：严格按 conversation_id 与 message_updates 中精确 message_id 更新，
 * 绝不拿最新 task_status 覆盖旧轮次消息，且通过 personalAgentTaskEvent 通知已展开详情按需刷新。
 */
export function applyPersonalAgentTaskUpdate(
  s: Pick<ReturnType<typeof getState>, "messages" | "conversations" | "personalAgentTaskEvent">,
  f: Extract<WsOut, { type: "personal_agent_task_updated" }>,
  updates?: PersonalAgentMessageStatusUpdate[],
) {
  const convId = f.conversation_id;
  const list = updates ?? f.message_updates ?? [];
  const byId = new Map(list.map((u) => [u.message_id, u]));
  const patch = (m: MessageView): MessageView => {
    const t = m.personal_agent_task;
    const u = !m.deleted_at && t ? byId.get(m.id) : undefined;
    if (!u || !t) return m;
    return {
      ...m,
      personal_agent_task: {
        ...t,
        status: u.status,
        task_status: f.task_status,
        cancel_requested: f.cancel_requested,
        approval_pending: u.approval_pending,
        approval_id: u.approval_pending ? t.approval_id : null,
        can_cancel: u.can_cancel,
        can_approve: u.can_approve,
        can_reject: u.can_reject,
        artifact_count: u.artifact_count,
      },
    };
  };
  let changed = false;
  const cached = s.messages[convId];
  const nextList = cached?.map((m) => {
    const p = patch(m);
    if (p !== m) changed = true;
    return p;
  });
  let convChanged = false;
  const nextConvs = s.conversations.map((c) => {
    if (c.id !== convId || !c.last_message) return c;
    const p = patch(c.last_message);
    if (p === c.last_message) return c;
    convChanged = true;
    return { ...c, last_message: p };
  });
  return {
    ...(changed && nextList ? { messages: { ...s.messages, [convId]: nextList } } : {}),
    ...(convChanged ? { conversations: nextConvs } : {}),
    personalAgentTaskEvent: {
      seq: (s.personalAgentTaskEvent?.seq ?? 0) + 1,
      convId,
      messageIds: f.message_ids,
    },
  };
}

function preserveNewer(
  cached: MessageView[] | undefined,
  incoming: MessageView[],
  beforeSeq: number,
): MessageView[] {
  if (wsSeq === beforeSeq || !cached?.length) return incoming;
  const byId = new Map(cached.map((m) => [m.id, m]));
  return incoming.map((m) => {
    if (m.deleted_at || (wsSeqByMsg.get(m.id) ?? 0) <= beforeSeq) return m;
    const live = byId.get(m.id)?.personal_agent_task;
    return live
      ? {
          ...m,
          personal_agent_task: m.personal_agent_task
            ? mergePersonalAgentTaskStatus(m.personal_agent_task, live)
            : live,
        }
      : m;
  });
}

function refreshMessagesForTask(
  convId: string,
  ids: string[],
  isCurrent: () => boolean,
  sess: number,
  allowFollowUp: boolean,
): void {
  if (!ids.length) return;
  const beforeSeq = wsSeq;
  void msgs
    .refresh(convId, ids)
    .then((p) => {
      if (!isCurrent() || sess !== session() || !p.messages.length) return;
      let followUpIds: string[] = [];
      setState((cur) => {
        const merged = preserveNewer(cur.messages[convId], p.messages, beforeSeq);
        const patch = applyRefreshed(cur, convId, merged);
        if (allowFollowUp) {
          const mergedIds = new Set(merged.map((m) => m.id));
          const list = patch.messages?.[convId] ?? merged;
          followUpIds = list
            .filter(
              (m) =>
                mergedIds.has(m.id) &&
                !m.deleted_at &&
                m.personal_agent_task?.approval_pending &&
                m.personal_agent_task.approval_callback_supported &&
                !m.personal_agent_task.approval_id,
            )
            .map((m) => m.id);
        }
        return patch;
      });
      if (allowFollowUp && followUpIds.length > 0) {
        refreshMessagesForTask(convId, followUpIds, isCurrent, sess, false);
      }
    })
    .catch(() => {});
}

export function handlePersonalAgentTaskUpdated(
  f: Extract<WsOut, { type: "personal_agent_task_updated" }>,
  isCurrent: () => boolean,
): void {
  const s = getState();
  const curPa = s.personalAgentStatus === "ready" ? s.personalAgent : null;
  if (curPa?.dm_id && curPa.dm_id !== f.conversation_id) return;

  const ts = paTimestamp(f.updated_at);
  const cached = s.messages[f.conversation_id] ?? [];
  const byId = new Map(cached.map((m) => [m.id, m]));
  const rawUpdates = f.message_updates ?? [];
  const validUpdates = rawUpdates.filter((u) => {
    const prevTs = updatedAtByMsg.get(u.message_id) ?? -Infinity;
    if (ts < prevTs) return false;
    const prevTask = byId.get(u.message_id)?.personal_agent_task;
    if (ts === prevTs && prevTask && PA_TERMINAL.has(prevTask.status) && !PA_TERMINAL.has(u.status)) {
      return false;
    }
    updatedAtByMsg.set(u.message_id, ts);
    wsSeqByMsg.set(u.message_id, ++wsSeq);
    return true;
  });

  const validById = new Map(validUpdates.map((u) => [u.message_id, u]));
  const taskResolved =
    PA_TERMINAL.has(f.task_status) ||
    f.cancel_requested ||
    f.approval_status === "approved" ||
    f.approval_status === "rejected";
  if (taskResolved) {
    for (const id of f.message_ids) resolvedReminderMsgs.add(id);
  }
  for (const u of validUpdates) {
    if (!u.approval_pending && PA_TERMINAL.has(u.status)) {
      resolvedReminderMsgs.add(u.message_id);
    }
  }
  const refreshIds = f.message_ids.filter((id) => {
    const m = byId.get(id);
    if (!m || m.deleted_at) return false;
    if (rawUpdates.length === 0) return true;
    const u = validById.get(id);
    if (!m.personal_agent_task) return true;
    if (u && u.approval_pending && !m.personal_agent_task.approval_id) return true;
    if (u && m.personal_agent_task.status !== u.status && PA_TERMINAL.has(u.status)) return true;
    return !f.operation_id && !f.approval_status;
  });

  setState((cur) => applyPersonalAgentTaskUpdate(cur, f, validUpdates));

  if (refreshIds.length > 0) {
    refreshMessagesForTask(f.conversation_id, refreshIds, isCurrent, session(), true);
  }
}

/**
 * 个人 Agent 离开后待审批补提醒：
 * - 不写入新消息气泡，沿用原消息 ID 与主人唯一私聊；
 * - 丢弃已撤回、已处理/终态、切号/退出或非本人启用私聊的陈旧事件；
 * - 遵守当前正在阅读、会话静音、隐私预览策略，并与 WS 重放/跨页/Android FCM 统一去重；
 * - 原消息静默时未记入去重集合，因此补提醒不会被吞掉，点击精准跳转到原消息。
 */
export function handlePersonalAgentReminder(
  f: Extract<WsOut, { type: "personal_agent_reminder" }>,
  isCurrent: () => boolean,
): void {
  if (!isCurrent()) return;
  const s = getState();
  if (!s.me) return;
  const convId = f.conversation_id?.trim();
  const msgId = f.message_id?.trim();
  const eventId = f.event_id?.trim();
  if (!convId || !msgId || !eventId) return;
  if (resolvedReminderMsgs.has(msgId)) return;

  if (s.personalAgentStatus === "unsupported") return;
  const paAccountKey = personalAgentAccountKeyOf(getServer(), s.me.id);
  const pa = selectPersonalAgent(s, paAccountKey);
  if (s.personalAgentStatus === "ready") {
    if (!pa?.enabled || !pa.dm_id || pa.dm_id !== convId) return;
  } else if (pa?.dm_id && pa.dm_id !== convId) {
    return;
  }

  const cached = (s.messages[convId] ?? []).find((m) => m.id === msgId);
  if (cached) {
    if (cached.deleted_at) return;
    const t = cached.personal_agent_task;
    if (
      t &&
      (!t.approval_pending ||
        t.cancel_requested ||
        PA_TERMINAL.has(t.status) ||
        PA_TERMINAL.has(t.task_status))
    ) {
      return;
    }
  }

  const conv = s.conversations.find((c) => c.id === convId);
  if (conv && isMuted(conv)) return;

  const rawServer = getServer();
  const acctId = accountIdOf(rawServer, s.me.id);
  const dedupKeys = [`rem:${eventId}`, `msg:${msgId}`];
  const android = isAndroidNotifyShell();
  const fg = windowForeground();

  if (!android && fg && isViewing(s, convId)) {
    markNotificationKeys(acctId, dedupKeys);
    return;
  }

  if (!claimNotificationKeys(acctId, dedupKeys)) return;

  const title = f.title?.trim() || (conv ? convTitle(conv) : "个人 Agent");
  const seq = f.message_seq > 0 ? f.message_seq : undefined;

  if (fg && !isViewing(s, convId)) {
    pushToast({
      convId,
      messageId: msgId,
      messageSeq: seq,
      title,
      text: reminderNotificationBody(f.summary ?? "", true),
    });
  }

  if (notifySupport() === "none" || !notifyEnabled()) return;
  if (!android && fg) return;

  void showSystemNotification({
    title,
    body: reminderNotificationBody(f.summary ?? "", notifyPreview()),
    convId,
    messageId: msgId,
    messageSeq: seq,
    ...(!android
      ? { serverUrl: normalizeServerUrl(rawServer) ?? rawServer, userId: s.me.id }
      : {}),
    tag: `chat-${convId}`,
    androidAccount: android ? acctId : undefined,
    androidMessageId: android ? msgId : undefined,
    onOpen: openConversationFromNotification,
  });
}

const bridge: PaTaskWsBridge = {
  onTaskUpdated: handlePersonalAgentTaskUpdated,
  onReminder: handlePersonalAgentReminder,
  markNotice: markNotificationKeys,
  preserveNewer,
  seq: () => wsSeq,
  reset: (full) => {
    updatedAtByMsg.clear();
    if (full) {
      wsSeqByMsg.clear();
      resolvedReminderMsgs.clear();
      localSeen.clear();
    }
  },
};

export function installPaTaskWsBridge(): void {
  setPaTaskWsBridge(bridge);
  setNotifyClaim(claimNotificationKeys);
}

export function resetPaTaskWsState(): void {
  updatedAtByMsg.clear();
  wsSeqByMsg.clear();
  resolvedReminderMsgs.clear();
  localSeen.clear();
  wsSeq = 0;
}
