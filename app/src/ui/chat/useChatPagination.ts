import { useCallback, useEffect, useRef, useState } from "react";
import { convs, msgs as msgsApi } from "../../api";
import { nativeCall, nativeDesktop } from "../../nativeCore";
import { contiguousSeq } from "../../syncCoordinator";
import { fetchForward, getState, prependMessages, setState, upsertMessage } from "../../store";

/** 正在拉取初始历史页的会话（避免 StrictMode 双挂载/快速切换重复请求） */
const historyInflight = new Set<string>();

export function useChatPagination(convId: string, lastSeq: number) {
  const [loadingMore, setLoadingMore] = useState(false);
  const loadingMoreRef = useRef(false);

  // 打开会话 → 拉历史（P1-11：每会话至少一次；实时缓存非空也要拉，按 id 合并不覆盖）
  useEffect(() => {
    if (!convId) return;
    if (getState().historyLoaded[convId] || historyInflight.has(convId)) return;
    historyInflight.add(convId);
    convs
      .messages(convId, { limit: 50 })
      .then((p) => {
        setState((st) => {
          const merged = p.messages.reduce(
            (l, m) => upsertMessage(l, m),
            st.messages[convId] ?? [],
          );
          return {
            messages: { ...st.messages, [convId]: merged },
            hasMore: { ...st.hasMore, [convId]: (merged[0]?.seq ?? 1) > 1 },
            historyLoaded: { ...st.historyLoaded, [convId]: true },
          };
        });
        if (nativeDesktop) {
          const seq = contiguousSeq(getState().messages[convId] ?? []);
          if (seq > 0) void nativeCall("sync", { cursors: { [convId]: seq }, seedOnly: true }).catch(console.warn);
        }
      })
      .catch(console.warn)
      .finally(() => historyInflight.delete(convId));
  }, [convId]);

  const loadMore = useCallback(async (): Promise<number> => {
    if (!convId || loadingMoreRef.current) return 0;
    const first = (getState().messages[convId] ?? [])[0];
    if (!first) return 0;
    loadingMoreRef.current = true;
    setLoadingMore(true);
    try {
      const p = await convs.messages(convId, { before_seq: first.seq, limit: 50 });
      setState((st) => ({
        messages: {
          ...st.messages,
          [convId]: prependMessages(st.messages[convId] ?? [], p.messages),
        },
        hasMore: { ...st.hasMore, [convId]: p.has_more },
      }));
      return p.messages.length;
    } finally {
      loadingMoreRef.current = false;
      setLoadingMore(false);
    }
  }, [convId]);

  const fetchRangeForJump = useCallback(
    async (id: string, seq: number, isStillCurrent: () => boolean): Promise<boolean> => {
      if ((getState().messages[convId] ?? []).some((x) => x.id === id)) return true;
      try {
        let targetSeq = seq;
        if (targetSeq <= 0) {
          const refreshed = await msgsApi.refresh(convId, [id]);
          if (!isStillCurrent()) return false;
          const hit = refreshed.messages.find((x) => x.id === id);
          if (!hit) return false;
          targetSeq = hit.seq;
        }
        // 补到缓存最早一条为止，不留断档；缓存为空或目标晚于缓存最早一条时补到目标/最新
        const cached = (getState().messages[convId] ?? []).filter(
          (x) => !x.id.startsWith("client:"),
        );
        const firstSeq = cached[0]?.seq;
        const stop =
          firstSeq != null && firstSeq > targetSeq
            ? firstSeq
            : Math.max(lastSeq + 1, targetSeq + 1);
        const got = await fetchForward(
          async (after) => {
            if (!isStillCurrent()) return { messages: [], has_more: false };
            return convs.messages(convId, { after_seq: after, limit: 200 });
          },
          Math.max(0, targetSeq - 25),
          stop,
        );
        if (!isStillCurrent()) return false;
        let found = false;
        // P1-11：按 id/seq 合并进现有窗口，不能整体替换（会丢弃实时/乐观消息）
        setState((st) => {
          const merged = got.reduce(
            (l, x) => upsertMessage(l, x),
            st.messages[convId] ?? [],
          );
          found = merged.some((x) => x.id === id);
          return {
            messages: { ...st.messages, [convId]: merged },
            hasMore: { ...st.hasMore, [convId]: (merged[0]?.seq ?? 1) > 1 },
          };
        });
        return found;
      } catch (e) {
        console.warn(e);
        return false;
      }
    },
    [convId, lastSeq],
  );

  return { loadingMore, loadMore, fetchRangeForJump };
}
