import { useVirtualizer } from "@tanstack/react-virtual";
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { MessageView } from "../../types";

export const ESTIMATED_ROW_HEIGHT = 68;

interface UseTimelineScrollOptions {
  convId: string;
  displayMsgs: MessageView[];
  hasMore: boolean;
  loadingMore: boolean;
  onLoadMore: () => Promise<number>;
  fetchRangeForJump: (id: string, seq: number, isStillCurrent: () => boolean) => Promise<boolean>;
  bottomStickKey: string;
}

export function useTimelineScroll({
  convId,
  displayMsgs,
  hasMore,
  loadingMore,
  onLoadMore,
  fetchRangeForJump,
  bottomStickKey,
}: UseTimelineScrollOptions) {
  const scrollRef = useRef<HTMLDivElement>(null);
  const stickBottom = useRef(true);
  const jumpRequest = useRef(0);
  const jumpingRef = useRef(false);
  const programmaticScrollRef = useRef(false);
  const [flashId, setFlashId] = useState<string | null>(null);
  const [pendingJumpTarget, setPendingJumpTarget] = useState<{
    id: string;
    token: number;
  } | null>(null);

  const displayMsgsRef = useRef(displayMsgs);
  displayMsgsRef.current = displayMsgs;

  const prevConvIdRef = useRef(convId);
  const prevFirstIdRef = useRef<string | null>(displayMsgs[0]?.id ?? null);

  const virtualizer = useVirtualizer({
    count: displayMsgs.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => ESTIMATED_ROW_HEIGHT,
    getItemKey: (index) => displayMsgsRef.current[index]?.id ?? index,
    overscan: 8,
    useFlushSync: false,
    initialRect: { width: 800, height: 600 },
    measureElement: (el) => {
      const h = el.getBoundingClientRect().height;
      return h > 0 ? h : ESTIMATED_ROW_HEIGHT;
    },
    scrollToFn: (offset, options, instance) => {
      const el = instance.scrollElement;
      if (!el) return;
      programmaticScrollRef.current = true;
      try {
        const adjustedOffset = Math.max(0, offset + (options.adjustments ?? 0));
        el.scrollTop = adjustedOffset;
        el.dispatchEvent(new Event("scroll"));
      } finally {
        programmaticScrollRef.current = false;
      }
    },
    observeElementRect: (instance, cb) => {
      const el = instance.scrollElement;
      if (!el) return;
      const notify = () => {
        const rect = el.getBoundingClientRect();
        const height = rect.height || el.clientHeight || 600;
        const width = rect.width || el.clientWidth || 800;
        cb({ width, height });
      };
      notify();
      if (typeof ResizeObserver === "undefined") return;
      const ro = new ResizeObserver(notify);
      ro.observe(el);
      return () => ro.disconnect();
    },
  });

  // 向上翻页并测量上方行高时自动补偿 scrollOffset，防止可见消息跳动；
  // 贴底态（stickBottom）由底部贴合逻辑统一保持，避免图片加载时闪烁。
  virtualizer.shouldAdjustScrollPositionOnItemSizeChange = (item, _delta, instance) =>
    !stickBottom.current && item.start < (instance.scrollOffset ?? 0);

  // 会话切换时复位贴底状态与闪烁高亮
  useEffect(() => {
    stickBottom.current = true;
    jumpingRef.current = false;
    jumpRequest.current++;
    setFlashId(null);
    setPendingJumpTarget(null);
  }, [convId]);

  // 向上 prepend（loadMore）时按新增行数即时补偿 scrollTop，保持当前视口锚点不动
  useLayoutEffect(() => {
    if (prevConvIdRef.current !== convId) {
      prevConvIdRef.current = convId;
      prevFirstIdRef.current = displayMsgs[0]?.id ?? null;
      return;
    }

    const prevFirstId = prevFirstIdRef.current;
    const nextFirstId = displayMsgs[0]?.id ?? null;
    prevFirstIdRef.current = nextFirstId;

    if (jumpingRef.current) return;
    if (!prevFirstId || !nextFirstId || prevFirstId === nextFirstId) return;
    const prependedCount = displayMsgs.findIndex((m) => m.id === prevFirstId);
    if (prependedCount <= 0) return;

    const el = scrollRef.current;
    if (!el) return;

    let addedHeight = 0;
    for (let i = 0; i < prependedCount; i++) {
      addedHeight += virtualizer.measurementsCache[i]?.size ?? ESTIMATED_ROW_HEIGHT;
    }
    if (addedHeight > 0) {
      const nextTop = el.scrollTop + addedHeight;
      virtualizer.scrollToOffset(nextTop, { align: "start" });
    }
  }, [convId, displayMsgs, virtualizer]);

  const totalSize = virtualizer.getTotalSize();

  // 新消息 / 主管步骤条 / 审批条 / 输入态 / 媒体高度变化时贴底（若本来就在底部）
  useLayoutEffect(() => {
    const el = scrollRef.current;
    if (!stickBottom.current || !el) return;
    const target = el.scrollHeight > 0 ? el.scrollHeight : totalSize;
    if (target > 0) {
      el.scrollTop = target;
    }
  }, [convId, displayMsgs.length, totalSize, bottomStickKey]);

  const scrollToBottom = useCallback(() => {
    stickBottom.current = true;
    const el = scrollRef.current;
    if (!el) return;
    const lastIdx = displayMsgsRef.current.length - 1;
    if (lastIdx >= 0) {
      virtualizer.scrollToIndex(lastIdx, { align: "end" });
    }
    const target = el.scrollHeight > 0 ? el.scrollHeight : virtualizer.getTotalSize();
    if (target > 0) {
      el.scrollTop = target;
    }
  }, [virtualizer]);

  const onScroll = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    if (programmaticScrollRef.current) return;
    const contentHeight = Math.max(el.scrollHeight, virtualizer.getTotalSize());
    const viewportHeight = el.clientHeight || 600;
    stickBottom.current = contentHeight - el.scrollTop - viewportHeight < 60;
    if (el.scrollTop < 40 && hasMore && !loadingMore) {
      void onLoadMore();
    }
  }, [hasMore, loadingMore, onLoadMore, virtualizer]);

  // 基于虚拟索引滚动到目标消息并在动态行高测量稳定后按固定消息 ID 做二次对齐
  const alignToMessage = useCallback(
    (targetId: string, index: number, token: number) => {
      if (token !== jumpRequest.current || index < 0) return;
      virtualizer.scrollToIndex(index, { align: "center" });
      jumpingRef.current = false;
      const refine = () => {
        if (token !== jumpRequest.current) return;
        const curIdx = displayMsgsRef.current.findIndex((m) => m.id === targetId);
        if (curIdx >= 0) {
          virtualizer.scrollToIndex(curIdx, { align: "center" });
        }
      };
      setTimeout(refine, 60);
      setTimeout(refine, 240);
    },
    [virtualizer],
  );

  // 当 fetchRangeForJump 把目标消息合入 displayMsgs 后，消费待定位目标
  useEffect(() => {
    if (!pendingJumpTarget) return;
    const { id, token } = pendingJumpTarget;
    if (token !== jumpRequest.current) {
      setPendingJumpTarget(null);
      return;
    }
    const idx = displayMsgs.findIndex((m) => m.id === id);
    if (idx < 0) return;
    setPendingJumpTarget(null);
    alignToMessage(id, idx, token);
  }, [displayMsgs, pendingJumpTarget, alignToMessage]);

  const jumpToMessage = useCallback(
    async (id: string, seq: number) => {
      const token = ++jumpRequest.current;
      stickBottom.current = false;
      jumpingRef.current = true;
      setPendingJumpTarget(null);
      setFlashId(id);

      const found = await fetchRangeForJump(id, seq, () => token === jumpRequest.current);
      if (token !== jumpRequest.current) return;

      const idx = displayMsgsRef.current.findIndex((m) => m.id === id);
      if (idx >= 0) {
        alignToMessage(id, idx, token);
      } else if (found) {
        setPendingJumpTarget({ id, token });
      } else {
        jumpingRef.current = false;
        setPendingJumpTarget(null);
        setFlashId(null);
        return;
      }

      setTimeout(() => {
        if (token === jumpRequest.current) setFlashId(null);
      }, 2600);
    },
    [fetchRangeForJump, alignToMessage],
  );

  return {
    scrollRef,
    virtualizer,
    totalSize,
    flashId,
    onScroll,
    scrollToBottom,
    jumpToMessage,
  };
}
