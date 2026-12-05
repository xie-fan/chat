import { useEffect, useRef } from "react";

/**
 * 为原生 `<dialog closedby="any">` 提供 `showModal()` 挂载、close 同步，
 * 以及对尚不支持 `HTMLDialogElement.prototype.closedBy` 的浏览器（如 Safari）提供背景点击回退。
 * 同时兼容 jsdom（无 `showModal` 方法时降级为 `open` 属性 + `Escape` 监听）。
 */
export function useLightDismissDialog(onClose: () => void) {
  const ref = useRef<HTMLDialogElement | null>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

  useEffect(() => {
    const dialog = ref.current;
    if (!dialog) return;

    let closingFromUnmount = false;

    const handleClose = () => {
      if (!closingFromUnmount) {
        onCloseRef.current();
      }
    };
    dialog.addEventListener("close", handleClose);

    const hasShowModal = typeof dialog.showModal === "function";
    if (hasShowModal) {
      if (!dialog.open) {
        try {
          dialog.showModal();
        } catch {
          dialog.setAttribute("open", "");
        }
      }
    } else {
      dialog.setAttribute("open", "");
    }

    const supportsClosedBy =
      typeof HTMLDialogElement !== "undefined" &&
      "closedBy" in HTMLDialogElement.prototype;

    const handleBackdropClick = (event: MouseEvent) => {
      if (event.target !== dialog) return;
      const rect = dialog.getBoundingClientRect();
      if (rect.width === 0 && rect.height === 0) return;
      const inside =
        rect.top <= event.clientY &&
        event.clientY <= rect.top + rect.height &&
        rect.left <= event.clientX &&
        event.clientX <= rect.left + rect.width;
      if (!inside) {
        if (typeof dialog.close === "function" && dialog.open) {
          dialog.close();
        } else {
          onCloseRef.current();
        }
      }
    };

    const handleKeyFallback = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.stopPropagation();
        onCloseRef.current();
      }
    };

    if (!supportsClosedBy) {
      dialog.addEventListener("click", handleBackdropClick);
    }
    if (!hasShowModal) {
      window.addEventListener("keydown", handleKeyFallback);
    }

    return () => {
      closingFromUnmount = true;
      dialog.removeEventListener("close", handleClose);
      if (!supportsClosedBy) {
        dialog.removeEventListener("click", handleBackdropClick);
      }
      if (!hasShowModal) {
        window.removeEventListener("keydown", handleKeyFallback);
      }
      if (typeof dialog.close === "function" && dialog.open) {
        try {
          dialog.close();
        } catch {}
      }
    };
  }, []);

  return ref;
}

export const LIGHT_DISMISS_PROPS = { closedby: "any" } as Record<string, string>;
