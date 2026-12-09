import type {
  AcpHost,
  BrainEventView,
  BrainRunDetailView,
  BrainRunView,
  MessageView,
  SupervisorActivityState,
  SupervisorView,
} from "../../types";
import { brainEventKindLabel, fmtElapsedMs, hostRoleRank } from "./supervisorMeta";

export interface NormalizedExecutionStep {
  key: string;
  kind: string;
  kindLabel: string;
  label: string;
  detail?: string;
  isError: boolean;
  tsMs: number | null;
  clock: string;
  deltaLabel: string;
}

export function fmtStepClock(tsMs: number | null): string {
  if (tsMs === null || !Number.isFinite(tsMs)) return "";
  const d = new Date(tsMs);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

export function brainEventTsMs(ev: {
  created_at?: string;
  payload?: Record<string, unknown>;
}): number | null {
  const rawTs = ev.payload?.ts;
  if (typeof rawTs === "number" && Number.isFinite(rawTs)) return rawTs;
  if (ev.created_at) {
    const parsed = Date.parse(ev.created_at);
    if (Number.isFinite(parsed)) return parsed;
  }
  return null;
}

function phaseToKind(phase: string, isError?: boolean): string {
  if (isError || phase === "error") return "error";
  if (phase === "thinking") return "thought";
  if (phase === "tool" || phase === "tool_call") return "tool_call";
  return "step";
}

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

  for (const ev of snap) {
    byKey.set(keyOf(ev), ev);
    if (Number.isFinite(ev.seq)) seenSeq.add(ev.seq);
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
  }

  return Array.from(byKey.values()).sort((a, b) =>
    a.seq !== b.seq ? a.seq - b.seq : a.id - b.id,
  );
}

/**
 * 合并当前会话拉取的历史轮次快照与实时推送的 `brainRuns` / `brainEvents`，
 * 确保每个轮次的 `events` 同时包含历史快照与实时增量，不被任一方覆盖。
 */
export function mergeBrainRunsWithLiveEvents(opts: {
  convId: string;
  convRuns: BrainRunDetailView[];
  liveRuns: BrainRunView[];
  liveEventsByRun: Record<string, BrainEventView[]>;
  localSupervisorBotId?: string | null;
}): BrainRunDetailView[] {
  const map = new Map<string, BrainRunDetailView>();
  for (const r of opts.convRuns) {
    if (r.conversation_id !== opts.convId) continue;
    map.set(r.id, {
      ...r,
      events: mergeBrainEvents(r.events, opts.liveEventsByRun[r.id]),
    });
  }
  for (const r of opts.liveRuns) {
    if (r.conversation_id !== opts.convId) continue;
    const prev = map.get(r.id);
    map.set(r.id, {
      ...prev,
      ...r,
      supervisor_bot_id:
        r.supervisor_bot_id ?? prev?.supervisor_bot_id ?? opts.localSupervisorBotId ?? undefined,
      events: mergeBrainEvents(prev?.events, opts.liveEventsByRun[r.id]),
    });
  }
  return Array.from(map.values()).sort(
    (a, b) => Date.parse(a.started_at) - Date.parse(b.started_at),
  );
}

/**
 * 仅在远端历史接口明确返回 `host_online === true` 且包含 `runs` 数组时提取结果；
 * 当服务端返回 `200 { host_online: false, runs: [] }` 时返回 `null`，避免清空已缓存的步骤卡。
 */
export function extractRemoteBrainHistoryRuns(
  res: { host_online?: boolean; runs?: BrainRunDetailView[] } | null | undefined,
): BrainRunDetailView[] | null {
  if (!res || res.host_online !== true || !Array.isArray(res.runs)) return null;
  return res.runs;
}

/**
 * 将持久化的 `BrainEventView[]` 与实时 `SupervisorActivityState[]` 归一化为单一真相的步骤列表：
 * - 连续的 `thought` 增量块合并为一条可读的思考记录（避免逐 token 碎片刷屏）；
 * - 隐藏与 `run.final_text` 重复的 `final_text` 事件；
 * - 若远端/实时态尚无持久化事件，则无缝使用 `liveTrail` / `activeActivity`；
 * - 若有持久化事件且当前仍在运行，补充最新的未落库实时步骤（如思考摘要）。
 */
export function buildNormalizedSteps(opts: {
  run?: BrainRunDetailView | null;
  events?: BrainEventView[] | null;
  liveTrail?: SupervisorActivityState[] | null;
  activeActivity?: SupervisorActivityState | null;
  /** 仅当该轮最终结果已由对应的聊天消息气泡展示时，才对 final_text 去重 */
  hasReplyMessage?: boolean;
}): NormalizedExecutionStep[] {
  const run = opts.run ?? null;
  const rawEvents = mergeBrainEvents(run?.events, opts.events);
  const liveTrail = opts.liveTrail ?? [];
  const activeActivity = opts.activeActivity ?? null;
  const hasReplyMessage = Boolean(opts.hasReplyMessage);
  const trimmedFinal = (run?.final_text ?? "").trim();

  type RawStep = {
    key: string;
    kind: string;
    label: string;
    detail?: string;
    isError: boolean;
    tsMs: number | null;
  };

  const items: RawStep[] = [];

  if (rawEvents.length > 0) {
    const sorted = [...rawEvents].sort((a, b) => a.seq - b.seq);
    for (const ev of sorted) {
      if (ev.kind === "final_text") {
        const evText = String(ev.payload?.text ?? "").trim();
        if (!evText) continue;
        if (hasReplyMessage && trimmedFinal && evText === trimmedFinal) continue;
      }
      const tsMs = brainEventTsMs(ev);
      if (ev.kind === "thought") {
        const chunk = String(ev.payload?.text ?? "");
        if (!chunk.trim()) continue;
        const prev = items[items.length - 1];
        if (prev && prev.kind === "thought") {
          const combined = `${prev.detail ?? ""}${chunk}`;
          prev.label = "思考过程";
          prev.detail = combined.slice(0, 1200);
          if (tsMs !== null) prev.tsMs = tsMs;
        } else {
          items.push({
            key: `ev-${ev.id}-${ev.seq}`,
            kind: "thought",
            label: "思考过程",
            detail: chunk.slice(0, 1200),
            isError: false,
            tsMs,
          });
        }
        continue;
      }
      const fullText = String(
        ev.payload?.label ??
          ev.payload?.tool ??
          ev.payload?.error ??
          ev.payload?.text ??
          JSON.stringify(ev.payload),
      ).trim();
      const mainText = fullText.slice(0, 260);
      if (!mainText) continue;
      const rawDetail =
        typeof ev.payload?.detail === "string" ? ev.payload.detail.trim() : "";
      const detail =
        rawDetail && rawDetail !== mainText
          ? rawDetail.slice(0, 320)
          : ev.kind === "final_text" && fullText.length > 260
            ? fullText.slice(0, 1200)
            : undefined;
      items.push({
        key: `ev-${ev.id}-${ev.seq}`,
        kind: ev.kind,
        label: mainText,
        detail,
        isError: ev.kind === "error" || Boolean(ev.payload?.is_error),
        tsMs,
      });
    }
  } else if (liveTrail.length > 0) {
    liveTrail.forEach((step, idx) => {
      const label = step.label.trim();
      if (!label) return;
      const detail = step.detail?.trim() || undefined;
      items.push({
        key: `live-${step.run_id}-${idx}-${step.ts}`,
        kind: phaseToKind(step.phase, step.is_error),
        label,
        detail: detail && detail !== label ? detail.slice(0, 320) : undefined,
        isError: Boolean(step.is_error || step.phase === "error"),
        tsMs: Number.isFinite(step.ts) ? step.ts : null,
      });
    });
  }

  // 若该轮未对应聊天回复消息（如不发消息的定时巡检），确保展开后能看到最终结果
  if (!hasReplyMessage && trimmedFinal) {
    const finalPrefix = trimmedFinal.slice(0, 260);
    const hasFinalStep = items.some(
      (it) => it.kind === "final_text" && it.label === finalPrefix,
    );
    if (!hasFinalStep) {
      const endMs = run?.finished_at ? Date.parse(run.finished_at) : NaN;
      items.push({
        key: `final-${run?.id ?? "run"}`,
        kind: "final_text",
        label: finalPrefix,
        detail: trimmedFinal.length > 260 ? trimmedFinal.slice(0, 1200) : undefined,
        isError: false,
        tsMs: Number.isFinite(endMs) ? endMs : null,
      });
    }
  }

  // 若当前仍有实时活动且尚未体现在最后一条步骤中（例如未落库的思考片段），补充为最新步骤
  if (
    activeActivity &&
    activeActivity.phase !== "idle" &&
    activeActivity.phase !== "done" &&
    activeActivity.label.trim()
  ) {
    const actLabel = activeActivity.label.trim();
    const actDetail = activeActivity.detail?.trim() || undefined;
    const actErr = Boolean(activeActivity.is_error || activeActivity.phase === "error");
    const last = items[items.length - 1];
    const dupLast =
      last &&
      last.label === actLabel &&
      (last.detail ?? "") === (actDetail ?? "") &&
      last.isError === actErr;
    if (!dupLast) {
      items.push({
        key: `act-${activeActivity.run_id}-${activeActivity.ts}`,
        kind: phaseToKind(activeActivity.phase, activeActivity.is_error),
        label: actLabel,
        detail: actDetail && actDetail !== actLabel ? actDetail.slice(0, 320) : undefined,
        isError: actErr,
        tsMs: Number.isFinite(activeActivity.ts) ? activeActivity.ts : null,
      });
    }
  }

  return items.map((item, idx) => {
    const prevTs = idx > 0 ? items[idx - 1].tsMs : null;
    const deltaLabel =
      item.tsMs !== null && prevTs !== null && item.tsMs > prevTs
        ? `+${fmtElapsedMs(item.tsMs - prevTs)}`
        : "";
    return {
      ...item,
      kindLabel: brainEventKindLabel(item.kind),
      clock: fmtStepClock(item.tsMs),
      deltaLabel,
    };
  });
}

export interface MatchedBrainRuns {
  /** 挂在主管回复消息上方的已完成/失败轮次（key = message.id） */
  beforeMessage: Record<string, BrainRunDetailView[]>;
  /** 无主管回复但有触发消息时，挂在触发消息下方的轮次（key = message.id） */
  afterMessage: Record<string, BrainRunDetailView[]>;
  /** 无法关联到任何消息、且非运行中的尾部轮次 */
  trailing: BrainRunDetailView[];
}

/**
 * 将已结束（completed / failed / cancelled）的主管执行轮次锚定到聊天消息流中，
 * 确保聊天窗口内联展示为唯一真相，不再需要单独的「主管推理界面」。
 */
export function matchBrainRunsToMessages(
  runs: BrainRunDetailView[],
  messages: MessageView[],
  supervisorBotIds: Set<string>,
  activeRunId?: string | null,
): MatchedBrainRuns {
  const beforeMessage: Record<string, BrainRunDetailView[]> = {};
  const afterMessage: Record<string, BrainRunDetailView[]> = {};
  const trailing: BrainRunDetailView[] = [];

  const settled = runs
    .filter((r) => r.status !== "running" && r.status !== "pending" && r.id !== activeRunId)
    .sort((a, b) => Date.parse(a.started_at) - Date.parse(b.started_at));

  if (settled.length === 0) {
    return { beforeMessage, afterMessage, trailing };
  }

  const claimedSupMsgIds = new Set<string>();
  const isSupMessage = (m: MessageView) =>
    supervisorBotIds.has(m.sender_id) && m.kind !== "supervisor_approval";
  const matchesRunSupervisor = (m: MessageView, run: BrainRunDetailView) => {
    if (!isSupMessage(m)) return false;
    if (run.supervisor_bot_id && m.sender_id !== run.supervisor_bot_id) return false;
    return true;
  };

  for (let i = 0; i < settled.length; i++) {
    const run = settled[i];
    let nextRunStartMs = Number.POSITIVE_INFINITY;
    for (let j = i + 1; j < settled.length; j++) {
      const cand = settled[j];
      if (
        run.supervisor_bot_id &&
        cand.supervisor_bot_id &&
        cand.supervisor_bot_id !== run.supervisor_bot_id
      ) {
        continue;
      }
      const candStart = Date.parse(cand.started_at);
      if (Number.isFinite(candStart)) {
        nextRunStartMs = candStart;
        break;
      }
    }
    const runStartMs = Date.parse(run.started_at);
    const runEndMs = run.finished_at ? Date.parse(run.finished_at) : runStartMs;
    const trimmedFinal = (run.final_text ?? "").trim();

    let targetSupMsg: MessageView | undefined;

    // 1. 精确匹配 reply_to_id === source_server_msg_id（群聊多主管场景下同时核对主管身份）
    if (run.source_server_msg_id) {
      targetSupMsg = messages.find(
        (m) =>
          !claimedSupMsgIds.has(m.id) &&
          matchesRunSupervisor(m, run) &&
          m.reply_to_id === run.source_server_msg_id,
      );
    }

    // 2. 匹配正文内容（final_text 与消息正文一致或为其前缀）
    if (!targetSupMsg && trimmedFinal) {
      const prefix = trimmedFinal.slice(0, 80);
      targetSupMsg = messages.find((m) => {
        if (claimedSupMsgIds.has(m.id) || !matchesRunSupervisor(m, run)) return false;
        const c = (m.content ?? "").trim();
        if (!c) return false;
        const mMs = Date.parse(m.created_at);
        if (Number.isFinite(runStartMs) && Number.isFinite(mMs) && mMs < runStartMs - 10_000) {
          return false;
        }
        return c === trimmedFinal || c.startsWith(prefix) || trimmedFinal.startsWith(c.slice(0, 80));
      });
    }

    // 3. 时间窗口匹配：落在该轮开始后、同一主管下一轮开始前（且在结束 +120s 内）的首条主管回复
    if (!targetSupMsg && Number.isFinite(runStartMs)) {
      const upper = Math.min(
        nextRunStartMs,
        (Number.isFinite(runEndMs) ? runEndMs : runStartMs) + 120_000,
      );
      targetSupMsg = messages.find((m) => {
        if (claimedSupMsgIds.has(m.id) || !matchesRunSupervisor(m, run)) return false;
        const mMs = Date.parse(m.created_at);
        return Number.isFinite(mMs) && mMs >= runStartMs - 2_000 && mMs <= upper;
      });
    }

    if (targetSupMsg) {
      claimedSupMsgIds.add(targetSupMsg.id);
      (beforeMessage[targetSupMsg.id] ??= []).push(run);
      continue;
    }

    // 4. 无回复消息（例如已取消或静默触发）：锚定在触发用户消息之后
    if (run.source_server_msg_id || run.source_client_msg_id) {
      const triggerMsg = messages.find(
        (m) =>
          (run.source_server_msg_id && m.id === run.source_server_msg_id) ||
          (run.source_client_msg_id && m.client_msg_id === run.source_client_msg_id),
      );
      if (triggerMsg) {
        (afterMessage[triggerMsg.id] ??= []).push(run);
        continue;
      }
    }

    // 5. 兜底：无匹配回复消息且无触发消息（例如静默定时巡检），全部保留在尾部供回看
    if (
      (run.events?.length ?? 0) > 0 ||
      Boolean(run.error_text) ||
      Boolean(trimmedFinal) ||
      run.trigger_kind !== "chat_message"
    ) {
      trailing.push(run);
    }
  }

  return { beforeMessage, afterMessage, trailing };
}

/**
 * 确认紧邻匹配的聊天气泡确实展示了该轮的 `final_text` 结论，
 * 避免主管先用 `post_message` 发「正在检查」进度消息、最终另有结论时把结论误去重。
 */
export function replyDisplaysFinalText(
  replyMsg: Pick<MessageView, "content" | "deleted_at"> | null | undefined,
  finalText?: string | null,
): boolean {
  const trimmedFinal = (finalText ?? "").trim();
  if (!trimmedFinal || !replyMsg || replyMsg.deleted_at) return false;
  const content = (replyMsg.content ?? "").trim();
  if (!content) return false;
  return content === trimmedFinal || content.includes(trimmedFinal);
}

/**
 * 按主管维度增量合并刷新到的脑轮次历史：
 * 只替换本次成功拉取的主管（`refreshedBotIds`）对应的缓存，
 * 离线或请求失败的主管已缓存的历史步骤卡保持不变。
 */
export function mergeRefreshedBrainRuns(
  existing: BrainRunDetailView[],
  fetched: BrainRunDetailView[],
  refreshedBotIds: Set<string>,
  convId: string,
): BrainRunDetailView[] {
  if (refreshedBotIds.size === 0) return existing;
  const dedup = new Map<string, BrainRunDetailView>();
  for (const r of existing) {
    if (r.conversation_id !== convId) continue;
    if (!r.supervisor_bot_id || !refreshedBotIds.has(r.supervisor_bot_id)) {
      dedup.set(r.id, r);
    }
  }
  for (const r of fetched) {
    if (r.conversation_id === convId) {
      dedup.set(r.id, r);
    }
  }
  return Array.from(dedup.values());
}

export interface ResolvedLiveRunSupervisor {
  botUserId: string | null;
  supervisor: SupervisorView | null;
  hostId: string | null;
  displayName: string;
  canCancel: boolean;
}

/**
 * 为实时步骤条和停止操作解析当前 run 所属的主管：
 * 在多主管群聊中优先按 `activity.supervisor_bot_id` / `run.supervisor_bot_id` 定位，
 * 仅在完全缺少 bot 标识时才回退到群内默认主管。
 */
export function resolveLiveRunSupervisor(opts: {
  activity?: SupervisorActivityState | null;
  activeRun?: BrainRunDetailView | null;
  convSupervisors: SupervisorView[];
  allSupervisors: SupervisorView[];
  acpHosts: AcpHost[];
  members?: Array<{ user: { id: string; display_name: string } }>;
  fallbackSupervisor?: SupervisorView | null;
  fallbackHostId?: string | null;
  fallbackDisplayName: string;
  isLocalHost: (hostId: string | null | undefined) => boolean;
}): ResolvedLiveRunSupervisor {
  const explicitBotId =
    opts.activity?.supervisor_bot_id?.trim() ||
    opts.activeRun?.supervisor_bot_id?.trim() ||
    null;

  if (explicitBotId) {
    const sup =
      opts.convSupervisors.find((x) => x.bot_user_id === explicitBotId) ??
      opts.allSupervisors.find((x) => x.bot_user_id === explicitBotId) ??
      null;
    const hostId =
      sup?.host_id ??
      opts.acpHosts.find((h) => h.supervisor?.bot_user_id === explicitBotId)?.id ??
      null;
    const displayName =
      sup?.display_name ??
      opts.members?.find((m) => m.user.id === explicitBotId)?.user.display_name ??
      opts.fallbackDisplayName;
    const canCancel = Boolean(
      (hostId && opts.isLocalHost(hostId)) ||
        (sup && sup.host_online && hostRoleRank(sup.my_role) >= 2),
    );
    return {
      botUserId: explicitBotId,
      supervisor: sup,
      hostId,
      displayName,
      canCancel,
    };
  }

  const fallbackSup = opts.fallbackSupervisor ?? null;
  const fallbackHostId = fallbackSup?.host_id ?? opts.fallbackHostId ?? null;
  const canCancel = Boolean(
    fallbackSup &&
      (opts.isLocalHost(fallbackHostId) ||
        (fallbackSup.host_online && hostRoleRank(fallbackSup.my_role) >= 2)),
  );
  return {
    botUserId: fallbackSup?.bot_user_id ?? null,
    supervisor: fallbackSup,
    hostId: fallbackHostId,
    displayName: fallbackSup?.display_name ?? opts.fallbackDisplayName,
    canCancel,
  };
}

