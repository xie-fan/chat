import { getServer, isDesktopShell, normalizeServerUrl, session } from "./api";
import { accountIdOf } from "./servers";
import { nativeHidden } from "./nativeCore";
import { convTitle, isMuted, isOwnMessage, type AppState } from "./store";
import { RECORD_TITLE_MAX, recordLabel } from "./ui/chat/chatRecord";
import { systemBarText } from "./ui/chat/systemMessage";
import type { ConversationView, MessageView } from "./types";

/**
 * ===== V2 P1-1 =====
 * 系统通知（Web Notification / 原生通知）+ 标题未读数 + 任务栏提醒。
 * 判定逻辑做成纯函数便于单测；Tauri API 一律动态 import，Web 端不受影响。
 */

/** 本设备持久化开关（localStorage；读写都吞异常，隐私模式/禁用存储不炸） */
const LS_ENABLED = "chat_notify_enabled";
const LS_PREVIEW = "chat_notify_preview";

export type NotifyKind = "web" | "tauri" | "none";
export type NotifyPermission = "granted" | "denied" | "default" | "unavailable";
export interface NotificationJump {
  messageId: string;
  seq?: number;
}

let notifyClaim: ((accountKey: string | null, keys: string[]) => boolean) | null = null;
export function setNotifyClaim(
  fn: ((accountKey: string | null, keys: string[]) => boolean) | null,
): void {
  notifyClaim = fn;
}

export const isAndroidNotifyShell = () =>
  __IS_DESKTOP_TARGET__ && notifySupport() === "tauri" && !isDesktopShell();
const isAndroidShell = isAndroidNotifyShell;
const invokeNotify = async <T>(command: string, args?: Record<string, unknown>): Promise<T> => {
  if (!__IS_DESKTOP_TARGET__) {
    throw new Error("Tauri notify unavailable in web build");
  }
  return (await import("@tauri-apps/api/core")).invoke<T>(command, args);
};

/** 系统通知能力：浏览器要求 Web Notification 可用 */
export function notifySupport(): NotifyKind {
  if (typeof window === "undefined") return "none";
  if (__IS_DESKTOP_TARGET__ && "__TAURI_INTERNALS__" in window) return "tauri";
  if ("Notification" in window) return "web";
  return "none";
}

export function notifyEnabled(): boolean {
  try {
    const value = localStorage.getItem(LS_ENABLED);
    return value == null ? notifySupport() === "tauri" : value === "1";
  } catch {
    return false;
  }
}

export function setNotifyEnabled(v: boolean) {
  try {
    localStorage.setItem(LS_ENABLED, v ? "1" : "0");
  } catch {}
  if (isAndroidShell()) window.dispatchEvent(new Event("chat:android-push-settings"));
}

/** 「通知显示消息内容」默认开 */
export function notifyPreview(): boolean {
  try {
    return localStorage.getItem(LS_PREVIEW) !== "0";
  } catch {
    return true;
  }
}

export function setNotifyPreview(v: boolean) {
  try {
    if (v) localStorage.removeItem(LS_PREVIEW);
    else localStorage.setItem(LS_PREVIEW, "0");
  } catch {}
}

export async function notifyPermission(): Promise<NotifyPermission> {
  const kind = notifySupport();
  if (kind === "web") {
    try {
      return Notification.permission;
    } catch {
      return "denied";
    }
  }
  if (__IS_DESKTOP_TARGET__ && kind === "tauri") {
    try {
      return await invokeNotify<NotifyPermission>("notification_permission");
    } catch {
      return "unavailable";
    }
  }
  return "denied";
}

/** 必须在用户点击事件里调用（浏览器不允许自动弹权限框） */
export async function requestNotifyPermission(): Promise<boolean> {
  const kind = notifySupport();
  try {
    if (kind === "web") return (await Notification.requestPermission()) === "granted";
    if (__IS_DESKTOP_TARGET__ && kind === "tauri") {
      return await invokeNotify<NotifyPermission>("notification_permission", { request: true }) === "granted";
    }
  } catch {}
  return false;
}

/** 判定环境：窗口是否在前台 + 本设备是否已开启桌面通知 */
export interface NotifyEnv {
  foreground: boolean;
  enabled: boolean;
}

export function windowForeground(): boolean {
  try {
    return !nativeHidden && !document.hidden && document.hasFocus();
  } catch {
    return true; // 读不到就当前台处理，宁可不打扰
  }
}

/**
 * 系统通知判定：本设备已开启 + 窗口不在前台 + 非本人消息 + 非服务端静默；
 * 静音会话只放行 @本人。与 shouldNotify 的差异：窗口已在后台时，
 * 「当前打开的会话」也需要系统通知（用户实际看不到它）。
 */
export function shouldSystemNotify(s: AppState, m: MessageView, env: NotifyEnv): boolean {
  if (!env.enabled || env.foreground) return false;
  if (s.me == null || isOwnMessage(m, s.me.id) || m.notify_silent) return false;
  const conv = s.conversations.find((c) => c.id === m.conversation_id);
  if (conv && isMuted(conv) && !m.mentions.includes(s.me.id)) return false;
  return true;
}

/** 标题未读数：未静音会话 unread_count 之和 + 静音但 @我 会话的未读数；>99 显示 99+ */
export function unreadLabel(conversations: ConversationView[]): string | null {
  let n = 0;
  for (const c of conversations) {
    if (isMuted(c) && !c.has_mention) continue;
    n += c.unread_count;
  }
  return n === 0 ? null : n > 99 ? "99+" : String(n);
}

export function unreadTitle(conversations: ConversationView[]): string {
  const label = unreadLabel(conversations);
  return label ? `(${label}) Chat` : "Chat";
}

/** 非文本 kind 的占位摘要（与 ChatView 的 kindLabel 一致） */
function kindLabel(kind: string): string {
  if (kind === "image") return "[图片]";
  if (kind === "file") return "[文件]";
  if (kind === "audio") return "[语音]";
  if (kind === "poll") return "[投票]";
  if (kind === "chat_record") return "[聊天记录]";
  if (kind === "system") return "[系统消息]";
  return "";
}

/** toast / 系统通知共用摘要：附件、聊天记录、系统条（JSON → 中文文案）等按 kind 映射 */
export function messageExcerpt(m: MessageView): string {
  if (m.attachment) {
    if (m.kind === "image") return "[图片]";
    if (m.kind === "audio" || m.attachment.duration_ms != null) return "[语音]";
    return `[文件] ${m.attachment.file_name}`;
  }
  if (m.kind === "chat_record") return recordLabel(m, RECORD_TITLE_MAX);
  if (m.kind === "system") return systemBarText(m.content);
  if (m.kind === "meeting") return "[视频会议]";
  return kindLabel(m.kind) || m.content.slice(0, 80);
}

/** "发送者: 摘要"；系统条文案自带操作者，不再加发送者前缀 */
export function messageLine(m: MessageView): string {
  const excerpt = messageExcerpt(m);
  return m.kind === "system" ? excerpt : `${m.sender_name}: ${excerpt}`;
}

/**
 * 通知正文：预览开 → "发送者: 摘要"（@我 加前缀，摘要规则与 toast 一致）；
 * 预览关 → "你收到一条新消息" / "有人@了你"，不含消息内容。
 */
export function notificationBody(
  m: MessageView,
  o: { preview: boolean; mentioned: boolean },
): string {
  if (!o.preview) return o.mentioned ? "有人@了你" : "你收到一条新消息";
  return `${o.mentioned ? "[有人@我] " : ""}${messageLine(m)}`;
}

/**
 * 弹一条系统通知。Web 端用 tag 保证同会话通知互相替换（不刷屏）；
 * 点击聚焦窗口并打开会话（切号/登出后忽略旧会话点击）；桌面壳由原生通知处理点击。
 */
export async function showSystemNotification(o: {
  title: string;
  body: string;
  convId?: string;
  messageId?: string;
  messageSeq?: number;
  serverUrl?: string;
  userId?: string;
  tag?: string;
  androidAccount?: string;
  androidMessageId?: string;
  onOpen?: (convId: string, jump?: NotificationJump) => void;
}): Promise<boolean> {
  const kind = notifySupport();
  if (kind === "web") {
    try {
      if (Notification.permission !== "granted") return false;
      const gen = session();
      const n = new Notification(o.title, {
        body: o.body,
        tag: o.tag ?? `chat-${o.convId ?? "test"}`,
      });
      n.onclick = () => {
        if (gen !== session()) return;
        try {
          window.focus();
        } catch {}
        if (o.convId) {
          if (o.messageId) o.onOpen?.(o.convId, { messageId: o.messageId, seq: o.messageSeq });
          else o.onOpen?.(o.convId);
        }
      };
      return true;
    } catch {}
  }
  if (__IS_DESKTOP_TARGET__ && kind === "tauri") {
    try {
      const serverUrl = o.serverUrl ? (normalizeServerUrl(o.serverUrl) ?? o.serverUrl) : undefined;
      const target = o.convId
        ? {
            convId: o.convId,
            session: session(),
            ...(o.messageId ? { messageId: o.messageId } : {}),
            ...(o.messageId && o.messageSeq ? { messageSeq: o.messageSeq } : {}),
            ...(serverUrl ? { serverUrl } : {}),
            ...(o.userId ? { userId: o.userId } : {}),
          }
        : null;
      const shown = await invokeNotify<boolean>("show_chat_notification", {
        title: o.title,
        body: o.body,
        target,
        ...(o.androidAccount ? { androidAccount: o.androidAccount } : {}),
        ...(o.androidMessageId ? { androidMessageId: o.androidMessageId } : {}),
      });
      if (shown && isDesktopShell()) {
        void import("@tauri-apps/api/window")
          .then(({ getCurrentWindow, UserAttentionType }) =>
            getCurrentWindow().requestUserAttention(UserAttentionType.Informational),
          )
          .catch(() => {});
      }
      return shown;
    } catch {}
  }
  return false;
}

/** ws 新消息入口：读环境 → 判定 → 跨页/重放去重 → 组文案 → 弹通知（Tauri 顺带闪任务栏） */
export async function notifyIncoming(
  s: AppState,
  m: MessageView,
  onOpen?: (convId: string, jump?: NotificationJump) => void,
): Promise<void> {
  if (notifySupport() === "none") return;
  // Android 的原生通知入口按 Activity 状态判断前后台。
  if (!shouldSystemNotify(s, m, {
    foreground: !isAndroidShell() && windowForeground(),
    enabled: notifyEnabled(),
  }))
    return;
  const android = isAndroidShell();
  const rawServer = getServer();
  const accountKey = s.me ? accountIdOf(rawServer, s.me.id) : null;
  if (notifyClaim && !notifyClaim(accountKey, [`msg:${m.id}`])) return;
  const conv = s.conversations.find((c) => c.id === m.conversation_id);
  const mentioned = s.me != null && m.mentions.includes(s.me.id);
  await showSystemNotification({
    title: conv ? convTitle(conv) : "新消息",
    body: notificationBody(m, { preview: notifyPreview(), mentioned }),
    convId: m.conversation_id,
    ...(__IS_DESKTOP_TARGET__ && !android
      ? { serverUrl: normalizeServerUrl(rawServer) ?? rawServer, userId: s.me?.id }
      : {}),
    ...(__IS_DESKTOP_TARGET__ && android
      ? { androidAccount: accountKey ?? undefined, androidMessageId: m.id }
      : {}),
    onOpen,
  });
}

/** 同步标题：浏览器 document.title + Tauri 窗口 setTitle */
export function syncWindowTitle(conversations: ConversationView[]): void {
  const title = unreadTitle(conversations);
  try {
    document.title = title;
  } catch {}
  if (__IS_DESKTOP_TARGET__ && notifySupport() === "tauri") {
    void import("@tauri-apps/api/window")
      .then(({ getCurrentWindow }) => {
        const win = getCurrentWindow();
        const updates = [win.setTitle(title)];
        if (/Macintosh/i.test(navigator.userAgent)) {
          updates.push(win.setBadgeLabel(unreadLabel(conversations) ?? undefined));
        }
        return Promise.all(updates);
      })
      .catch(() => {});
  }
}

export async function listenForNotificationClicks(
  onOpen: (convId: string, jump?: NotificationJump) => void,
  userId?: string,
) {
  if (!__IS_DESKTOP_TARGET__ || notifySupport() !== "tauri") return;
  if (isAndroidShell()) {
    if (!userId) return;
    const gen = session();
    const { Channel, invoke } = await import("@tauri-apps/api/core");
    if (gen !== session()) return;
    const channel = new Channel<
      string | { convId: string; messageId?: string; messageSeq?: number }
    >((raw) => {
      if (gen !== session()) return;
      if (typeof raw === "string") {
        onOpen(raw);
      } else if (raw?.convId) {
        if (raw.messageId) onOpen(raw.convId, { messageId: raw.messageId, seq: raw.messageSeq });
        else onOpen(raw.convId);
      }
    });
    await invoke("listen_for_android_notification_open", {
      account: accountIdOf(getServer(), userId),
      channel,
    });
    return () => { channel.onmessage = () => {}; };
  }
  const { listen } = await import("@tauri-apps/api/event");
  return listen<{
    convId: string;
    session: number;
    messageId?: string;
    messageSeq?: number;
    serverUrl?: string;
    userId?: string;
  }>(
    "chat-notification-open",
    ({ payload }) => {
      if (payload.session !== session()) return;
      if (userId && payload.userId != null && payload.userId !== userId) return;
      if (payload.serverUrl != null) {
        const curServer = normalizeServerUrl(getServer()) ?? getServer();
        const targetServer = normalizeServerUrl(payload.serverUrl) ?? payload.serverUrl;
        if (targetServer !== curServer) return;
      }
      if (payload.messageId) {
        onOpen(payload.convId, { messageId: payload.messageId, seq: payload.messageSeq });
      } else {
        onOpen(payload.convId);
      }
    },
  );
}

export async function notificationReady(userId?: string): Promise<void> {
  if (__IS_DESKTOP_TARGET__ && notifySupport() === "tauri" && /Windows/i.test(navigator.userAgent)) {
    const args = userId
      ? {
          session: session(),
          serverUrl: normalizeServerUrl(getServer()) ?? getServer(),
          userId,
        }
      : { session: session() };
    await invokeNotify("notification_ready", args);
  }
}
