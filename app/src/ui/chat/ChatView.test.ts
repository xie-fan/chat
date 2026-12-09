import { describe, expect, it } from "vitest";
import { mergeBrainEvents, mergeBrainRunsWithLiveEvents } from "../supervisor/supervisorSteps";
import { ApiError } from "../../api";
import {
  applyLocalHostEvent,
  getState,
  MAX_EVENTS_PER_BRAIN_RUN,
  resetSessionState,
  setState,
} from "../../store";
import type {
  AttachmentView,
  BrainEventView,
  BrainRunDetailView,
  ConversationView,
  MessageView,
} from "../../types";
import {
  editRejected,
  ownsEditResult,
  prepareEditSubmission,
  uploadPendingAttachments,
} from "./ChatView";

it("reuses successful uploads when a later attachment is retried", async () => {
  const first = new File(["a"], "a.txt");
  const second = new File(["b"], "b.txt");
  const uploaded = new Map<File, AttachmentView>();
  const keys = new Map<File, string>();
  const calls: string[] = [];
  let secondAttempt = false;
  await expect(uploadPendingAttachments(
    [first, second], uploaded, keys,
    async (file, key) => {
      calls.push(`${file.name}:${key}`);
      if (file === second && !secondAttempt) throw new Error("temporary upload failure");
      return {
        id: file === first ? "a" : "b.txt", file_name: file.name, mime: "text/plain", size: 1,
        width: null, height: null, has_thumb: false, duration_ms: null,
      };
    },
  )).rejects.toThrow("temporary upload failure");
  expect(uploaded.get(first)?.id).toBe("a");
  expect(calls).toHaveLength(2);
  const firstKey = keys.get(first);
  const secondKey = keys.get(second);
  expect(firstKey).toBeTruthy();
  expect(secondKey).toBeTruthy();
  secondAttempt = true;
  const retry = await uploadPendingAttachments(
    [first, second], uploaded, keys,
    async (file, key) => { calls.push(`${file.name}:${key}`); return {
      id: file.name, file_name: file.name, mime: "text/plain", size: 1,
      width: null, height: null, has_thumb: false, duration_ms: null,
    }; },
  );
  expect(retry.map((item) => item.id)).toEqual(["a", "b.txt"]);
  expect(calls).toHaveLength(3);
  expect(uploaded.get(first)?.id).toBe("a");
  expect(uploaded.get(second)?.id).toBe("b.txt");
  expect(keys.get(first)).toBe(firstKey);
  expect(keys.get(second)).toBe(secondKey);
  expect(calls[2]).toBe(`b.txt:${secondKey}`);
});

describe("edit submission callback ownership", () => {
  const token = {};
  const submitted = { token, rev: 2, messageId: "m1", convId: "c1", gen: 7 };

  it("accepts the result only for the same owner token, edit revision, message, conv and session", () => {
    const live = { owner: token, rev: 2, editingId: "m1", activeConv: "c1", gen: 7 };
    expect(ownsEditResult(submitted, live)).toBe(true);
  });

  it("rejects the result after cancel, switching to another message, or account/conv change", () => {
    // 取消编辑：editingId 清空且代次递增
    expect(ownsEditResult(submitted, { owner: token, rev: 3, editingId: null, activeConv: "c1", gen: 7 })).toBe(false);
    // 改编辑另一条消息
    expect(ownsEditResult(submitted, { owner: token, rev: 3, editingId: "m2", activeConv: "c1", gen: 7 })).toBe(false);
    // 会话切换/组件重挂：owner token 被替换
    expect(ownsEditResult(submitted, { owner: {}, rev: 2, editingId: "m1", activeConv: "c1", gen: 7 })).toBe(false);
    expect(ownsEditResult(submitted, { owner: null, rev: 2, editingId: "m1", activeConv: "c1", gen: 7 })).toBe(false);
    // 已切走会话或换账号
    expect(ownsEditResult(submitted, { owner: token, rev: 2, editingId: "m1", activeConv: "c2", gen: 7 })).toBe(false);
    expect(ownsEditResult(submitted, { owner: token, rev: 2, editingId: "m1", activeConv: "c1", gen: 8 })).toBe(false);
    // token 为空时永不相等
    expect(ownsEditResult({ ...submitted, token: null }, { owner: null, rev: 2, editingId: "m1", activeConv: "c1", gen: 7 })).toBe(false);
  });
});

describe("edit submission retention by outcome", () => {
  it("keeps the same op only when the outcome is uncertain", () => {
    // 结果未确认（网络错误/会话代次中断/5xx）：必须保留 clientOpId 供幂等重试
    expect(editRejected(new Error("network down"))).toBe(false);
    expect(editRejected(new ApiError(0, "session changed"))).toBe(false);
    expect(editRejected(new ApiError(500, "boom"))).toBe(false);
    // 服务端明确拒绝：内容或版本需变化，下一次提交必须是新 op
    for (const st of [400, 403, 404, 409, 422]) {
      expect(editRejected(new ApiError(st, "rejected"))).toBe(true);
    }
  });
});

describe("edit submission payload", () => {
  it("retains operation ID, body and expected version for an uncertain retry", () => {
    const first = prepareEditSubmission(null, "message", " edited ", 2);
    expect(prepareEditSubmission(first, "message", "edited", 3)).toBe(first);
    expect(first.expectedVersion).toBe(2);
    expect(first.content).toBe("edited");
    expect(prepareEditSubmission(first, "message", "new draft", 3).clientOpId).not.toBe(first.clientOpId);
    expect(prepareEditSubmission(null, "message", "edited", 3).clientOpId).not.toBe(first.clientOpId);
  });

  it("validates the Rust codepoint limit rather than UTF-16 units", () => {
    expect(prepareEditSubmission(null, "m", "𠀀".repeat(4000), 0).content).toHaveLength(8000);
    expect(() => prepareEditSubmission(null, "m", "𠀀".repeat(4001), 0)).toThrow();
  });
});

// ===== Agent A05 =====
// 专属会话里主人的附件消息显示「待交付」提示，被调用带走（attachment_ids）后消失。

describe("mergeBrainRunsWithLiveEvents", () => {
  const makeEvent = (runId: string, seq: number, convId = "c1"): BrainEventView => ({
    id: seq,
    run_id: runId,
    conversation_id: convId,
    seq,
    kind: "tool_call",
    payload: { tool: `step-${seq}` },
    created_at: new Date(1_700_000_000_000 + seq * 1000).toISOString(),
  });

  it("does not overwrite loaded run metadata with a late-event unknown placeholder", () => {
    setState(resetSessionState());
    const loadedRun: BrainRunDetailView = {
      id: "run-1",
      conversation_id: "c1",
      supervisor_bot_id: "sup-1",
      trigger_kind: "chat_message",
      status: "completed",
      resumed: true,
      model: "claude-opus-4-6",
      thinking_requested: "high",
      thinking_actual: "high",
      final_text: "任务已完成",
      started_at: "2026-01-01T00:00:00.000Z",
      finished_at: "2026-01-01T00:01:00.000Z",
      events: [makeEvent("run-1", 1), makeEvent("run-1", 2)],
    };

    // Late brain_event arrives when store.brainRuns does not cache run-1 -> synthesizes unknown placeholder.
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "brain_event",
        run_id: "run-1",
        conversation_id: "c1",
        event: makeEvent("run-1", 3),
      }),
    );
    const placeholder = getState().brainRuns.find((r) => r.id === "run-1");
    expect(placeholder).toBeDefined();
    expect(placeholder).toMatchObject({ status: "unknown", trigger_kind: "unknown" });

    const merged = mergeBrainRunsWithLiveEvents({
      convId: "c1",
      convRuns: [loadedRun],
      liveRuns: getState().brainRuns,
      liveEventsByRun: getState().brainEvents,
      localSupervisorBotId: "sup-local",
    });

    expect(merged).toHaveLength(1);
    expect(merged[0].status).toBe("completed");
    expect(merged[0].trigger_kind).toBe("chat_message");
    expect(merged[0].resumed).toBe(true);
    expect(merged[0].model).toBe("claude-opus-4-6");
    expect(merged[0].thinking_requested).toBe("high");
    expect(merged[0].thinking_actual).toBe("high");
    expect(merged[0].started_at).toBe("2026-01-01T00:00:00.000Z");
    expect(merged[0].finished_at).toBe("2026-01-01T00:01:00.000Z");
    expect(merged[0].final_text).toBe("任务已完成");
    expect(merged[0].supervisor_bot_id).toBe("sup-1");
    expect(merged[0].events?.map((e) => e.seq)).toEqual([1, 2, 3]);
  });

  it("suppresses a synthetic row once the real event with the same seq is available in either order", () => {
    const real = makeEvent("run-id", 7);
    const synthetic = { ...real, id: 0, kind: "step" };
    const other = makeEvent("run-id", 8);
    expect(mergeBrainEvents([real], [synthetic, other])).toEqual([real, other]);
    expect(mergeBrainEvents([synthetic], [real, other])).toEqual([real, other]);
    expect(mergeBrainEvents([synthetic, real], [other])).toEqual([real, other]);
  });

  it("uses placeholder only to fill gaps when no fetched run exists", () => {
    setState(resetSessionState());
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "brain_event",
        run_id: "run-orphan",
        conversation_id: "c1",
        event: makeEvent("run-orphan", 9),
      }),
    );

    const merged = mergeBrainRunsWithLiveEvents({
      convId: "c1",
      convRuns: [],
      liveRuns: getState().brainRuns,
      liveEventsByRun: getState().brainEvents,
      localSupervisorBotId: "sup-local",
    });

    expect(merged).toHaveLength(1);
    expect(merged[0].id).toBe("run-orphan");
    expect(merged[0].status).toBe("unknown");
    expect(merged[0].supervisor_bot_id).toBe("sup-local");
    expect(merged[0].events?.map((e) => e.seq)).toEqual([9]);
  });

  it("merges full fetched history (>400 events) with truncated cache and subsequent live increments", () => {
    const totalHistory = MAX_EVENTS_PER_BRAIN_RUN + 50; // 450
    const fetchedHistory = Array.from({ length: totalHistory }, (_, idx) =>
      makeEvent("run-long", idx + 1),
    );
    // Simulate a pre-expansion truncated store cache (last 400) plus 5 newer live events.
    const liveWithIncrements = [
      ...fetchedHistory.slice(totalHistory - MAX_EVENTS_PER_BRAIN_RUN),
      ...Array.from({ length: 5 }, (_, idx) => makeEvent("run-long", totalHistory + idx + 1)),
    ];

    const loadedRun: BrainRunDetailView = {
      id: "run-long",
      conversation_id: "c1",
      trigger_kind: "chat_message",
      status: "running",
      resumed: false,
      model: "claude-sonnet",
      thinking_requested: "medium",
      thinking_actual: "medium",
      started_at: "2026-01-01T00:00:00.000Z",
      events: fetchedHistory,
    };

    const merged = mergeBrainRunsWithLiveEvents({
      convId: "c1",
      convRuns: [loadedRun],
      liveRuns: [loadedRun],
      liveEventsByRun: { "run-long": liveWithIncrements },
    });

    expect(merged).toHaveLength(1);
    expect(merged[0].events).toHaveLength(totalHistory + 5);
    expect(merged[0].events?.[0].seq).toBe(1);
    expect(merged[0].events?.[merged[0].events.length - 1].seq).toBe(totalHistory + 5);
  });
});
