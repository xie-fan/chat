import { useEffect, useRef } from "react";
import { BACK_PRIORITY, pushBackLayer } from "./chat/backStack";

export interface DialogBehaviorOptions {
  /** 为 true 时以非模态 `show()` 打开，不阻断背后聊天输入与滚动 */
  nonModal?: boolean;
  /** 为 false 时挂起 dialog 生命周期（例如组件切到非 dialog 布局时），默认 true */
  enabled?: boolean;
  /** 为 false 时非模态下不响应 Escape 关闭（如移动端已收起的抽屉），默认 true */
  escapeDismiss?: boolean;
  /** 为 false 时不注册进移动端返回栈（默认模态弹窗自动注册） */
  backDismiss?: boolean;
  /** 返回栈优先级（默认 overlay=10；DialogHost 确认/提示框使用 dialog=20） */
  backPriority?: number;
  /** 关闭前的防误触拦截器（仅拦截指针/点击轻触关窗，不阻止 Escape 或原生 dialog 已关闭后的 onClose 状态清理） */
  shouldIgnoreLightDismiss?: () => boolean;
  /** 指定关闭/卸载时归还焦点的目标元素（如排队弹窗跨项保留初始触发器） */
  restoreFocusTo?: HTMLElement | null;
}

/**
 * 追踪当前已打开的模态 `<dialog>` 栈，供嵌套弹窗按顶层顺序响应 Escape，
 * 也让外层快捷键（如 ChatView）在存在模态对话框时主动让路（同时兼容 happy-dom，
 * 因 happy-dom 不支持 `:modal` 伪类也不会在 Escape keydown 时自动关闭 dialog）。
 */
const modalStack: HTMLDialogElement[] = [];

function pushModal(dialog: HTMLDialogElement) {
  const idx = modalStack.indexOf(dialog);
  if (idx !== -1) modalStack.splice(idx, 1);
  modalStack.push(dialog);
}

function removeModal(dialog: HTMLDialogElement) {
  const idx = modalStack.indexOf(dialog);
  if (idx !== -1) modalStack.splice(idx, 1);
}

export function hasOpenModalDialog(): boolean {
  if (modalStack.length > 0) return true;
  if (typeof document === "undefined") return false;
  try {
    return document.querySelector("dialog:modal") !== null;
  } catch {
    return false;
  }
}

export function isTopModalDialog(dialog: HTMLDialogElement | null): boolean {
  if (!dialog) return false;
  if (modalStack.length > 0) {
    return modalStack[modalStack.length - 1] === dialog;
  }
  return dialog.open;
}

function restoreFocusIfSafe(prev: HTMLElement | null, dialog: HTMLDialogElement) {
  if (!prev || !prev.isConnected || dialog.contains(prev)) return;
  const topModal = modalStack[modalStack.length - 1];
  if (topModal && !topModal.contains(prev)) return;
  const active = document.activeElement;
  // 若关闭动作已主动把焦点移到弹窗外的有效控件（例如预览内点「回复」聚焦聊天输入框），不抢回焦点
  if (active && active !== document.body && !dialog.contains(active)) return;
  try {
    prev.focus();
  } catch {}
}

/**
 * 为原生 `<dialog>` 提供：
 * - 模态 `showModal()` / 非模态 `show()` 挂载与 `close` 事件同步
 * - 打开前捕获 `document.activeElement`，关闭或卸载时安全归还焦点
 * - 嵌套模态栈与顶层优先的 `Escape` 关闭（兼容浏览器原生与 happy-dom）
 * - 对尚不支持 `HTMLDialogElement.prototype.closedBy` 的浏览器提供
 *   pointerdown + pointerup 框外轻触关闭回退（避免文本拖选误关）
 * - 兼容无 `showModal`/`show` 的测试环境（降级为 `open` 属性）
 */
export function useLightDismissDialog(
  onClose: () => void,
  options: DialogBehaviorOptions = {},
) {
  const {
    nonModal = false,
    enabled = true,
    escapeDismiss = true,
    backDismiss = true,
    backPriority = BACK_PRIORITY.overlay,
    shouldIgnoreLightDismiss,
    restoreFocusTo,
  } = options;
  const ref = useRef<HTMLDialogElement | null>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const shouldIgnoreLightDismissRef = useRef(shouldIgnoreLightDismiss);
  shouldIgnoreLightDismissRef.current = shouldIgnoreLightDismiss;
  const restoreFocusToRef = useRef(restoreFocusTo);
  restoreFocusToRef.current = restoreFocusTo;

  // 在首次渲染挂载前捕获触发元素，避免 StrictMode 双挂载覆盖原始焦点
  const prevFocusRef = useRef<HTMLElement | null | undefined>(undefined);
  if (prevFocusRef.current === undefined && typeof document !== "undefined") {
    const active = document.activeElement;
    prevFocusRef.current = active instanceof HTMLElement ? active : null;
  }

  useEffect(() => {
    if (!enabled) return;
    const dialog = ref.current;
    if (!dialog) return;

    // 若上一次焦点尚未记录或已断开，尝试在打开前补充捕获
    if (!prevFocusRef.current || !prevFocusRef.current.isConnected) {
      const active = document.activeElement;
      if (active instanceof HTMLElement && !dialog.contains(active)) {
        prevFocusRef.current = active;
      }
    }

    let closingFromUnmount = false;
    let closedEmitted = false;
    let focusRestored = false;
    let unregisterBack: (() => void) | undefined;

    const releaseBack = () => {
      unregisterBack?.();
      unregisterBack = undefined;
    };

    const restoreOnce = () => {
      if (focusRestored) return;
      focusRestored = true;
      const target =
        restoreFocusToRef.current !== undefined
          ? restoreFocusToRef.current
          : (prevFocusRef.current ?? null);
      restoreFocusIfSafe(target, dialog);
    };

    const handleClose = () => {
      // 原生 dialog.close() 会按 HTML 规范异步入队 close 事件：
      // React StrictMode 双挂载或 nonModal 切换重跑 effect 时，前一次 cleanup 的
      // 延迟 close 事件到达时当前 dialog 已被重新打开（dialog.open === true），必须忽略。
      if (closingFromUnmount || dialog.open || closedEmitted) {
        return;
      }
      closedEmitted = true;
      releaseBack();
      removeModal(dialog);
      dialog.returnValue = "";
      restoreOnce();
      onCloseRef.current();
    };
    const handleCancel = (event: Event) => {
      if (shouldIgnoreLightDismissRef.current?.()) {
        event.preventDefault();
      }
    };
    dialog.addEventListener("cancel", handleCancel);
    dialog.addEventListener("close", handleClose);

    const hasShowModal = typeof dialog.showModal === "function";
    const hasShow = typeof dialog.show === "function";

    if (dialog.open && typeof dialog.close === "function") {
      closingFromUnmount = true;
      try {
        dialog.close();
      } catch {}
      closingFromUnmount = false;
    }

    if (nonModal) {
      removeModal(dialog);
      if (hasShow) {
        try {
          dialog.show();
        } catch {
          dialog.setAttribute("open", "");
        }
      } else {
        dialog.setAttribute("open", "");
      }
    } else {
      if (hasShowModal) {
        try {
          dialog.showModal();
        } catch {
          dialog.setAttribute("open", "");
        }
      } else {
        dialog.setAttribute("open", "");
      }
      pushModal(dialog);
    }

    const supportsClosedBy =
      typeof HTMLDialogElement !== "undefined" &&
      "closedBy" in HTMLDialogElement.prototype;

    const isTopModal = () => modalStack[modalStack.length - 1] === dialog;

    const isBackdropEvent = (event: MouseEvent | PointerEvent) => {
      if (!isTopModal() || event.target !== dialog) return false;
      const rect = dialog.getBoundingClientRect();
      if (rect.width === 0 && rect.height === 0) {
        return true;
      }
      return (
        event.clientX < rect.left ||
        event.clientX > rect.right ||
        event.clientY < rect.top ||
        event.clientY > rect.bottom
      );
    };

    const dismiss = (fromPointerDismiss: boolean) => {
      if (closedEmitted) return;
      if (fromPointerDismiss && shouldIgnoreLightDismissRef.current?.()) return;
      releaseBack();
      if (typeof dialog.close === "function" && dialog.open) {
        dialog.close();
      } else {
        closedEmitted = true;
        removeModal(dialog);
        restoreOnce();
        onCloseRef.current();
      }
    };

    if (!nonModal && backDismiss) {
      unregisterBack = pushBackLayer(() => dismiss(false), { priority: backPriority });
    }

    let pressedOutside: boolean | null = null;
    const handlePointerDown = (event: PointerEvent) => {
      if (!isTopModal()) {
        pressedOutside = null;
        return;
      }
      if (event.button !== 0) {
        pressedOutside = false;
        return;
      }
      pressedOutside = isBackdropEvent(event);
    };
    const handlePointerCancel = () => {
      pressedOutside = null;
    };
    const handlePointerUp = (event: PointerEvent) => {
      const wasOutside = pressedOutside === true;
      if (!wasOutside || !isBackdropEvent(event)) {
        if (wasOutside) pressedOutside = null;
        return;
      }
      pressedOutside = null;
      dismiss(true);
    };
    const handleClick = (event: MouseEvent) => {
      if (!isTopModal() || event.target !== dialog) {
        pressedOutside = null;
        return;
      }
      if (pressedOutside === false) {
        pressedOutside = null;
        return;
      }
      const rect = dialog.getBoundingClientRect();
      // 真实布局环境下，键盘合成 click 的 detail === 0 且没有前置 pointerdown，
      // 绝不能靠坐标 (0,0) 当作点遮罩关闭弹窗
      if ((rect.width > 0 || rect.height > 0) && event.detail === 0 && pressedOutside !== true) {
        pressedOutside = null;
        return;
      }
      const outside = isBackdropEvent(event);
      pressedOutside = null;
      if (!outside) return;
      dismiss(true);
    };

    const handleKeyFallback = (event: KeyboardEvent) => {
      if (event.defaultPrevented || event.key !== "Escape") return;
      if (nonModal) {
        if (!escapeDismiss || hasOpenModalDialog()) return;
      } else {
        if (!isTopModal()) return;
      }
      event.preventDefault();
      event.stopPropagation();
      dismiss(false);
    };

    const needBackdropFallback = !nonModal && !supportsClosedBy;
    const needEscListener = !nonModal || escapeDismiss;

    if (needBackdropFallback) {
      dialog.addEventListener("pointerdown", handlePointerDown);
      dialog.addEventListener("pointercancel", handlePointerCancel);
      dialog.addEventListener("pointerup", handlePointerUp);
      dialog.addEventListener("click", handleClick);
    }
    if (needEscListener) {
      window.addEventListener("keydown", handleKeyFallback);
    }

    return () => {
      closingFromUnmount = true;
      releaseBack();
      removeModal(dialog);
      dialog.removeEventListener("cancel", handleCancel);
      dialog.removeEventListener("close", handleClose);
      if (needBackdropFallback) {
        dialog.removeEventListener("pointerdown", handlePointerDown);
        dialog.removeEventListener("pointercancel", handlePointerCancel);
        dialog.removeEventListener("pointerup", handlePointerUp);
        dialog.removeEventListener("click", handleClick);
      }
      if (needEscListener) {
        window.removeEventListener("keydown", handleKeyFallback);
      }
      if (typeof dialog.close === "function" && dialog.open) {
        try {
          dialog.close();
        } catch {}
      }
      restoreOnce();
    };
  }, [nonModal, enabled, escapeDismiss, backDismiss, backPriority]);

  return ref;
}

export const LIGHT_DISMISS_PROPS = { closedby: "any" } as Record<string, string>;
