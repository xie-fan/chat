import type { StateCreator } from "zustand";
import type { UserPublic } from "../types";

/** 应用内新消息提示（最小通知出口；点击打开会话） */
export interface Toast {
  id: string;
  /** 点击后打开的会话；下载结果等非会话 toast 为空 */
  convId?: string;
  /** 点击后定位的原消息（如个人 Agent 待审批补提醒） */
  messageId?: string;
  messageSeq?: number;
  /** 点击后打开对应机器的通知记录 */
  harnessMachineId?: string;
  title: string;
  text: string;
  ts: number;
  /** MM4：下载成功 toast 点击「在文件夹中显示」（仅桌面端设置） */
  filePath?: string;
  /** MF2：失败操作的重试入口（如批量转发网络错误后同 client_op_id 重发） */
  action?: { label: string; run: () => void };
}

/** 头像缓存条目：版本较大的那组才有效。 */
export interface AvatarInfo {
  version: number;
  has: boolean;
}

export type AppTab = "chats" | "tasks" | "contacts" | "me" | "admin";

export interface AuthShellState {
  me: UserPublic | null;
  wsReady: boolean;
  tab: AppTab;
  /** 应用内通知栈（新消息提示，自动过期） */
  toasts: Toast[];
  /** user_id -> 已知最新头像版本。只增不减；404 回落时把 has 记为 false。 */
  avatars: Record<string, AvatarInfo>;
}

export const initialAuthShellState = (): AuthShellState => ({
  me: null,
  wsReady: false,
  tab: "chats",
  toasts: [],
  avatars: {},
});

export function createAuthShellSlice<S extends AuthShellState>(): StateCreator<
  S,
  [],
  [],
  AuthShellState
> {
  return () => initialAuthShellState();
}

/** 只接受更大的版本；同版本允许更新 has（例如同一次刷新把有无写实）。 */
export function mergeAvatar(
  current: AvatarInfo | undefined,
  incoming: AvatarInfo,
): AvatarInfo {
  if (!current || incoming.version > current.version) return incoming;
  if (incoming.version === current.version) return { version: current.version, has: incoming.has };
  return current;
}

/** 把一批 UserPublic 合并进头像表，只接受更大的版本。 */
export function absorbAvatarUsers(
  avatars: Record<string, AvatarInfo>,
  users: Array<UserPublic | null | undefined>,
): Record<string, AvatarInfo> {
  let next = avatars;
  for (const user of users) {
    if (!user?.id) continue;
    const merged = mergeAvatar(next[user.id], {
      version: user.avatar_version ?? 0,
      has: !!user.has_avatar,
    });
    if (next[user.id]?.version === merged.version && next[user.id]?.has === merged.has) continue;
    if (next === avatars) next = { ...avatars };
    next[user.id] = merged;
  }
  return next;
}

/** 消息行：消息自带版本与 store 里的值取较大的那组。 */
export function senderAvatar(
  stored: AvatarInfo | undefined,
  version: number | undefined,
  has: boolean | undefined,
): AvatarInfo {
  return mergeAvatar(stored, { version: version ?? 0, has: !!has });
}

// Track active toast auto-dismiss timeouts to prevent leaks on update, dismiss, eviction, or reset.
const toastTimers = new Map<string, ReturnType<typeof setTimeout>>();

export function clearToastTimer(id: string): void {
  const timer = toastTimers.get(id);
  if (timer != null) {
    clearTimeout(timer);
    toastTimers.delete(id);
  }
}

export function setToastTimer(id: string, timer: ReturnType<typeof setTimeout>): void {
  clearToastTimer(id);
  toastTimers.set(id, timer);
}

export function deleteToastTimerRef(id: string): void {
  toastTimers.delete(id);
}

export function clearToastTimers(): void {
  for (const timer of toastTimers.values()) {
    clearTimeout(timer);
  }
  toastTimers.clear();
}

export function activeToastTimerCount(): number {
  return toastTimers.size;
}
