import { useEffect, useRef } from "react";
import { pushBackLayer } from "./backStack";
import type { RecordViewState } from "./ChatRecordView";
import { escClose } from "./msgMenu";

interface UseChatKeyboardOptions {
  msMode: boolean;
  recordView: RecordViewState | null;
  previewBlocksBack: boolean;
  fwdOpen: boolean;
  msgMenuOpen: boolean;
  sheetOpen: boolean;
  onExitMultiSelect: () => void;
  onPopRecordLevel: () => void;
  onCloseRecordView: () => void;
  onCloseAllPreview: () => void;
  onCloseForward: () => void;
}

export function useChatKeyboard({
  msMode,
  recordView,
  previewBlocksBack,
  fwdOpen,
  msgMenuOpen,
  sheetOpen,
  onExitMultiSelect,
  onPopRecordLevel,
  onCloseRecordView,
  onCloseAllPreview,
  onCloseForward,
}: UseChatKeyboardOptions) {
  const rvRef = useRef<RecordViewState | null>(null);
  rvRef.current = recordView;

  const stateRef = useRef({
    msMode,
    recordView,
    previewBlocksBack,
    fwdOpen,
    msgMenuOpen,
    sheetOpen,
    onExitMultiSelect,
    onPopRecordLevel,
    onCloseRecordView,
    onCloseAllPreview,
    onCloseForward,
  });
  stateRef.current = {
    msMode,
    recordView,
    previewBlocksBack,
    fwdOpen,
    msgMenuOpen,
    sheetOpen,
    onExitMultiSelect,
    onPopRecordLevel,
    onCloseRecordView,
    onCloseAllPreview,
    onCloseForward,
  };

  // Android 返回键层栈（顺序由下往上：多选 → 记录查看 → 预览 → 转发弹窗）
  useEffect(
    () => (msMode ? pushBackLayer(() => stateRef.current.onExitMultiSelect()) : undefined),
    [msMode],
  );

  const hasRecordView = recordView != null;
  useEffect(() => {
    if (!hasRecordView) return;
    let unreg: (() => void) | undefined;
    const popOrClose = () => {
      const cur = rvRef.current;
      if (!cur) return;
      if (cur.levels.length > 1) {
        // 弹一层后查看页仍开着：本次 back 已消费注册项，重新占栈顶
        stateRef.current.onPopRecordLevel();
        unreg = pushBackLayer(popOrClose);
      } else {
        stateRef.current.onCloseRecordView();
      }
    };
    unreg = pushBackLayer(popOrClose);
    return () => unreg?.();
  }, [hasRecordView]);

  useEffect(
    () =>
      previewBlocksBack ? pushBackLayer(() => stateRef.current.onCloseAllPreview()) : undefined,
    [previewBlocksBack],
  );

  useEffect(
    () => (fwdOpen ? pushBackLayer(() => stateRef.current.onCloseForward()) : undefined),
    [fwdOpen],
  );

  // Esc 编排（document 捕获阶段）：只绑定一次，通过 ref 读取最新状态，避免每次渲染反复解绑/重绑。
  // 顺序：ForwardModal → 查看器/预览 → 记录查看页(逐层) → 多选。
  // 右键菜单/动作面板各自挂了捕获 Esc（escClose + stopPropagation），这里让路；
  // composer 的 Esc 在 textarea 目标阶段，捕获拦截后事件不下沉，不会连发。
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      const cur = stateRef.current;
      if (cur.msgMenuOpen || cur.sheetOpen) return;
      const closeTop = cur.fwdOpen
        ? cur.onCloseForward
        : cur.previewBlocksBack
          ? cur.onCloseAllPreview
          : cur.recordView
            ? cur.onPopRecordLevel
            : cur.msMode
              ? cur.onExitMultiSelect
              : null;
      if (closeTop) escClose(e, closeTop);
    };
    document.addEventListener("keydown", onKey, true);
    return () => document.removeEventListener("keydown", onKey, true);
  }, []);
}
