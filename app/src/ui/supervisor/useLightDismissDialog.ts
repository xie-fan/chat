import { useEffect, useRef } from "react";

export interface DialogBehaviorOptions {
  /** 为 true 时以非模态 `show()` 打开，不阻断背后聊天输入与滚动 */
  nonModal?: boolean;
}

/**
 * 为原生 `<dialog>` 提供模态 `showModal()` / 非模态 `show()` 挂载、close 同步，
 * 以及对尚不支持 `HTMLDialogElement.prototype.closedBy` 的浏览器提供
 * pointerdown + pointerup 框外轻触关闭回退（避免文本拖选误关）。
 * 同时兼容 jsdom（无 `showModal`/`show` 时降级为 `open` 属性 + `Escape` 监听）。
 */
export function useLightDismissDialog(
  onClose: () => void,
  options: DialogBehaviorOptions = {},
) {
  const { nonModal = false } = options;
  const ref = useRef<HTMLDialogElement | null>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

  useEffect(() => {
    const dialog = ref.current;
    if (!dialog) return;

    let closingFromUnmount = false;
    let closedEmitted = false;

    const handleClose = () => {
      // 原生 dialog.close() 会按 HTML 规范异步入队 close 事件：
      // React StrictMode 双挂载或 nonModal 切换重跑 effect 时，前一次 cleanup 的
      // 延迟 close 事件到达时当前 dialog 已被重新打开（dialog.open === true），必须忽略。
      if (closingFromUnmount || dialog.open || closedEmitted) {
        return;
      }
      closedEmitted = true;
      dialog.returnValue = "";
      onCloseRef.current();
    };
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
      if (hasShow) {
        try {
          dialog.show();
        } catch {
          dialog.setAttribute("open", "");
        }
      } else {
        dialog.setAttribute("open", "");
      }
    } else if (hasShowModal) {
      try {
        dialog.showModal();
      } catch {
        dialog.setAttribute("open", "");
      }
    } else {
      dialog.setAttribute("open", "");
    }

    const supportsClosedBy =
      typeof HTMLDialogElement !== "undefined" &&
      "closedBy" in HTMLDialogElement.prototype;

    const isOutside = (event: PointerEvent) => {
      const rect = dialog.getBoundingClientRect();
      if (rect.width === 0 && rect.height === 0) return false;
      return (
        event.clientX < rect.left ||
        event.clientX > rect.right ||
        event.clientY < rect.top ||
        event.clientY > rect.bottom
      );
    };

    let pressedOutside = false;
    const handlePointerDown = (event: PointerEvent) => {
      pressedOutside = isOutside(event);
    };
    const handlePointerUp = (event: PointerEvent) => {
      if (!pressedOutside || !isOutside(event)) return;
      pressedOutside = false;
      if (typeof dialog.close === "function" && dialog.open) {
        dialog.close();
      } else {
        onCloseRef.current();
      }
    };

    const handleKeyFallback = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      if (nonModal && document.querySelector("dialog:modal")) return;
      event.stopPropagation();
      if (typeof dialog.close === "function" && dialog.open) {
        dialog.close();
      } else {
        onCloseRef.current();
      }
    };

    const needBackdropFallback = !nonModal && !supportsClosedBy;
    const needEscFallback = nonModal || !hasShowModal;

    if (needBackdropFallback) {
      dialog.addEventListener("pointerdown", handlePointerDown);
      dialog.addEventListener("pointerup", handlePointerUp);
    }
    if (needEscFallback) {
      window.addEventListener("keydown", handleKeyFallback);
    }

    return () => {
      closingFromUnmount = true;
      dialog.removeEventListener("close", handleClose);
      if (needBackdropFallback) {
        dialog.removeEventListener("pointerdown", handlePointerDown);
        dialog.removeEventListener("pointerup", handlePointerUp);
      }
      if (needEscFallback) {
        window.removeEventListener("keydown", handleKeyFallback);
      }
      if (typeof dialog.close === "function" && dialog.open) {
        try {
          dialog.close();
        } catch {}
      }
    };
  }, [nonModal]);

  return ref;
}

export const LIGHT_DISMISS_PROPS = { closedby: "any" } as Record<string, string>;
