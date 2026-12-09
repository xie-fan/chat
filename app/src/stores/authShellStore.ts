import { newClientId } from "../clientId";
import type { UserPublic } from "../types";
import { createStore } from "./createStore";

/** 应用内新消息提示（最小通知出口；点击打开会话） */
export interface Toast {
  id: string;
  /** 点击后打开的会话；下载结果等非会话 toast 为空 */
  convId?: string;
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

export type AppTab = "chats" | "contacts" | "agents" | "me" | "admin";

export interface AuthShellState {
  me: UserPublic | null;
  wsReady: boolean;
  tab: AppTab;
  /** 应用内通知栈（新消息提示，自动过期） */
  toasts: Toast[];
  /** user_id -> 已知最新头像版本。只增不减；404 回落时把 has 记为 false。 */
  avatars: Record<string, AvatarInfo>;
}

const initialAuthShellState = (): AuthShellState => ({
  me: null,
  wsReady: false,
  tab: "chats",
  toasts: [],
  avatars: {},
});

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

function clearToastTimer(id: string) {
  const timer = toastTimers.get(id);
  if (timer != null) {
    clearTimeout(timer);
    toastTimers.delete(id);
  }
}

export function clearToastTimers() {
  for (const timer of toastTimers.values()) {
    clearTimeout(timer);
  }
  toastTimers.clear();
}

export function activeToastTimerCount(): number {
  return toastTimers.size;
}

export const authShellStore = createStore<AuthShellState>(initialAuthShellState, {
  transformPatch: (prev, patch) => {
    const me = patch.me === undefined ? prev.me : patch.me;
    if (me === prev.me) return patch;
    const baseAvatars = patch.avatars ?? prev.avatars;
    const absorbed = absorbAvatarUsers(baseAvatars, [me]);
    if (absorbed === baseAvatars) return patch;
    return { ...patch, avatars: absorbed };
  },
  onReset: () => {
    clearToastTimers();
  },
});

export const useAuthShellStore = authShellStore.useStore;

/** 图片 404：该版本记为无头像，避免反复请求。 */
export function noteAvatarMiss(userId: string, version: number): void {
  authShellStore.setState((s) => {
    const merged = mergeAvatar(s.avatars[userId], { version, has: false });
    if (s.avatars[userId]?.version === merged.version && s.avatars[userId]?.has === merged.has) {
      return {};
    }
    return {
      avatars: { ...s.avatars, [userId]: merged },
    };
  });
}

/** timeoutMs 传 0 = 常驻不自动消失（MM4「下载中…」在途提示，由结果 toast 接替） */
export function pushToast(t: Omit<Toast, "id" | "ts">, opts?: { timeoutMs?: number }): string {
  const id = newClientId();
  authShellStore.setState((s) => {
    const kept = s.toasts.slice(-3);
    if (s.toasts.length > kept.length) {
      const evicted = s.toasts.slice(0, s.toasts.length - kept.length);
      for (const old of evicted) clearToastTimer(old.id);
    }
    return {
      toasts: [...kept, { ...t, id, ts: Date.now() }],
    };
  });
  const ms = opts?.timeoutMs ?? 5000;
  if (ms > 0) {
    const timer = setTimeout(() => {
      toastTimers.delete(id);
      dismissToast(id);
    }, ms);
    toastTimers.set(id, timer);
  }
  return id;
}

/** MM4：更新已弹出的 toast（下载中 → 结果）；结果重新计 5s 消失 */
export function updateToast(id: string, patch: Partial<Omit<Toast, "id" | "ts">>) {
  clearToastTimer(id);
  let exists = false;
  authShellStore.setState((s) => {
    if (!s.toasts.some((t) => t.id === id)) return {};
    exists = true;
    return {
      toasts: s.toasts.map((t) => (t.id === id ? { ...t, ...patch } : t)),
    };
  });
  if (exists) {
    const timer = setTimeout(() => {
      toastTimers.delete(id);
      dismissToast(id);
    }, 5000);
    toastTimers.set(id, timer);
  }
}

export function dismissToast(id: string) {
  clearToastTimer(id);
  authShellStore.setState((s) => {
    const next = s.toasts.filter((t) => t.id !== id);
    return next.length === s.toasts.length ? {} : { toasts: next };
  });
}
