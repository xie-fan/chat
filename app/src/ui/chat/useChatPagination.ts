import { useCallback, useEffect, useRef, useState } from "react";
import { convs, msgs as msgsApi, session } from "../../api";
import { nativeCall, nativeDesktop } from "../../nativeCore";
import { contiguousSeq } from "../../syncCoordinator";
import {
  fetchForward,
  getState,
  prependMessages,
  setState,
  upsertMessage,
  useAppSelector,
} from "../../store";

/** 正在拉取初始历史页的会话（按 session() 代次隔离，避免 StrictMode 双挂载/重连重复请求与跨账号阻挡） */
const historyInflight = new Set<string>();

export function useChatPagination(convId: string, lastSeq: number) {
  const wsReady = useAppSelector((s) => s.wsReady);
  const meId = useAppSelector((s) => s.me?.id ?? null);
  const convIdRef = useRef(convId);
  convIdRef.current = convId;
  const loadMoreGenRef = useRef(0);
  const [loadingMore, setLoadingMore] = useState(false);
  const loadingMoreRef = useRef(false);

  useEffect(() => {
    loadMoreGenRef.current += 1;
    if (loadingMoreRef.current) {
      loadingMoreRef.current = false;
      setLoadingMore(false);
    }
  }, [convId, meId]);

  // 打开会话 → 拉历史（P1-11：每会话至少一次；实时缓存非空也要拉，按 id 合并不覆盖）
  // 断线失败后 historyLoaded 保持未置位，wsReady 恢复或切换账号后自动重新补拉
  useEffect(() => {
    if (!convId) return;
    const sess = session();
    const inflightKey = `${sess}:${convId}`;
    if (getState().historyLoaded[convId] || historyInflight.has(inflightKey)) return;
    historyInflight.add(inflightKey);
    convs
      .messages(convId, { limit: 50 })
      .then((p) => {
        if (sess !== session()) return;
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
        if (nativeDesktop && sess === session()) {
          const seq = contiguousSeq(getState().messages[convId] ?? []);
          if (seq > 0) void nativeCall("sync", { cursors: { [convId]: seq }, seedOnly: true }).catch(console.warn);
        }
      })
      .catch(console.warn)
      .finally(() => historyInflight.delete(inflightKey));
  }, [convId, wsReady, meId]);

  const loadMore = useCallback(async (): Promise<number> => {
    const targetConv = convIdRef.current;
    const sess = session();
    if (!targetConv || loadingMoreRef.current) return 0;
    const first = (getState().messages[targetConv] ?? [])[0];
    if (!first) return 0;
    const gen = ++loadMoreGenRef.current;
    loadingMoreRef.current = true;
    setLoadingMore(true);
    try {
      const p = await convs.messages(targetConv, { before_seq: first.seq, limit: 50 });
      if (gen !== loadMoreGenRef.current || targetConv !== convIdRef.current || sess !== session()) {
        return 0;
      }
      setState((st) => ({
        messages: {
          ...st.messages,
          [targetConv]: prependMessages(st.messages[targetConv] ?? [], p.messages),
        },
        hasMore: { ...st.hasMore, [targetConv]: p.has_more },
      }));
      return p.messages.length;
    } finally {
      if (gen === loadMoreGenRef.current) {
        loadingMoreRef.current = false;
        setLoadingMore(false);
      }
    }
  }, [convId]);

  const fetchRangeForJump = useCallback(
    async (id: string, seq: number, isStillCurrent: () => boolean): Promise<boolean> => {
      const targetConv = convIdRef.current;
      const sess = session();
      if (!targetConv) return false;
      const stillValid = () =>
        isStillCurrent() && targetConv === convIdRef.current && sess === session();
      if ((getState().messages[targetConv] ?? []).some((x) => x.id === id)) return true;
      try {
        let targetSeq = seq;
        if (targetSeq <= 0) {
          const refreshed = await msgsApi.refresh(targetConv, [id]);
          if (!stillValid()) return false;
          const hit = refreshed.messages.find((x) => x.id === id);
          if (!hit) return false;
          targetSeq = hit.seq;
        }
        // 补到缓存最早一条为止，不留断档；缓存为空或目标晚于缓存最早一条时补到目标/最新
        const cached = (getState().messages[targetConv] ?? []).filter(
          (x) => !x.id.startsWith("client:"),
        );
        const firstSeq = cached[0]?.seq;
        const stop =
          firstSeq != null && firstSeq > targetSeq
            ? firstSeq
            : Math.max(lastSeq + 1, targetSeq + 1);
        const got = await fetchForward(
          async (after) => {
            if (!stillValid()) return { messages: [], has_more: false };
            return convs.messages(targetConv, { after_seq: after, limit: 200 });
          },
          Math.max(0, targetSeq - 25),
          stop,
        );
        if (!stillValid()) return false;
        let found = false;
        // P1-11：按 id/seq 合并进现有窗口，不能整体替换（会丢弃实时/乐观消息）
        setState((st) => {
          const merged = got.reduce(
            (l, x) => upsertMessage(l, x),
            st.messages[targetConv] ?? [],
          );
          found = merged.some((x) => x.id === id);
          return {
            messages: { ...st.messages, [targetConv]: merged },
            hasMore: { ...st.hasMore, [targetConv]: (merged[0]?.seq ?? 1) > 1 },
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
