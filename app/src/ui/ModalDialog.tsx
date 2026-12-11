import type { CSSProperties, ReactNode } from "react";
import { LIGHT_DISMISS_PROPS, useLightDismissDialog } from "./useLightDismissDialog";

type AccessibleNameProps =
  | { labelledBy: string; label?: undefined }
  | { label: string; labelledBy?: undefined };

export type ModalDialogProps = AccessibleNameProps & {
  onClose: () => void;
  children: ReactNode;
  className?: string;
  style?: CSSProperties;
  nonModal?: boolean;
  escapeDismiss?: boolean;
  backDismiss?: boolean;
  backPriority?: number;
  shouldIgnoreLightDismiss?: () => boolean;
  restoreFocusTo?: HTMLElement | null;
  "data-testid"?: string;
};

/**
 * 共享原生 `<dialog>` 模态容器：
 * - 强制调用方传入 `labelledBy`（ARIA16）或 `label`（ARIA14）以提供可访问名称
 * - 复用 `useLightDismissDialog` 提供 top-layer 叠放、模态 inert、Escape 关闭、
 *   点遮罩轻触关闭与焦点归还
 */
export default function ModalDialog({
  labelledBy,
  label,
  onClose,
  children,
  className,
  style,
  nonModal = false,
  escapeDismiss = true,
  backDismiss = true,
  backPriority,
  shouldIgnoreLightDismiss,
  restoreFocusTo,
  "data-testid": testId,
}: ModalDialogProps) {
  const dialogRef = useLightDismissDialog(onClose, {
    nonModal,
    escapeDismiss,
    backDismiss,
    backPriority,
    shouldIgnoreLightDismiss,
    restoreFocusTo,
  });

  return (
    <dialog
      ref={dialogRef}
      {...LIGHT_DISMISS_PROPS}
      className={className ? `modal-dialog ${className}` : "modal-dialog"}
      style={style}
      aria-labelledby={labelledBy}
      aria-label={label}
      data-testid={testId}
    >
      {children}
    </dialog>
  );
}
