import { useEffect, useRef } from "react";
import { hasOpenModalDialog } from "../useLightDismissDialog";
import { pushBackLayer } from "./backStack";
import type { RecordViewState } from "./ChatRecordView";
import { escClose } from "./msgMenu";

interface UseChatKeyboardOptions {
  msMode: boolean;
  showInfo: boolean;
  recordView: RecordViewState | null;
  previewBlocksBack: boolean;
  fwdOpen: boolean;
  msgMenuOpen: boolean;
  sheetOpen: boolean;
  onExitMultiSelect: () => void;
  onCloseInfo: () => void;
  onCloseSheet: () => void;
  onPopRecordLevel: () => void;
  onCloseRecordView: () => void;
  onCloseAllPreview: () => void;
  onCloseForward: () => void;
}

export function useChatKeyboard({
  msMode,
  showInfo,
  recordView,
  previewBlocksBack,
  fwdOpen,
  msgMenuOpen,
  sheetOpen,
  onExitMultiSelect,
  onCloseInfo,
  onCloseSheet,
  onPopRecordLevel,
  onCloseRecordView,
  onCloseAllPreview,
  onCloseForward,
}: UseChatKeyboardOptions) {
  const rvRef = useRef<RecordViewState | null>(null);
  rvRef.current = recordView;

  const stateRef = useRef({
    msMode,
    showInfo,
    recordView,
    previewBlocksBack,
    fwdOpen,
    msgMenuOpen,
    sheetOpen,
    onExitMultiSelect,
    onCloseInfo,
    onCloseSheet,
    onPopRecordLevel,
    onCloseRecordView,
    onCloseAllPreview,
    onCloseForward,
  });
  stateRef.current = {
    msMode,
    showInfo,
    recordView,
    previewBlocksBack,
    fwdOpen,
    msgMenuOpen,
    sheetOpen,
    onExitMultiSelect,
    onCloseInfo,
    onCloseSheet,
    onPopRecordLevel,
    onCloseRecordView,
    onCloseAllPreview,
    onCloseForward,
  };

  // 非 <dialog> 浮层注册进返回栈（ForwardModal / FilePreview / NewPollModal /
  // SubagentDrawer / SupervisorConfigModal / DialogHost 等原生 <dialog> 已由
  // useLightDismissDialog 自动按打开顺序注册；CtxMenu 与 ChatHeader 搜索自行注册）
  useEffect(
    () => (msMode ? pushBackLayer(() => stateRef.current.onExitMultiSelect()) : undefined),
    [msMode],
  );

  useEffect(
    () => (showInfo ? pushBackLayer(() => stateRef.current.onCloseInfo()) : undefined),
    [showInfo],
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
    () => (sheetOpen ? pushBackLayer(() => stateRef.current.onCloseSheet()) : undefined),
    [sheetOpen],
  );

  // Esc 编排（document 捕获阶段）：只绑定一次，通过 ref 读取最新状态，避免每次渲染反复解绑/重绑。
  // 模态 dialog 自己按顶层优先关闭；Android 返回键仍使用上面的独立 back stack。
  // 右键菜单/动作面板同样自行关闭；剩余顺序为记录查看页逐层关闭，再退出多选。
  // composer 的 Esc 在 textarea 目标阶段，捕获拦截后事件不下沉，不会连发。
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      const cur = stateRef.current;
      if (cur.msgMenuOpen || cur.sheetOpen || hasOpenModalDialog()) return;
      // A lazy preview can still be loading (or show a chunk error) without an open dialog.
      // Preserve Escape for this fallback, before it can dismiss a lower layer.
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
