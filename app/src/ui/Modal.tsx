import { useEffect, useId, useRef, useSyncExternalStore } from "react";
import { BACK_PRIORITY } from "./chat/backStack";
import ModalDialog from "./ModalDialog";
import { bindStyles } from "../styles/cx";
import styles from "./Modal.module.css";

const cx = bindStyles(styles);

/**
 * 应用内 Modal（GLOSSARY: In-app Modal）——替代 window.confirm/alert。
 * 用法：App 根部挂一次 <DialogHost />；任何地方 await confirmDialog/alertDialog。
 */

export interface DialogOptions {
  /** 标题；默认 confirm=「请确认」、alert=「提示」 */
  title?: string;
  /** 主按钮文案，默认「确定」 */
  okText?: string;
  /** 副按钮文案，默认「取消」（alert 无副按钮） */
  cancelText?: string;
  /** 危险操作（删除/解散/退出）：主按钮红色填充 */
  danger?: boolean;
}

export interface PendingDialog {
  id: number;
  kind: "confirm" | "alert";
  message: string;
  opts: DialogOptions;
  resolve: (ok: boolean) => void;
}

let nextDialogId = 1;
let current: PendingDialog | null = null;
const queue: PendingDialog[] = [];
const listeners = new Set<() => void>();

function emit() {
  listeners.forEach((l) => l());
}

function pump() {
  if (current || queue.length === 0) return;
  current = queue.shift()!;
}

function enqueue(kind: PendingDialog["kind"], message: string, opts: DialogOptions) {
  return new Promise<boolean>((resolve) => {
    queue.push({ id: nextDialogId++, kind, message, opts, resolve });
    const had = current;
    pump();
    if (current !== had) emit();
  });
}

/** 确认框：确定 → true；取消/Esc/点遮罩 → false */
export function confirmDialog(message: string, opts: DialogOptions = {}) {
  return enqueue("confirm", message, opts);
}

/** 提示框：仅「确定」，resolve 即关 */
export function alertDialog(message: string, opts: DialogOptions = {}) {
  return enqueue("alert", message, opts).then(() => {});
}

/** 供 DialogHost 订阅；测试也可读 getDialogSnapshot 断言当前请求 */
export function subscribeDialogs(l: () => void) {
  listeners.add(l);
  return () => {
    listeners.delete(l);
  };
}

export function getDialogSnapshot(): PendingDialog | null {
  return current;
}

export function resolveDialog(ok: boolean) {
  const c = current;
  if (!c) return;
  current = null;
  c.resolve(ok);
  pump();
  emit();
}

/** 全部按取消关闭（登出/会话切换时兜底；测试 afterEach 也用它排空） */
export function dismissAllDialogs() {
  while (current) resolveDialog(false);
  while (queue.length) queue.shift()!.resolve(false);
}

export function DialogHost() {
  const d = useSyncExternalStore(subscribeDialogs, getDialogSnapshot, () => null);
  const titleId = useId();

  // 队列从空闲进入激活时捕获原始触发元素，跨连续排队项保留，直到队列清空后归还焦点
  const queueTriggerRef = useRef<HTMLElement | null>(null);
  const prevDialogIdRef = useRef<number | null>(null);
  if (d && prevDialogIdRef.current === null && typeof document !== "undefined") {
    const active = document.activeElement;
    queueTriggerRef.current = active instanceof HTMLElement ? active : null;
  }
  prevDialogIdRef.current = d ? d.id : null;

  useEffect(() => {
    if (!d) {
      queueTriggerRef.current = null;
    }
  }, [d]);

  if (!d) return null;
  return (
    <ModalDialog
      key={d.id}
      labelledBy={titleId}
      backPriority={BACK_PRIORITY.dialog}
      restoreFocusTo={queueTriggerRef.current}
      onClose={() => resolveDialog(false)}
      data-testid="modal"
    >
      <div className={cx("dlg")}>
        <div id={titleId} className={cx("dlg-title")} data-testid="modal-title">
          {d.opts.title ?? (d.kind === "confirm" ? "请确认" : "提示")}
        </div>
        <div className={cx("dlg-msg")} data-testid="modal-message">
          {d.message}
        </div>
        <div className={cx("dlg-actions")}>
          {d.kind === "confirm" && (
            <button type="button" data-testid="modal-cancel" onClick={() => resolveDialog(false)}>
              {d.opts.cancelText ?? "取消"}
            </button>
          )}
          <button
            type="button"
            className={cx(d.opts.danger ? "danger-fill" : "primary")}
            data-testid="modal-ok"
            autoFocus
            onClick={() => resolveDialog(true)}
          >
            {d.opts.okText ?? "确定"}
          </button>
        </div>
      </div>
    </ModalDialog>
  );
}
