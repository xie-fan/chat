import type { BrainEventView } from "./types";

/**
 * 按事件 ID / 序号合并历史快照与实时增量 `BrainEventView[]`：
 * - 避免较晚加入会话时仅有 1 条实时 `brain_event` 就盖掉拉取到的完整历史；
 * - 避免快照之后新到达的实时事件被旧快照丢弃；
 * - 按 `seq` 升序（相同 `seq` 按 `id` 升序）输出去重结果。
 */
export function mergeBrainEvents(
  snapshotEvents?: BrainEventView[] | null,
  liveEvents?: BrainEventView[] | null,
): BrainEventView[] {
  const snap = snapshotEvents ?? [];
  const live = liveEvents ?? [];
  if (snap.length === 0 && live.length === 0) return [];
  const byKey = new Map<string, BrainEventView>();
  const keyOf = (ev: BrainEventView) =>
    ev.id > 0 ? `id:${ev.id}` : `seq:${ev.seq}:${ev.kind}`;
  const seenSeq = new Set<number>();
  const realSeq = new Set<number>();

  for (const ev of snap) {
    byKey.set(keyOf(ev), ev);
    if (Number.isFinite(ev.seq)) seenSeq.add(ev.seq);
    if (ev.id > 0) realSeq.add(ev.seq);
  }
  for (const ev of live) {
    const k = keyOf(ev);
    const prev = byKey.get(k);
    if (prev) {
      byKey.set(k, { ...prev, ...ev });
      continue;
    }
    if (ev.id <= 0 && Number.isFinite(ev.seq) && seenSeq.has(ev.seq)) {
      continue;
    }
    byKey.set(k, ev);
    if (Number.isFinite(ev.seq)) seenSeq.add(ev.seq);
    if (ev.id > 0) realSeq.add(ev.seq);
  }

  // A synthetic entry can arrive before or after the persisted event.
  return Array.from(byKey.values())
    .filter((ev) => ev.id > 0 || !realSeq.has(ev.seq))
    .sort((a, b) => a.seq - b.seq || a.id - b.id);
}
