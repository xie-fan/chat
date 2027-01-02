// @vitest-environment happy-dom
(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
import { act, createRef } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ApiError } from "../../api";
import {
  applyUpdatedMessage,
  getDraft,
  getState,
  patchDraftAi,
  personalAgentAccountKeyOf,
  resetSessionState,
  setState,
} from "../../store";
import type { ConversationView, MessageView, PersonalAgentView } from "../../types";

const mockApi = vi.hoisted(() => ({
  cancelBatch: vi.fn(),
  retryInput: vi.fn(),
  msgsRefresh: vi.fn(),
  convsMessages: vi.fn(),
  filesUpload: vi.fn(),
  filesAccess: vi.fn(),
  sessionGen: 1,
}));

const mockWs = vi.hoisted(() => ({
  sendChat: vi.fn(),
  retrySend: vi.fn(),
  discardSend: vi.fn(),
  retryOutboxBatch: vi.fn(),
  discardOutboxBatch: vi.fn(),
  getOutboxBatchItems: vi.fn(),
  holdOutboxBatch: vi.fn(),
  refreshPersonalAgent: vi.fn(),
}));

vi.mock("../../api", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../api")>();
  return {
    ...actual,
    session: () => mockApi.sessionGen,
    convs: { ...actual.convs, messages: mockApi.convsMessages },
    files: { ...actual.files, upload: mockApi.filesUpload, access: mockApi.filesAccess },
    msgs: { ...actual.msgs, refresh: mockApi.msgsRefresh },
    personalAgentApi: {
      ...actual.personalAgentApi,
      cancelBatch: mockApi.cancelBatch,
      retryInput: mockApi.retryInput,
    },
  };
});

vi.mock("../../ws", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../ws")>();
  return {
    ...actual,
    sendChat: mockWs.sendChat,
    retrySend: mockWs.retrySend,
    discardSend: mockWs.discardSend,
    retryOutboxBatch: mockWs.retryOutboxBatch,
    discardOutboxBatch: mockWs.discardOutboxBatch,
    getOutboxBatchItems: mockWs.getOutboxBatchItems,
    holdOutboxBatch: mockWs.holdOutboxBatch,
    refreshPersonalAgent: mockWs.refreshPersonalAgent,
  };
});

import { getServer } from "../../api";
import {
  cancelPersonalAgentBatch,
  MAX_PERSONAL_AGENT_BATCH_COUNT,
  planComposeSend,
  retryPersonalAgentFailedInput,
} from "./personalAgentChat";
import MessageRow from "./MessageRow";
import VoiceRecorder from "./VoiceRecorder";
import AttachmentImage from "./AttachmentImage";
import ChatComposer from "./ChatComposer";
import { toDraftAiReplyTarget } from "./aiComposer";
import type { ComposerHandle } from "./chatTypes";
import { MIC_DENIED, VOICE_TOO_SHORT } from "./voice";

function makeMsg(overrides: Partial<MessageView> = {}): MessageView {
  return {
    id: "m-1",
    conversation_id: "dm-pa",
    seq: 1,
    sender_id: "agent-1",
    sender_username: "pa_1",
    sender_name: "青岚",
    content: "尚未配置个人 Agent 主模型，请在个人 Agent 设置中选择已授权的模型后重试。",
    kind: "text",
    attachment: null,
    mentions: [],
    edit_version: 0,
    created_at: "2026-01-01T00:00:00Z",
    ...overrides,
  };
}

function makeConv(id = "dm-pa"): ConversationView {
  return {
    id,
    kind: "dm",
    name: null,
    owner_id: null,
    peer: {
      id: "agent-1",
      username: "pa_1",
      display_name: "青岚",
      role: "user",
      last_seen_at: null,
      is_bot: true,
      account_kind: "bot",
    },
    member_count: 2,
    last_seq: 1,
    unread_count: 0,
    has_mention: false,
    last_message: null,
    created_at: "2026-01-01T00:00:00Z",
  };
}

function makePaView(overrides: Partial<PersonalAgentView> = {}): PersonalAgentView {
  return {
    enabled: true,
    agent_user_id: "agent-1",
    dm_id: "dm-pa",
    username: "pa_1",
    display_name: "青岚",
    persona: "",
    default_harness: "auto",
    has_avatar: false,
    avatar_version: 0,
    primary_model_id: "model-1",
    summary_model_id: null,
    summary_follows_primary: true,
    effective_summary_model_id: "model-1",
    stt_model_id: null,
    updated_at: "2026-01-01T00:00:00Z",
    ...overrides,
  };
}

describe("planComposeSend", () => {
  it("tags personal agent DM multi-attachment sends with shared batch id and keeps caption/reply on final item only", () => {
    const replyTarget = makeMsg({ id: "task-reply-1", seq: 4 });
    const plan = planComposeSend({
      isPersonalAgentActiveDm: true,
      fileCount: 3,
      text: "核对三份材料",
      replyTo: replyTarget,
      newBatchId: () => "11111111-1111-4111-8111-111111111111",
    });
    expect(plan.ok).toBe(true);
    if (!plan.ok) return;
    expect(plan.items).toEqual([
      {
        content: "",
        replyTo: undefined,
        aiContext: { batch: { id: "11111111-1111-4111-8111-111111111111", index: 0, count: 3 } },
      },
      {
        content: "",
        replyTo: undefined,
        aiContext: { batch: { id: "11111111-1111-4111-8111-111111111111", index: 1, count: 3 } },
      },
      {
        content: "核对三份材料",
        replyTo: replyTarget,
        aiContext: { batch: { id: "11111111-1111-4111-8111-111111111111", index: 2, count: 3 } },
      },
    ]);
  });

  it("omits batch for single attachment or regular chats and rejects >20 attachments in personal agent DM", () => {
    const single = planComposeSend({
      isPersonalAgentActiveDm: true,
      fileCount: 1,
      text: "单张截图",
    });
    expect(single.ok && single.items[0].aiContext).toBeUndefined();

    const regularMulti = planComposeSend({
      isPersonalAgentActiveDm: false,
      fileCount: 3,
      text: "群聊多图",
    });
    expect(regularMulti.ok && regularMulti.items.every((x) => !x.aiContext?.batch)).toBe(true);

    const overLimit = planComposeSend({
      isPersonalAgentActiveDm: true,
      fileCount: MAX_PERSONAL_AGENT_BATCH_COUNT + 1,
      text: "太多附件",
    });
    expect(overLimit.ok).toBe(false);
  });
});

describe("cancelPersonalAgentBatch & retryPersonalAgentFailedInput", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    resetSessionState();
    setState({
      me: {
        id: "owner-1",
        username: "owner",
        display_name: "主人",
        role: "admin",
        last_seen_at: null,
      },
      wsReady: true,
    });
    mockWs.getOutboxBatchItems.mockReturnValue([]);
    mockApi.convsMessages.mockResolvedValue({ messages: [], has_more: false });
    mockWs.refreshPersonalAgent.mockResolvedValue(null);
    mockApi.msgsRefresh.mockResolvedValue({ messages: [], has_more: false });
  });

  it("cancels batch on 200/404, syncs on 409 already completed, and unholds on network error", async () => {
    mockApi.cancelBatch.mockResolvedValueOnce({
      batch_id: "b-1",
      status: "cancelled",
      received_count: 1,
      item_count: 3,
    });
    const ok = await cancelPersonalAgentBatch("dm-pa", "b-1");
    expect(ok.status).toBe("cancelled");
    expect(mockWs.holdOutboxBatch).toHaveBeenCalledWith("b-1", true);
    expect(mockWs.discardOutboxBatch).toHaveBeenCalledWith("b-1");

    mockApi.cancelBatch.mockRejectedValueOnce(new ApiError(409, "batch already completed"));
    const done = await cancelPersonalAgentBatch("dm-pa", "b-2");
    expect(done.status).toBe("already_completed");
    expect(mockWs.discardOutboxBatch).toHaveBeenCalledWith("b-2");
    expect(mockApi.convsMessages).toHaveBeenCalledWith("dm-pa", { limit: 50 });

    mockApi.cancelBatch.mockRejectedValueOnce(new Error("网络断开"));
    const fail = await cancelPersonalAgentBatch("dm-pa", "b-3");
    expect(fail.status).toBe("error");
    expect(mockWs.holdOutboxBatch).toHaveBeenCalledWith("b-3", false);

    // 离线时若本地批次已有发送尝试（如原生端已发并失败），不可静默跳过服务端取消
    setState({ wsReady: false });
    mockWs.getOutboxBatchItems.mockReturnValueOnce([
      {
        convId: "dm-pa",
        clientMsgId: "cm-0",
        content: "",
        aiContext: { batch: { id: "b-4", index: 0, count: 2 } },
        optimistic: makeMsg({ id: "client:cm-0", seq: 0 }),
        localOrder: 1,
        attemptCount: 1,
        status: "failed",
      },
      {
        convId: "dm-pa",
        clientMsgId: "cm-1",
        content: "末项",
        aiContext: { batch: { id: "b-4", index: 1, count: 2 } },
        optimistic: makeMsg({ id: "client:cm-1", seq: 0 }),
        localOrder: 2,
        attemptCount: 1,
        status: "failed",
      },
    ]);
    mockApi.cancelBatch.mockRejectedValueOnce(new Error("网络断开"));
    const offlineAttempted = await cancelPersonalAgentBatch("dm-pa", "b-4");
    expect(offlineAttempted.status).toBe("error");
    expect(mockApi.cancelBatch).toHaveBeenCalledWith("b-4");
    expect(mockWs.discardOutboxBatch).not.toHaveBeenCalledWith("b-4");
    expect(mockWs.holdOutboxBatch).toHaveBeenCalledWith("b-4", false);
  });

  it("deduplicates double-click retry and clears retry marker across local and remote message_updated", async () => {
    const notice = makeMsg({
      id: "notice-1",
      seq: 2,
      personal_agent_retry_input_id: "input-1",
    });
    setState({
      conversations: [makeConv("dm-pa")],
      messages: { "dm-pa": [notice] },
      personalAgent: makePaView(),
      personalAgentAccountKey: personalAgentAccountKeyOf(getServer(), "owner-1"),
      personalAgentStatus: "ready",
    });

    let resolveRetry!: (v: unknown) => void;
    mockApi.retryInput.mockImplementationOnce(
      () => new Promise((resolve) => { resolveRetry = resolve; }),
    );

    const p1 = retryPersonalAgentFailedInput("dm-pa", "notice-1", "input-1");
    const p2 = retryPersonalAgentFailedInput("dm-pa", "notice-1", "input-1");
    expect(mockApi.retryInput).toHaveBeenCalledTimes(1);
    resolveRetry({ input_id: "input-1", seq: 1, status: "pending" });
    const [r1, r2] = await Promise.all([p1, p2]);
    expect(r1.ok).toBe(true);
    expect(r2.skipped).toBe(true);
    expect(getState().messages["dm-pa"][0].personal_agent_retry_input_id).toBeUndefined();

    // 模拟另一端收到同 edit_version 的 WS message_updated（不含 retry 标志）立即同步清除
    setState({
      messages: { "dm-pa": [notice] },
    });
    const { personal_agent_retry_input_id: _dropped, ...clearedNotice } = notice;
    setState((cur) => applyUpdatedMessage(cur, clearedNotice));
    expect(getState().messages["dm-pa"][0].personal_agent_retry_input_id).toBeUndefined();
  });
});

describe("VoiceRecorder quoted voice & cancel/re-record", () => {
  const origMediaDevices = navigator.mediaDevices;
  const origMediaRecorder = globalThis.MediaRecorder;
  let container: HTMLDivElement;

  beforeEach(() => {
    vi.clearAllMocks();
    container = document.createElement("div");
    document.body.appendChild(container);
  });

  afterEach(() => {
    container.remove();
    Object.defineProperty(navigator, "mediaDevices", {
      value: origMediaDevices,
      configurable: true,
    });
    globalThis.MediaRecorder = origMediaRecorder;
  });

  it("carries replyTo on send and does not send or clear reply on cancel", async () => {
    const stopTrack = vi.fn();
    Object.defineProperty(navigator, "mediaDevices", {
      value: {
        getUserMedia: vi.fn().mockResolvedValue({ getTracks: () => [{ stop: stopTrack }] }),
      },
      configurable: true,
    });
    class FakeRecorder {
      static isTypeSupported = () => true;
      state: "inactive" | "recording" = "inactive";
      ondataavailable: ((e: { data: Blob }) => void) | null = null;
      onstop: (() => void) | null = null;
      start() {
        this.state = "recording";
      }
      requestData() {
        this.ondataavailable?.({ data: new Blob(["voice-bytes"], { type: "audio/webm" }) });
      }
      stop() {
        this.state = "inactive";
        this.onstop?.();
      }
    }
    globalThis.MediaRecorder = FakeRecorder as unknown as typeof MediaRecorder;

    const uploadedAtt = {
      id: "att-voice-1",
      file_name: "voice.webm",
      mime: "audio/webm;codecs=opus",
      size: 64,
      duration_ms: 1500,
    };
    mockApi.filesUpload.mockResolvedValue(uploadedAtt);

    const replyTarget = makeMsg({ id: "task-msg-9", seq: 9, content: "原任务结果" });
    const onSent = vi.fn();
    const onError = vi.fn();
    const root = createRoot(container);
    await act(async () => {
      root.render(
        <VoiceRecorder convId="dm-pa" replyTo={replyTarget} onSent={onSent} onError={onError} />,
      );
    });

    // 1. 开始录音并取消 -> 不上传、不发送、不清空回复目标
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="发送语音"]')?.click();
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>("button.voice-cancel, button")?.click();
      const cancelBtn = Array.from(container.querySelectorAll("button")).find(
        (b) => b.textContent === "取消",
      );
      cancelBtn?.click();
    });
    expect(mockApi.filesUpload).not.toHaveBeenCalled();
    expect(mockWs.sendChat).not.toHaveBeenCalled();
    expect(onSent).not.toHaveBeenCalled();

    // 2. 重录并发送（模拟 >1s 时长）-> 携带 replyTo 发送并触发 onSent
    const nowSpy = vi.spyOn(Date, "now");
    nowSpy.mockReturnValue(10_000);
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="发送语音"]')?.click();
    });
    nowSpy.mockReturnValue(11_600);
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="发送语音消息"]')?.click();
    });
    nowSpy.mockRestore();

    expect(mockApi.filesUpload).toHaveBeenCalledTimes(1);
    expect(mockWs.sendChat).toHaveBeenCalledWith("dm-pa", "", uploadedAtt, replyTarget);
    expect(onSent).toHaveBeenCalledWith("dm-pa", replyTarget);
    await act(async () => root.unmount());
  });

  function installFakeMediaRecorder() {
    const instances: FakeRecorder[] = [];
    class FakeRecorder {
      static isTypeSupported = () => true;
      state: "inactive" | "recording" = "inactive";
      ondataavailable: ((e: { data: Blob }) => void) | null = null;
      onstop: (() => void) | null = null;
      constructor(public stream: MediaStream) {
        instances.push(this);
      }
      start() {
        this.state = "recording";
      }
      requestData() {
        this.ondataavailable?.({ data: new Blob(["voice-bytes"], { type: "audio/webm" }) });
      }
      stop() {
        this.state = "inactive";
        this.onstop?.();
      }
    }
    globalThis.MediaRecorder = FakeRecorder as unknown as typeof MediaRecorder;
    return instances;
  }

  function deferred<T>() {
    let resolve!: (v: T) => void;
    let reject!: (err: unknown) => void;
    const promise = new Promise<T>((res, rej) => {
      resolve = res;
      reject = rej;
    });
    return { promise, resolve, reject };
  }

  it("deduplicates double-clicking mic while getUserMedia is pending and stops tracks cleanly", async () => {
    const d1 = deferred<MediaStream>();
    const getUserMedia = vi.fn().mockReturnValue(d1.promise);
    Object.defineProperty(navigator, "mediaDevices", {
      value: { getUserMedia },
      configurable: true,
    });
    const recorders = installFakeMediaRecorder();
    const stopTrack = vi.fn();

    const root = createRoot(container);
    const onError = vi.fn();
    await act(async () => {
      root.render(<VoiceRecorder convId="conv-1" onError={onError} />);
    });

    const micBtn = () => container.querySelector<HTMLButtonElement>('button[aria-label="发送语音"]')!;
    await act(async () => {
      micBtn().click();
      micBtn().click();
    });
    expect(getUserMedia).toHaveBeenCalledTimes(1);
    expect(micBtn().disabled).toBe(true);

    await act(async () => {
      d1.resolve({ getTracks: () => [{ stop: stopTrack }] } as unknown as MediaStream);
    });
    expect(recorders).toHaveLength(1);
    expect(container.querySelector('button[aria-label="发送语音消息"]')).not.toBeNull();

    await act(async () => root.unmount());
    expect(stopTrack).toHaveBeenCalledTimes(1);
    expect(onError).not.toHaveBeenCalled();
  });

  it("ignores stale getUserMedia rejection after conv switch & re-start without clearing newer starting", async () => {
    mockApi.sessionGen = 1;
    const d1 = deferred<MediaStream>();
    const d2 = deferred<MediaStream>();
    const getUserMedia = vi
      .fn()
      .mockReturnValueOnce(d1.promise)
      .mockReturnValueOnce(d2.promise);
    Object.defineProperty(navigator, "mediaDevices", {
      value: { getUserMedia },
      configurable: true,
    });
    const recorders = installFakeMediaRecorder();
    const stopTrack2 = vi.fn();

    const onError = vi.fn();
    const root = createRoot(container);
    await act(async () => {
      root.render(<VoiceRecorder convId="conv-a" onError={onError} />);
    });

    const micBtn = () => container.querySelector<HTMLButtonElement>('button[aria-label="发送语音"]')!;
    await act(async () => {
      micBtn().click();
    });
    expect(micBtn().disabled).toBe(true);

    // Switch to conv-b while conv-a getUserMedia is pending -> button must not stay stuck
    await act(async () => {
      root.render(<VoiceRecorder convId="conv-b" onError={onError} />);
    });
    expect(micBtn().disabled).toBe(false);

    // Start new getUserMedia on conv-b
    await act(async () => {
      micBtn().click();
    });
    expect(getUserMedia).toHaveBeenCalledTimes(2);
    expect(micBtn().disabled).toBe(true);

    // Stale rejection from conv-a must neither emit MIC_DENIED nor clear conv-b's starting state
    await act(async () => {
      d1.reject(new Error("Permission denied"));
    });
    expect(onError).not.toHaveBeenCalled();
    expect(micBtn().disabled).toBe(true);

    // Resolving conv-b starts recording normally
    await act(async () => {
      d2.resolve({ getTracks: () => [{ stop: stopTrack2 }] } as unknown as MediaStream);
    });
    expect(recorders).toHaveLength(1);
    expect(container.querySelector('button[aria-label="发送语音消息"]')).not.toBeNull();

    await act(async () => root.unmount());
    expect(stopTrack2).toHaveBeenCalledTimes(1);
  });

  it("drops stale getUserMedia resolution after conv switch A->B->A and ignores rejection after session change", async () => {
    mockApi.sessionGen = 10;
    const d1 = deferred<MediaStream>();
    const d2 = deferred<MediaStream>();
    const getUserMedia = vi
      .fn()
      .mockReturnValueOnce(d1.promise)
      .mockReturnValueOnce(d2.promise);
    Object.defineProperty(navigator, "mediaDevices", {
      value: { getUserMedia },
      configurable: true,
    });
    const recorders = installFakeMediaRecorder();
    const staleTrackStop = vi.fn();

    const onError = vi.fn();
    const root = createRoot(container);
    await act(async () => {
      root.render(<VoiceRecorder convId="conv-a" onError={onError} />);
    });

    const micBtn = () => container.querySelector<HTMLButtonElement>('button[aria-label="发送语音"]')!;
    await act(async () => {
      micBtn().click();
    });
    // Switch A -> B -> A while d1 is pending
    await act(async () => {
      root.render(<VoiceRecorder convId="conv-b" onError={onError} />);
    });
    await act(async () => {
      root.render(<VoiceRecorder convId="conv-a" onError={onError} />);
    });
    await act(async () => {
      d1.resolve({ getTracks: () => [{ stop: staleTrackStop }] } as unknown as MediaStream);
    });
    expect(staleTrackStop).toHaveBeenCalledTimes(1);
    expect(recorders).toHaveLength(0);
    expect(micBtn().disabled).toBe(false);

    // Start again and simulate logout/account switch (session() changes) before rejection
    await act(async () => {
      micBtn().click();
    });
    mockApi.sessionGen = 11;
    await act(async () => {
      d2.reject(new Error("denied"));
    });
    expect(onError).not.toHaveBeenCalled();
    expect(micBtn().disabled).toBe(false);

    // Verify genuine current-epoch rejection still surfaces MIC_DENIED
    const d3 = deferred<MediaStream>();
    getUserMedia.mockReturnValueOnce(d3.promise);
    await act(async () => {
      micBtn().click();
    });
    await act(async () => {
      d3.reject(new Error("denied"));
    });
    expect(onError).toHaveBeenCalledWith(MIC_DENIED);

    await act(async () => root.unmount());
  });

  it("clears pendingReplySelectionRef on too-short recording so a later send does not leak stale reply refs", async () => {
    const stopTrack = vi.fn();
    Object.defineProperty(navigator, "mediaDevices", {
      value: {
        getUserMedia: vi.fn().mockResolvedValue({ getTracks: () => [{ stop: stopTrack }] }),
      },
      configurable: true,
    });
    installFakeMediaRecorder();
    const uploadedAtt = {
      id: "att-voice-2",
      file_name: "voice.webm",
      mime: "audio/webm;codecs=opus",
      size: 64,
      duration_ms: 1400,
    };
    mockApi.filesUpload.mockResolvedValue(uploadedAtt);

    const replyTarget = makeMsg({ id: "task-msg-short", seq: 11, content: "短录音测试" });
    const captureReplyRef = vi.fn(() => ({ id: replyTarget.id, selection_id: "rs-short-1" }));
    const onSent = vi.fn();
    const onError = vi.fn();
    const root = createRoot(container);
    await act(async () => {
      root.render(
        <VoiceRecorder
          convId="dm-pa"
          replyTo={replyTarget}
          captureReplyRef={captureReplyRef}
          onSent={onSent}
          onError={onError}
        />,
      );
    });

    // 1. Short recording (< 500ms) -> VOICE_TOO_SHORT, no upload
    const nowSpy = vi.spyOn(Date, "now");
    nowSpy.mockReturnValue(20_000);
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="发送语音"]')?.click();
    });
    nowSpy.mockReturnValue(20_200);
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="发送语音消息"]')?.click();
    });
    expect(onError).toHaveBeenCalledWith(VOICE_TOO_SHORT);
    expect(mockApi.filesUpload).not.toHaveBeenCalled();

    // 2. Re-render without replyTo, re-record (> 1s) and send -> must not leak rs-short-1
    await act(async () => {
      root.render(
        <VoiceRecorder
          convId="dm-pa"
          replyTo={null}
          captureReplyRef={captureReplyRef}
          onSent={onSent}
          onError={onError}
        />,
      );
    });
    nowSpy.mockReturnValue(30_000);
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="发送语音"]')?.click();
    });
    nowSpy.mockReturnValue(31_500);
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="发送语音消息"]')?.click();
    });
    nowSpy.mockRestore();

    expect(mockApi.filesUpload).toHaveBeenCalledTimes(1);
    expect(mockWs.sendChat).toHaveBeenCalledWith("dm-pa", "", uploadedAtt, undefined);
    expect(onSent).toHaveBeenCalledWith("dm-pa", undefined);

    await act(async () => root.unmount());
  });

  it("preserves re-selected AI reply target in ChatComposer if changed during slow voice upload", async () => {
    resetSessionState();
    mockApi.sessionGen = 1;
    const stopTrack = vi.fn();
    Object.defineProperty(navigator, "mediaDevices", {
      value: {
        getUserMedia: vi.fn().mockResolvedValue({ getTracks: () => [{ stop: stopTrack }] }),
      },
      configurable: true,
    });
    installFakeMediaRecorder();

    const uploadDeferred = deferred<{
      id: string;
      file_name: string;
      mime: string;
      size: number;
      duration_ms: number;
    }>();
    mockApi.filesUpload.mockReturnValueOnce(uploadDeferred.promise);

    const conv = makeConv("dm-pa");
    const msg1 = makeMsg({ id: "task-msg-100", conversation_id: "dm-pa", seq: 10, content: "结果一" });
    const initialDraftReply = { ...toDraftAiReplyTarget(msg1), selection_id: "rs-initial" };
    setState({
      me: {
        id: "owner-1",
        username: "owner",
        display_name: "主人",
        role: "admin",
        last_seen_at: null,
      },
      conversations: [conv],
      activeConv: "dm-pa",
      messages: { "dm-pa": [msg1] },
      replyingTo: msg1,
    });
    patchDraftAi("dm-pa", { reply_to: initialDraftReply });

    const composerRef = createRef<ComposerHandle>();
    const viewOwnerRef = { current: {} };
    const root = createRoot(container);
    await act(async () => {
      root.render(
        <ChatComposer
          ref={composerRef}
          conv={conv}
          readonly={false}
          isLocalSupDm={false}
          members={[]}
          msMode={false}
          ms={null}
          activeConvHasSupervisor={true}
          activeSupervisorTarget={{ bot_user_id: "agent-1", username: "pa_1" }}
          starterSummary={null}
          isActiveSupervisorLocal={false}
          onShowHint={vi.fn()}
          onRestoreSelection={vi.fn()}
          msSelectedCount={0}
          reuseUrls={{}}
          emojiPickOpen={false}
          mutBusy={false}
          mutErr={null}
          viewOwnerRef={viewOwnerRef}
          onSetMutBusy={vi.fn()}
          onSetMutErr={vi.fn()}
          onClearEmojiPick={vi.fn()}
          onOpenPoll={vi.fn()}
          onOpenPendingFilePreview={vi.fn()}
          onOpenReusePreview={vi.fn()}
          onClearStagedPreviewForFile={vi.fn()}
          onClearStagedPreviewForFiles={vi.fn()}
          onClearStagedPreviewForReuse={vi.fn()}
          onOpenBatchForward={vi.fn()}
          onExitMultiSelect={vi.fn()}
          onScrollToBottom={vi.fn()}
        />,
      );
    });

    const nowSpy = vi.spyOn(Date, "now");
    nowSpy.mockReturnValue(40_000);
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="发送语音"]')?.click();
    });
    nowSpy.mockReturnValue(41_500);
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="发送语音消息"]')?.click();
    });
    nowSpy.mockRestore();

    // While upload is in flight, user re-selects the same message with a fresh selection_id
    const reselectedDraftReply = { ...toDraftAiReplyTarget(msg1), selection_id: "rs-reselected" };
    await act(async () => {
      patchDraftAi("dm-pa", { reply_to: reselectedDraftReply });
      setState({ replyingTo: { ...msg1 } });
    });

    await act(async () => {
      uploadDeferred.resolve({
        id: "att-voice-slow",
        file_name: "voice.webm",
        mime: "audio/webm;codecs=opus",
        size: 128,
        duration_ms: 1500,
      });
    });

    expect(mockWs.sendChat).toHaveBeenCalledTimes(1);
    expect(getState().replyingTo?.id).toBe("task-msg-100");
    expect(getDraft("dm-pa")?.ai?.reply_to?.selection_id).toBe("rs-reselected");

    await act(async () => root.unmount());
  });
});

describe("MessageRow batch failure and personal agent retry UI", () => {
  let container: HTMLDivElement;

  beforeEach(() => {
    vi.clearAllMocks();
    resetSessionState();
    container = document.createElement("div");
    document.body.appendChild(container);
  });

  afterEach(() => {
    container.remove();
  });

  function renderRow(m: MessageView, isPersonalAgentActiveDm = true) {
    const conv = makeConv("dm-pa");
    const root = createRoot(container);
    act(() => {
      root.render(
        <MessageRow
          m={m}
          conv={conv}
          meId="owner-1"
          readonly={false}
          grouped={false}
          showTime={false}
          msMode={false}
          msSelected={false}
          isFlashing={false}
          isEmojiPickOpen={false}
          isPinned={false}
          isPollBusy={false}
          isSupervisorMsg={false}
          isSupervisorSender={false}
          isPersonalAgentActiveDm={isPersonalAgentActiveDm}
          members={[]}
          activeSupervisor={null}
          activeSupervisorHost={null}
          getMenuCtx={() => ({ meId: "owner-1", convType: "dm", myRole: "member", now: Date.now(), readOnly: false, serverSupportsRecall: true })}
          itemsFor={() => []}
          onToggleMs={vi.fn()}
          onBubblePointerDown={vi.fn()}
          onBubblePointerUp={vi.fn()}
          onBubbleClick={vi.fn()}
          onMsgContextMenu={vi.fn()}
          onStartReply={vi.fn()}
          onCopy={vi.fn()}
          onForward={vi.fn()}
          onOpenMenu={vi.fn()}
          onOpenSheet={vi.fn()}
          onSetEmojiPick={vi.fn()}
          onToggleReaction={vi.fn()}
          onStartEdit={vi.fn()}
          onRecall={vi.fn()}
          onPin={vi.fn()}
          onFavorite={vi.fn()}
          onReedit={vi.fn()}
          onJumpPreview={vi.fn()}
          onOpenPreview={vi.fn()}
          onOpenRecord={vi.fn()}
          onOpenSupDrawer={vi.fn()}
          onSetPollBusy={vi.fn()}
          onSetMutErr={vi.fn()}
        />,
      );
    });
    return root;
  }

  it("shows batch retry & cancel buttons on failed batch item and invokes batch actions", async () => {
    mockApi.cancelBatch.mockResolvedValue({ batch_id: "b-9", status: "cancelled", received_count: 1, item_count: 3 });
    const failedBatchMsg = makeMsg({
      id: "client:cm-9",
      seq: 0,
      sender_id: "owner-1",
      sender_name: "主人",
      content: "[图片]",
      send_error: "发送超时，请重试",
      ai_context: { batch: { id: "b-9", index: 1, count: 3 } },
    });
    const root = renderRow(failedBatchMsg);
    const bar = container.querySelector('[data-testid="batch-send-fail"]');
    expect(bar?.textContent).toContain("第 2/3 项发送失败");
    const buttons = Array.from(bar!.querySelectorAll("button"));
    expect(buttons.map((b) => b.textContent)).toEqual(["重试", "取消本批"]);
    await act(async () => {
      buttons[0].click();
    });
    expect(mockWs.retryOutboxBatch).toHaveBeenCalledWith("b-9");
    await act(async () => {
      buttons[1].click();
    });
    expect(mockApi.cancelBatch).toHaveBeenCalledWith("b-9");
    await act(async () => root.unmount());
  });

  it("shows in-place retry & switch model buttons on retryable failure notice and deduplicates synchronous double click", async () => {
    let resolveRetry!: (v: unknown) => void;
    mockApi.retryInput.mockImplementationOnce(
      () => new Promise((resolve) => { resolveRetry = resolve; }),
    );
    const notice = makeMsg({
      id: "notice-9",
      seq: 5,
      personal_agent_retry_input_id: "input-9",
    });
    setState({ conversations: [makeConv("dm-pa")], messages: { "dm-pa": [notice] } });
    const root = renderRow(notice, true);
    const bar = container.querySelector('[data-testid="pa-retry-bar"]');
    expect(bar).not.toBeNull();
    const retryBtn = Array.from(bar!.querySelectorAll("button")).find((b) => b.textContent === "重试")!;
    const switchBtn = Array.from(bar!.querySelectorAll("button")).find((b) => b.textContent === "切换模型")!;
    await act(async () => {
      retryBtn.click();
      retryBtn.click();
    });
    expect(mockApi.retryInput).toHaveBeenCalledTimes(1);
    expect(mockApi.retryInput).toHaveBeenCalledWith("input-9");
    await act(async () => {
      resolveRetry({ input_id: "input-9", seq: 1, status: "pending" });
    });
    await act(async () => {
      switchBtn.click();
    });
    expect(getState().tab).toBe("me");
    expect(getState().personalAgentSettingsJump).toBe(1);
    await act(async () => root.unmount());
  });

  it("retries attachment image access once wsReady recovers after an offline load failure", async () => {
    setState({ wsReady: false });
    mockApi.filesAccess
      .mockRejectedValueOnce(new Error("offline"))
      .mockResolvedValueOnce({ url: "http://127.0.0.1/v1/files/att-offline/thumb", expiresAt: Date.now() + 60_000 });
    const root = createRoot(container);
    const att = {
      id: "att-offline",
      file_name: "shot.png",
      mime: "image/png",
      size: 128,
      has_thumb: true,
      duration_ms: null,
      width: 100,
      height: 100,
    };
    await act(async () => {
      root.render(<AttachmentImage attachment={att} fallback={<div data-testid="img-fb">ph</div>} />);
    });
    expect(container.querySelector('[data-testid="img-fb"]')).not.toBeNull();
    expect(mockApi.filesAccess).toHaveBeenCalledTimes(1);

    await act(async () => {
      setState({ wsReady: true });
    });
    expect(mockApi.filesAccess).toHaveBeenCalledTimes(2);
    expect(container.querySelector("img")?.getAttribute("src")).toBe("http://127.0.0.1/v1/files/att-offline/thumb");

    // 已加载成功后再次断网重连不再重复拉取
    await act(async () => {
      setState({ wsReady: false });
    });
    await act(async () => {
      setState({ wsReady: true });
    });
    expect(mockApi.filesAccess).toHaveBeenCalledTimes(2);
    await act(async () => root.unmount());
  });
});
