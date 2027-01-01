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
  const headerRef = useRef<HTMLDivElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const stickBottom = useRef(true);
  const jumpRequest = useRef(0);
  const alignTokenRef = useRef(0);
  const refineTimersRef = useRef<ReturnType<typeof setTimeout>[]>([]);
  const flashTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const jumpingRef = useRef(false);
  const programmaticScrollRef = useRef(false);
  const lastProgrammaticScrollTopRef = useRef<number | null>(null);
  const [scrollMargin, setScrollMargin] = useState(0);
  const scrollMarginRef = useRef(0);
  const prevScrollMarginRef = useRef(0);
  const [flashId, setFlashId] = useState<string | null>(null);
  const [pendingJumpTarget, setPendingJumpTarget] = useState<{
    id: string;
    token: number;
  } | null>(null);

  const displayMsgsRef = useRef(displayMsgs);
  displayMsgsRef.current = displayMsgs;

  const prevConvIdRef = useRef(convId);
  const prevFirstIdRef = useRef<string | null>(displayMsgs[0]?.id ?? null);

  const clearFlashTimer = useCallback(() => {
    if (flashTimerRef.current !== null) {
      clearTimeout(flashTimerRef.current);
      flashTimerRef.current = null;
    }
  }, []);

  const cancelPendingJumpAlign = useCallback(() => {
    alignTokenRef.current++;
    if (refineTimersRef.current.length > 0) {
      for (const t of refineTimersRef.current) clearTimeout(t);
      refineTimersRef.current = [];
    }
  }, []);

  // 作废尚未完成的跳转请求（含慢历史拉取与待消费目标）并取消延迟二次对齐
  const cancelPendingJump = useCallback(() => {
    cancelPendingJumpAlign();
    if (jumpingRef.current) {
      jumpRequest.current++;
      jumpingRef.current = false;
      clearFlashTimer();
      setPendingJumpTarget(null);
      setFlashId(null);
    }
  }, [cancelPendingJumpAlign, clearFlashTimer]);

  const applyProgrammaticScrollTop = useCallback((el: HTMLDivElement, nextTop: number) => {
    const prevTop = el.scrollTop;
    el.scrollTop = nextTop;
    if (el.scrollTop !== prevTop) {
      lastProgrammaticScrollTopRef.current = el.scrollTop;
    }
  }, []);

  const measureScrollMargin = useCallback(() => {
    const scrollEl = scrollRef.current;
    const listEl = listRef.current;
    const headerEl = headerRef.current;
    let next = 0;
    if (scrollEl && listEl) {
      const scrollRect = scrollEl.getBoundingClientRect();
      const listRect = listEl.getBoundingClientRect();
      if (listRect.height > 0 || scrollRect.height > 0 || listRect.top !== scrollRect.top) {
        const delta = Math.round(listRect.top - scrollRect.top + scrollEl.scrollTop);
        if (delta > 0) next = delta;
      }
      if (next === 0 && listEl.offsetTop > 0) {
        next = listEl.offsetTop;
      }
    }
    if (next === 0 && headerEl) {
      const h = Math.round(headerEl.getBoundingClientRect().height || headerEl.offsetHeight || 0);
      if (h > 0) next = h;
    }
    scrollMarginRef.current = next;
    setScrollMargin((prev) => (prev === next ? prev : next));
  }, []);

  const hasMsgs = displayMsgs.length > 0;
  useLayoutEffect(() => {
    measureScrollMargin();
    if (typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(measureScrollMargin);
    if (headerRef.current) ro.observe(headerRef.current);
    if (scrollRef.current) ro.observe(scrollRef.current);
    return () => ro.disconnect();
  }, [convId, loadingMore, hasMore, hasMsgs, measureScrollMargin]);

  const virtualizer = useVirtualizer({
    count: displayMsgs.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => ESTIMATED_ROW_HEIGHT,
    getItemKey: (index) => displayMsgsRef.current[index]?.id ?? index,
    overscan: 8,
    scrollMargin,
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
        applyProgrammaticScrollTop(el, adjustedOffset);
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

  // 兜底监听已挂载行高变化（如 Suspense 懒加载 PersonalAgentTaskBlock/AcpMarkdown 或展开详情后行高增长），
  // 避免首帧 ref 早于 virtualizer._didMount 导致未挂上 ResizeObserver 而出现气泡重叠。
  const observedRowsRef = useRef<Set<HTMLElement>>(new Set());
  const rowObserverRef = useRef<ResizeObserver | null>(null);
  useEffect(() => {
    if (typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver((entries) => {
      for (const entry of entries) {
        const el = entry.target as HTMLElement;
        if (!el.isConnected) {
          ro.unobserve(el);
          observedRowsRef.current.delete(el);
          continue;
        }
        virtualizer.measureElement(el);
      }
    });
    rowObserverRef.current = ro;
    for (const el of observedRowsRef.current) {
      if (el.isConnected) ro.observe(el);
      else observedRowsRef.current.delete(el);
    }
    return () => {
      ro.disconnect();
      rowObserverRef.current = null;
      observedRowsRef.current.clear();
    };
  }, [virtualizer]);

  const measureRow = useCallback(
    (el: HTMLElement | null) => {
      virtualizer.measureElement(el);
      if (el) {
        observedRowsRef.current.add(el);
        rowObserverRef.current?.observe(el);
      } else {
        for (const node of observedRowsRef.current) {
          if (!node.isConnected) {
            rowObserverRef.current?.unobserve(node);
            observedRowsRef.current.delete(node);
          }
        }
      }
    },
    [virtualizer],
  );

  // 会话切换或卸载时复位贴底状态、高亮并清理挂起跳转与延迟对齐定时器
  useEffect(() => {
    stickBottom.current = true;
    jumpingRef.current = false;
    jumpRequest.current++;
    cancelPendingJumpAlign();
    clearFlashTimer();
    lastProgrammaticScrollTopRef.current = null;
    setFlashId(null);
    setPendingJumpTarget(null);
    return () => {
      jumpRequest.current++;
      jumpingRef.current = false;
      cancelPendingJumpAlign();
      clearFlashTimer();
    };
  }, [convId, cancelPendingJumpAlign, clearFlashTimer]);

  // 向上 prepend（loadMore）时按新增行数与顶部提示偏移变化即时补偿 scrollTop，保持当前视口锚点不动
  useLayoutEffect(() => {
    const prevScrollMargin = prevScrollMarginRef.current;
    prevScrollMarginRef.current = scrollMargin;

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
    const marginDelta = scrollMargin - prevScrollMargin;
    if (addedHeight + marginDelta !== 0) {
      const nextTop = Math.max(0, el.scrollTop + addedHeight + marginDelta);
      virtualizer.scrollToOffset(nextTop, { align: "start" });
    }
  }, [convId, displayMsgs, scrollMargin, virtualizer]);

  const totalSize = virtualizer.getTotalSize();

  // 新消息 / 主管步骤条 / 审批条 / 输入态 / 媒体高度变化时贴底（若本来就在底部）
  useLayoutEffect(() => {
    const el = scrollRef.current;
    if (!stickBottom.current || !el) return;
    const target = el.scrollHeight > 0 ? el.scrollHeight : totalSize + scrollMarginRef.current;
    if (target > 0) {
      applyProgrammaticScrollTop(el, target);
    }
  }, [convId, displayMsgs.length, totalSize, scrollMargin, bottomStickKey, applyProgrammaticScrollTop]);

  const scrollToBottom = useCallback(() => {
    stickBottom.current = true;
    cancelPendingJump();
    const el = scrollRef.current;
    if (!el) return;
    const lastIdx = displayMsgsRef.current.length - 1;
    if (lastIdx >= 0) {
      virtualizer.scrollToIndex(lastIdx, { align: "end" });
    }
    const target = el.scrollHeight > 0 ? el.scrollHeight : virtualizer.getTotalSize() + scrollMarginRef.current;
    if (target > 0) {
      applyProgrammaticScrollTop(el, target);
    }
  }, [virtualizer, cancelPendingJump, applyProgrammaticScrollTop]);

  const onScroll = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    if (programmaticScrollRef.current) return;
    const isProgrammaticEcho =
      lastProgrammaticScrollTopRef.current !== null &&
      Math.abs(el.scrollTop - lastProgrammaticScrollTopRef.current) <= 1;
    lastProgrammaticScrollTopRef.current = null;
    if (!isProgrammaticEcho) {
      cancelPendingJump();
    }
    const contentHeight = Math.max(el.scrollHeight, virtualizer.getTotalSize() + scrollMarginRef.current);
    const viewportHeight = el.clientHeight || 600;
    if (!isProgrammaticEcho || !jumpingRef.current) {
      stickBottom.current = contentHeight - el.scrollTop - viewportHeight < 60;
    }
    if (!jumpingRef.current && el.scrollTop < 40 && hasMore && !loadingMore) {
      void onLoadMore();
    }
  }, [hasMore, loadingMore, onLoadMore, virtualizer, cancelPendingJump]);

  // 基于虚拟索引滚动到目标消息并在动态行高测量稳定后按固定消息 ID 做二次对齐；
  // 若期间用户手动滚动，则立即失效，避免把视口拉回。
  const alignToMessage = useCallback(
    (targetId: string, index: number, token: number) => {
      if (token !== jumpRequest.current || index < 0) return;
      cancelPendingJumpAlign();
      const alignToken = alignTokenRef.current;
      virtualizer.scrollToIndex(index, { align: "center" });
      jumpingRef.current = false;
      const refine = () => {
        if (token !== jumpRequest.current || alignToken !== alignTokenRef.current) return;
        const curIdx = displayMsgsRef.current.findIndex((m) => m.id === targetId);
        if (curIdx >= 0) {
          virtualizer.scrollToIndex(curIdx, { align: "center" });
        }
      };
      refineTimersRef.current = [setTimeout(refine, 60), setTimeout(refine, 240)];
    },
    [virtualizer, cancelPendingJumpAlign],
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
      cancelPendingJumpAlign();
      clearFlashTimer();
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

      flashTimerRef.current = setTimeout(() => {
        flashTimerRef.current = null;
        if (token === jumpRequest.current) setFlashId(null);
      }, 2600);
    },
    [fetchRangeForJump, alignToMessage, cancelPendingJumpAlign, clearFlashTimer],
  );

  return {
    scrollRef,
    headerRef,
    listRef,
    virtualizer,
    measureRow,
    totalSize,
    scrollMargin,
    flashId,
    onScroll,
    scrollToBottom,
    jumpToMessage,
  };
}
