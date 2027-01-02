// @vitest-environment happy-dom
(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
import { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ApiError, clearSession, getServer, saveSession } from "../../api";
import {
  applyUpdatedMessage,
  getState,
  personalAgentAccountKeyOf,
  resetSessionState,
  setState,
} from "../../store";
import type {
  ConversationView,
  MessageTaskDetailView,
  MessageView,
  PersonalAgentMessageStatusView,
  PersonalAgentView,
  WsOut,
} from "../../types";

const mockApi = vi.hoisted(() => ({
  messageDetail: vi.fn(),
  taskAction: vi.fn(),
  msgsRefresh: vi.fn(),
  filesAccess: vi.fn(),
}));

const mockWs = vi.hoisted(() => ({
  refreshPersonalAgent: vi.fn(),
}));

vi.mock("../../api", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../api")>();
  return {
    ...actual,
    msgs: { ...actual.msgs, refresh: mockApi.msgsRefresh },
    files: { ...actual.files, access: mockApi.filesAccess },
    personalAgentApi: {
      ...actual.personalAgentApi,
      messageDetail: mockApi.messageDetail,
      taskAction: mockApi.taskAction,
    },
  };
});

vi.mock("../../ws", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../ws")>();
  return {
    ...actual,
    refreshPersonalAgent: mockWs.refreshPersonalAgent,
  };
});

import {
  applyPersonalAgentTaskUpdate,
  handlePersonalAgentTaskUpdated,
  resetPaTaskWsState,
} from "../../personalAgentTaskSync";
import { setPaTaskWsBridge } from "../../ws";
import PersonalAgentTaskBlock from "./PersonalAgentTaskBlock";
import {
  executePersonalAgentTaskAction,
  fetchMessageTaskDetail,
  getCachedMessageTaskDetail,
  invalidateMessageTaskDetails,
  resetPersonalAgentTaskCache,
  taskExecutorLabel,
  taskStatusMeta,
} from "./personalAgentTask";

function makeStatus(
  overrides: Partial<PersonalAgentMessageStatusView> = {},
): PersonalAgentMessageStatusView {
  return {
    task_id: "task-1",
    operation_id: "op-1",
    event_id: null,
    link_source: "operation_reply",
    task_kind: "local_tool",
    executor: "write_file",
    status: "waiting",
    task_status: "waiting",
    cancel_requested: false,
    has_detail: true,
    has_instruction: true,
    has_result: false,
    artifact_count: 0,
    approval_pending: true,
    approval_id: "appr-1",
    approval_callback_supported: true,
    can_cancel: true,
    can_approve: true,
    can_reject: true,
    ...overrides,
  };
}

function makeMsg(id: string, seq: number, overrides: Partial<MessageView> = {}): MessageView {
  return {
    id,
    conversation_id: "dm-pa",
    seq,
    sender_id: "agent-1",
    sender_username: "pa_1",
    sender_name: "青岚",
    content: "任务消息",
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
    last_seq: 2,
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
    primary_model_id: "m1",
    summary_model_id: null,
    summary_follows_primary: true,
    effective_summary_model_id: "m1",
    stt_model_id: null,
    updated_at: "2026-01-01T00:00:00Z",
    ...overrides,
  };
}

function makeDetail(overrides: Partial<MessageTaskDetailView> = {}): MessageTaskDetailView {
  return {
    message_id: "m-1",
    conversation_id: "dm-pa",
    link_source: "operation_reply",
    task_id: "task-1",
    task_kind: "harness",
    executor: "codex",
    title: "检查登录页",
    status: "completed",
    task_status: "completed",
    approval_pending: false,
    cancel_requested: false,
    target: {
      host_id: "host-1",
      host_name: "办公室台式机",
      host_online: true,
      host_authorized: true,
      project_id: "proj-1",
      project_name: "晨光项目",
      work_dir: "/srv/work",
      native_session_id: "sess-a04",
      native_turn_id: "turn-1",
    },
    operation: {
      id: "op-1",
      seq: 1,
      kind: "create",
      tool_name: "harness_start",
      status: "completed",
      dispatch_state: "delivered",
      queued_while_offline: false,
      verbatim: true,
      source_message_id: "m-src-1",
      reply_message_id: "m-1",
      source_recalled: false,
      instruction: "原始规划指令",
      delivered_instruction: "  第一行缩进\r\n    第二行原样指令  ",
      delivered_instruction_truncated: false,
      delivered_attachments: [],
      params: {},
      attachments: [],
      approval: {
        required: false,
        callback_supported: true,
        native_ui_required: false,
      },
      created_at: "2026-01-01T00:00:00Z",
      updated_at: "2026-01-01T00:00:01Z",
    },
    event: {
      id: "ev-1",
      external_event_id: "ext-1",
      kind: "completed",
      summary: "摘要文案",
      content: "## 结果标题\n\n<script>window.__xss=1</script>\n![外链图](https://evil.example/a.png)\n[危险链接](https://evil.example/jump)\nhttps://evil.example/bare\n\n```ts\nconst safe = 1;\n```",
      text_status: "full",
      content_truncated: false,
      content_chars: 140,
      occurred_at: "2026-01-01T00:00:02Z",
    },
    artifacts: [],
    task_artifact_count: 0,
    actions: {
      can_cancel: false,
      can_approve: false,
      can_reject: false,
      approval_callback_supported: true,
      native_ui_required: false,
    },
    created_at: "2026-01-01T00:00:00Z",
    updated_at: "2026-01-01T00:00:02Z",
    ...overrides,
  };
}

describe("personalAgentTaskSync & selectMessage isolation", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    resetPersonalAgentTaskCache();
    resetPaTaskWsState();
    setState(resetSessionState());
    mockApi.msgsRefresh.mockResolvedValue({ messages: [], has_more: false });
    mockWs.refreshPersonalAgent.mockResolvedValue(null);
  });

  afterEach(() => {
    setPaTaskWsBridge(null);
  });

  it("isolates per-turn message updates and clears task state on recall", () => {
    const m1 = makeMsg("m-turn1", 1, {
      personal_agent_task: makeStatus({
        operation_id: "op-1",
        status: "completed",
        task_status: "completed",
        approval_pending: false,
        approval_id: null,
        can_cancel: false,
        can_approve: false,
        can_reject: false,
      }),
    });
    const m2 = makeMsg("m-turn2", 2, {
      personal_agent_task: makeStatus({
        operation_id: "op-2",
        status: "queued",
        task_status: "queued",
        approval_pending: false,
        approval_id: null,
        can_cancel: true,
        can_approve: false,
        can_reject: false,
      }),
    });

    setState({
      conversations: [makeConv("dm-pa")],
      messages: { "dm-pa": [m1, m2] },
      personalAgent: makePaView(),
      personalAgentAccountKey: personalAgentAccountKeyOf(getServer(), "owner-1"),
      personalAgentStatus: "ready",
    });

    // Turn 2 enters waiting approval while Turn 1 stays completed (never flips back!)
    const frame: Extract<WsOut, { type: "personal_agent_task_updated" }> = {
      type: "personal_agent_task_updated",
      conversation_id: "dm-pa",
      task_id: "task-1",
      task_status: "waiting",
      cancel_requested: false,
      message_ids: ["m-turn2", "m-turn1"],
      message_updates: [
        {
          message_id: "m-turn2",
          status: "waiting",
          approval_pending: true,
          can_cancel: true,
          can_approve: true,
          can_reject: true,
          artifact_count: 0,
        },
        {
          message_id: "m-turn1",
          status: "completed",
          approval_pending: false,
          can_cancel: false,
          can_approve: false,
          can_reject: false,
          artifact_count: 1,
        },
      ],
      operation_id: "op-2",
      operation_status: "waiting",
      approval_status: "pending",
      artifact_count: 1,
      updated_at: "2026-01-01T00:01:00.000000Z",
    };

    setState((cur) => applyPersonalAgentTaskUpdate(cur, frame));
    const list = getState().messages["dm-pa"];
    expect(list[0].personal_agent_task?.status).toBe("completed");
    expect(list[0].personal_agent_task?.approval_pending).toBe(false);
    expect(list[0].personal_agent_task?.can_approve).toBe(false);
    expect(list[0].personal_agent_task?.artifact_count).toBe(1);
    expect(list[1].personal_agent_task?.status).toBe("waiting");
    expect(list[1].personal_agent_task?.approval_pending).toBe(true);
    expect(list[1].personal_agent_task?.can_approve).toBe(true);

    // Recalling m-turn2 clears personal_agent_task via selectMessage
    setState((cur) =>
      applyUpdatedMessage(cur, {
        ...m2,
        content: "",
        deleted_at: "2026-01-01T00:02:00Z",
        recalled: true,
        edit_version: 1,
        personal_agent_task: undefined,
      }),
    );
    expect(getState().messages["dm-pa"][1].personal_agent_task).toBeUndefined();
  });

  it("drops out-of-order older WS frames, triggers targeted refresh on legacy frames, and never exposes raw English status codes", async () => {
    const m1 = makeMsg("m-1", 1, {
      personal_agent_task: makeStatus({ status: "waiting", approval_pending: true }),
    });
    setState({
      conversations: [makeConv("dm-pa")],
      messages: { "dm-pa": [m1] },
      personalAgent: makePaView(),
      personalAgentStatus: "ready",
    });

    // Newer completed frame arrives first
    handlePersonalAgentTaskUpdated(
      {
        type: "personal_agent_task_updated",
        conversation_id: "dm-pa",
        task_id: "task-1",
        task_status: "completed",
        cancel_requested: false,
        message_ids: ["m-1"],
        message_updates: [
          {
            message_id: "m-1",
            status: "completed",
            approval_pending: false,
            can_cancel: false,
            can_approve: false,
            can_reject: false,
            artifact_count: 1,
          },
        ],
        operation_id: "op-1",
        operation_status: "completed",
        artifact_count: 1,
        updated_at: "2026-01-01T00:05:00.000000Z",
      },
      () => true,
    );
    expect(getState().messages["dm-pa"][0].personal_agent_task?.status).toBe("completed");
    expect(getState().messages["dm-pa"][0].personal_agent_task?.approval_pending).toBe(false);

    // Delayed older waiting frame arrives out-of-order -> MUST be dropped!
    handlePersonalAgentTaskUpdated(
      {
        type: "personal_agent_task_updated",
        conversation_id: "dm-pa",
        task_id: "task-1",
        task_status: "waiting",
        cancel_requested: false,
        message_ids: ["m-1"],
        message_updates: [
          {
            message_id: "m-1",
            status: "waiting",
            approval_pending: true,
            can_cancel: true,
            can_approve: true,
            can_reject: true,
            artifact_count: 0,
          },
        ],
        operation_id: "op-1",
        operation_status: "waiting",
        approval_status: "pending",
        artifact_count: 0,
        updated_at: "2026-01-01T00:04:00.000000Z",
      },
      () => true,
    );
    expect(getState().messages["dm-pa"][0].personal_agent_task?.status).toBe("completed");
    expect(getState().messages["dm-pa"][0].personal_agent_task?.approval_pending).toBe(false);

    // Frame for a different conversation is ignored
    handlePersonalAgentTaskUpdated(
      {
        type: "personal_agent_task_updated",
        conversation_id: "other-dm",
        task_id: "task-1",
        task_status: "failed",
        cancel_requested: false,
        message_ids: ["m-1"],
        message_updates: [],
        artifact_count: 0,
        updated_at: "2026-01-01T00:06:00.000000Z",
      },
      () => true,
    );
    expect(getState().messages["dm-pa"][0].personal_agent_task?.status).toBe("completed");

    // 409 conflict during action surfaces Chinese message and triggers targeted refresh
    mockApi.taskAction.mockRejectedValueOnce(
      new ApiError(409, "already decided", { code: "approval_already_decided" }),
    );
    const conflict = await executePersonalAgentTaskAction({
      convId: "dm-pa",
      messageId: "m-1",
      taskId: "task-1",
      action: "approve",
      statusView: makeStatus({ operation_id: "op-1", approval_id: "appr-1" }),
    });
    expect(conflict.ok).toBe(false);
    expect(conflict.retryable).toBe(false);
    expect(conflict.message).toContain("已完成处理");
    expect(mockApi.msgsRefresh).toHaveBeenCalledWith("dm-pa", ["m-1"]);

    // All status labels are concise Chinese (never raw English)
    for (const raw of ["queued", "running", "progress", "waiting", "completed", "failed", "canceled", "superseded", "reconciling", "mystery_state"]) {
      const label = taskStatusMeta(raw).label;
      expect(label).not.toMatch(/[a-z_]/i);
    }
  });
});

describe("PersonalAgentTaskBlock UI, security, actions & cache lifecycle", () => {
  let container: HTMLDivElement;

  beforeEach(() => {
    vi.clearAllMocks();
    resetPersonalAgentTaskCache();
    setState(resetSessionState());
    container = document.createElement("div");
    document.body.appendChild(container);
    mockApi.msgsRefresh.mockResolvedValue({ messages: [], has_more: false });
    mockApi.filesAccess.mockResolvedValue({ url: "blob:local-thumb", expiresAt: Date.now() + 60_000 });
    mockWs.refreshPersonalAgent.mockResolvedValue(null);
  });

  afterEach(() => {
    container.remove();
  });

  it("keeps details collapsed by default, renders safe Markdown without executing HTML/links/external images, and hides recalled instructions", async () => {
    const task = makeStatus({
      task_kind: "harness",
      executor: "codex",
      status: "completed",
      task_status: "completed",
      approval_pending: false,
      approval_id: null,
      can_cancel: false,
      can_approve: false,
      can_reject: false,
      has_instruction: true,
      has_result: true,
      artifact_count: 1,
    });
    const msg = makeMsg("m-1", 1, { personal_agent_task: task });
    const detail = makeDetail({
      artifacts: [
        {
          artifact_id: "art-1",
          attachment_id: "att-1",
          message_id: "m-art-1",
          task_id: "task-1",
          operation_id: "op-1",
          event_id: "ev-1",
          source: "host_upload",
          available: true,
          file_name: "report.md",
          mime: "text/markdown",
          size: 2048,
          has_thumb: false,
          created_at: "2026-01-01T00:00:02Z",
        },
        {
          artifact_id: "art-2",
          attachment_id: "att-2",
          task_id: "task-1",
          source: "host_upload",
          available: false,
          has_thumb: false,
          created_at: "2026-01-01T00:00:02Z",
        },
      ],
    });
    mockApi.messageDetail.mockResolvedValueOnce(detail);

    const onOpenPreview = vi.fn();
    const root = createRoot(container);
    await act(async () => {
      root.render(
        <PersonalAgentTaskBlock
          m={msg}
          convId="dm-pa"
          task={task}
          interactive
          onOpenPreview={onOpenPreview}
        />,
      );
    });

    // Collapsed by default -> zero GET /detail calls
    expect(mockApi.messageDetail).not.toHaveBeenCalled();

    // Expand instruction -> calls GET /detail once and preserves verbatim whitespace
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="pa-toggle-instruction"]')?.click();
    });
    expect(mockApi.messageDetail).toHaveBeenCalledTimes(1);
    expect(mockApi.messageDetail).toHaveBeenCalledWith("m-1");
    expect(container.querySelector('[data-testid="pa-delivered-instruction"]')?.textContent).toBe(
      "  第一行缩进\r\n    第二行原样指令  ",
    );

    // Expand full result -> reuses cached detail, renders safe Markdown with no script/img/a
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="pa-toggle-result"]')?.click();
    });
    await vi.waitFor(() => {
      expect(container.querySelector('[data-testid="pa-result-markdown"] h2')).not.toBeNull();
    });
    expect(mockApi.messageDetail).toHaveBeenCalledTimes(1);
    const mdRoot = container.querySelector('[data-testid="pa-result-markdown"]')!;
    expect(mdRoot.querySelector("script")).toBeNull();
    expect(mdRoot.querySelector("img")).toBeNull();
    expect(mdRoot.querySelector("a")).toBeNull();
    expect(mdRoot.textContent).toContain("<script>window.__xss=1</script>");
    expect(mdRoot.textContent).toContain("[图片：外链图]");
    // Code block copy button remains interactive
    expect(mdRoot.querySelector('button[aria-label="复制代码"]')).not.toBeNull();

    // Artifacts: available clickable to preview, unavailable shown as unavailable
    const artSection = container.querySelector('[data-testid="pa-artifacts-list"]')!;
    expect(artSection.textContent).toContain("report.md");
    expect(artSection.textContent).toContain("产物已不可用或已撤回");
    await act(async () => {
      Array.from(artSection.querySelectorAll("button")).find((b) =>
        b.textContent?.includes("report.md"),
      )?.click();
    });
    expect(onOpenPreview).toHaveBeenCalledTimes(1);
    expect(onOpenPreview.mock.calls[0][0].id).toBe("att-1");

    // Source recall while open refreshes detail and hides instruction
    mockApi.messageDetail.mockResolvedValueOnce(
      makeDetail({
        operation: {
          ...detail.operation!,
          source_recalled: true,
          instruction: "",
          delivered_instruction: null,
          attachments: [],
        },
      }),
    );
    await act(async () => {
      setState({
        personalAgentTaskEvent: {
          seq: 1,
          convId: "dm-pa",
          messageIds: ["m-1"],
          recalled: true,
        },
      });
    });
    expect(container.querySelector('[data-testid="pa-delivered-instruction"]')).toBeNull();
    expect(container.querySelector('[data-testid="pa-source-recalled"]')?.textContent).toContain("原消息已撤回");

    await act(async () => root.unmount());
  });

  it("shows pending delivery text when delivered_instruction is null, distinguishes text_status, and stays non-interactive in multi-select", async () => {
    const task = makeStatus({
      status: "queued",
      task_status: "queued",
      approval_pending: false,
      approval_id: null,
      can_cancel: true,
      can_approve: false,
      can_reject: false,
      has_instruction: true,
      has_result: true,
    });
    const msg = makeMsg("m-q", 2, { personal_agent_task: task });
    mockApi.messageDetail.mockResolvedValueOnce(
      makeDetail({
        message_id: "m-q",
        status: "queued",
        operation: {
          ...makeDetail().operation!,
          status: "queued",
          queued_while_offline: true,
          delivered_instruction: null,
          instruction: "等上线后执行",
        },
        event: {
          id: "ev-2",
          external_event_id: "ext-2",
          kind: "completed",
          summary: "仅摘要内容",
          content: "",
          text_status: "summary_only",
          content_truncated: false,
          content_chars: 0,
          occurred_at: "2026-01-01T00:00:02Z",
        },
      }),
    );

    const root = createRoot(container);
    await act(async () => {
      root.render(
        <PersonalAgentTaskBlock m={msg} convId="dm-pa" task={task} interactive onOpenPreview={vi.fn()} />,
      );
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="pa-toggle-instruction"]')?.click();
      container.querySelector<HTMLButtonElement>('[data-testid="pa-toggle-result"]')?.click();
    });
    expect(container.querySelector('[data-testid="pa-delivery-pending"]')?.textContent).toContain("待发送");
    expect(container.querySelector('[data-testid="pa-text-status"]')?.textContent).toContain("仅返回摘要");

    // Multi-select mode renders zero interactive controls
    await act(async () => {
      root.render(
        <PersonalAgentTaskBlock m={msg} convId="dm-pa" task={task} interactive={false} onOpenPreview={vi.fn()} />,
      );
    });
    expect(container.querySelector("button, a")).toBeNull();
    await act(async () => root.unmount());
  });

  it("uses exact operation_id/approval_id, preserves idempotent client_op_id on network retry, and renders native-only hint without callback buttons", async () => {
    const task = makeStatus({
      operation_id: "op-exact-2",
      approval_id: "appr-exact-2",
    });
    const msg = makeMsg("m-appr", 3, { personal_agent_task: task });
    setState({ conversations: [makeConv("dm-pa")], messages: { "dm-pa": [msg] } });

    mockApi.taskAction
      .mockRejectedValueOnce(new Error("offline"))
      .mockResolvedValueOnce({
        task: { id: "task-1", status: "queued", cancel_requested: false, updated_at: "2026-01-01T00:01:00Z" },
        operation: { id: "op-exact-2", status: "queued", approval_status: "approved", updated_at: "2026-01-01T00:01:00Z" },
        replayed: false,
      });

    const first = await executePersonalAgentTaskAction({
      convId: "dm-pa",
      messageId: "m-appr",
      taskId: "task-1",
      action: "approve",
      statusView: task,
    });
    expect(first.ok).toBe(false);
    expect(first.retryable).toBe(true);
    // Server status was NOT overwritten optimistically on failure
    expect(getState().messages["dm-pa"][0].personal_agent_task?.status).toBe("waiting");

    const second = await executePersonalAgentTaskAction({
      convId: "dm-pa",
      messageId: "m-appr",
      taskId: "task-1",
      action: "approve",
      statusView: task,
    });
    expect(second.ok).toBe(true);
    expect(mockApi.taskAction).toHaveBeenCalledTimes(2);
    const body1 = mockApi.taskAction.mock.calls[0][1];
    const body2 = mockApi.taskAction.mock.calls[1][1];
    expect(body1.operation_id).toBe("op-exact-2");
    expect(body1.approval_id).toBe("appr-exact-2");
    expect(body1.client_op_id).toBeTruthy();
    expect(body2.client_op_id).toBe(body1.client_op_id);
    expect(getState().messages["dm-pa"][0].personal_agent_task?.status).toBe("queued");

    // Native-only reminder (no operation_id, callback unsupported): shows hint, no buttons
    const nativeTask = makeStatus({
      task_kind: "harness",
      executor: "antigravity",
      operation_id: null,
      approval_id: null,
      approval_pending: true,
      approval_callback_supported: false,
      can_cancel: false,
      can_approve: false,
      can_reject: false,
    });
    const root = createRoot(container);
    await act(async () => {
      root.render(
        <PersonalAgentTaskBlock
          m={makeMsg("m-native", 4, { personal_agent_task: nativeTask })}
          convId="dm-pa"
          task={nativeTask}
          interactive
          onOpenPreview={vi.fn()}
        />,
      );
    });
    expect(container.querySelector('[data-testid="pa-approval-actions"]')).toBeNull();
    expect(container.querySelector('[data-testid="pa-native-hint"]')?.textContent).toContain("原生界面");
    await act(async () => root.unmount());
  });

  it("purges cached task detail on logout / session change", async () => {
    saveSession({
      user: { id: "u-a", username: "a", display_name: "A", role: "user", last_seen_at: null },
      access_token: "tok-a",
      refresh_token: "ref-a",
      access_expires_in: 900,
    });
    mockApi.messageDetail.mockResolvedValue(makeDetail({ message_id: "m-sess" }));
    await fetchMessageTaskDetail("m-sess");
    expect(mockApi.messageDetail).toHaveBeenCalledTimes(1);
    await fetchMessageTaskDetail("m-sess");
    expect(mockApi.messageDetail).toHaveBeenCalledTimes(1);

    clearSession(true);
    await fetchMessageTaskDetail("m-sess");
    expect(mockApi.messageDetail).toHaveBeenCalledTimes(2);
  });

  it("maps canonical claude and deepseek executor ids alongside legacy aliases (M-45)", async () => {
    expect(taskExecutorLabel("harness", "claude")).toBe("Claude Code");
    expect(taskExecutorLabel("harness", "claude_code")).toBe("Claude Code");
    expect(taskExecutorLabel("harness", "deepseek")).toBe("DeepSeek Harness");
    expect(taskExecutorLabel("harness", "dsh")).toBe("DeepSeek Harness");

    const claudeTask = makeStatus({ task_kind: "harness", executor: "claude" });
    const deepseekTask = makeStatus({ task_kind: "harness", executor: "deepseek" });
    const root = createRoot(container);
    await act(async () => {
      root.render(
        <div>
          <PersonalAgentTaskBlock
            m={makeMsg("m-claude", 10, { personal_agent_task: claudeTask })}
            convId="dm-pa"
            task={claudeTask}
            interactive
            onOpenPreview={vi.fn()}
          />
          <PersonalAgentTaskBlock
            m={makeMsg("m-deepseek", 11, { personal_agent_task: deepseekTask })}
            convId="dm-pa"
            task={deepseekTask}
            interactive
            onOpenPreview={vi.fn()}
          />
        </div>,
      );
    });
    expect(container.textContent).toContain("Claude Code");
    expect(container.textContent).toContain("DeepSeek Harness");
    await act(async () => root.unmount());
  });

  it("avoids duplicate GET /detail on first expand with pre-existing taskEvent and ignores stale inflight completion (L-21)", async () => {
    const task = makeStatus({
      task_kind: "harness",
      executor: "codex",
      status: "running",
      task_status: "running",
      approval_pending: false,
      approval_id: null,
      can_approve: false,
      can_reject: false,
      has_instruction: true,
      has_result: true,
    });
    const msg = makeMsg("m-l21", 12, { personal_agent_task: task });

    // Pre-existing personalAgentTaskEvent in store before user clicks expand
    setState({
      personalAgentTaskEvent: {
        seq: 5,
        convId: "dm-pa",
        messageIds: ["m-l21"],
      },
    });
    mockApi.messageDetail.mockResolvedValueOnce(
      makeDetail({ message_id: "m-l21", title: "首次展开详情" }),
    );

    const root = createRoot(container);
    await act(async () => {
      root.render(
        <PersonalAgentTaskBlock
          m={msg}
          convId="dm-pa"
          task={task}
          interactive
          onOpenPreview={vi.fn()}
        />,
      );
    });
    expect(mockApi.messageDetail).not.toHaveBeenCalled();

    // First expand sends exactly 1 GET /detail (NOT 2!)
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="pa-toggle-instruction"]')?.click();
    });
    expect(mockApi.messageDetail).toHaveBeenCalledTimes(1);
    expect(mockApi.messageDetail).toHaveBeenCalledWith("m-l21");

    // Subsequent live event while open refreshes detail
    mockApi.messageDetail.mockResolvedValueOnce(
      makeDetail({
        message_id: "m-l21",
        operation: {
          ...makeDetail().operation!,
          delivered_instruction: "实时更新后的指令",
        },
      }),
    );
    await act(async () => {
      setState({
        personalAgentTaskEvent: {
          seq: 6,
          convId: "dm-pa",
          messageIds: ["m-l21"],
        },
      });
    });
    expect(mockApi.messageDetail).toHaveBeenCalledTimes(2);
    expect(container.querySelector('[data-testid="pa-delivered-instruction"]')?.textContent).toBe(
      "实时更新后的指令",
    );

    await act(async () => root.unmount());

    // Out-of-order inflight completion: invalidated earlier request must not overwrite newer cache
    let resolveReq1!: (v: MessageTaskDetailView) => void;
    let resolveReq2!: (v: MessageTaskDetailView) => void;
    mockApi.messageDetail
      .mockImplementationOnce(() => new Promise((r) => { resolveReq1 = r; }))
      .mockImplementationOnce(() => new Promise((r) => { resolveReq2 = r; }));

    const p1 = fetchMessageTaskDetail("m-race");
    invalidateMessageTaskDetails(["m-race"]);
    const p2 = fetchMessageTaskDetail("m-race", { force: true });

    resolveReq2(makeDetail({ message_id: "m-race", title: "fresh-detail" }));
    await p2;
    expect(getCachedMessageTaskDetail("m-race")?.title).toBe("fresh-detail");

    resolveReq1(makeDetail({ message_id: "m-race", title: "stale-detail" }));
    await p1;
    expect(getCachedMessageTaskDetail("m-race")?.title).toBe("fresh-detail");

    // Subsequent non-forced read hits fresh cache with 0 extra requests
    const cached = await fetchMessageTaskDetail("m-race");
    expect(cached.title).toBe("fresh-detail");
    expect(mockApi.messageDetail).toHaveBeenCalledTimes(4);
  });

  it("shares operation mutex across bubbles, prevents same-tick double click, disables sibling buttons, and patches both bubbles (H-27)", async () => {
    const taskOp1 = makeStatus({
      task_id: "task-1",
      operation_id: "op-1",
      approval_id: "appr-1",
      status: "waiting",
      task_status: "waiting",
      approval_pending: true,
      can_approve: true,
      can_reject: true,
      can_cancel: true,
    });
    const taskOp2 = makeStatus({
      task_id: "task-1",
      operation_id: "op-2",
      approval_id: "appr-2",
      status: "waiting",
      task_status: "waiting",
      approval_pending: true,
      can_approve: true,
      can_reject: true,
      can_cancel: true,
    });
    const m1 = makeMsg("m-b1", 1, { personal_agent_task: taskOp1 });
    const m2 = makeMsg("m-b2", 2, { personal_agent_task: { ...taskOp1 } });
    const m3 = makeMsg("m-op2", 3, { personal_agent_task: taskOp2 });

    setState({
      conversations: [makeConv("dm-pa")],
      messages: { "dm-pa": [m1, m2, m3] },
    });

    let resolveAction!: (v: unknown) => void;
    mockApi.taskAction.mockImplementationOnce(
      () => new Promise((resolve) => { resolveAction = resolve; }),
    );

    const root = createRoot(container);
    const renderAll = () => {
      const msgsList = getState().messages["dm-pa"] ?? [];
      root.render(
        <div>
          {msgsList.map((msg) => (
            <div key={msg.id} data-msg-id={msg.id}>
              <PersonalAgentTaskBlock
                m={msg}
                convId="dm-pa"
                task={msg.personal_agent_task!}
                interactive
                onOpenPreview={vi.fn()}
              />
            </div>
          ))}
        </div>,
      );
    };
    await act(async () => renderAll());

    const btnIn = (msgId: string, label: string) =>
      Array.from(
        container.querySelectorAll<HTMLButtonElement>(`[data-msg-id="${msgId}"] button`),
      ).find((b) => b.textContent === label)!;

    const b1Approve = btnIn("m-b1", "允许执行");
    const b2Approve = btnIn("m-b2", "允许执行");
    const b2Reject = btnIn("m-b2", "拒绝");
    const b3Approve = btnIn("m-op2", "允许执行");

    // Same-tick double click on m-b1 invokes taskAction only once
    await act(async () => {
      b1Approve.click();
      b1Approve.click();
    });
    expect(mockApi.taskAction).toHaveBeenCalledTimes(1);

    // Sibling bubble sharing (task-1, op-1) is disabled while in flight; op-2 bubble stays enabled
    expect(b2Approve.disabled).toBe(true);
    expect(b2Reject.disabled).toBe(true);
    expect(b2Approve.textContent).toBe("提交中…");
    expect(b3Approve.disabled).toBe(false);

    // Direct competing action on m-b2 for same (task-1, op-1) is skipped
    const skipped = await executePersonalAgentTaskAction({
      convId: "dm-pa",
      messageId: "m-b2",
      taskId: "task-1",
      action: "reject",
      statusView: m2.personal_agent_task!,
    });
    expect(skipped).toEqual({ ok: true, skipped: true });
    expect(mockApi.taskAction).toHaveBeenCalledTimes(1);

    // Resolve action -> both m-b1 and m-b2 are patched, m-op2 stays waiting
    await act(async () => {
      resolveAction({
        task: { id: "task-1", status: "queued", cancel_requested: false, updated_at: "2026-01-01T00:01:00Z" },
        operation: { id: "op-1", status: "queued", approval_status: "approved", updated_at: "2026-01-01T00:01:00Z" },
        replayed: false,
      });
    });

    const updated = getState().messages["dm-pa"];
    expect(updated[0].personal_agent_task?.status).toBe("queued");
    expect(updated[0].personal_agent_task?.approval_pending).toBe(false);
    expect(updated[1].personal_agent_task?.status).toBe("queued");
    expect(updated[1].personal_agent_task?.approval_pending).toBe(false);
    expect(updated[2].personal_agent_task?.status).toBe("waiting");
    expect(updated[2].personal_agent_task?.approval_pending).toBe(true);

    await act(async () => root.unmount());
  });

  it("disables sibling bubble resolved via detail effectiveOpId, patches cancel targets accurately, and reuses client_op_id across retries (H-27)", async () => {
    // Sibling bubble without statusView.operation_id resolves effectiveOpId via detail
    const statusWithOp = makeStatus({
      task_id: "task-2",
      operation_id: "op-20",
      approval_id: "appr-20",
    });
    const statusNoOp = makeStatus({
      task_id: "task-2",
      operation_id: null,
      approval_id: null,
      has_instruction: true,
    });
    const mPrimary = makeMsg("m-prim", 1, { personal_agent_task: statusWithOp });
    const mDetailSibling = makeMsg("m-det", 2, { personal_agent_task: statusNoOp });
    const mTaskLevel = makeMsg("m-task", 3, {
      personal_agent_task: makeStatus({
        task_id: "task-2",
        operation_id: null,
        status: "running",
        task_status: "running",
        approval_pending: false,
        approval_id: null,
        can_approve: false,
        can_reject: false,
        can_cancel: true,
      }),
    });
    const mOtherQueued = makeMsg("m-other-q", 4, {
      personal_agent_task: makeStatus({
        task_id: "task-2",
        operation_id: "op-21",
        status: "queued",
        task_status: "queued",
        approval_pending: false,
        approval_id: null,
        can_approve: false,
        can_reject: false,
        can_cancel: true,
      }),
    });

    setState({
      conversations: [makeConv("dm-pa")],
      messages: { "dm-pa": [mPrimary, mDetailSibling, mTaskLevel, mOtherQueued] },
    });

    mockApi.messageDetail.mockResolvedValueOnce(
      makeDetail({
        message_id: "m-det",
        task_id: "task-2",
        actions: {
          can_cancel: true,
          can_approve: true,
          can_reject: true,
          approval_op_id: "op-20",
          approval_id: "appr-20",
          approval_callback_supported: true,
          native_ui_required: false,
        },
      }),
    );

    const root = createRoot(container);
    await act(async () => {
      root.render(
        <div>
          <div data-msg-id="m-prim">
            <PersonalAgentTaskBlock
              m={mPrimary}
              convId="dm-pa"
              task={statusWithOp}
              interactive
              onOpenPreview={vi.fn()}
            />
          </div>
          <div data-msg-id="m-det">
            <PersonalAgentTaskBlock
              m={mDetailSibling}
              convId="dm-pa"
              task={statusNoOp}
              interactive
              onOpenPreview={vi.fn()}
            />
          </div>
        </div>,
      );
    });

    // Expand m-det so it loads detail and resolves effectiveOpId = "op-20"
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-msg-id="m-det"] [data-testid="pa-toggle-instruction"]')?.click();
    });

    let resolveApprove!: (v: unknown) => void;
    mockApi.taskAction.mockImplementationOnce(
      () => new Promise((resolve) => { resolveApprove = resolve; }),
    );

    const btnIn = (msgId: string, label: string) =>
      Array.from(
        container.querySelectorAll<HTMLButtonElement>(`[data-msg-id="${msgId}"] button`),
      ).find((b) => b.textContent === label)!;

    await act(async () => {
      btnIn("m-prim", "允许执行").click();
    });
    expect(btnIn("m-det", "提交中…").disabled).toBe(true);

    await act(async () => {
      resolveApprove({
        task: { id: "task-2", status: "queued", cancel_requested: false, updated_at: "2026-01-01T00:01:00Z" },
        operation: { id: "op-20", status: "queued", approval_status: "approved", updated_at: "2026-01-01T00:01:00Z" },
        replayed: false,
      });
    });
    await act(async () => root.unmount());

    // Cancel retry reuses client_op_id and patches targetOpId + task-level bubble without forcing "canceled" while another op remains active
    mockApi.taskAction
      .mockRejectedValueOnce(new Error("timeout"))
      .mockResolvedValueOnce({
        task: { id: "task-2", status: "running", cancel_requested: true, updated_at: "2026-01-01T00:02:00Z" },
        operation: { id: "op-cancel-row", status: "canceled", approval_status: null, updated_at: "2026-01-01T00:02:00Z" },
        replayed: false,
      });

    const c1 = await executePersonalAgentTaskAction({
      convId: "dm-pa",
      messageId: "m-prim",
      taskId: "task-2",
      action: "cancel",
      statusView: statusWithOp,
    });
    expect(c1.ok).toBe(false);
    expect(c1.retryable).toBe(true);

    const c2 = await executePersonalAgentTaskAction({
      convId: "dm-pa",
      messageId: "m-det",
      taskId: "task-2",
      action: "cancel",
      statusView: { ...statusWithOp, operation_id: "op-20" },
    });
    expect(c2.ok).toBe(true);
    const req1 = mockApi.taskAction.mock.calls[1][1];
    const req2 = mockApi.taskAction.mock.calls[2][1];
    expect(req1.operation_id).toBe("op-20");
    expect(req2.client_op_id).toBe(req1.client_op_id);

    const afterCancel = getState().messages["dm-pa"];
    // m-prim (targetOpId=op-20) has cancel_requested=true, can_cancel=false
    expect(afterCancel[0].personal_agent_task?.cancel_requested).toBe(true);
    expect(afterCancel[0].personal_agent_task?.can_cancel).toBe(false);
    // m-task (!t.operation_id) reflects resp.task.status ("running"), NOT forced "canceled"
    expect(afterCancel[2].personal_agent_task?.status).toBe("running");
    expect(afterCancel[2].personal_agent_task?.cancel_requested).toBe(true);
    expect(afterCancel[2].personal_agent_task?.can_cancel).toBe(false);
    // m-other-q (op-21) untouched
    expect(afterCancel[3].personal_agent_task?.status).toBe("queued");
    expect(afterCancel[3].personal_agent_task?.can_cancel).toBe(true);
  });

  it("invalidates cached detail for sibling bubbles appearing after the acted-on message in list (H-27)", async () => {
    const sharedStatus = makeStatus({
      task_id: "task-inv",
      operation_id: "op-inv",
      approval_id: "appr-inv",
      status: "waiting",
      task_status: "waiting",
      approval_pending: true,
      can_approve: true,
      can_reject: true,
      can_cancel: true,
    });
    const mFirst = makeMsg("m-inv-1", 1, { personal_agent_task: sharedStatus });
    const mSecond = makeMsg("m-inv-2", 2, { personal_agent_task: { ...sharedStatus } });

    setState({
      conversations: [makeConv("dm-pa")],
      messages: { "dm-pa": [mFirst, mSecond] },
    });

    mockApi.messageDetail
      .mockResolvedValueOnce(
        makeDetail({
          message_id: "m-inv-2",
          task_id: "task-inv",
          status: "waiting",
          approval_pending: true,
          actions: {
            can_cancel: true,
            can_approve: true,
            can_reject: true,
            approval_op_id: "op-inv",
            approval_id: "appr-inv",
            approval_callback_supported: true,
            native_ui_required: false,
          },
        }),
      )
      .mockResolvedValueOnce(
        makeDetail({
          message_id: "m-inv-2",
          task_id: "task-inv",
          status: "queued",
          approval_pending: false,
          actions: {
            can_cancel: true,
            can_approve: false,
            can_reject: false,
            approval_callback_supported: true,
            native_ui_required: false,
          },
        }),
      );

    const beforeDetail = await fetchMessageTaskDetail("m-inv-2");
    expect(beforeDetail.approval_pending).toBe(true);

    mockApi.taskAction.mockResolvedValueOnce({
      task: { id: "task-inv", status: "queued", cancel_requested: false, updated_at: "2026-01-01T00:01:00Z" },
      operation: { id: "op-inv", status: "queued", approval_status: "approved", updated_at: "2026-01-01T00:01:00Z" },
      replayed: false,
    });

    const outcome = await executePersonalAgentTaskAction({
      convId: "dm-pa",
      messageId: "m-inv-1",
      taskId: "task-inv",
      action: "approve",
      statusView: sharedStatus,
    });
    expect(outcome.ok).toBe(true);

    const afterDetail = await fetchMessageTaskDetail("m-inv-2");
    expect(mockApi.messageDetail).toHaveBeenCalledTimes(2);
    expect(afterDetail.approval_pending).toBe(false);
    expect(afterDetail.actions.can_approve).toBe(false);
  });

  it("does not coalesce a non-forced fetchMessageTaskDetail onto an already-invalidated in-flight request (L-21)", async () => {
    let resolveReq1!: (v: MessageTaskDetailView) => void;
    let resolveReq2!: (v: MessageTaskDetailView) => void;
    mockApi.messageDetail
      .mockImplementationOnce(() => new Promise((r) => { resolveReq1 = r; }))
      .mockImplementationOnce(() => new Promise((r) => { resolveReq2 = r; }));

    const p1 = fetchMessageTaskDetail("m-coal");
    invalidateMessageTaskDetails(["m-coal"]);
    const p2 = fetchMessageTaskDetail("m-coal");
    expect(mockApi.messageDetail).toHaveBeenCalledTimes(2);

    resolveReq2(makeDetail({ message_id: "m-coal", title: "fresh-nonforced" }));
    const d2 = await p2;
    expect(d2.title).toBe("fresh-nonforced");
    expect(getCachedMessageTaskDetail("m-coal")?.title).toBe("fresh-nonforced");

    resolveReq1(makeDetail({ message_id: "m-coal", title: "stale-invalidated" }));
    await p1;
    expect(getCachedMessageTaskDetail("m-coal")?.title).toBe("fresh-nonforced");
  });
});
