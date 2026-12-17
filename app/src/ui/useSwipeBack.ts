import { useEffect, useRef, type RefObject } from "react";

const EXCLUDED_SWIPE_SELECTOR =
  'input, textarea, select, [contenteditable="true"], [contenteditable=""], [role="slider"], audio, video, canvas, [data-no-swipe-back]';

const AXIS_LOCK_DISTANCE_PX = 10;
const AXIS_LOCK_RATIO = 1.25;
const TRANSITION_FALLBACK_MS = 240;

/**
 * 右滑返回提交判定（纯函数，便于单测）：
 * - 反向向左甩手（vx < -0.25 px/ms）一律取消，避免误触发；
 * - 拖拽超过视图宽度 28%（夹紧在 72~120px）或明显右甩（dx >= 32 且 vx >= 0.45）时提交返回。
 */
export function shouldCommitSwipeBack(dx: number, vx: number, width: number): boolean {
  if (dx <= 0) return false;
  if (vx < -0.25) return false;
  const w = width > 0 ? width : 360;
  const threshold = Math.min(120, Math.max(72, w * 0.28));
  return dx >= threshold || (dx >= 32 && vx >= 0.45);
}

/**
 * 向上查找手势起点是否位于「仍有向左滚动余量」的横向可滚容器内
 *（如代码块 <pre>、宽表格、横向标签条），优先把右滑留给容器滚回最左端。
 */
export function canScrollLeftInside(
  target: EventTarget | null,
  boundary: HTMLElement | null,
): boolean {
  if (!(target instanceof HTMLElement)) return false;
  let el: HTMLElement | null = target;
  while (el && el !== boundary) {
    if (el.scrollWidth > el.clientWidth + 2 && el.scrollLeft > 0) {
      return true;
    }
    el = el.parentElement;
  }
  return false;
}

/** 起点是否命中输入控件、音视频、滑块或显式禁用侧滑返回的区域 */
export function isSwipeBackExcludedTarget(target: EventTarget | null): boolean {
  if (!(target instanceof Element)) return false;
  return Boolean(target.closest(EXCLUDED_SWIPE_SELECTOR));
}

function hasActiveTextSelection(win: Window): boolean {
  try {
    const sel = win.getSelection?.();
    return Boolean(sel && !sel.isCollapsed && sel.toString().length > 0);
  } catch {
    return false;
  }
}

function prefersReducedMotion(win: Window): boolean {
  try {
    return Boolean(win.matchMedia?.("(prefers-reduced-motion: reduce)").matches);
  } catch {
    return false;
  }
}

function hasRunningTransition(el: HTMLElement): boolean {
  if (typeof el.getAnimations !== "function") return false;
  try {
    return el.getAnimations().length > 0;
  } catch {
    return false;
  }
}

export interface UseSwipeBackOptions<T extends HTMLElement = HTMLElement> {
  /** 需要跟手向右平移的页面或抽屉容器 ref */
  ref: RefObject<T | null>;
  /** 可选外部遮罩元素 ref（如 GroupInfo 的 .slide-mask、ChatRecordView 的 .rv-mask） */
  scrimRef?: RefObject<HTMLElement | null>;
  /** 是否启用页内右滑返回（仅移动端且无更高层浮层阻挡时为 true） */
  enabled: boolean;
  /** 滑过阈值提交后执行的返回回调 */
  onBack: () => void;
  /**
   * 附加判断（例如检查 hasOpenModalDialog()），在手势开始和提交瞬间动态调用，
   * 避免上层弹出确认框后底层容器响应侧滑。
   */
  canStart?: () => boolean;
  /**
   * 当使用内置 ::before 遮罩（未传 scrimRef）时设为 true，
   * 会同步更新 CSS 变量 `--swipe-scrim-opacity`（默认在未传 scrimRef 时为 true）。
   */
  useBuiltInScrim?: boolean;
  /** 最大遮罩透明度（仅用于外部 scrimRef 联动；默认 1） */
  maxScrimOpacity?: number;
  /**
   * 当返回只是弹出一层内容而不是卸载当前 DOM（例如 ChatRecordView 多层嵌套、
   * SubagentDrawer 从详情退回列表）时设为 true，提交动画结束后立即复位样式。
   */
  resetAfterCommit?: boolean;
}

interface GestureSession {
  source: "touch" | "pointer";
  pointerId?: number;
  startX: number;
  startY: number;
  lastX: number;
  lastTime: number;
  vx: number;
  width: number;
  axis: "undecided" | "x" | "y";
  blockedByInnerScroll: boolean;
}

/**
 * 移动端页内跟手右滑返回手势引擎：
 * - 直接操作 DOM transform / opacity（compositor-only），拖拽全程零 React 重渲染；
 * - 仅响应触控（touch 事件或 pointerType === "touch"），不破坏窄窗桌面鼠标拖选；
 * - 支持 prefers-reduced-motion 与无动画环境（happy-dom）下即时回退不卡住；
 * - 与 Android 系统边缘侧滑返回协同：系统接管时收到 touchcancel/pointercancel 立刻复位。
 */
export function useSwipeBack<T extends HTMLElement = HTMLElement>({
  ref,
  scrimRef,
  enabled,
  onBack,
  canStart,
  useBuiltInScrim,
  maxScrimOpacity = 1,
  resetAfterCommit = false,
}: UseSwipeBackOptions<T>) {
  const onBackRef = useRef(onBack);
  onBackRef.current = onBack;
  const canStartRef = useRef(canStart);
  canStartRef.current = canStart;
  const resetAfterCommitRef = useRef(resetAfterCommit);
  resetAfterCommitRef.current = resetAfterCommit;
  const maxScrimOpacityRef = useRef(maxScrimOpacity);
  maxScrimOpacityRef.current = maxScrimOpacity;
  const builtInScrim = useBuiltInScrim ?? !scrimRef;

  useEffect(() => {
    const el = ref.current;
    if (!enabled || !el) return;

    const win = el.ownerDocument?.defaultView ?? window;
    let gesture: GestureSession | null = null;
    let animating = false;
    let finishTimer: number | null = null;
    let suppressClickUntil = 0;

    if (builtInScrim) {
      el.dataset.swipeBackScrim = "true";
    }

    const clearTimer = () => {
      if (finishTimer !== null) {
        win.clearTimeout(finishTimer);
        finishTimer = null;
      }
    };

    const clearVisualState = () => {
      clearTimer();
      animating = false;
      el.style.removeProperty("transform");
      el.style.removeProperty("--swipe-scrim-opacity");
      delete el.dataset.swipeBack;
      const scrim = scrimRef?.current;
      if (scrim) {
        scrim.style.removeProperty("opacity");
        scrim.style.removeProperty("transition");
        delete scrim.dataset.swipeScrim;
      }
    };

    const getWidth = () => {
      const measured = el.offsetWidth || el.getBoundingClientRect().width;
      if (measured > 0) return measured;
      return win.innerWidth > 0 ? win.innerWidth : 360;
    };

    const applyDragOffset = (offsetPx: number, width: number) => {
      const clamped = Math.max(0, Math.min(width, offsetPx));
      const progress = width > 0 ? clamped / width : 0;
      const remain = Math.max(0, Math.min(1, 1 - progress));
      el.dataset.swipeBack = "dragging";
      el.style.transform = `translate3d(${clamped}px, 0, 0)`;
      if (builtInScrim) {
        el.style.setProperty("--swipe-scrim-opacity", remain.toFixed(3));
      }
      const scrim = scrimRef?.current;
      if (scrim) {
        scrim.dataset.swipeScrim = "active";
        scrim.style.transition = "none";
        scrim.style.opacity = (remain * maxScrimOpacityRef.current).toFixed(3);
      }
    };

    const runTransitionOrImmediate = (
      mode: "settling" | "committing",
      targetTransform: string,
      targetRemain: number,
      onDone: () => void,
    ) => {
      clearTimer();
      const reduced = prefersReducedMotion(win);
      if (reduced) {
        onDone();
        return;
      }

      animating = true;
      el.dataset.swipeBack = mode;
      // 第一次 reflow 固化起始位移与 transition，第二次 reflow 触发真实 CSSTransition 创建
      void el.offsetWidth;
      el.style.transform = targetTransform;
      if (builtInScrim) {
        el.style.setProperty("--swipe-scrim-opacity", targetRemain.toFixed(3));
      }
      const scrim = scrimRef?.current;
      if (scrim) {
        scrim.dataset.swipeScrim = "active";
        scrim.style.transition = "opacity 0.2s cubic-bezier(0.22, 1, 0.36, 1)";
        scrim.style.opacity = (targetRemain * maxScrimOpacityRef.current).toFixed(3);
      }
      void el.offsetWidth;

      // 若当前环境未启动真实 CSS 过渡（如 prefers-reduced-motion 或 happy-dom），立即完成
      if (!hasRunningTransition(el)) {
        animating = false;
        onDone();
        return;
      }

      let finished = false;
      const complete = () => {
        if (finished) return;
        finished = true;
        clearTimer();
        el.removeEventListener("transitionend", onTransitionEnd);
        el.removeEventListener("transitioncancel", onTransitionEnd);
        animating = false;
        onDone();
      };
      const onTransitionEnd = (ev: TransitionEvent) => {
        if (ev.target === el && ev.propertyName === "transform") {
          complete();
        }
      };
      el.addEventListener("transitionend", onTransitionEnd);
      el.addEventListener("transitioncancel", onTransitionEnd);
      finishTimer = win.setTimeout(complete, TRANSITION_FALLBACK_MS);
    };

    const begin = (
      source: "touch" | "pointer",
      clientX: number,
      clientY: number,
      target: EventTarget | null,
      pointerId?: number,
    ) => {
      if (animating) return;
      if (gesture && gesture.source !== source) {
        // Android WebView / Chrome 下 pointerdown 先于 touchstart 触发：
        // 尚在 undecided 阶段时升级为 touch 源，以便 touchmove 能可靠 preventDefault 止滚。
        if (source === "touch" && gesture.source === "pointer" && gesture.axis === "undecided") {
          gesture.source = "touch";
          gesture.pointerId = undefined;
          gesture.startX = clientX;
          gesture.startY = clientY;
          gesture.lastX = clientX;
          gesture.lastTime = performance.now();
          gesture.vx = 0;
        }
        return;
      }
      if (gesture && source === "pointer" && gesture.pointerId !== pointerId) {
        finish("pointer", undefined, true, gesture.pointerId);
        return;
      }
      if (canStartRef.current && !canStartRef.current()) return;
      if (isSwipeBackExcludedTarget(target)) return;
      if (hasActiveTextSelection(win)) return;
      const now = performance.now();
      gesture = {
        source,
        pointerId,
        startX: clientX,
        startY: clientY,
        lastX: clientX,
        lastTime: now,
        vx: 0,
        width: getWidth(),
        axis: "undecided",
        blockedByInnerScroll: canScrollLeftInside(target, el),
      };
    };

    const move = (
      source: "touch" | "pointer",
      clientX: number,
      clientY: number,
      pointerId?: number,
      preventDefault?: () => void,
    ) => {
      if (!gesture || gesture.source !== source) return;
      if (pointerId !== undefined && gesture.pointerId !== pointerId) return;

      const dx = clientX - gesture.startX;
      const dy = clientY - gesture.startY;
      const now = performance.now();
      const dt = now - gesture.lastTime;
      if (dt > 0) {
        gesture.vx = (clientX - gesture.lastX) / dt;
        gesture.lastX = clientX;
        gesture.lastTime = now;
      }

      if (gesture.axis === "undecided") {
        if (Math.hypot(dx, dy) < AXIS_LOCK_DISTANCE_PX) return;
        if (
          dx > 0 &&
          Math.abs(dx) > Math.abs(dy) * AXIS_LOCK_RATIO &&
          !gesture.blockedByInnerScroll &&
          !hasActiveTextSelection(win)
        ) {
          gesture.axis = "x";
        } else {
          gesture.axis = "y";
          return;
        }
      }

      if (gesture.axis !== "x") return;
      preventDefault?.();
      applyDragOffset(dx, gesture.width);
    };

    const finish = (
      source: "touch" | "pointer",
      clientX?: number,
      canceled = false,
      pointerId?: number,
    ) => {
      const g = gesture;
      if (!g || g.source !== source) return;
      if (pointerId !== undefined && g.pointerId !== pointerId) return;
      gesture = null;

      if (g.axis !== "x") return;

      if (canceled) {
        clearVisualState();
        return;
      }

      suppressClickUntil = performance.now() + 80;
      const endX = clientX ?? g.lastX;
      const dx = endX - g.startX;

      if (shouldCommitSwipeBack(dx, g.vx, g.width) && (!canStartRef.current || canStartRef.current())) {
        runTransitionOrImmediate("committing", "translate3d(100%, 0, 0)", 0, () => {
          const shouldResetNow = resetAfterCommitRef.current;
          onBackRef.current();
          if (shouldResetNow) {
            clearVisualState();
          } else {
            // 保持滑出终态直到组件卸载或 enabled 变 false，避免关闭前闪回原位；
            // 若 onBack 未触发卸载/禁用，兜底复位防止视图停在屏外。
            clearTimer();
            finishTimer = win.setTimeout(() => {
              finishTimer = null;
              clearVisualState();
            }, 120);
          }
        });
      } else {
        runTransitionOrImmediate("settling", "translate3d(0, 0, 0)", 1, () => {
          clearVisualState();
        });
      }
    };

    const onTouchStart = (e: TouchEvent) => {
      if (e.touches.length !== 1) {
        if (gesture?.source === "touch") finish("touch", undefined, true);
        return;
      }
      const t = e.touches[0];
      begin("touch", t.clientX, t.clientY, e.target);
    };

    const onTouchMove = (e: TouchEvent) => {
      if (e.touches.length !== 1) {
        if (gesture?.source === "touch") finish("touch", undefined, true);
        return;
      }
      const t = e.touches[0];
      move("touch", t.clientX, t.clientY, undefined, () => {
        if (e.cancelable) e.preventDefault();
      });
    };

    const onTouchEnd = (e: TouchEvent) => {
      const t = e.changedTouches[0];
      finish("touch", t?.clientX, false);
    };

    const onTouchCancel = () => {
      finish("touch", undefined, true);
    };

    const onPointerDown = (e: PointerEvent) => {
      if (e.pointerType !== "touch") return;
      begin("pointer", e.clientX, e.clientY, e.target, e.pointerId);
    };

    const onPointerMove = (e: PointerEvent) => {
      if (e.pointerType !== "touch") return;
      move("pointer", e.clientX, e.clientY, e.pointerId);
    };

    const onPointerUp = (e: PointerEvent) => {
      if (e.pointerType !== "touch") return;
      finish("pointer", e.clientX, false, e.pointerId);
    };

    const onPointerCancel = (e: PointerEvent) => {
      if (e.pointerType !== "touch") return;
      finish("pointer", undefined, true, e.pointerId);
    };

    const onClickCapture = (e: MouseEvent) => {
      if (performance.now() < suppressClickUntil) {
        e.preventDefault();
        e.stopPropagation();
      }
    };

    el.addEventListener("touchstart", onTouchStart, { passive: true });
    el.addEventListener("touchmove", onTouchMove, { passive: false });
    el.addEventListener("touchend", onTouchEnd, { passive: true });
    el.addEventListener("touchcancel", onTouchCancel, { passive: true });
    el.addEventListener("pointerdown", onPointerDown);
    el.addEventListener("pointermove", onPointerMove);
    el.addEventListener("pointerup", onPointerUp);
    el.addEventListener("pointercancel", onPointerCancel);
    el.addEventListener("click", onClickCapture, true);

    return () => {
      gesture = null;
      clearVisualState();
      if (builtInScrim) {
        delete el.dataset.swipeBackScrim;
      }
      el.removeEventListener("touchstart", onTouchStart);
      el.removeEventListener("touchmove", onTouchMove);
      el.removeEventListener("touchend", onTouchEnd);
      el.removeEventListener("touchcancel", onTouchCancel);
      el.removeEventListener("pointerdown", onPointerDown);
      el.removeEventListener("pointermove", onPointerMove);
      el.removeEventListener("pointerup", onPointerUp);
      el.removeEventListener("pointercancel", onPointerCancel);
      el.removeEventListener("click", onClickCapture, true);
    };
  }, [ref, scrimRef, enabled, builtInScrim]);
}
