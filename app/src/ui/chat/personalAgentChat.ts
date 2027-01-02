import { ApiError, convs, msgs, personalAgentApi, session } from "../../api";
import { newClientId } from "../../clientId";
import { nativeDesktop, whileActive } from "../../nativeCore";
import { applyRefreshed, applySyncMessages, getState, pushToast, setState } from "../../store";
import { contiguousSeq } from "../../syncCoordinator";
import type { AiBatchContext, AiContext, MessageView } from "../../types";
import {
  discardOutboxBatch,
  getOutboxBatchItems,
  holdOutboxBatch,
  refreshPersonalAgent,
} from "../../ws";

/** 与 server/src/model.rs MAX_AI_BATCH_COUNT 保持一致 */
export const MAX_PERSONAL_AGENT_BATCH_COUNT = 20;

export interface PlannedSendItem {
  content: string;
  replyTo?: MessageView;
  aiContext?: AiContext | null;
}

export type ComposeSendPlan =
  | { ok: true; batchId?: string; items: PlannedSendItem[] }
  | { ok: false; error: string };

/**
 * 规划一次发送的逐项负载：
 * - 仅在当前用户已启用的个人 Agent 私聊且附件数 > 1 时附带同一 `ai_context.batch={id,index,count}`（0 起，UUID）；
 * - 仅末项携带文字要求与回复目标；单附件、纯文字、普通私聊/群聊保持原行为不变；
 * - 超过服务端单批上限（20）时在上传前直接拦截，避免浪费上传回合。
 */
export function planComposeSend(params: {
  isPersonalAgentActiveDm: boolean;
  fileCount: number;
  text: string;
  replyTo?: MessageView;
  aiContext?: AiContext | null;
  newBatchId?: () => string;
}): ComposeSendPlan {
  const { isPersonalAgentActiveDm, fileCount, text, replyTo, aiContext } = params;
  if (fileCount <= 0) {
    return {
      ok: true,
      items: text ? [{ content: text, replyTo, aiContext }] : [],
    };
  }
  if (isPersonalAgentActiveDm && fileCount > MAX_PERSONAL_AGENT_BATCH_COUNT) {
    return {
      ok: false,
      error: `单次组合发送最多支持 ${MAX_PERSONAL_AGENT_BATCH_COUNT} 个附件，请移除多余附件后重试`,
    };
  }
  const useBatch = isPersonalAgentActiveDm && fileCount > 1;
  const batchId = useBatch ? (params.newBatchId ?? newClientId)() : undefined;
  const items: PlannedSendItem[] = [];
  for (let i = 0; i < fileCount; i++) {
    const last = i === fileCount - 1;
    const batch: AiBatchContext | undefined = batchId
      ? { id: batchId, index: i, count: fileCount }
      : undefined;
    const itemAiContext: AiContext | null | undefined = batch
      ? last && aiContext
        ? { ...aiContext, batch }
        : { batch }
      : last
        ? aiContext
        : undefined;
    items.push({
      content: last ? text : "",
      replyTo: last ? replyTo : undefined,
      aiContext: itemAiContext,
    });
  }
  return { ok: true, batchId, items };
}

const cancellingBatches = new Set<string>();
const retryingInputs = new Set<string>();

export function clearMessageRetryMarker(convId: string, messageId: string): void {
  setState((cur) => {
    const list = cur.messages[convId];
    const hasInList = list?.some((m) => m.id === messageId && Boolean(m.personal_agent_retry_input_id));
    const hasInConv = cur.conversations.some(
      (c) => c.id === convId && c.last_message?.id === messageId && Boolean(c.last_message.personal_agent_retry_input_id),
    );
    if (!hasInList && !hasInConv) return {};
    const strip = (m: MessageView): MessageView => {
      if (m.id !== messageId || !m.personal_agent_retry_input_id) return m;
      const { personal_agent_retry_input_id: _removed, ...rest } = m;
      return rest;
    };
    return {
      ...(hasInList && list ? { messages: { ...cur.messages, [convId]: list.map(strip) } } : {}),
      ...(hasInConv
        ? {
            conversations: cur.conversations.map((c) =>
              c.id === convId && c.last_message ? { ...c, last_message: strip(c.last_message) } : c,
            ),
          }
        : {}),
    };
  });
}

export type CancelBatchOutcome =
  | { status: "busy" | "stale" | "cancelled" }
  | { status: "already_completed"; message: string }
  | { status: "error"; message: string };

/**
 * 取消未完成的个人 Agent 组合批次：
 * - 先暂停该批本地剩余未发项（不影响其他批次），再调用 POST /v1/personal-agent/batches/{batch_id}/cancel；
 * - 200（已取消或重复取消）与 404（尚未有任何项到达服务端）均停止并清理本地该批剩余项；
 * - 409（服务端已处理完成）按实际状态清理本地残余并同步消息，明确告知用户已处理；
 * - 网络错误时恢复暂停态并保留本地项供继续重试或取消。
 */
export async function cancelPersonalAgentBatch(
  convId: string,
  batchId: string,
): Promise<CancelBatchOutcome> {
  if (!batchId || cancellingBatches.has(batchId)) return { status: "busy" };
  cancellingBatches.add(batchId);
  const sess = session();
  let discarded = false;
  return await whileActive((async (): Promise<CancelBatchOutcome> => {
    try {
      await holdOutboxBatch(batchId, true);
      if (sess !== session()) return { status: "stale" };
      const localItems = getOutboxBatchItems(batchId);
      const expectedCount = localItems[0]?.aiContext?.batch?.count;
      const strictlyUnsentOffline =
        !getState().wsReady &&
        localItems.length > 0 &&
        expectedCount != null &&
        localItems.length === expectedCount &&
        localItems.every(
          (item) =>
            item.attemptCount === 0 &&
            !item.unconfirmed &&
            (!nativeDesktop || Boolean(item.stagedLocalPath)),
        );
      if (strictlyUnsentOffline) {
        discardOutboxBatch(batchId);
        discarded = true;
        return { status: "cancelled" };
      }

      await personalAgentApi.cancelBatch(batchId);
      if (sess !== session()) return { status: "stale" };
      discardOutboxBatch(batchId);
      discarded = true;
      return { status: "cancelled" };
    } catch (err) {
      if (sess !== session()) return { status: "stale" };
      if (err instanceof ApiError && err.status === 404) {
        discardOutboxBatch(batchId);
        discarded = true;
        return { status: "cancelled" };
      }
      if (err instanceof ApiError && err.status === 409) {
        discardOutboxBatch(batchId);
        discarded = true;
        const lastSeq = contiguousSeq(getState().messages[convId] ?? []);
        void convs
          .messages(convId, lastSeq > 0 ? { after_seq: lastSeq, limit: 50 } : { limit: 50 })
          .then((page) => {
            if (sess === session() && page.messages.length > 0) {
              setState((cur) => applySyncMessages(cur, convId, page.messages));
            }
          })
          .catch(() => {});
        const message = "本批已处理完成，无法取消";
        pushToast({ convId, title: "组合发送状态已更新", text: message });
        return { status: "already_completed", message };
      }
      return {
        status: "error",
        message: err instanceof Error && err.message ? err.message : "取消本批失败，请稍后重试",
      };
    } finally {
      if (!discarded) void holdOutboxBatch(batchId, false);
      cancellingBatches.delete(batchId);
    }
  })());
}

function formatRetryRejectReason(raw: string): string {
  const msg = raw.toLowerCase();
  if (msg.includes("disabled")) return "个人 Agent 已停用，请先在设置中启用";
  if (msg.includes("recalled")) return "原消息已撤回，无法重试";
  if (msg.includes("completed")) return "该输入已处理完成，无需重复重试";
  if (msg.includes("only failed")) return "该输入已在重试队列中";
  if (msg.includes("not retryable")) return "该失败消息不可重试";
  return raw || "当前无法重试";
}

export interface RetryInputOutcome {
  ok: boolean;
  skipped?: boolean;
  message?: string;
}

/**
 * 按服务端真实 input_id 原地重试失败输入（POST /v1/personal-agent/inputs/{input_id}/retry）：
 * - 同步去重防止双击并发触发；
 * - 成功后立即撤下本端入口，其余端由服务端 WS message_updated 同步撤下；
 * - 404/409（已重试/已完成/已撤回/不可重试/已停用）回刷该条消息以收敛最新状态。
 */
export async function retryPersonalAgentFailedInput(
  convId: string,
  messageId: string,
  inputId: string,
): Promise<RetryInputOutcome> {
  if (!inputId || retryingInputs.has(inputId)) return { ok: true, skipped: true };
  retryingInputs.add(inputId);
  const sess = session();
  try {
    await personalAgentApi.retryInput(inputId);
    if (sess !== session()) return { ok: false, skipped: true };
    clearMessageRetryMarker(convId, messageId);
    return { ok: true };
  } catch (err) {
    if (sess !== session()) return { ok: false, skipped: true };
    if (err instanceof ApiError && (err.status === 404 || err.status === 409)) {
      if (err.message.toLowerCase().includes("disabled")) {
        void refreshPersonalAgent({ force: true }).catch(() => {});
      }
      void msgs
        .refresh(convId, [messageId])
        .then((page) => {
          if (sess !== session()) return;
          if (page.messages.length > 0) setState((cur) => applyRefreshed(cur, convId, page.messages));
          else clearMessageRetryMarker(convId, messageId);
        })
        .catch(() => {});
      return { ok: false, message: formatRetryRejectReason(err.message) };
    }
    return {
      ok: false,
      message: err instanceof Error && err.message ? err.message : "重试失败，请稍后重试",
    };
  } finally {
    retryingInputs.delete(inputId);
  }
}

export function openPersonalAgentModelSettings(): void {
  setState((s) => ({
    tab: "me",
    personalAgentSettingsJump: s.personalAgentSettingsJump + 1,
  }));
}
