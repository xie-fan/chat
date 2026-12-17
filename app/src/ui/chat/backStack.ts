// ===== 移动端返回栈 & 浏览器/Android 历史同步 =====
// 统一管理所有「可返回」页面与浮层（Android 系统边缘侧滑返回 / 硬件返回键 /
// 浏览器后退 / iOS 边缘后退均走 popstate → consumeBack()）：
// - priority = 0 ：移动端全屏二级页（ChatView 会话页、SettingsShell 子页）
// - priority = 10：页内浮层/抽屉/弹窗（多选、搜索、GroupInfo、ActionSheet、
//                  CtxMenu、ChatRecordView、SubagentDrawer、FilePreview、ModalDialog 等）
// - priority = 20：全局确认/提示框（DialogHost，始终最顶层）
// 同优先级严格 LIFO（后打开的先关闭）。
//
// 仅在栈非空时由 bindBackHistory() 维护单条历史哨兵（{ __chatBack: 1 }）：
// - 根页面（栈空）不占额外历史条目，Android 系统侧滑可直接退出/切后台；
// - 从任意深层逐级返回到根后自动清理哨兵，不会留下空历史导致返回两次才退出；
// - 同一 commit 内替换图层（如切换会话）经微任务合并，不触发多余 history.back()。

export const BACK_PRIORITY = {
  page: 0,
  overlay: 10,
  dialog: 20,
} as const;

export interface PushBackLayerOptions {
  /** 数值越大越先被返回键消费；同优先级按 LIFO 顺序。默认 overlay (10)。 */
  priority?: number;
}

type Layer = { close: () => void; priority: number };

const stack: Layer[] = [];
const depthListeners = new Set<() => void>();

function notifyDepthChange() {
  for (const listener of depthListeners) {
    listener();
  }
}

/** 订阅返回栈深度变化（供 bindBackHistory 同步浏览器历史哨兵） */
export function subscribeBackLayers(listener: () => void): () => void {
  depthListeners.add(listener);
  return () => {
    depthListeners.delete(listener);
  };
}

/** 入栈一层可返回目标；返回 unregister()（UI 路径关闭或卸载时调用，防止栈里留尸体） */
export function pushBackLayer(
  close: () => void,
  options?: PushBackLayerOptions,
): () => void {
  const layer: Layer = { close, priority: options?.priority ?? BACK_PRIORITY.overlay };
  stack.push(layer);
  notifyDepthChange();
  return () => {
    const i = stack.indexOf(layer);
    if (i >= 0) {
      stack.splice(i, 1);
      notifyDepthChange();
    }
  };
}

/** 当前是否还有待消费的返回层 */
export function hasBackLayers(): boolean {
  return stack.length > 0;
}

/** 仅测试用 */
export const backLayerDepth = () => stack.length;

function findTopLayerIndex(): number {
  if (stack.length === 0) return -1;
  let bestIdx = stack.length - 1;
  let bestPriority = stack[bestIdx].priority;
  for (let i = stack.length - 2; i >= 0; i--) {
    if (stack[i].priority > bestPriority) {
      bestPriority = stack[i].priority;
      bestIdx = i;
    }
  }
  return bestIdx;
}

/** 触发一次返回：关闭最高优先级中的最顶层；true=已消费 */
export function consumeBack(): boolean {
  const idx = findTopLayerIndex();
  if (idx < 0) return false;
  const [layer] = stack.splice(idx, 1);
  layer.close();
  notifyDepthChange();
  return true;
}

/** 会话切换/登出兜底清空（组件 effect 的 unregister 正常已足够） */
export function resetBackLayers() {
  if (stack.length === 0) return;
  stack.length = 0;
  notifyDepthChange();
}

const SENTINEL_KEY = "__chatBack";

function isBackSentinelState(state: unknown): boolean {
  return Boolean(
    state &&
      typeof state === "object" &&
      (state as Record<string, unknown>)[SENTINEL_KEY] === 1,
  );
}

/**
 * 在应用主壳（ChatScreen）挂载时绑定一次：把 backStack 与 window.history 哨兵同步。
 * 使用三态状态机（idle / active / popping）避免 UI 主动返回（history.back()）
 * 与用户紧接着再次点开新页面之间的异步 popstate 竞态。
 */
export function bindBackHistory(win: Window = window): () => void {
  if (typeof win === "undefined" || !win.history) return () => {};

  type SentinelState = "idle" | "active" | "popping";
  let sentinel: SentinelState = isBackSentinelState(win.history.state) ? "active" : "idle";
  let disposed = false;
  let popScheduled = false;
  let poppingSafetyTimer: number | null = null;

  const clearPoppingTimer = () => {
    if (poppingSafetyTimer !== null) {
      win.clearTimeout(poppingSafetyTimer);
      poppingSafetyTimer = null;
    }
  };

  const pushSentinel = () => {
    if (disposed || sentinel !== "idle") return;
    try {
      const base =
        win.history.state && typeof win.history.state === "object"
          ? { ...(win.history.state as Record<string, unknown>) }
          : {};
      base[SENTINEL_KEY] = 1;
      win.history.pushState(base, "");
      sentinel = "active";
    } catch {
      // 某些受限环境（如 sandbox iframe）禁止 pushState；忽略即可
    }
  };

  const scheduleSentinelPop = () => {
    if (popScheduled || disposed) return;
    popScheduled = true;
    queueMicrotask(() => {
      popScheduled = false;
      if (disposed) return;
      if (hasBackLayers()) {
        if (sentinel === "idle") pushSentinel();
        return;
      }
      if (sentinel !== "active") return;
      if (!isBackSentinelState(win.history.state)) {
        sentinel = "idle";
        return;
      }
      sentinel = "popping";
      clearPoppingTimer();
      poppingSafetyTimer = win.setTimeout(() => {
        poppingSafetyTimer = null;
        if (disposed || sentinel !== "popping") return;
        sentinel = isBackSentinelState(win.history.state) ? "active" : "idle";
        if (hasBackLayers() && sentinel === "idle") pushSentinel();
      }, 250);
      try {
        win.history.back();
      } catch {
        clearPoppingTimer();
        sentinel = isBackSentinelState(win.history.state) ? "active" : "idle";
      }
    });
  };

  const sync = () => {
    if (disposed) return;
    if (hasBackLayers()) {
      if (sentinel === "idle") pushSentinel();
    } else if (sentinel === "active") {
      scheduleSentinelPop();
    }
  };

  const onPopState = () => {
    if (disposed) return;
    if (sentinel === "popping") {
      // 这是我们自己清理空闲哨兵触发的 history.back()，绝不消费新打开的层
      clearPoppingTimer();
      sentinel = isBackSentinelState(win.history.state) ? "active" : "idle";
      if (hasBackLayers() && sentinel === "idle") {
        pushSentinel();
      }
      return;
    }
    if (isBackSentinelState(win.history.state)) {
      // 前进导航回到哨兵态（如浏览器 Forward）：同步状态但不触发返回关闭
      sentinel = "active";
      return;
    }
    sentinel = "idle";
    if (consumeBack() && hasBackLayers()) {
      pushSentinel();
    }
  };

  const unsub = subscribeBackLayers(sync);
  win.addEventListener("popstate", onPopState);
  sync();

  return () => {
    disposed = true;
    clearPoppingTimer();
    unsub();
    win.removeEventListener("popstate", onPopState);
  };
}
