// @vitest-environment happy-dom
import { act, StrictMode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { acp, hostControlApi, setServer, supervisors } from "../../api";
import { hostBridge } from "../../hostBridge";
import {
  applyAcpEvent,
  applyApprovalUpdated,
  applyLiveMessage,
  applyLocalHostEvent,
  applySubagentStreamEvent,
  applySupervisorActivity,
  getActiveBrainRunIds,
  getState,
  MAX_EVENTS_PER_BRAIN_RUN,
  resetSessionState,
  setActiveBrainRunIds,
  setBrainEventsDetail,
  setState,
} from "../../store";
import type {
  AcpHost,
  MessageView,
  SubagentRefView,
  SubagentRunView,
  SupervisorApprovalView,
  SupervisorView,
} from "../../types";
import { convPreview, stripMarkdownPreview } from "../chat/convPreview";
import { canForward, copyTextFor, isPending } from "../chat/msgMenu";
import ApprovalInlineBar from "./ApprovalInlineBar";
import supStyles from "./supervisor.module.css";
import IdentityProfileBinder, { reorderBindings } from "./IdentityProfileBinder";
import ModelProfileManager from "./ModelProfileManager";
import SubagentDrawer, { parseDiffLinesWithNumbers } from "./SubagentDrawer";
import { DialogHost } from "../Modal";
import SubagentRefPills from "./SubagentRefPills";
import SupervisorConfigModal from "./SupervisorConfigModal";
import SupervisorStepBar from "./SupervisorStepBar";
import {
  buildNormalizedSteps,
  extractRemoteBrainHistoryRuns,
  matchBrainRunsToMessages,
  mergeBrainEvents,
  mergeBrainRunsWithLiveEvents,
  mergeRefreshedBrainRuns,
  replyDisplaysFinalText,
  resolveLiveRunSupervisor,
} from "./supervisorSteps";
import { useLightDismissDialog } from "../useLightDismissDialog";
import {
  formatThinkingBadge,
  isPiPreset,
  isSubagentActive,
  isSupervisorUser,
  subagentStateMeta,
} from "./supervisorMeta";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const invokeMock = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

const mounted: Array<{ root: Root; host: HTMLDivElement }> = [];
async function mount(node: React.ReactNode): Promise<HTMLDivElement> {
  const host = document.createElement("div");
  document.body.appendChild(host);
  const root = createRoot(host);
  mounted.push({ root, host });
  await act(async () => {
    root.render(node);
  });
  return host;
}

function enableDesktop(on: boolean) {
  const w = globalThis as { __TAURI_INTERNALS__?: unknown };
  if (on) w.__TAURI_INTERNALS__ = {};
  else delete w.__TAURI_INTERNALS__;
}

const baseRef: SubagentRefView = {
  run_id: "run-1",
  host_id: "host-1",
  conversation_id: "conv-1",
  identity_name: "代码审查官",
  agent_name: "Codex CLI",
  project_name: "chat",
  title: "Review chat repo",
  model: "xy-openai/gpt-6.2-astra",
  thinking_requested: "max",
  thinking_actual: "xhigh",
  status: "completed",
  elapsed_ms: 12400,
  can_drill_down: true,
};

const baseApproval: SupervisorApprovalView = {
  id: "appr-1",
  host_id: "host-1",
  conversation_id: "conv-1",
  message_id: "msg-appr-1",
  subagent_run_id: "run-1",
  identity_name: "代码审查官",
  project_name: "chat",
  tool_kind: "execute",
  tool_title: "运行 cargo test",
  command_preview: "cargo test --offline",
  status: "pending",
  can_operate: true,
  created_at: "2026-12-05T10:00:00Z",
};

const baseHost: AcpHost = {
  id: "host-1",
  name: "14X",
  os: "Windows",
  ip: "Client-Daemon",
  roots: ["C:\\projects"],
  online: true,
  latency_ms: 12,
  last_seen: "2026-12-05T10:00:00Z",
  my_role: "owner",
};

const baseSup: SupervisorView = {
  bot_user_id: "bot-1",
  username: "sup_14x",
  display_name: "14X 主管",
  host_id: "host-1",
  host_name: "14X",
  host_online: true,
  my_role: "owner",
  driver_kind: "acp_cli",
  driver_config: {},
  trigger_policy: "owner_only",
  allowed_sender_ids: [],
  notify_conv_ids: [],
  profile_md: "",
  profile_version: 1,
  max_parallel_workers: 3,
  max_hop_depth: 3,
  disabled_at: null,
  created_at: "2026-12-05T10:00:00Z",
  updated_at: "2026-12-05T10:00:00Z",
};

beforeEach(() => {
  localStorage.clear();
  sessionStorage.clear();
  setServer("http://127.0.0.1:18080");
  enableDesktop(false);
  invokeMock.mockReset();
  setState(resetSessionState());
});

afterEach(async () => {
  while (mounted.length) {
    const item = mounted.pop()!;
    await act(async () => {
      item.root.unmount();
    });
    item.host.remove();
  }
  enableDesktop(false);
  vi.restoreAllMocks();
});

describe("supervisorMeta helpers", () => {
  it("formats thinking badge including downgrade arrows", () => {
    expect(formatThinkingBadge("max", "max")).toBe("max");
    expect(formatThinkingBadge("max", "xhigh")).toBe("max → xhigh");
    expect(formatThinkingBadge("high", "")).toBe("high");
    expect(formatThinkingBadge("", "")).toBe("");
  });

  it("identifies Pi protocol and supervisor users", () => {
    expect(isPiPreset("pi")).toBe(true);
    expect(isPiPreset("codex")).toBe(false);
    expect(isSupervisorUser({ account_kind: "supervisor" })).toBe(true);
    expect(isSupervisorUser({ account_kind: "human" })).toBe(false);
    expect(isSubagentActive("running")).toBe(true);
    expect(isSubagentActive("completed")).toBe(false);
    expect(subagentStateMeta("waiting_approval").tone).toBe("warn");
  });
});

it("reserves a hashed dock host only while the subagent drawer is wide", async () => {
  const query = Object.assign(new EventTarget(), { matches: true });
  vi.spyOn(window, "matchMedia").mockReturnValue(query as unknown as MediaQueryList);
  const el = await mount(
    <div data-drawer-host="">
      <SubagentDrawer onClose={() => {}} />
    </div>,
  );
  const layout = el.querySelector<HTMLElement>("[data-drawer-host]")!;
  const dialog = el.querySelector<HTMLDialogElement>('dialog[data-testid="subagent-drawer"]')!;
  expect(dialog.open).toBe(true);
  expect(dialog.getAttribute("data-sup-drawer")).toBe("docked");
  expect(layout.style.getPropertyValue("--sup-drawer-w")).toBe("min(440px, 68vw)");

  await act(async () => {
    query.matches = false;
    query.dispatchEvent(Object.assign(new Event("change"), { matches: false }));
  });
  expect(dialog.open).toBe(true);
  expect(dialog.getAttribute("data-sup-drawer")).toBe("modal");
  expect(layout.style.getPropertyValue("--sup-drawer-w")).toBe("");
});

describe("SubagentRefPills", () => {
  it("renders compact clickable pill with thinking downgrade for viewers", async () => {
    const onOpen = vi.fn();
    const el = await mount(<SubagentRefPills refs={[baseRef]} onOpenSubagent={onOpen} />);
    const btn = el.querySelector<HTMLButtonElement>('[data-testid="subagent-ref-run-1"]');
    expect(btn).toBeTruthy();
    expect(btn!.textContent).toContain("代码审查官");
    expect(btn!.textContent).toContain("Codex CLI");
    expect(btn!.textContent).toContain("chat");
    expect(btn!.textContent).toContain("max → xhigh");
    await act(async () => {
      btn!.click();
    });
    expect(onOpen).toHaveBeenCalledWith(baseRef);
  });

  it("renders non-interactive locked pill for redacted group members", async () => {
    const redacted: SubagentRefView = {
      run_id: "run-2",
      host_id: "host-1",
      identity_name: "子代理",
      agent_name: "",
      project_name: "",
      title: "子代理任务",
      status: "completed",
      can_drill_down: false,
    };
    const el = await mount(<SubagentRefPills refs={[redacted]} onOpenSubagent={() => {}} />);
    expect(el.querySelector("button")).toBeNull();
    expect(el.textContent).toContain("子代理");
    expect(el.textContent).not.toContain("chat");
  });
});

describe("SupervisorStepBar", () => {
  it("uses aria-live=off during interstitial steps and role=alert on errors", async () => {
    const el = await mount(
      <SupervisorStepBar
        supervisorName="14X 主管"
        activity={{
          conversation_id: "conv-1",
          run_id: "br-1",
          phase: "tooling",
          label: "正在调用 代码审查官",
          detail: "chat",
          ts: Date.now(),
        }}
      />,
    );
    const bar = el.querySelector('[data-testid="supervisor-step-bar"]')!;
    expect(bar.getAttribute("role")).toBe("status");
    expect(bar.getAttribute("aria-live")).toBe("off");

    const onDismiss = vi.fn();
    const errEl = await mount(
      <SupervisorStepBar
        supervisorName="14X 主管"
        activity={{
          conversation_id: "conv-1",
          run_id: "br-2",
          phase: "error",
          label: "连续拦截工具达到上限",
          is_error: true,
          ts: Date.now(),
        }}
        onDismissError={onDismiss}
      />,
    );
    const errBar = errEl.querySelector('[data-testid="supervisor-step-bar"]')!;
    expect(errBar.getAttribute("role")).toBe("alert");
    expect(errBar.getAttribute("aria-live")).toBe("assertive");
  });

  it("collapses into a compact single line by default and expands inline steps on click", async () => {
    const onExpand = vi.fn();
    const onCancel = vi.fn();
    const el = await mount(
      <SupervisorStepBar
        supervisorName="14X 主管"
        activity={{
          conversation_id: "conv-1",
          run_id: "br-3",
          phase: "thinking",
          label: "正在思考...",
          thinking_requested: "low",
          thinking_actual: "low",
          ts: Date.now(),
        }}
        liveTrail={[
          {
            conversation_id: "conv-1",
            run_id: "br-3",
            phase: "starting",
            label: "正在冷启动 Codex 进程…",
            ts: Date.now() - 3000,
          },
          {
            conversation_id: "conv-1",
            run_id: "br-3",
            phase: "thinking",
            label: "正在思考...",
            detail: "检查项目结构",
            ts: Date.now(),
          },
        ]}
        onCancel={onCancel}
        onExpand={onExpand}
      />,
    );
    const bar = el.querySelector('[data-testid="supervisor-step-bar"]')!;
    expect(bar.classList.contains(supStyles["is-clickable"])).toBe(true);
    expect(bar.classList.contains(supStyles["is-expanded"])).toBe(false);
    expect(el.querySelector('[data-testid="supervisor-step-panel"]')).toBeNull();
    const trigger = el.querySelector<HTMLButtonElement>('[data-testid="supervisor-step-trigger"]')!;
    expect(trigger.getAttribute("aria-expanded")).toBe("false");

    await act(async () => {
      trigger.click();
    });
    expect(onExpand).toHaveBeenCalledTimes(1);
    expect(onCancel).not.toHaveBeenCalled();
    expect(trigger.getAttribute("aria-expanded")).toBe("true");
    const panel = el.querySelector('[data-testid="supervisor-step-panel"]')!;
    expect(panel).toBeTruthy();
    expect(panel.textContent).toContain("正在冷启动 Codex 进程…");
    expect(panel.textContent).toContain("检查项目结构");

    const cancelBtn = el.querySelector<HTMLButtonElement>('[data-testid="supervisor-step-cancel"]')!;
    await act(async () => {
      cancelBtn.click();
    });
    expect(onCancel).toHaveBeenCalledTimes(1);
    expect(trigger.getAttribute("aria-expanded")).toBe("true");

    const onDismiss = vi.fn();
    const errEl = await mount(
      <SupervisorStepBar
        supervisorName="14X 主管"
        activity={{
          conversation_id: "conv-1",
          run_id: "br-4",
          phase: "error",
          label: "执行失败",
          detail: "主管推理超时（600s）",
          is_error: true,
          ts: Date.now(),
        }}
        onDismissError={onDismiss}
      />,
    );
    expect(errEl.querySelector('[data-testid="supervisor-step-panel"]')).toBeNull();
    await act(async () => {
      errEl.querySelector<HTMLButtonElement>('[data-testid="supervisor-step-trigger"]')!.click();
    });
    expect(errEl.querySelector('[data-testid="supervisor-step-panel"]')?.textContent).toContain(
      "主管推理超时（600s）",
    );
    expect(onDismiss).not.toHaveBeenCalled();
    await act(async () => {
      errEl.querySelector<HTMLButtonElement>('[aria-label="关闭错误提示"]')!.click();
    });
    expect(onDismiss).toHaveBeenCalledTimes(1);
  });

  it("renders completed brain runs collapsed inline, coalesces thoughts, and hides duplicated final_text", async () => {
    const completedRun = {
      id: "br-done-1",
      conversation_id: "conv-1",
      trigger_kind: "chat_message",
      status: "completed",
      resumed: true,
      model: "test-model",
      thinking_requested: "high",
      thinking_actual: "high",
      final_text: "审查完毕",
      started_at: "2026-12-06T06:50:00Z",
      finished_at: "2026-12-06T06:50:12Z",
      events: [
        {
          id: 1,
          run_id: "br-done-1",
          conversation_id: "conv-1",
          seq: 1,
          kind: "thought",
          payload: { text: "先检查 " },
          created_at: "2026-12-06T06:50:01Z",
        },
        {
          id: 2,
          run_id: "br-done-1",
          conversation_id: "conv-1",
          seq: 2,
          kind: "thought",
          payload: { text: "diff 变更" },
          created_at: "2026-12-06T06:50:02Z",
        },
        {
          id: 3,
          run_id: "br-done-1",
          conversation_id: "conv-1",
          seq: 3,
          kind: "step",
          payload: { label: "调度子代理" },
          created_at: "2026-12-06T06:50:05Z",
        },
        {
          id: 4,
          run_id: "br-done-1",
          conversation_id: "conv-1",
          seq: 4,
          kind: "final_text",
          payload: { text: "审查完毕" },
          created_at: "2026-12-06T06:50:12Z",
        },
      ],
    };
    const el = await mount(
      <SupervisorStepBar supervisorName="14X 主管" run={completedRun} inline hasReplyMessage />,
    );
    const bar = el.querySelector('[data-testid="supervisor-step-bar"]')!;
    expect(bar.textContent).toContain("已完成");
    expect(bar.textContent).toContain("2 步");
    expect(bar.textContent).toContain("12s");
    expect(el.querySelector('[data-testid="supervisor-step-panel"]')).toBeNull();

    await act(async () => {
      el.querySelector<HTMLButtonElement>('[data-testid="supervisor-step-trigger"]')!.click();
    });
    const panel = el.querySelector('[data-testid="supervisor-step-panel"]')!;
    expect(panel.textContent).toContain("用户消息");
    expect(panel.textContent).toContain("热复用");
    expect(panel.textContent).toContain("先检查 diff 变更");
    expect(panel.textContent).toContain("调度子代理");
    expect(panel.textContent).not.toContain("审查完毕");
    expect(panel.textContent).not.toContain("chat_message");
  });

  it("matches completed brain runs to supervisor reply messages and fallback trigger messages", () => {
    const steps = buildNormalizedSteps({
      liveTrail: [
        {
          conversation_id: "conv-1",
          run_id: "br-live",
          phase: "thinking",
          label: "正在思考…",
          ts: 1000,
        },
      ],
    });
    expect(steps).toHaveLength(1);

    const matched = matchBrainRunsToMessages(
      [
        {
          id: "br-a",
          conversation_id: "conv-1",
          trigger_kind: "chat_message",
          source_server_msg_id: "m-user-1",
          status: "completed",
          resumed: false,
          model: "m",
          thinking_requested: "",
          thinking_actual: "",
          final_text: "done",
          started_at: "2026-12-06T06:50:00Z",
          finished_at: "2026-12-06T06:50:04Z",
        },
        {
          id: "br-b",
          conversation_id: "conv-1",
          trigger_kind: "chat_message",
          source_server_msg_id: "m-user-2",
          status: "cancelled",
          resumed: true,
          model: "m",
          thinking_requested: "",
          thinking_actual: "",
          started_at: "2026-12-06T06:51:00Z",
          finished_at: "2026-12-06T06:51:02Z",
        },
      ],
      [
        {
          id: "m-user-1",
          conversation_id: "conv-1",
          seq: 1,
          sender_id: "u1",
          sender_username: "alice",
          sender_name: "Alice",
          kind: "text",
          content: "hi",
          attachment: null,
          mentions: [],
          created_at: "2026-12-06T06:49:59Z",
        },
        {
          id: "m-sup-1",
          conversation_id: "conv-1",
          seq: 2,
          sender_id: "sup-1",
          sender_username: "sup_14x",
          sender_name: "14X 主管",
          kind: "text",
          content: "done",
          attachment: null,
          reply_to_id: "m-user-1",
          mentions: [],
          created_at: "2026-12-06T06:50:04Z",
        },
        {
          id: "m-user-2",
          conversation_id: "conv-1",
          seq: 3,
          sender_id: "u1",
          sender_username: "alice",
          sender_name: "Alice",
          kind: "text",
          content: "stop",
          attachment: null,
          mentions: [],
          created_at: "2026-12-06T06:50:59Z",
        },
      ],
      new Set(["sup-1"]),
    );
    expect(matched.beforeMessage["m-sup-1"]?.map((r) => r.id)).toEqual(["br-a"]);
    expect(matched.afterMessage["m-user-2"]?.map((r) => r.id)).toEqual(["br-b"]);
  });

  it("keeps final_text visible when run has no chat reply message (silent scheduled patrol)", async () => {
    const silentRun = {
      id: "br-sched-1",
      conversation_id: "conv-1",
      trigger_kind: "schedule",
      status: "completed",
      resumed: false,
      model: "test-model",
      thinking_requested: "",
      thinking_actual: "",
      final_text: "定时巡检正常：所有服务在线",
      started_at: "2026-12-06T07:00:00Z",
      finished_at: "2026-12-06T07:00:05Z",
      events: [
        {
          id: 10,
          run_id: "br-sched-1",
          conversation_id: "conv-1",
          seq: 1,
          kind: "step",
          payload: { label: "检查服务健康状态" },
          created_at: "2026-12-06T07:00:02Z",
        },
        {
          id: 11,
          run_id: "br-sched-1",
          conversation_id: "conv-1",
          seq: 2,
          kind: "final_text",
          payload: { text: "定时巡检正常：所有服务在线" },
          created_at: "2026-12-06T07:00:05Z",
        },
      ],
    };
    const el = await mount(
      <SupervisorStepBar supervisorName="14X 主管" run={silentRun} hasReplyMessage={false} />,
    );
    await act(async () => {
      el.querySelector<HTMLButtonElement>('[data-testid="supervisor-step-trigger"]')!.click();
    });
    const panel = el.querySelector('[data-testid="supervisor-step-panel"]')!;
    expect(panel.textContent).toContain("检查服务健康状态");
    expect(panel.textContent).toContain("定时巡检正常：所有服务在线");
  });

  it("matches runs per supervisor in multi-supervisor group chat and retains multiple silent scheduled runs", () => {
    const matchedGroup = matchBrainRunsToMessages(
      [
        {
          id: "br-sup-a-cancelled",
          conversation_id: "conv-grp",
          supervisor_bot_id: "sup-a",
          trigger_kind: "chat_message",
          source_server_msg_id: "m-trigger",
          status: "cancelled",
          resumed: false,
          model: "m",
          thinking_requested: "",
          thinking_actual: "",
          started_at: "2026-12-06T08:00:01Z",
          finished_at: "2026-12-06T08:00:02Z",
        },
        {
          id: "br-sup-b-ok",
          conversation_id: "conv-grp",
          supervisor_bot_id: "sup-b",
          trigger_kind: "chat_message",
          source_server_msg_id: "m-trigger",
          status: "completed",
          resumed: false,
          model: "m",
          thinking_requested: "",
          thinking_actual: "",
          final_text: "B 已完成",
          started_at: "2026-12-06T08:00:01Z",
          finished_at: "2026-12-06T08:00:05Z",
        },
      ],
      [
        {
          id: "m-trigger",
          conversation_id: "conv-grp",
          seq: 1,
          sender_id: "u1",
          sender_username: "alice",
          sender_name: "Alice",
          kind: "text",
          content: "@supA @supB 检查一下",
          attachment: null,
          mentions: [],
          created_at: "2026-12-06T08:00:00Z",
        },
        {
          id: "m-reply-b",
          conversation_id: "conv-grp",
          seq: 2,
          sender_id: "sup-b",
          sender_username: "sup_b",
          sender_name: "主管 B",
          kind: "text",
          content: "B 已完成",
          attachment: null,
          reply_to_id: "m-trigger",
          mentions: [],
          created_at: "2026-12-06T08:00:05Z",
        },
      ],
      new Set(["sup-a", "sup-b"]),
    );
    // A 被取消且没有回复，必须挂在触发消息下方，绝不能错挂到 B 的回复上
    expect(matchedGroup.beforeMessage["m-reply-b"]?.map((r) => r.id)).toEqual(["br-sup-b-ok"]);
    expect(matchedGroup.afterMessage["m-trigger"]?.map((r) => r.id)).toEqual([
      "br-sup-a-cancelled",
    ]);

    // 连续两次静默定时巡检（无回复消息、无触发消息），两条都必须保留在 trailing 中
    const matchedSched = matchBrainRunsToMessages(
      [
        {
          id: "br-patrol-1",
          conversation_id: "conv-1",
          supervisor_bot_id: "sup-1",
          trigger_kind: "schedule",
          status: "completed",
          resumed: false,
          model: "m",
          thinking_requested: "",
          thinking_actual: "",
          final_text: "巡检 #1 正常",
          started_at: "2026-12-06T09:00:00Z",
          finished_at: "2026-12-06T09:00:04Z",
        },
        {
          id: "br-patrol-2",
          conversation_id: "conv-1",
          supervisor_bot_id: "sup-1",
          trigger_kind: "schedule",
          status: "completed",
          resumed: true,
          model: "m",
          thinking_requested: "",
          thinking_actual: "",
          final_text: "巡检 #2 正常",
          started_at: "2026-12-06T10:00:00Z",
          finished_at: "2026-12-06T10:00:04Z",
        },
      ],
      [],
      new Set(["sup-1"]),
    );
    expect(matchedSched.trailing.map((r) => r.id)).toEqual(["br-patrol-1", "br-patrol-2"]);
  });

  it("replyDisplaysFinalText only deduplicates when the matched bubble actually contains final_text", () => {
    const progressMsg = { content: "正在检查", deleted_at: null };
    const finalText = "检查完毕：所有服务均正常。";
    expect(replyDisplaysFinalText(progressMsg, finalText)).toBe(false);

    // 进度消息之后另有结论时，展开步骤必须能看到最终结论
    const stepsWithProgressReply = buildNormalizedSteps({
      run: {
        id: "br-progress",
        conversation_id: "conv-1",
        trigger_kind: "chat_message",
        status: "completed",
        resumed: false,
        model: "m",
        thinking_requested: "",
        thinking_actual: "",
        final_text: finalText,
        started_at: "2026-12-06T08:00:00Z",
        finished_at: "2026-12-06T08:00:05Z",
        events: [
          {
            id: 1,
            run_id: "br-progress",
            conversation_id: "conv-1",
            seq: 1,
            kind: "tool_call",
            payload: { label: "post_message", detail: "正在检查" },
            created_at: "2026-12-06T08:00:01Z",
          },
          {
            id: 2,
            run_id: "br-progress",
            conversation_id: "conv-1",
            seq: 2,
            kind: "final_text",
            payload: { text: finalText },
            created_at: "2026-12-06T08:00:05Z",
          },
        ],
      },
      hasReplyMessage: replyDisplaysFinalText(progressMsg, finalText),
    });
    expect(stepsWithProgressReply.some((s) => s.kind === "final_text" && s.label === finalText)).toBe(
      true,
    );

    // 仅当聊天气泡正文确实展示了该结论时才去重
    const exactReplyMsg = { content: finalText, deleted_at: null };
    expect(replyDisplaysFinalText(exactReplyMsg, finalText)).toBe(true);
    const stepsWithExactReply = buildNormalizedSteps({
      run: {
        id: "br-exact",
        conversation_id: "conv-1",
        trigger_kind: "chat_message",
        status: "completed",
        resumed: false,
        model: "m",
        thinking_requested: "",
        thinking_actual: "",
        final_text: finalText,
        started_at: "2026-12-06T08:00:00Z",
        finished_at: "2026-12-06T08:00:05Z",
        events: [
          {
            id: 1,
            run_id: "br-exact",
            conversation_id: "conv-1",
            seq: 1,
            kind: "final_text",
            payload: { text: finalText },
            created_at: "2026-12-06T08:00:05Z",
          },
        ],
      },
      hasReplyMessage: replyDisplaysFinalText(exactReplyMsg, finalText),
    });
    expect(stepsWithExactReply.some((s) => s.kind === "final_text")).toBe(false);
  });

  it("mergeRefreshedBrainRuns preserves cached runs for offline supervisors in multi-supervisor groups", () => {
    const existing = [
      {
        id: "br-a-old",
        conversation_id: "conv-grp",
        supervisor_bot_id: "sup-a",
        trigger_kind: "chat_message",
        status: "completed",
        resumed: false,
        model: "m",
        thinking_requested: "",
        thinking_actual: "",
        started_at: "2026-12-06T08:00:00Z",
      },
      {
        id: "br-b-cached",
        conversation_id: "conv-grp",
        supervisor_bot_id: "sup-b",
        trigger_kind: "chat_message",
        status: "completed",
        resumed: false,
        model: "m",
        thinking_requested: "",
        thinking_actual: "",
        started_at: "2026-12-06T08:01:00Z",
      },
    ];
    const fetchedFromA = [
      {
        id: "br-a-new",
        conversation_id: "conv-grp",
        supervisor_bot_id: "sup-a",
        trigger_kind: "chat_message",
        status: "completed",
        resumed: true,
        model: "m",
        thinking_requested: "",
        thinking_actual: "",
        started_at: "2026-12-06T08:05:00Z",
      },
    ];
    // 宿主 B 离线，仅成功刷新宿主 A：应替换 A 的缓存并完整保留 B 的缓存
    const merged = mergeRefreshedBrainRuns(existing, fetchedFromA, new Set(["sup-a"]), "conv-grp");
    expect(merged.map((r) => r.id).sort()).toEqual(["br-a-new", "br-b-cached"]);
  });

  it("resolveLiveRunSupervisor picks the supervisor owning the current run in multi-supervisor groups", () => {
    const supA: SupervisorView = {
      bot_user_id: "sup-a",
      username: "sup_a",
      display_name: "主管 A",
      host_id: "host-a",
      host_name: "Host A",
      host_online: true,
      my_role: "owner",
      driver_kind: "acp_cli",
      driver_config: {},
      trigger_policy: "group_any",
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "",
      profile_version: 1,
      max_parallel_workers: 2,
      max_hop_depth: 2,
      disabled_at: null,
      created_at: "2026-12-06T08:00:00Z",
      updated_at: "2026-12-06T08:00:00Z",
    };
    const supB: SupervisorView = {
      ...supA,
      bot_user_id: "sup-b",
      username: "sup_b",
      display_name: "主管 B",
      host_id: "host-b",
      host_name: "Host B",
      my_role: "operator",
    };
    const supBViewerOnly: SupervisorView = { ...supB, my_role: "viewer" };

    // 群内第一个主管是 A，但当前 live activity 属于 B -> 必须返回 B 作为展示名和停止目标
    const resolvedB = resolveLiveRunSupervisor({
      activity: {
        conversation_id: "conv-grp",
        supervisor_bot_id: "sup-b",
        run_id: "run-b-1",
        phase: "thinking",
        label: "正在分析",
        ts: 1000,
      },
      convSupervisors: [supA, supB],
      allSupervisors: [supA, supB],
      acpHosts: [],
      fallbackSupervisor: supA,
      fallbackDisplayName: "主管 A",
      isLocalHost: () => false,
    });
    expect(resolvedB.botUserId).toBe("sup-b");
    expect(resolvedB.displayName).toBe("主管 B");
    expect(resolvedB.hostId).toBe("host-b");
    expect(resolvedB.canCancel).toBe(true);

    // 若当前用户对 B 仅 viewer 权限（即使对 A 是 owner），不得误用 A 的权限放行停止操作
    const resolvedBViewer = resolveLiveRunSupervisor({
      activity: {
        conversation_id: "conv-grp",
        supervisor_bot_id: "sup-b",
        run_id: "run-b-2",
        phase: "thinking",
        label: "正在分析",
        ts: 2000,
      },
      convSupervisors: [supA, supBViewerOnly],
      allSupervisors: [supA, supBViewerOnly],
      acpHosts: [],
      fallbackSupervisor: supA,
      fallbackDisplayName: "主管 A",
      isLocalHost: () => false,
    });
    expect(resolvedBViewer.botUserId).toBe("sup-b");
    expect(resolvedBViewer.displayName).toBe("主管 B");
    expect(resolvedBViewer.canCancel).toBe(false);
  });

  it("merges fetched snapshot events with live brainEvents when joining a conversation late and expanding steps", async () => {
    const ev1 = {
      id: 101,
      run_id: "br-late",
      conversation_id: "conv-1",
      seq: 1,
      kind: "step",
      payload: { label: "步骤 1：扫描代码仓" },
      created_at: "2026-12-06T08:00:01Z",
    };
    const ev2 = {
      id: 102,
      run_id: "br-late",
      conversation_id: "conv-1",
      seq: 2,
      kind: "tool_call",
      payload: { label: "步骤 2：派发代码审查官" },
      created_at: "2026-12-06T08:00:03Z",
    };
    const ev3 = {
      id: 103,
      run_id: "br-late",
      conversation_id: "conv-1",
      seq: 3,
      kind: "step",
      payload: { label: "步骤 3：汇总审查结论" },
      created_at: "2026-12-06T08:00:05Z",
    };
    const ev4 = {
      id: 104,
      run_id: "br-late",
      conversation_id: "conv-1",
      seq: 4,
      kind: "step",
      payload: { label: "步骤 4：验证测试通过" },
      created_at: "2026-12-06T08:00:07Z",
    };

    const liveRunBase = {
      id: "br-late",
      conversation_id: "conv-1",
      supervisor_bot_id: "sup-1",
      trigger_kind: "chat_message",
      status: "running",
      resumed: false,
      model: "m",
      thinking_requested: "",
      thinking_actual: "",
      started_at: "2026-12-06T08:00:00Z",
    };

    // 较晚加入会话：客户端实时数组只收到了第 3 条事件，快照尚未拉取
    const initialLiveEvents = { "br-late": [ev3] };
    const beforeExpandRuns = mergeBrainRunsWithLiveEvents({
      convId: "conv-1",
      convRuns: [],
      liveRuns: [liveRunBase],
      liveEventsByRun: initialLiveEvents,
    });
    expect(beforeExpandRuns[0].events?.map((e) => e.seq)).toEqual([3]);

    // 模拟用户展开步骤条触发刷新，后端返回完整快照 [ev1, ev2, ev3]，同时本地仍保留 liveEvents=[ev3]
    const host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    mounted.push({ root, host });

    let fetchedSnapshot = false;
    const renderBar = (
      convRuns: typeof beforeExpandRuns,
      liveEvents: typeof initialLiveEvents,
      actLabel = "步骤 3：汇总审查结论",
      actTs = Date.parse("2026-12-06T08:00:05Z"),
    ) => {
      const merged = mergeBrainRunsWithLiveEvents({
        convId: "conv-1",
        convRuns,
        liveRuns: [liveRunBase],
        liveEventsByRun: liveEvents,
      });
      const runDetail = merged[0];
      return (
        <SupervisorStepBar
          supervisorName="14X 主管"
          activity={{
            conversation_id: "conv-1",
            supervisor_bot_id: "sup-1",
            run_id: "br-late",
            phase: "tooling",
            label: actLabel,
            ts: actTs,
          }}
          run={runDetail}
          events={mergeBrainEvents(runDetail?.events, liveEvents["br-late"])}
          onExpand={() => {
            fetchedSnapshot = true;
          }}
        />
      );
    };

    await act(async () => {
      root.render(renderBar([], initialLiveEvents));
    });
    await act(async () => {
      host.querySelector<HTMLButtonElement>('[data-testid="supervisor-step-trigger"]')!.click();
    });
    expect(fetchedSnapshot).toBe(true);

    // 展开后拉回完整快照 [ev1, ev2, ev3]，即使 liveEvents 仅有 [ev3] 也不得盖掉历史步骤
    const snapshotRuns = [{ ...liveRunBase, events: [ev1, ev2, ev3] }];
    await act(async () => {
      root.render(renderBar(snapshotRuns, initialLiveEvents));
    });
    const panel = host.querySelector('[data-testid="supervisor-step-panel"]')!;
    expect(panel.textContent).toContain("步骤 1：扫描代码仓");
    expect(panel.textContent).toContain("步骤 2：派发代码审查官");
    expect(panel.textContent).toContain("步骤 3：汇总审查结论");
    // 确认 seq=3 已去重，不重复展示
    expect(panel.querySelectorAll(`.${supStyles["sup-step-item"]}`)).toHaveLength(3);

    // 快照之后又到达新的实时事件 ev4 -> 与快照合并为 [1, 2, 3, 4]
    await act(async () => {
      root.render(
        renderBar(
          snapshotRuns,
          { "br-late": [ev3, ev4] },
          "步骤 4：验证测试通过",
          Date.parse("2026-12-06T08:00:07Z"),
        ),
      );
    });
    expect(panel.textContent).toContain("步骤 1：扫描代码仓");
    expect(panel.textContent).toContain("步骤 4：验证测试通过");
    expect(panel.querySelectorAll(`.${supStyles["sup-step-item"]}`)).toHaveLength(4);
  });

  it("extractRemoteBrainHistoryRuns ignores 200 host_online=false responses so cached runs are not wiped", () => {
    expect(extractRemoteBrainHistoryRuns({ host_online: false, runs: [] })).toBeNull();
    expect(extractRemoteBrainHistoryRuns(null)).toBeNull();
    expect(extractRemoteBrainHistoryRuns(undefined)).toBeNull();

    const onlineRuns = [
      {
        id: "br-a-fresh",
        conversation_id: "conv-grp",
        supervisor_bot_id: "sup-a",
        trigger_kind: "chat_message",
        status: "completed",
        resumed: false,
        model: "m",
        thinking_requested: "",
        thinking_actual: "",
        started_at: "2026-12-06T08:05:00Z",
      },
    ];
    expect(extractRemoteBrainHistoryRuns({ host_online: true, runs: onlineRuns })).toEqual(
      onlineRuns,
    );

    // 模拟刷新时客户端仍认为 B 在线，但后端返回 200 { host_online: false, runs: [] }：
    // B 不加入 refreshedBotIds，已缓存的 B 步骤卡必须完整保留
    const existing = [
      {
        id: "br-a-old",
        conversation_id: "conv-grp",
        supervisor_bot_id: "sup-a",
        trigger_kind: "chat_message",
        status: "completed",
        resumed: false,
        model: "m",
        thinking_requested: "",
        thinking_actual: "",
        started_at: "2026-12-06T08:00:00Z",
      },
      {
        id: "br-b-cached",
        conversation_id: "conv-grp",
        supervisor_bot_id: "sup-b",
        trigger_kind: "chat_message",
        status: "completed",
        resumed: false,
        model: "m",
        thinking_requested: "",
        thinking_actual: "",
        started_at: "2026-12-06T08:01:00Z",
      },
    ];
    const refreshedBotIds = new Set<string>();
    const fetched = [];
    const aRuns = extractRemoteBrainHistoryRuns({ host_online: true, runs: onlineRuns });
    if (aRuns) {
      refreshedBotIds.add("sup-a");
      fetched.push(...aRuns);
    }
    const bRuns = extractRemoteBrainHistoryRuns({ host_online: false, runs: [] });
    if (bRuns) {
      refreshedBotIds.add("sup-b");
      fetched.push(...bRuns);
    }
    const merged = mergeRefreshedBrainRuns(existing, fetched, refreshedBotIds, "conv-grp");
    expect(merged.map((r) => r.id).sort()).toEqual(["br-a-fresh", "br-b-cached"]);
  });
});

describe("ApprovalInlineBar", () => {
  it("renders inline buttons when pending and collapses into one line when settled", async () => {
    const onResolve = vi.fn().mockResolvedValue(undefined);
    const el = await mount(
      <ApprovalInlineBar approval={baseApproval} canOperate onResolve={onResolve} />,
    );
    const btns = Array.from(el.querySelectorAll("button"));
    const allowBtn = btns.find((b) => b.textContent?.includes("允许一次"));
    expect(allowBtn).toBeTruthy();
    await act(async () => {
      allowBtn!.click();
    });
    expect(onResolve).toHaveBeenCalledWith(baseApproval, "allow_once");

    const settledEl = await mount(
      <ApprovalInlineBar
        approval={{ ...baseApproval, status: "allow_always", decided_by_name: "Alice" }}
        canOperate
        onResolve={onResolve}
      />,
    );
    expect(settledEl.querySelector('[data-testid="approval-settled-appr-1"]')).toBeTruthy();
    expect(settledEl.textContent).toContain("Alice");
  });

  it("hides decision buttons for viewers without operator permission", async () => {
    const el = await mount(
      <ApprovalInlineBar
        approval={{ ...baseApproval, can_operate: false }}
        canOperate={false}
        onResolve={vi.fn()}
      />,
    );
    expect(el.textContent).not.toContain("允许一次");
  });

  it("expands long commands inline and provides copy button", async () => {
    const longCmd = "cargo test --manifest-path crates/host-runtime/Cargo.toml --offline -- --nocapture";
    const el = await mount(
      <ApprovalInlineBar
        approval={{ ...baseApproval, command_preview: longCmd }}
        canOperate
        onResolve={vi.fn()}
      />,
    );
    const expandBtn = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("展开全文"),
    );
    expect(expandBtn).toBeTruthy();
    await act(async () => {
      expandBtn!.click();
    });
    expect(el.querySelector(`.${supStyles["sup-appr-cmd-full"]}`)?.textContent).toBe(longCmd);
    expect(el.textContent).toContain("收起");
    expect(el.textContent).toContain("复制");
  });

  it("disables allow_always for compound shell commands and displays local cwd", async () => {
    const el = await mount(
      <ApprovalInlineBar
        approval={{
          ...baseApproval,
          cwd: "C:\\repo\\demo-repo",
          command_preview: "git status --short; git diff HEAD",
        }}
        canOperate
        onResolve={vi.fn()}
      />,
    );
    const alwaysBtn = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("始终允许"),
    ) as HTMLButtonElement | undefined;
    expect(alwaysBtn).toBeTruthy();
    expect(alwaysBtn!.disabled).toBe(true);
    expect(el.querySelector(`.${supStyles["sup-appr-cwd"]}`)?.textContent).toBe("C:\\repo\\demo-repo");
  });
});

describe("SupervisorStepBar cancel button", () => {
  it("invokes onCancel while running and hides cancel on error state", async () => {
    const onCancel = vi.fn();
    const el = await mount(
      <SupervisorStepBar
        supervisorName="Local 主管"
        activity={{
          conversation_id: "conv-1",
          run_id: "brain-1",
          phase: "starting",
          label: "正在冷启动…",
          ts: Date.now(),
        }}
        onCancel={onCancel}
      />,
    );
    const btn = el.querySelector('[data-testid="supervisor-step-cancel"]') as HTMLButtonElement;
    expect(btn).toBeTruthy();
    await act(async () => {
      btn.click();
    });
    expect(onCancel).toHaveBeenCalledTimes(1);

    const errEl = await mount(
      <SupervisorStepBar
        supervisorName="Local 主管"
        activity={{
          conversation_id: "conv-1",
          run_id: "brain-1",
          phase: "error",
          label: "执行失败",
          is_error: true,
          ts: Date.now(),
        }}
        onCancel={onCancel}
      />,
    );
    expect(errEl.querySelector('[data-testid="supervisor-step-cancel"]')).toBeNull();
  });

  it("registers expanded inline run for truncation protection (>400 events) and unregisters on collapse/unmount", async () => {
    const expanded = new Set<string>();
    const onExpandedChange = (open: boolean, runId: string) => {
      if (open) expanded.add(runId);
      else expanded.delete(runId);
      setActiveBrainRunIds(expanded);
    };

    const runId = "brain-long-inline";
    const makeEv = (seq: number) => ({
      id: seq,
      run_id: runId,
      conversation_id: "conv-1",
      seq,
      kind: "tool_call",
      payload: { tool: `tool-${seq}` },
      created_at: new Date(1_700_000_000_000 + seq * 1000).toISOString(),
    });

    const el = await mount(
      <SupervisorStepBar
        supervisorName="Local 主管"
        run={{
          id: runId,
          conversation_id: "conv-1",
          trigger_kind: "chat_message",
          status: "running",
          resumed: false,
          model: "claude-sonnet",
          thinking_requested: "medium",
          thinking_actual: "medium",
          started_at: "2026-01-01T00:00:00.000Z",
        }}
        inline
        onExpandedChange={onExpandedChange}
      />,
    );

    const trigger = el.querySelector('[data-testid="supervisor-step-trigger"]') as HTMLButtonElement;
    expect(trigger).toBeTruthy();
    expect(getActiveBrainRunIds().has(runId)).toBe(false);

    // Expand: registers runId as active so store skips 400-event truncation.
    await act(async () => {
      trigger.click();
    });
    expect(getActiveBrainRunIds().has(runId)).toBe(true);

    // Fetch 420 historical events + receive 30 subsequent live events (> MAX_EVENTS_PER_BRAIN_RUN = 400).
    const history = Array.from({ length: MAX_EVENTS_PER_BRAIN_RUN + 20 }, (_, i) => makeEv(i + 1));
    setBrainEventsDetail(runId, history);
    for (let i = 1; i <= 30; i++) {
      setState((s) =>
        applyLocalHostEvent(s, {
          type: "brain_event",
          run_id: runId,
          conversation_id: "conv-1",
          event: makeEv(MAX_EVENTS_PER_BRAIN_RUN + 20 + i),
        }),
      );
    }
    expect(getState().brainEvents[runId]).toHaveLength(MAX_EVENTS_PER_BRAIN_RUN + 50);
    expect(getState().brainEvents[runId][0].seq).toBe(1);
    expect(getState().brainEvents[runId][MAX_EVENTS_PER_BRAIN_RUN + 49].seq).toBe(
      MAX_EVENTS_PER_BRAIN_RUN + 50,
    );

    // Collapse: unregisters runId so normal cap enforcement can resume.
    await act(async () => {
      trigger.click();
    });
    expect(getActiveBrainRunIds().has(runId)).toBe(false);

    // Re-expand and unmount: cleanup must also unregister runId.
    await act(async () => {
      trigger.click();
    });
    expect(getActiveBrainRunIds().has(runId)).toBe(true);

    const entry = mounted.pop()!;
    await act(async () => {
      entry.root.unmount();
    });
    entry.host.remove();
    expect(getActiveBrainRunIds().has(runId)).toBe(false);
  });
});

describe("SubagentDrawer", () => {
  it("removes the separate brain reasoning tab and keeps subagents/delegations with offline notice", async () => {
    vi.spyOn(supervisors, "listSubagents").mockResolvedValue({ host_online: false, runs: [] });
    vi.spyOn(supervisors, "listDelegations").mockResolvedValue([]);
    setState({ supervisors: [{ ...baseSup, host_online: false }] });

    const el = await mount(
      <SubagentDrawer
        supervisor={{ ...baseSup, host_online: false }}
        conversationId="conv-1"
        onClose={() => {}}
      />,
    );
    expect(el.textContent).toContain("子代理");
    expect(el.textContent).not.toContain("主管推理");
    expect(el.querySelector('[data-testid="drawer-tab-brain"]')).toBeNull();
    expect(el.textContent).toContain("跨机委派");
    expect(el.textContent).toContain("离线");
  });

  it("renders approval fallback card instead of empty not-found when run missing", async () => {
    vi.spyOn(supervisors, "listSubagents").mockResolvedValue({ host_online: false, runs: [] });
    const el = await mount(
      <SubagentDrawer
        supervisor={{ ...baseSup, host_online: false }}
        conversationId="conv-1"
        initialRunId="run-missing"
        initialFallbackApproval={{ ...baseApproval, subagent_run_id: "run-missing" }}
        onClose={() => {}}
      />,
    );
    expect(el.querySelector('[data-testid="approval-fallback-card"]')).toBeTruthy();
    expect(el.textContent).toContain("cargo test --offline");
    expect(el.textContent).not.toContain("未找到该子代理记录");
  });

  it("checks canOperate against resolvedSup.host_id rather than citation hostId in dual-supervisor group chat", async () => {
    const hostA: AcpHost = {
      ...baseHost,
      id: "host-a",
      name: "Host A",
      my_role: "viewer",
      grant_version: 2,
    };
    const hostB: AcpHost = {
      ...baseHost,
      id: "host-b",
      name: "Host B",
      my_role: "operator",
      grant_version: 2,
    };
    const supA: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-a",
      username: "sup_a",
      display_name: "主管 A",
      host_id: "host-a",
      host_name: "Host A",
      host_online: true,
      my_role: "viewer",
      grant_version: 2,
    };
    const supB: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-b",
      username: "sup_b",
      display_name: "主管 B",
      host_id: "host-b",
      host_name: "Host B",
      host_online: true,
      my_role: "operator",
      grant_version: 2,
    };
    const runningRunA: SubagentRunView = {
      id: "run-a-running",
      conversation_id: "conv-group",
      identity_id: "id-a",
      identity_name: "构建助手",
      project_name: "chat",
      cwd: "/repo/chat",
      agent_name: "Codex CLI",
      preset: "fast",
      model: "gpt-5",
      thinking_requested: "medium",
      thinking_actual: "medium",
      mode: "write",
      use_worktree: false,
      title: "宿主 A 运行中任务",
      prompt: "run checks",
      status: "running",
      started_at: "2026-12-09T08:00:00Z",
      updated_at: "2026-12-09T08:01:00Z",
    };

    vi.spyOn(supervisors, "listSubagents").mockResolvedValue({
      host_online: true,
      runs: [runningRunA],
    });
    vi.spyOn(supervisors, "getSubagentDetail").mockResolvedValue({
      run: runningRunA,
      turns: [],
    });
    vi.spyOn(supervisors, "getBrainHistory").mockResolvedValue({
      host_online: true,
      runs: [],
    });
    vi.spyOn(supervisors, "listDelegations").mockResolvedValue([]);

    setState({
      acpHosts: [hostA, hostB],
      supervisors: [supA, supB],
      subagentRuns: [runningRunA],
    });

    // Simulate opening SubagentDrawer in a dual-supervisor group chat by clicking
    // Host B's subagent citation (hostId="host-b", Operator) while activeSupervisor is Host A (Viewer).
    const el = await mount(
      <SubagentDrawer
        supervisor={supA}
        hostId="host-b"
        conversationId="conv-group"
        initialRunId="run-b-ref"
        initialFallbackRef={{
          ...baseRef,
          run_id: "run-b-ref",
          host_id: "host-b",
          conversation_id: "conv-group",
          title: "宿主 B 引用任务",
        }}
        onClose={() => {}}
      />,
    );

    const backBtn = el.querySelector<HTMLButtonElement>('button[aria-label="返回子代理列表"]');
    expect(backBtn).toBeTruthy();
    await act(async () => {
      backBtn!.click();
    });

    const rowA = await vi.waitFor(() => {
      const btn = el.querySelector<HTMLButtonElement>('[data-testid="subagent-row-run-a-running"]');
      expect(btn).toBeTruthy();
      return btn!;
    });
    await act(async () => {
      rowA.click();
    });

    await vi.waitFor(() => {
      expect(el.textContent).toContain("宿主 A 运行中任务");
    });

    const cancelBtn = Array.from(el.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "取消",
    );
    expect(cancelBtn).toBeUndefined();
  });

  it("hides cancel/followup and loads detail from Host B when activeSupervisor is Host A (Operator) and Host B is Viewer", async () => {
    const hostA: AcpHost = {
      ...baseHost,
      id: "host-a",
      name: "Host A",
      my_role: "operator",
      grant_version: 2,
    };
    const hostB: AcpHost = {
      ...baseHost,
      id: "host-b",
      name: "Host B",
      my_role: "viewer",
      grant_version: 2,
    };
    const supA: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-a",
      username: "sup_a",
      display_name: "主管 A",
      host_id: "host-a",
      host_name: "Host A",
      host_online: true,
      my_role: "operator",
      grant_version: 2,
    };
    const supB: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-b",
      username: "sup_b",
      display_name: "主管 B",
      host_id: "host-b",
      host_name: "Host B",
      host_online: true,
      my_role: "viewer",
      grant_version: 2,
    };
    const runningRunB: SubagentRunView = {
      id: "run-b-running",
      conversation_id: "conv-group",
      identity_id: "id-b",
      identity_name: "部署助手",
      project_name: "chat",
      cwd: "/repo/chat",
      agent_name: "Codex CLI",
      preset: "fast",
      model: "gpt-5",
      thinking_requested: "medium",
      thinking_actual: "medium",
      mode: "write",
      use_worktree: false,
      title: "宿主 B 运行中任务",
      prompt: "deploy",
      status: "running",
      started_at: "2026-12-09T08:00:00Z",
      updated_at: "2026-12-09T08:01:00Z",
    };

    vi.spyOn(supervisors, "listSubagents").mockResolvedValue({
      host_online: true,
      runs: [],
    });
    const detailSpy = vi.spyOn(supervisors, "getSubagentDetail").mockResolvedValue({
      run: runningRunB,
      turns: [],
    });
    const cancelSpy = vi.spyOn(supervisors, "cancelSubagent").mockResolvedValue({
      ok: true,
      run_id: runningRunB.id,
    } as never);
    vi.spyOn(supervisors, "getBrainHistory").mockResolvedValue({
      host_online: true,
      runs: [],
    });
    vi.spyOn(supervisors, "listDelegations").mockResolvedValue([]);

    setState({
      acpHosts: [hostA, hostB],
      supervisors: [supA, supB],
      subagentRuns: [runningRunB],
    });

    const el = await mount(
      <SubagentDrawer
        supervisor={supA}
        hostId="host-b"
        conversationId="conv-group"
        initialRunId="run-b-running"
        initialFallbackRef={{
          ...baseRef,
          run_id: "run-b-running",
          host_id: "host-b",
          conversation_id: "conv-group",
          title: "宿主 B 运行中任务",
        }}
        onClose={() => {}}
      />,
    );

    await vi.waitFor(() => {
      expect(detailSpy).toHaveBeenCalledWith("bot-b", "run-b-running");
    });
    expect(el.textContent).toContain("宿主 B 运行中任务");

    const cancelBtn = Array.from(el.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "取消",
    );
    expect(cancelBtn).toBeUndefined();
    expect(el.querySelector(`.${supStyles["sup-followup-bar"]}`)).toBeNull();
    expect(cancelSpy).not.toHaveBeenCalled();
  });

  it("targets Host B supervisor when cancelling Host B run even if activeSupervisor is Host A (Viewer)", async () => {
    const hostA: AcpHost = {
      ...baseHost,
      id: "host-a",
      name: "Host A",
      my_role: "viewer",
      grant_version: 2,
    };
    const hostB: AcpHost = {
      ...baseHost,
      id: "host-b",
      name: "Host B",
      my_role: "operator",
      grant_version: 2,
    };
    const supA: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-a",
      username: "sup_a",
      display_name: "主管 A",
      host_id: "host-a",
      host_name: "Host A",
      host_online: true,
      my_role: "viewer",
      grant_version: 2,
    };
    const supB: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-b",
      username: "sup_b",
      display_name: "主管 B",
      host_id: "host-b",
      host_name: "Host B",
      host_online: true,
      my_role: "operator",
      grant_version: 2,
    };
    const runningRunB: SubagentRunView = {
      id: "run-b-running",
      conversation_id: "conv-group",
      identity_id: "id-b",
      identity_name: "部署助手",
      project_name: "chat",
      cwd: "/repo/chat",
      agent_name: "Codex CLI",
      preset: "fast",
      model: "gpt-5",
      thinking_requested: "medium",
      thinking_actual: "medium",
      mode: "write",
      use_worktree: false,
      title: "宿主 B 运行中任务",
      prompt: "deploy",
      status: "running",
      started_at: "2026-12-09T08:00:00Z",
      updated_at: "2026-12-09T08:01:00Z",
    };

    vi.spyOn(supervisors, "listSubagents").mockResolvedValue({
      host_online: true,
      runs: [],
    });
    vi.spyOn(supervisors, "getSubagentDetail").mockResolvedValue({
      run: runningRunB,
      turns: [],
    });
    const cancelSpy = vi.spyOn(supervisors, "cancelSubagent").mockResolvedValue({
      ok: true,
      run_id: runningRunB.id,
    } as never);
    vi.spyOn(supervisors, "getBrainHistory").mockResolvedValue({
      host_online: true,
      runs: [],
    });
    vi.spyOn(supervisors, "listDelegations").mockResolvedValue([]);

    setState({
      acpHosts: [hostA, hostB],
      supervisors: [supA, supB],
      subagentRuns: [runningRunB],
    });

    const el = await mount(
      <>
        <DialogHost />
        <SubagentDrawer
          supervisor={supA}
          hostId="host-b"
          conversationId="conv-group"
          initialRunId="run-b-running"
          initialFallbackRef={{
            ...baseRef,
            run_id: "run-b-running",
            host_id: "host-b",
            conversation_id: "conv-group",
            title: "宿主 B 运行中任务",
          }}
          onClose={() => {}}
        />
      </>,
    );

    const cancelBtn = Array.from(el.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "取消",
    );
    expect(cancelBtn).toBeTruthy();

    await act(async () => {
      cancelBtn!.click();
    });

    // Confirm modal dialog button ("取消执行")
    const confirmBtn = await vi.waitFor(() => {
      const btn = Array.from(document.querySelectorAll("button")).find(
        (b) => b.textContent?.trim() === "取消执行",
      );
      expect(btn).toBeTruthy();
      return btn!;
    });
    await act(async () => {
      confirmBtn.click();
    });

    await vi.waitFor(() => {
      expect(cancelSpy).toHaveBeenCalledWith("bot-b", "run-b-running", "用户手动取消");
    });
  });

  it("passes the selected task's hostId to onOpenConfig and hides config when target host is unconfirmed", async () => {
    const hostA: AcpHost = {
      ...baseHost,
      id: "host-a",
      name: "Host A",
      my_role: "owner",
    };
    const hostB: AcpHost = {
      ...baseHost,
      id: "host-b",
      name: "Host B",
      my_role: "owner",
    };
    const supA: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-a",
      username: "sup_a",
      display_name: "主管 A",
      host_id: "host-a",
      host_name: "Host A",
      host_online: true,
      my_role: "owner",
    };
    const supB: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-b",
      username: "sup_b",
      display_name: "主管 B",
      host_id: "host-b",
      host_name: "Host B",
      host_online: true,
      my_role: "owner",
    };
    const runB: SubagentRunView = {
      id: "run-b-cfg",
      conversation_id: "conv-group",
      identity_id: "id-b",
      identity_name: "部署助手",
      project_name: "chat",
      cwd: "/repo/chat",
      agent_name: "Codex CLI",
      preset: "fast",
      model: "gpt-5",
      thinking_requested: "medium",
      thinking_actual: "medium",
      mode: "write",
      use_worktree: false,
      title: "宿主 B 任务",
      prompt: "deploy",
      status: "completed",
      started_at: "2026-12-09T08:00:00Z",
      updated_at: "2026-12-09T08:01:00Z",
    };

    vi.spyOn(supervisors, "listSubagents").mockResolvedValue({ host_online: true, runs: [] });
    vi.spyOn(supervisors, "getSubagentDetail").mockImplementation(async (botId, runId) => {
      if (runId === "run-unconfirmed") throw new Error("not found");
      return { run: runB, turns: [] };
    });
    vi.spyOn(supervisors, "getBrainHistory").mockResolvedValue({ host_online: true, runs: [] });
    vi.spyOn(supervisors, "listDelegations").mockResolvedValue([]);

    setState({
      acpHosts: [hostA, hostB],
      supervisors: [supA, supB],
      subagentRuns: [runB],
    });

    const onOpenConfig = vi.fn();
    const el = await mount(
      <SubagentDrawer
        supervisor={supA}
        hostId="host-b"
        initialRunHostId="host-b"
        conversationId="conv-group"
        initialRunId="run-b-cfg"
        initialFallbackRef={{
          ...baseRef,
          run_id: "run-b-cfg",
          host_id: "host-b",
          conversation_id: "conv-group",
          title: "宿主 B 任务",
        }}
        onOpenConfig={onOpenConfig}
        onClose={() => {}}
      />,
    );

    const cfgBtn = Array.from(el.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "配置",
    );
    expect(cfgBtn).toBeTruthy();
    await act(async () => {
      cfgBtn!.click();
    });
    expect(onOpenConfig).toHaveBeenCalledTimes(1);
    expect(onOpenConfig).toHaveBeenCalledWith("host-b");

    // Unconfirmed task target (initialRunHostId=null, no runHostIdMap entry, detail lookup fails)
    // must NOT display the config button.
    const elUnconfirmed = await mount(
      <SubagentDrawer
        supervisor={supA}
        hostId="host-a"
        initialRunHostId={null}
        conversationId="conv-group"
        initialRunId="run-unconfirmed"
        onOpenConfig={onOpenConfig}
        onClose={() => {}}
      />,
    );
    await act(async () => {
      await Promise.resolve();
    });
    const unconfirmedCfgBtn = Array.from(elUnconfirmed.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "配置",
    );
    expect(unconfirmedCfgBtn).toBeUndefined();
  });

  it("isolates offline state per target host when another host's list response arrives late", async () => {
    const hostA: AcpHost = { ...baseHost, id: "host-a", name: "Host A", my_role: "operator" };
    const hostB: AcpHost = { ...baseHost, id: "host-b", name: "Host B", my_role: "operator" };
    const supA: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-a",
      username: "sup_a",
      display_name: "主管 A",
      host_id: "host-a",
      host_name: "Host A",
      host_online: false,
      my_role: "operator",
    };
    const supB: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-b",
      username: "sup_b",
      display_name: "主管 B",
      host_id: "host-b",
      host_name: "Host B",
      host_online: true,
      my_role: "operator",
    };
    const runB: SubagentRunView = {
      id: "run-b-online",
      conversation_id: "conv-group",
      identity_id: "id-b",
      identity_name: "部署助手",
      project_name: "chat",
      cwd: "/repo/chat",
      agent_name: "Codex CLI",
      preset: "fast",
      model: "gpt-5",
      thinking_requested: "medium",
      thinking_actual: "medium",
      mode: "write",
      use_worktree: false,
      title: "宿主 B 在线任务",
      prompt: "deploy",
      status: "running",
      started_at: "2026-12-09T08:00:00Z",
      updated_at: "2026-12-09T08:01:00Z",
    };

    let resolveLateList!: (v: { host_online: boolean; runs: SubagentRunView[] }) => void;
    vi.spyOn(supervisors, "listSubagents").mockImplementation(
      () =>
        new Promise((resolve) => {
          resolveLateList = resolve;
        }),
    );
    vi.spyOn(supervisors, "getSubagentDetail").mockResolvedValue({
      run: runB,
      turns: [],
    });
    vi.spyOn(supervisors, "getBrainHistory").mockResolvedValue({ host_online: true, runs: [] });
    vi.spyOn(supervisors, "listDelegations").mockResolvedValue([]);

    setState({
      acpHosts: [hostA, hostB],
      supervisors: [supA, supB],
      subagentRuns: [runB],
    });

    const el = await mount(
      <SubagentDrawer
        supervisor={supA}
        hostId="host-b"
        initialRunHostId="host-b"
        conversationId="conv-group"
        initialRunId="run-b-online"
        initialFallbackRef={{
          ...baseRef,
          run_id: "run-b-online",
          host_id: "host-b",
          conversation_id: "conv-group",
          title: "宿主 B 在线任务",
        }}
        onClose={() => {}}
      />,
    );

    await vi.waitFor(() => {
      expect(el.textContent).toContain("宿主 B 在线任务");
    });
    expect(el.querySelector(`.${supStyles["sup-offline-banner"]}`)).toBeNull();

    // Host A's listSubagents resolves late with host_online: false
    await act(async () => {
      resolveLateList({ host_online: false, runs: [] });
      await Promise.resolve();
    });

    // Host B's online detail view must NOT be marked offline by Host A's late list response
    expect(el.querySelector(`.${supStyles["sup-offline-banner"]}`)).toBeNull();

    // Returning to Host A's list view should show Host A's offline status
    const backBtn = el.querySelector<HTMLButtonElement>('button[aria-label="返回子代理列表"]');
    expect(backBtn).toBeTruthy();
    await act(async () => {
      backBtn!.click();
    });
    expect(el.querySelector(`.${supStyles["sup-offline-banner"]}`)).not.toBeNull();
  });

  it("matches config target host with each tab's data-loading host when local task is opened in a group with remote default supervisor", async () => {
    enableDesktop(true);
    localStorage.setItem(
      `chat_acp_local_host_v1:${encodeURIComponent("http://127.0.0.1:18080")}`,
      "host-local",
    );

    const hostLocal: AcpHost = {
      ...baseHost,
      id: "host-local",
      name: "Local Host",
      my_role: "owner",
    };
    const hostRemote: AcpHost = {
      ...baseHost,
      id: "host-remote",
      name: "Remote Host",
      my_role: "owner",
    };
    const supLocal: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-local",
      username: "sup_local",
      display_name: "本机主管",
      host_id: "host-local",
      host_name: "Local Host",
      host_online: true,
      my_role: "owner",
    };
    const supRemote: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-remote",
      username: "sup_remote",
      display_name: "远端主管",
      host_id: "host-remote",
      host_name: "Remote Host",
      host_online: true,
      my_role: "owner",
    };
    const localRun: SubagentRunView = {
      id: "run-local-1",
      conversation_id: "conv-group",
      identity_id: "id-local",
      identity_name: "本机助手",
      project_name: "chat",
      cwd: "/repo/chat",
      agent_name: "Codex CLI",
      preset: "fast",
      model: "gpt-5",
      thinking_requested: "medium",
      thinking_actual: "medium",
      mode: "write",
      use_worktree: false,
      title: "本机任务",
      prompt: "check local",
      status: "completed",
      started_at: "2026-12-09T08:00:00Z",
      updated_at: "2026-12-09T08:01:00Z",
    };

    const localListSpy = vi.spyOn(hostBridge, "listSubagents").mockResolvedValue([localRun]);
    const localDetailSpy = vi.spyOn(hostBridge, "getSubagentDetail").mockResolvedValue({
      run: localRun,
      turns: [],
    });
    const localBrainSpy = vi.spyOn(hostBridge, "listBrainRuns").mockResolvedValue([]);
    const remoteListSpy = vi
      .spyOn(supervisors, "listSubagents")
      .mockResolvedValue({ host_online: true, runs: [] });
    const remoteBrainSpy = vi
      .spyOn(supervisors, "getBrainHistory")
      .mockResolvedValue({ host_online: true, runs: [] });
    const remoteDelegationsSpy = vi
      .spyOn(supervisors, "listDelegations")
      .mockResolvedValue([]);

    setState({
      acpHosts: [hostLocal, hostRemote],
      supervisors: [supLocal, supRemote],
      subagentRuns: [localRun],
    });

    const onOpenConfig = vi.fn();
    const el = await mount(
      <SubagentDrawer
        supervisor={supRemote}
        hostId="host-local"
        initialRunHostId="host-local"
        conversationId="conv-group"
        initialRunId="run-local-1"
        initialFallbackRef={{
          ...baseRef,
          run_id: "run-local-1",
          host_id: "host-local",
          conversation_id: "conv-group",
          title: "本机任务",
        }}
        onOpenConfig={onOpenConfig}
        onClose={() => {}}
      />,
    );

    const clickConfig = async () => {
      const btn = Array.from(el.querySelectorAll("button")).find(
        (b) => b.textContent?.trim() === "配置",
      );
      expect(btn).toBeTruthy();
      await act(async () => {
        btn!.click();
      });
    };

    // 1. Local task detail -> opens local host config
    await vi.waitFor(() => {
      expect(localDetailSpy).toHaveBeenCalledWith("run-local-1");
    });
    await clickConfig();
    expect(onOpenConfig).toHaveBeenLastCalledWith("host-local");

    // 2. Back to subagents list (loaded from local host) -> opens local host config
    const backBtn = el.querySelector<HTMLButtonElement>('button[aria-label="返回子代理列表"]');
    expect(backBtn).toBeTruthy();
    await act(async () => {
      backBtn!.click();
    });
    expect(localListSpy).toHaveBeenCalled();
    expect(remoteListSpy).not.toHaveBeenCalled();
    await clickConfig();
    expect(onOpenConfig).toHaveBeenLastCalledWith("host-local");

    // Brain history is inline after #48, so the refactored drawer does not fetch it.
    expect(el.querySelector('[data-testid="drawer-tab-brain"]')).toBeNull();
    expect(localBrainSpy).not.toHaveBeenCalled();
    expect(remoteBrainSpy).not.toHaveBeenCalled();

    // 3. Switch to delegations tab (loaded from remote default supervisor) -> opens remote host config
    const delTab = el.querySelector<HTMLButtonElement>('[data-testid="drawer-tab-delegations"]');
    expect(delTab).toBeTruthy();
    await act(async () => {
      delTab!.click();
    });
    await vi.waitFor(() => {
      expect(remoteDelegationsSpy).toHaveBeenCalledWith("bot-remote");
    });
    await clickConfig();
    expect(onOpenConfig).toHaveBeenLastCalledWith("host-remote");
  });

  it("preserves confirmed remote host for cached runs after closing and reopening drawer from a local task, and hides unknown-origin cached runs in local view", async () => {
    enableDesktop(true);
    localStorage.setItem(
      `chat_acp_local_host_v1:${encodeURIComponent("http://127.0.0.1:18080")}`,
      "host-local",
    );

    const hostLocal: AcpHost = {
      ...baseHost,
      id: "host-local",
      name: "Local Host",
      my_role: "owner",
    };
    const hostRemote: AcpHost = {
      ...baseHost,
      id: "host-remote",
      name: "Remote Host",
      my_role: "operator",
    };
    const supLocal: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-local",
      username: "sup_local",
      display_name: "本机主管",
      host_id: "host-local",
      host_name: "Local Host",
      host_online: true,
      my_role: "owner",
    };
    const supRemote: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-remote",
      username: "sup_remote",
      display_name: "远端主管",
      host_id: "host-remote",
      host_name: "Remote Host",
      host_online: true,
      my_role: "operator",
    };
    const remoteRun: SubagentRunView = {
      id: "run-remote-cached",
      conversation_id: "conv-group",
      identity_id: "id-remote",
      identity_name: "远端助手",
      project_name: "chat",
      cwd: "/remote/chat",
      agent_name: "Codex CLI",
      preset: "fast",
      model: "gpt-5",
      thinking_requested: "medium",
      thinking_actual: "medium",
      mode: "write",
      use_worktree: false,
      title: "远端缓存任务",
      prompt: "run remote",
      status: "running",
      started_at: "2026-12-09T08:00:00Z",
      updated_at: "2026-12-09T08:02:00Z",
    };
    const localRun: SubagentRunView = {
      ...remoteRun,
      id: "run-local-cached",
      identity_id: "id-local",
      identity_name: "本机助手",
      cwd: "/local/chat",
      title: "本机任务",
      status: "completed",
      updated_at: "2026-12-09T08:01:00Z",
    };
    const unknownRun: SubagentRunView = {
      ...remoteRun,
      id: "run-unknown-origin",
      title: "来源未知任务",
      status: "running",
      updated_at: "2026-12-09T08:03:00Z",
    };

    const remoteListSpy = vi
      .spyOn(supervisors, "listSubagents")
      .mockResolvedValue({ host_online: true, runs: [remoteRun] });
    const remoteDetailSpy = vi.spyOn(supervisors, "getSubagentDetail").mockResolvedValue({
      run: remoteRun,
      turns: [],
    });
    const remoteCancelSpy = vi.spyOn(supervisors, "cancelSubagent").mockResolvedValue({
      ok: true,
      run_id: remoteRun.id,
    } as never);
    const localListSpy = vi.spyOn(hostBridge, "listSubagents").mockResolvedValue([localRun]);
    const localDetailSpy = vi.spyOn(hostBridge, "getSubagentDetail").mockResolvedValue({
      run: localRun,
      turns: [],
    });
    const localCancelSpy = vi.spyOn(hostBridge, "cancelSubagent").mockResolvedValue({
      ok: true,
      run_id: localRun.id,
    } as never);
    vi.spyOn(supervisors, "getBrainHistory").mockResolvedValue({ host_online: true, runs: [] });
    vi.spyOn(supervisors, "listDelegations").mockResolvedValue([]);
    vi.spyOn(hostBridge, "listBrainRuns").mockResolvedValue([]);

    // No messages referencing run-remote-cached are loaded in s.messages["conv-group"].
    setState({
      acpHosts: [hostLocal, hostRemote],
      supervisors: [supLocal, supRemote],
      messages: { "conv-group": [] },
    });

    // 1. Open drawer on remote supervisor list, caching remoteRun into global store
    const firstEl = await mount(
      <SubagentDrawer
        supervisor={supRemote}
        hostId="host-remote"
        conversationId="conv-group"
        onClose={() => {}}
      />,
    );
    await vi.waitFor(() => {
      expect(remoteListSpy).toHaveBeenCalledWith("bot-remote", {
        conversationId: "conv-group",
        limit: 80,
      });
      expect(firstEl.querySelector('[data-testid="subagent-row-run-remote-cached"]')).toBeTruthy();
    });
    expect(getState().subagentRunHosts?.["run-remote-cached"]).toBe("host-remote");

    // 2. Close (unmount) remote drawer
    const firstMounted = mounted.pop()!;
    await act(async () => {
      firstMounted.root.unmount();
    });
    firstMounted.host.remove();

    // Seed an untagged cached run with unknown source host
    setState((cur) => ({
      subagentRuns: [...cur.subagentRuns, unknownRun],
    }));

    // 3. Reopen drawer from a local task (same group chat, remote default supervisor)
    const onOpenConfig = vi.fn();
    const reopenedEl = await mount(
      <>
        <DialogHost />
        <SubagentDrawer
          supervisor={supRemote}
          hostId="host-local"
          initialRunHostId="host-local"
          conversationId="conv-group"
          initialRunId="run-local-cached"
          initialFallbackRef={{
            ...baseRef,
            run_id: "run-local-cached",
            host_id: "host-local",
            conversation_id: "conv-group",
            title: "本机任务",
          }}
          onOpenConfig={onOpenConfig}
          onClose={() => {}}
        />
      </>,
    );
    await vi.waitFor(() => {
      expect(localListSpy).toHaveBeenCalledWith("conv-group", 80);
      expect(localDetailSpy).toHaveBeenCalledWith("run-local-cached");
    });

    // 4. Return to subagents list: cached remote run & local run appear; unknown-origin run is hidden
    const backBtn = reopenedEl.querySelector<HTMLButtonElement>('button[aria-label="返回子代理列表"]');
    expect(backBtn).toBeTruthy();
    await act(async () => {
      backBtn!.click();
    });
    expect(reopenedEl.querySelector('[data-testid="subagent-row-run-local-cached"]')).toBeTruthy();
    const remoteRow = reopenedEl.querySelector<HTMLButtonElement>(
      '[data-testid="subagent-row-run-remote-cached"]',
    );
    expect(remoteRow).toBeTruthy();
    expect(reopenedEl.querySelector('[data-testid="subagent-row-run-unknown-origin"]')).toBeNull();

    // 5. Click cached remote run -> detail, config, and cancel MUST all target host-remote (NOT hostBridge)
    localDetailSpy.mockClear();
    await act(async () => {
      remoteRow!.click();
    });
    await vi.waitFor(() => {
      expect(remoteDetailSpy).toHaveBeenCalledWith("bot-remote", "run-remote-cached");
    });
    expect(localDetailSpy).not.toHaveBeenCalled();

    const cfgBtn = Array.from(reopenedEl.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "配置",
    );
    expect(cfgBtn).toBeTruthy();
    await act(async () => {
      cfgBtn!.click();
    });
    expect(onOpenConfig).toHaveBeenLastCalledWith("host-remote");

    const cancelBtn = Array.from(reopenedEl.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "取消",
    );
    expect(cancelBtn).toBeTruthy();
    await act(async () => {
      cancelBtn!.click();
    });
    const confirmBtn = await vi.waitFor(() => {
      const btn = Array.from(document.querySelectorAll("button")).find(
        (b) => b.textContent?.trim() === "取消执行",
      );
      expect(btn).toBeTruthy();
      return btn!;
    });
    await act(async () => {
      confirmBtn.click();
    });
    await vi.waitFor(() => {
      expect(remoteCancelSpy).toHaveBeenCalledWith("bot-remote", "run-remote-cached", "用户手动取消");
    });
    expect(localCancelSpy).not.toHaveBeenCalled();
  });
});

describe("SupervisorConfigModal", () => {
  it("exposes ADR-003 tabs with no custom_http or memory-proposals", async () => {
    enableDesktop(true);
    localStorage.setItem(
      `chat_acp_local_host_v1:${encodeURIComponent("http://127.0.0.1:18080")}`,
      "host-1",
    );
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "host_get_supervisor_config") {
        return {
          driver_kind: "acp_cli",
          agent_id: null,
          model: "",
          thinking_level: "high",
          profile_md: "",
          allowed_global_mcp_prefixes: [],
          isolate_default_customizations: true,
          warm_ttl_secs: 900,
          warm_max_turns: 20,
          max_parallel_subagents: 3,
          max_blocked_tool_calls: 5,
          approval_timeout_secs: 600,
        };
      }
      return [];
    });
    setState({ acpHosts: [baseHost], supervisors: [baseSup] });
    vi.spyOn(acp, "bootstrap").mockResolvedValue({
      settings: { default_permission: "auto_read" },
      hosts: [baseHost],
      agents: [],
      workspaces: [],
      sessions: [],
    });

    const el = await mount(<SupervisorConfigModal host={baseHost} onClose={() => {}} />);
    expect(el.textContent).toContain("模型档位");
    expect(el.textContent).toContain("子代理 (0)");
    expect(el.textContent).toContain("常用项目");
    expect(el.textContent).toContain("定时巡检");
    expect(el.textContent).toContain("审批规则");
    expect(el.textContent).not.toContain("custom_http");
    expect(el.textContent).not.toContain("记忆提议");
  });

  it("rejects 30-59s interval schedules on create and displays effective 60s period for legacy schedules", async () => {
    enableDesktop(true);
    (globalThis as { __TAURI_INTERNALS__?: { invoke?: unknown } }).__TAURI_INTERNALS__ = {
      invoke: (...args: unknown[]) => invokeMock(...args),
    };
    localStorage.setItem(
      `chat_acp_local_host_v1:${encodeURIComponent("http://127.0.0.1:18080")}`,
      "host-1",
    );
    const upserted: unknown[] = [];
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "host_get_supervisor_config") {
        return {
          driver_kind: "acp_cli",
          agent_id: null,
          model: "",
          thinking_level: "high",
          profile_md: "",
          allowed_global_mcp_prefixes: [],
          isolate_default_customizations: true,
          warm_ttl_secs: 900,
          warm_max_turns: 20,
          max_parallel_subagents: 3,
          max_blocked_tool_calls: 5,
          approval_timeout_secs: 600,
        };
      }
      if (cmd === "host_list_schedules") {
        return [
          {
            id: "legacy-45",
            conversation_id: "conv-dm-1",
            name: "旧任务",
            schedule_kind: "interval",
            interval_secs: 45,
            cron_expr: null,
            prompt: "巡检",
            enabled: true,
            max_runs: null,
            run_count: 2,
            next_run_at: "2026-12-09T05:00:00Z",
            last_run_at: null,
            expires_at: null,
            created_at: "2026-12-09T04:00:00Z",
            updated_at: "2026-12-09T04:00:00Z",
          },
        ];
      }
      if (cmd === "host_upsert_schedule") {
        upserted.push(args);
        return args?.schedule;
      }
      return [];
    });
    setState({
      activeConv: "conv-dm-1",
      acpHosts: [baseHost],
      supervisors: [{ ...baseSup, dm_conversation_id: "conv-dm-1" }],
    });
    vi.spyOn(acp, "bootstrap").mockResolvedValue({
      settings: { default_permission: "auto_read" },
      hosts: [baseHost],
      agents: [],
      workspaces: [],
      sessions: [],
    });

    const el = await mount(<SupervisorConfigModal host={baseHost} onClose={() => {}} />);
    const schedTab = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("定时巡检"),
    ) as HTMLButtonElement;
    await act(async () => {
      schedTab.click();
    });

    // Legacy 45s schedule explicitly shows effective 60s period
    expect(el.textContent).toContain("每 60s（原 45s 已按最低 60s 执行）");

    // Fill name, select interval kind, fill prompt, and enter 45s
    const setInput = (input: HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement, val: string) => {
      const proto =
        input instanceof HTMLTextAreaElement
          ? window.HTMLTextAreaElement.prototype
          : input instanceof HTMLSelectElement
            ? window.HTMLSelectElement.prototype
            : window.HTMLInputElement.prototype;
      Object.getOwnPropertyDescriptor(proto, "value")!.set!.call(input, val);
      input.dispatchEvent(new Event("input", { bubbles: true }));
      input.dispatchEvent(new Event("change", { bubbles: true }));
    };

    const nameInput = el.querySelector('input[id$="-sname"]') as HTMLInputElement;
    const kindSelect = el.querySelector('select[id$="-skind"]') as HTMLSelectElement;
    const promptInput = el.querySelector('textarea[id$="-sprompt"]') as HTMLTextAreaElement;
    await act(async () => {
      setInput(nameInput, "高频巡检");
      setInput(kindSelect, "interval");
      setInput(promptInput, "检查状态");
    });

    const intervalInput = el.querySelector('input[id$="-sint"]') as HTMLInputElement;
    const addBtn = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("添加定时巡检"),
    ) as HTMLButtonElement;

    // 45s must be rejected without calling host_upsert_schedule
    await act(async () => {
      setInput(intervalInput, "45");
    });
    await act(async () => {
      addBtn.click();
    });
    expect(upserted).toHaveLength(0);
    expect(el.textContent).toContain("间隔秒数必须在 60");

    // 60s succeeds and invokes host_upsert_schedule with interval_secs: 60
    await act(async () => {
      setInput(intervalInput, "60");
    });
    await act(async () => {
      addBtn.click();
    });
    expect(upserted).toHaveLength(1);
    expect((upserted[0] as { schedule: { interval_secs: number } }).schedule.interval_secs).toBe(60);
  });

  it("reorders bound profiles, supports copy/inline create, and preserves MCP on Pi warning", async () => {
    const moved = reorderBindings(
      [
        { profile_id: "p1", preference: "后端" },
        { profile_id: "p2", preference: "前端" },
        { profile_id: "p3", preference: "兜底" },
      ],
      2,
      0,
    );
    expect(moved.map((x) => x.profile_id)).toEqual(["p3", "p1", "p2"]);

    const agents = [
      {
        id: "ag-codex",
        preset: "codex",
        name: "Codex CLI",
        cmd: "codex-acp",
        env: {},
        default_model: "gpt-6.2",
        model_options: ["gpt-6.2"],
        supports_mcp: true,
        supports_supervisor: true,
        created_at: "2026-12-07T00:00:00Z",
        updated_at: "2026-12-07T00:00:00Z",
      },
      {
        id: "ag-pi",
        preset: "pi",
        name: "Pi RPC",
        cmd: "pi --mode rpc",
        env: {},
        default_model: "pi-fast",
        model_options: [],
        supports_mcp: false,
        supports_supervisor: false,
        created_at: "2026-12-07T00:00:00Z",
        updated_at: "2026-12-07T00:00:00Z",
      },
    ];
    const profiles = [
      {
        id: "p-codex",
        name: "Codex 深度",
        description: "",
        agent_id: "ag-codex",
        model: "gpt-6.2",
        thinking_level: "max",
        created_at: "2026-12-07T00:00:00Z",
        updated_at: "2026-12-07T00:00:00Z",
      },
      {
        id: "p-pi",
        name: "Pi 备用",
        description: "",
        agent_id: "ag-pi",
        model: "pi-fast",
        thinking_level: "low",
        created_at: "2026-12-07T00:00:00Z",
        updated_at: "2026-12-07T00:00:00Z",
      },
    ];
    const otherIdent = {
      id: "id-other",
      name: "参考身份",
      description: "",
      agent_id: "ag-pi",
      model: "pi-fast",
      thinking_level: "low",
      profiles: [
        { profile_id: "p-pi", preference: "兜底" },
        { profile_id: "p-codex", preference: "深度" },
      ],
      permission_policy: "auto_read" as const,
      mode: "read" as const,
      use_worktree: false,
      system_prompt: "",
      builtin_tools: ["report_progress"],
      custom_mcp_servers: [],
      created_at: "2026-12-07T00:00:00Z",
      updated_at: "2026-12-07T00:00:00Z",
    };

    const onChange = vi.fn();
    const onCreateInline = vi.fn().mockResolvedValue({
      id: "p-new",
      name: "新档位",
      description: "",
      agent_id: "ag-codex",
      model: "gpt-6.2",
      thinking_level: "high",
      created_at: "2026-12-07T00:00:00Z",
      updated_at: "2026-12-07T00:00:00Z",
    });

    const el = await mount(
      <IdentityProfileBinder
        agents={agents}
        profiles={profiles}
        otherIdentities={[otherIdent]}
        bindings={[
          { profile_id: "p-codex", preference: "负责后端开发" },
          { profile_id: "p-pi", preference: "负责前端开发" },
        ]}
        hasCustomMcp
        onChange={onChange}
        onCreateInlineProfile={onCreateInline}
      />,
    );
    expect(el.querySelector('[data-testid="bound-rank-0"]')?.textContent).toBe("主");
    expect(el.querySelector('[data-testid="bound-rank-1"]')?.textContent).toBe("备1");
    expect(el.querySelector('[data-testid="pi-mcp-disabled-hint"]')?.textContent).toContain(
      "自定义 MCP 会完整保留",
    );

    // Move second item up via ↑ button
    const upBtn = el.querySelector('button[aria-label="上移档位 Pi 备用"]') as HTMLButtonElement;
    await act(async () => {
      upBtn.click();
    });
    expect(onChange).toHaveBeenCalledWith([
      { profile_id: "p-pi", preference: "负责前端开发" },
      { profile_id: "p-codex", preference: "负责后端开发" },
    ]);

    // Copy from another identity
    onChange.mockClear();
    const copySel = el.querySelector(
      'select[aria-label="从已有子代理复制档位列表"]',
    ) as HTMLSelectElement;
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")?.set;
      setter?.call(copySel, "id-other");
      copySel.dispatchEvent(new Event("change", { bubbles: true }));
    });
    const applyBtn = el.querySelector(
      '[data-testid="copy-identity-profiles-btn"]',
    ) as HTMLButtonElement;
    await act(async () => {
      applyBtn.click();
    });
    expect(onChange).toHaveBeenCalledWith([
      { profile_id: "p-pi", preference: "兜底" },
      { profile_id: "p-codex", preference: "深度" },
    ]);

    // ModelProfileManager shows shared ref count and save-as-new when editing
    const onDelete = vi.fn().mockResolvedValue(undefined);
    const mgrEl = await mount(
      <ModelProfileManager
        agents={agents}
        profiles={profiles}
        identities={[otherIdent]}
        busy={false}
        onSaveProfile={vi.fn().mockResolvedValue(undefined)}
        onDeleteProfile={onDelete}
      />,
    );
    expect(mgrEl.textContent).toContain("被 1 个子代理共用");
    const delBtn = mgrEl.querySelector(
      'button[aria-label="删除档位 Codex 深度"]',
    ) as HTMLButtonElement;
    await act(async () => {
      delBtn.click();
    });
    expect(onDelete).toHaveBeenCalledWith(profiles[0], ["参考身份"]);
    const editBtn = Array.from(mgrEl.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "编辑",
    ) as HTMLButtonElement;
    await act(async () => {
      editBtn.click();
    });
    expect(mgrEl.querySelector('[data-testid="save-as-new-profile-btn"]')).toBeTruthy();
    expect(mgrEl.textContent).toContain("此档位正被 1 个子代理共用");
  });

  it("renders SubagentDrawer fallback attempt trail and system switch turn", async () => {
    setState({
      subagentRuns: [
        {
          id: "run-fb-1",
          conversation_id: "conv-1",
          identity_id: "id-dev",
          identity_name: "开发",
          profile_id: "p-ag",
          profile_name: "Antigravity",
          agent_id: "ag-2",
          agent_name: "Antigravity CLI",
          preset: "antigravity",
          project_name: "chat",
          cwd: "/repo",
          mode: "read",
          use_worktree: false,
          title: "查前端样式",
          prompt: "检查样式",
          model: "gemini-pro",
          thinking_requested: "high",
          thinking_actual: "high",
          status: "completed",
          attempts: [
            {
              attempt_index: 1,
              profile_id: "p-cx",
              profile_name: "Codex 深度",
              agent_name: "Codex",
              model: "gpt-6.2",
              status: "failed",
              error_text: "quota exceeded",
              started_at: "2026-12-07T00:00:00Z",
              finished_at: "2026-12-07T00:00:02Z",
            },
            {
              attempt_index: 2,
              profile_id: "p-ag",
              profile_name: "Antigravity",
              agent_name: "Antigravity CLI",
              model: "gemini-pro",
              status: "completed",
              error_text: null,
              started_at: "2026-12-07T00:00:02Z",
              finished_at: "2026-12-07T00:00:05Z",
            },
          ],
          started_at: "2026-12-07T00:00:00Z",
          finished_at: "2026-12-07T00:00:05Z",
          updated_at: "2026-12-07T00:00:05Z",
        },
      ],
      subagentTurns: {
        "run-fb-1": [
          {
            id: "t-sys-1",
            session_id: "run-fb-1",
            seq: 2,
            role: "system",
            status: "done",
            payload: {
              kind: "fallback_switch",
              text: "档位「Codex 深度」执行失败（quota exceeded），已自动回退至「Antigravity」。",
            },
            created_at: "2026-12-07T00:00:02Z",
            updated_at: "2026-12-07T00:00:02Z",
          },
        ],
      },
    });
    const el = await mount(
      <SubagentDrawer
        supervisor={baseSup}
        conversationId="conv-1"
        hostId={baseHost.id}
        initialRunId="run-fb-1"
        onClose={() => {}}
      />,
    );
    expect(el.querySelector('[data-testid="subagent-fallback-badge"]')?.textContent).toContain(
      "2 次尝试",
    );
    expect(el.querySelector('[data-testid="subagent-attempt-trail"]')?.textContent).toMatch(
      /Codex 深度\s+✕/,
    );
    expect(el.querySelector('[data-testid="subagent-attempt-trail"]')?.textContent).toMatch(
      /Antigravity\s+✓/,
    );
    expect(el.querySelector('[data-testid="system-turn-fallback_switch"]')?.textContent).toContain(
      "已自动回退至「Antigravity」",
    );
  });
});

describe("echo-driven store reducers & preview helpers", () => {
  it("deduplicates local pending reply when server echo arrives", () => {
    setState((s) =>
      applyLocalHostEvent(s, {
        type: "supervisor_local_reply",
        id: "pr-1",
        conversation_id: "conv-1",
        source_client_msg_id: "cm-user-1",
        reply_client_msg_id: "cm-reply-1",
        content: "已收到，正在审查",
        subagent_refs: [baseRef],
        status: "waiting_echo",
        attempts: 0,
        created_at: "2026-12-05T10:00:01Z",
        updated_at: "2026-12-05T10:00:01Z",
      }),
    );
    expect(getState().localPendingReplies["conv-1"]).toHaveLength(1);

    setState((s) =>
      applyLocalHostEvent(s, {
        type: "message_id_bound",
        conversation_id: "conv-1",
        client_msg_id: "cm-user-1",
        server_msg_id: "srv-user-1",
        server_seq: 10,
      }),
    );
    expect(getState().localPendingReplies["conv-1"][0].reply_to_server_msg_id).toBe("srv-user-1");

    const echoed: MessageView = {
      id: "srv-reply-1",
      conversation_id: "conv-1",
      seq: 11,
      sender_id: "bot-1",
      sender_username: "sup_14x",
      sender_name: "14X 主管",
      content: "已收到，正在审查",
      kind: "text",
      attachment: null,
      mentions: [],
      reply_to_id: "srv-user-1",
      edited_at: null,
      edit_version: 0,
      deleted_at: null,
      reactions: [],
      subagent_refs: [baseRef],
      client_msg_id: "cm-reply-1",
      created_at: "2026-12-05T10:00:02Z",
    };
    setState((s) => applyLiveMessage(s, echoed));
    expect(getState().localPendingReplies["conv-1"]).toHaveLength(0);
    expect(getState().messages["conv-1"]).toHaveLength(1);
  });

  it("handles approval updates, stream turns, activity clearing, and preview formatting", () => {
    const apprMsg: MessageView = {
      id: "msg-appr-1",
      conversation_id: "conv-1",
      seq: 12,
      sender_id: "bot-1",
      sender_username: "sup_14x",
      sender_name: "14X 主管",
      content: "[权限审批] 运行 cargo test",
      kind: "supervisor_approval",
      attachment: null,
      mentions: [],
      edited_at: null,
      edit_version: 0,
      deleted_at: null,
      reactions: [],
      supervisor_approval: baseApproval,
      created_at: "2026-12-05T10:00:03Z",
    };
    expect(canForward(apprMsg)).toBe(false);
    expect(copyTextFor(apprMsg)).toBe("cargo test --offline");
    expect(isPending({ ...apprMsg, id: "local:reply:1" })).toBe(true);
    const sampleConv = {
      id: "conv-1",
      kind: "dm" as const,
      name: null,
      owner_id: null,
      peer: null,
      member_count: 2,
      last_seq: 12,
      unread_count: 0,
      has_mention: false,
      last_message: apprMsg,
      created_at: "2026-12-05T10:00:00Z",
    };
    expect(convPreview(sampleConv, { active: false, typing: false }).text).toBe(
      "[权限审批·待审批] 运行 cargo test",
    );
    expect(
      convPreview(
        {
          ...sampleConv,
          last_message: {
            ...apprMsg,
            supervisor_approval: { ...baseApproval, status: "allow_once" },
          },
        },
        { active: false, typing: false },
      ).text,
    ).toBe("[权限审批·已允许] 运行 cargo test");
    expect(
      convPreview(
        {
          ...sampleConv,
          kind: "group",
          last_message: {
            ...apprMsg,
            sender_id: "bot-1",
            sender_name: "14X 主管",
            content: "[权限审批]",
            supervisor_approval: { ...baseApproval, tool_title: "", command_preview: "" },
          },
        },
        { active: false, typing: false, meId: "u-other" },
      ).text,
    ).toBe("14X 主管：[权限审批·待审批]");

    setState({ messages: { "conv-1": [apprMsg] }, conversations: [sampleConv] });
    setState((s) =>
      applyApprovalUpdated(s, "conv-1", "msg-appr-1", { ...baseApproval, status: "reject_once" }),
    );
    expect(getState().messages["conv-1"][0].supervisor_approval?.status).toBe("reject_once");
    expect(getState().conversations[0].last_message?.supervisor_approval?.status).toBe(
      "reject_once",
    );

    setState((s) =>
      applySubagentStreamEvent(s, "run-1", {
        turn: {
          id: "t1",
          session_id: "run-1",
          seq: 1,
          role: "agent_text",
          status: "done",
          payload: { text: "ok" },
          created_at: "2026-12-05T10:00:04Z",
          updated_at: "2026-12-05T10:00:04Z",
        },
      }),
    );
    expect(getState().subagentTurns["run-1"]).toHaveLength(1);

    setState((s) =>
      applySupervisorActivity(s, {
        conversation_id: "conv-1",
        run_id: "br-9",
        phase: "error",
        label: "boom",
        is_error: true,
        ts: 1,
      }),
    );
    setState((s) =>
      applySupervisorActivity(s, {
        conversation_id: "conv-1",
        run_id: "br-9",
        phase: "done",
        label: "",
        ts: 2,
      }),
    );
    // Error stays visible on same run_id until explicitly dismissed
    expect(getState().supervisorActivity["conv-1"]?.is_error).toBe(true);
  });

  it("useLightDismissDialog ignores delayed async close from StrictMode and nonModal toggle", async () => {
    const proto = HTMLDialogElement.prototype as HTMLDialogElement & {
      showModal?: () => void;
      show?: () => void;
      close?: () => void;
    };
    const origShowModal = proto.showModal;
    const origShow = proto.show;
    const origClose = proto.close;
    const pendingCloses: Array<() => void> = [];
    proto.showModal = function showModal(this: HTMLDialogElement) {
      this.setAttribute("open", "");
    };
    proto.show = function show(this: HTMLDialogElement) {
      this.setAttribute("open", "");
    };
    proto.close = function close(this: HTMLDialogElement) {
      this.removeAttribute("open");
      pendingCloses.push(() => this.dispatchEvent(new Event("close")));
    };

    const onClose = vi.fn();
    function Probe({ nonModal }: { nonModal: boolean }) {
      const ref = useLightDismissDialog(onClose, { nonModal });
      return <dialog ref={ref} data-testid="async-dialog">ok</dialog>;
    }

    const hostEl = document.createElement("div");
    document.body.appendChild(hostEl);
    const r: Root = createRoot(hostEl);
    try {
      await act(async () => {
        r.render(
          <StrictMode>
            <Probe nonModal={false} />
          </StrictMode>,
        );
      });
      // Flush delayed close events queued by StrictMode's first cleanup
      await act(async () => {
        while (pendingCloses.length) pendingCloses.shift()!();
      });
      expect(onClose).not.toHaveBeenCalled();

      // Switch nonModal (simulates resizing drawer across wide/narrow breakpoint)
      await act(async () => {
        r.render(
          <StrictMode>
            <Probe nonModal={true} />
          </StrictMode>,
        );
      });
      await act(async () => {
        while (pendingCloses.length) pendingCloses.shift()!();
      });
      expect(onClose).not.toHaveBeenCalled();

      // Genuine user close (dialog stays closed when async close event arrives)
      const dlg = hostEl.querySelector("dialog") as HTMLDialogElement;
      await act(async () => {
        dlg.close();
        while (pendingCloses.length) pendingCloses.shift()!();
      });
      expect(onClose).toHaveBeenCalledTimes(1);
    } finally {
      await act(async () => r.unmount());
      hostEl.remove();
      proto.showModal = origShowModal;
      proto.show = origShow;
      proto.close = origClose;
    }
  });

  it("stripMarkdownPreview removes headings, bold, inline code and table pipes", () => {
    expect(stripMarkdownPreview("# `mini-calc` 代码审查报告\n\n细节")).toBe(
      "mini-calc 代码审查报告",
    );
    expect(stripMarkdownPreview("**Coder** 子代理已完成 `src.js` 开发")).toBe(
      "Coder 子代理已完成 src.js 开发",
    );
    expect(stripMarkdownPreview("| P1 | src.js:16 | 缺少校验 |")).toBe(
      "P1 · src.js:16 · 缺少校验",
    );
    expect(stripMarkdownPreview("[语音]")).toBe("[语音]");
  });

  it("parseDiffLinesWithNumbers computes old/new line numbers from hunk headers", () => {
    const rows = parseDiffLinesWithNumbers([
      "@@ -10,2 +10,3 @@ export function demo() {",
      " const a = 1;",
      "-const b = 2;",
      "+const b = 3;",
      "+const c = 4;",
    ]);
    expect(rows.map((x) => [x.oldNo, x.newNo])).toEqual([
      [null, null],
      [10, 10],
      [11, null],
      [null, 11],
      [null, 12],
    ]);
  });

  it("IdentityProfileBinder async inline create preserves concurrent binding edits", async () => {
    const agents = [
      {
        id: "ag-codex",
        preset: "codex",
        name: "Codex CLI",
        cmd: "codex-acp",
        env: {},
        default_model: "gpt-6.2",
        model_options: ["gpt-6.2"],
        supports_mcp: true,
        supports_supervisor: true,
        created_at: "2026-12-01T00:00:00Z",
        updated_at: "2026-12-01T00:00:00Z",
      },
    ];
    const profiles = [
      {
        id: "p-1",
        name: "档位一",
        description: "",
        agent_id: "ag-codex",
        model: "gpt-6.2",
        thinking_level: "high",
        created_at: "2026-12-01T00:00:00Z",
        updated_at: "2026-12-01T00:00:00Z",
      },
    ];
    let resolveCreate!: (p: (typeof profiles)[number]) => void;
    const onCreateInline = vi.fn(
      () =>
        new Promise<(typeof profiles)[number]>((resolve) => {
          resolveCreate = resolve;
        }),
    );
    const changes: Array<Array<{ profile_id: string; preference: string }>> = [];
    const hostEl = document.createElement("div");
    document.body.appendChild(hostEl);
    const r = createRoot(hostEl);
    const renderWith = async (bindings: Array<{ profile_id: string; preference: string }>) => {
      await act(async () => {
        r.render(
          <IdentityProfileBinder
            agents={agents}
            profiles={profiles}
            otherIdentities={[]}
            bindings={bindings}
            hasCustomMcp={false}
            onChange={(next) => {
              changes.push(next);
            }}
            onCreateInlineProfile={onCreateInline}
          />,
        );
      });
    };
    try {
      await renderWith([{ profile_id: "p-1", preference: "旧偏好" }]);
      const openBtn = Array.from(hostEl.querySelectorAll("button")).find((b) =>
        b.textContent?.includes("新建档位"),
      ) as HTMLButtonElement;
      await act(async () => openBtn.click());
      const nameInput = hostEl.querySelector('input[placeholder*="Codex"]') as HTMLInputElement;
      const setNative = Object.getOwnPropertyDescriptor(
        window.HTMLInputElement.prototype,
        "value",
      )!.set!;
      await act(async () => {
        setNative.call(nameInput, "档位二");
        nameInput.dispatchEvent(new Event("input", { bubbles: true }));
      });
      const saveBtn = Array.from(hostEl.querySelectorAll("button")).find((b) =>
        b.textContent?.includes("创建并绑定"),
      ) as HTMLButtonElement;
      await act(async () => {
        saveBtn.click();
      });
      expect(onCreateInline).toHaveBeenCalledTimes(1);

      // 模拟异步创建等待期间，父层 bindings 已被用户修改为「新偏好」
      await renderWith([{ profile_id: "p-1", preference: "新偏好" }]);

      await act(async () => {
        resolveCreate({
          id: "p-2",
          name: "档位二",
          description: "",
          agent_id: "ag-codex",
          model: "gpt-6.2",
          thinking_level: "high",
          created_at: "2026-12-07T00:00:00Z",
          updated_at: "2026-12-07T00:00:00Z",
        });
      });

      expect(changes[changes.length - 1]).toEqual([
        { profile_id: "p-1", preference: "新偏好" },
        { profile_id: "p-2", preference: "" },
      ]);
    } finally {
      await act(async () => r.unmount());
      hostEl.remove();
    }
  });

  it("renders builtin_api fields and saves api_key only to local SQLite, never server", async () => {
    enableDesktop(true);
    localStorage.setItem(
      `chat_acp_local_host_v1:${encodeURIComponent("http://127.0.0.1:18080")}`,
      "host-1",
    );
    let storedLocalCfg: Record<string, unknown> = {
      driver_kind: "acp_cli",
      agent_id: null,
      model: "",
      thinking_level: "high",
      profile_md: "",
      allowed_global_mcp_prefixes: [],
      isolate_default_customizations: true,
      warm_ttl_secs: 900,
      warm_max_turns: 20,
      max_parallel_subagents: 3,
      max_blocked_tool_calls: 5,
      approval_timeout_secs: 600,
      api_base_url: "",
      api_key: "",
      api_timeout_secs: 120,
      api_max_steps: 16,
      config_version: 1,
    };
    const savedLocalCalls: Record<string, unknown>[] = [];
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "host_get_supervisor_config") {
        return { ...storedLocalCfg };
      }
      if (cmd === "host_compare_and_swap_supervisor_config") {
        const expectedVersion = Number(args?.expectedVersion ?? 0);
        if (expectedVersion !== Number(storedLocalCfg.config_version ?? 0)) {
          return { status: "conflict", current: { ...storedLocalCfg } };
        }
        const previous = { ...storedLocalCfg };
        const nextCfg = {
          ...((args?.config ?? {}) as Record<string, unknown>),
          config_version: expectedVersion + 1,
        };
        savedLocalCalls.push(nextCfg);
        storedLocalCfg = nextCfg;
        return { status: "updated", config: { ...storedLocalCfg }, previous };
      }
      return [];
    });
    const updateSpy = vi
      .spyOn(supervisors, "update")
      .mockResolvedValue({ ...baseSup, driver_kind: "builtin_api" });
    setState({ acpHosts: [baseHost], supervisors: [baseSup] });

    const el = await mount(<SupervisorConfigModal host={baseHost} onClose={() => {}} />);
    const driverSelect = el.querySelector('select[id$="-driver"]') as HTMLSelectElement;
    expect(driverSelect).toBeTruthy();

    const setSelect = Object.getOwnPropertyDescriptor(
      window.HTMLSelectElement.prototype,
      "value",
    )!.set!;
    await act(async () => {
      setSelect.call(driverSelect, "builtin_api");
      driverSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });

    expect(el.textContent).toContain("直连模型 API 设置（仅存本机）");
    const urlInput = el.querySelector('input[id$="-api-url"]') as HTMLInputElement;
    const keyInput = el.querySelector('input[id$="-api-key"]') as HTMLInputElement;
    const modelInput = el.querySelector('input[id$="-api-model"]') as HTMLInputElement;
    expect(urlInput).toBeTruthy();
    expect(keyInput).toBeTruthy();
    expect(keyInput.type).toBe("password");
    expect(modelInput).toBeTruthy();

    const setInput = Object.getOwnPropertyDescriptor(
      window.HTMLInputElement.prototype,
      "value",
    )!.set!;
    await act(async () => {
      setInput.call(urlInput, "https://api.example.com/v1");
      urlInput.dispatchEvent(new Event("input", { bubbles: true }));
      setInput.call(keyInput, "sk-super-secret-local");
      keyInput.dispatchEvent(new Event("input", { bubbles: true }));
      setInput.call(modelInput, "gpt-4o");
      modelInput.dispatchEvent(new Event("input", { bubbles: true }));
    });

    const saveBtn = el.querySelector('[data-testid="sup-cfg-save"]') as HTMLButtonElement;
    expect(saveBtn).toBeTruthy();
    await act(async () => {
      saveBtn.click();
    });

    await vi.waitFor(() => {
      expect(savedLocalCalls.length).toBe(1);
    });
    expect(savedLocalCalls[0]).toMatchObject({
      driver_kind: "builtin_api",
      api_base_url: "https://api.example.com/v1",
      api_key: "sk-super-secret-local",
      model: "gpt-4o",
    });
    expect(updateSpy).toHaveBeenCalledTimes(1);
    const serverPayload = JSON.stringify(updateSpy.mock.calls[0][1]);
    expect(serverPayload).not.toContain("sk-super-secret-local");
    expect(serverPayload).not.toContain("api_key");
  });

  it("blocks invalid builtin_api api_base_url before calling server update", async () => {
    enableDesktop(true);
    localStorage.setItem(
      `chat_acp_local_host_v1:${encodeURIComponent("http://127.0.0.1:18080")}`,
      "host-1",
    );
    const savedLocalCalls: unknown[] = [];
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "host_get_supervisor_config") {
        return {
          driver_kind: "acp_cli",
          agent_id: null,
          model: "",
          thinking_level: "high",
          profile_md: "",
          allowed_global_mcp_prefixes: [],
          isolate_default_customizations: true,
          warm_ttl_secs: 900,
          warm_max_turns: 20,
          max_parallel_subagents: 3,
          max_blocked_tool_calls: 5,
          approval_timeout_secs: 600,
          api_base_url: "",
          api_key: "",
          api_timeout_secs: 120,
          api_max_steps: 16,
          config_version: 1,
        };
      }
      if (cmd === "host_compare_and_swap_supervisor_config") {
        savedLocalCalls.push(args?.config);
        return { status: "updated", config: args?.config, previous: args?.config };
      }
      return [];
    });
    const updateSpy = vi
      .spyOn(supervisors, "update")
      .mockResolvedValue({ ...baseSup, driver_kind: "builtin_api" });
    setState({ acpHosts: [baseHost], supervisors: [baseSup] });

    const el = await mount(<SupervisorConfigModal host={baseHost} onClose={() => {}} />);
    const driverSelect = el.querySelector('select[id$="-driver"]') as HTMLSelectElement;
    const setSelect = Object.getOwnPropertyDescriptor(
      window.HTMLSelectElement.prototype,
      "value",
    )!.set!;
    await act(async () => {
      setSelect.call(driverSelect, "builtin_api");
      driverSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });

    const urlInput = el.querySelector('input[id$="-api-url"]') as HTMLInputElement;
    const setInput = Object.getOwnPropertyDescriptor(
      window.HTMLInputElement.prototype,
      "value",
    )!.set!;
    await act(async () => {
      setInput.call(urlInput, "api.example.com/v1");
      urlInput.dispatchEvent(new Event("input", { bubbles: true }));
    });

    const saveBtn = el.querySelector('[data-testid="sup-cfg-save"]') as HTMLButtonElement;
    await act(async () => {
      saveBtn.click();
    });

    expect(el.textContent).toContain("模型 API Base URL 必须以 http:// 或 https:// 开头");
    expect(updateSpy).not.toHaveBeenCalled();
    expect(savedLocalCalls.length).toBe(0);
  });

  it("rolls back local SQLite config via CAS when server supervisor update fails", async () => {
    enableDesktop(true);
    localStorage.setItem(
      `chat_acp_local_host_v1:${encodeURIComponent("http://127.0.0.1:18080")}`,
      "host-1",
    );
    let storedLocalCfg: Record<string, unknown> = {
      driver_kind: "acp_cli",
      agent_id: null,
      model: "",
      thinking_level: "high",
      profile_md: "",
      allowed_global_mcp_prefixes: [],
      isolate_default_customizations: true,
      warm_ttl_secs: 900,
      warm_max_turns: 20,
      max_parallel_subagents: 3,
      max_blocked_tool_calls: 5,
      approval_timeout_secs: 600,
      api_base_url: "",
      api_key: "",
      config_version: 2,
    };
    const casCalls: Array<{ expectedVersion: number; cfg: Record<string, unknown> }> = [];
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "host_get_supervisor_config") {
        return { ...storedLocalCfg };
      }
      if (cmd === "host_compare_and_swap_supervisor_config") {
        const expectedVersion = Number(args?.expectedVersion ?? 0);
        const cfg = { ...((args?.config ?? {}) as Record<string, unknown>) };
        casCalls.push({ expectedVersion, cfg });
        if (expectedVersion !== Number(storedLocalCfg.config_version ?? 0)) {
          return { status: "conflict", current: { ...storedLocalCfg } };
        }
        const previous = { ...storedLocalCfg };
        storedLocalCfg = { ...cfg, config_version: expectedVersion + 1 };
        return { status: "updated", config: { ...storedLocalCfg }, previous };
      }
      return [];
    });
    const updateSpy = vi
      .spyOn(supervisors, "update")
      .mockRejectedValue(new Error("server rejected driver update"));
    setState({ acpHosts: [baseHost], supervisors: [baseSup] });

    const el = await mount(<SupervisorConfigModal host={baseHost} onClose={() => {}} />);
    const driverSelect = el.querySelector('select[id$="-driver"]') as HTMLSelectElement;
    const setSelect = Object.getOwnPropertyDescriptor(
      window.HTMLSelectElement.prototype,
      "value",
    )!.set!;
    await act(async () => {
      setSelect.call(driverSelect, "builtin_api");
      driverSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });

    const saveBtn = el.querySelector('[data-testid="sup-cfg-save"]') as HTMLButtonElement;
    await act(async () => {
      saveBtn.click();
    });

    expect(updateSpy).toHaveBeenCalledTimes(1);
    expect(el.textContent).toContain("server rejected driver update");
    expect(casCalls.length).toBe(2);
    expect(casCalls[0].expectedVersion).toBe(2);
    expect(casCalls[0].cfg.driver_kind).toBe("builtin_api");
    expect(casCalls[1].expectedVersion).toBe(3);
    expect(casCalls[1].cfg.driver_kind).toBe("acp_cli");
    expect(storedLocalCfg.driver_kind).toBe("acp_cli");
    expect(storedLocalCfg.config_version).toBe(4);
  });

  it("disables saving and blocks local write when initial host_get_supervisor_config fails", async () => {
    enableDesktop(true);
    localStorage.setItem(
      `chat_acp_local_host_v1:${encodeURIComponent("http://127.0.0.1:18080")}`,
      "host-1",
    );
    let failGet = true;
    const savedLocalCalls: Record<string, unknown>[] = [];
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "host_get_supervisor_config") {
        if (failGet) throw new Error("sqlite busy");
        return {
          driver_kind: "acp_cli",
          agent_id: null,
          model: "claude-sonnet-4",
          thinking_level: "high",
          profile_md: "",
          allowed_global_mcp_prefixes: [],
          isolate_default_customizations: true,
          warm_ttl_secs: 900,
          warm_max_turns: 20,
          max_parallel_subagents: 3,
          max_blocked_tool_calls: 5,
          approval_timeout_secs: 600,
          api_base_url: "",
          api_key: "",
          config_version: 1,
        };
      }
      if (cmd === "host_compare_and_swap_supervisor_config") {
        const cfg = { ...((args?.config ?? {}) as Record<string, unknown>), config_version: 2 };
        savedLocalCalls.push(cfg);
        return { status: "updated", config: cfg, previous: { ...cfg, config_version: 1 } };
      }
      return [];
    });
    const updateSpy = vi
      .spyOn(supervisors, "update")
      .mockResolvedValue({ ...baseSup, driver_kind: "acp_cli" });
    setState({ acpHosts: [baseHost], supervisors: [baseSup] });

    const el = await mount(<SupervisorConfigModal host={baseHost} onClose={() => {}} />);
    expect(el.textContent).toContain("sqlite busy");

    const saveBtn = el.querySelector('[data-testid="sup-cfg-save"]') as HTMLButtonElement;
    expect(saveBtn.disabled).toBe(true);
    await act(async () => {
      saveBtn.click();
    });
    expect(savedLocalCalls.length).toBe(0);
    expect(updateSpy).not.toHaveBeenCalled();

    // Retry loading succeeds -> save button becomes enabled
    failGet = false;
    const retryBtn = Array.from(el.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "重试",
    ) as HTMLButtonElement;
    expect(retryBtn).toBeTruthy();
    await act(async () => {
      retryBtn.click();
    });

    expect(saveBtn.disabled).toBe(false);
    await act(async () => {
      saveBtn.click();
    });
    expect(savedLocalCalls.length).toBe(1);
    expect(savedLocalCalls[0].model).toBe("claude-sonnet-4");
    expect(updateSpy).toHaveBeenCalledTimes(1);
  });

  it("rejects stale first save via CAS without overwriting concurrent local changes or calling server", async () => {
    enableDesktop(true);
    localStorage.setItem(
      `chat_acp_local_host_v1:${encodeURIComponent("http://127.0.0.1:18080")}`,
      "host-1",
    );
    let storedLocalCfg: Record<string, unknown> = {
      driver_kind: "acp_cli",
      agent_id: null,
      model: "claude-v1",
      thinking_level: "high",
      profile_md: "",
      allowed_global_mcp_prefixes: [],
      isolate_default_customizations: true,
      warm_ttl_secs: 900,
      warm_max_turns: 20,
      max_parallel_subagents: 3,
      max_blocked_tool_calls: 5,
      approval_timeout_secs: 600,
      api_base_url: "",
      api_key: "",
      config_version: 1,
    };
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "host_get_supervisor_config") {
        return { ...storedLocalCfg };
      }
      if (cmd === "host_compare_and_swap_supervisor_config") {
        const expectedVersion = Number(args?.expectedVersion ?? 0);
        if (expectedVersion !== Number(storedLocalCfg.config_version ?? 0)) {
          return { status: "conflict", current: { ...storedLocalCfg } };
        }
        const previous = { ...storedLocalCfg };
        storedLocalCfg = {
          ...((args?.config ?? {}) as Record<string, unknown>),
          config_version: expectedVersion + 1,
        };
        return { status: "updated", config: { ...storedLocalCfg }, previous };
      }
      return [];
    });
    const updateSpy = vi.spyOn(supervisors, "update");
    setState({ acpHosts: [baseHost], supervisors: [baseSup] });

    const el = await mount(<SupervisorConfigModal host={baseHost} onClose={() => {}} />);

    // Another window commits v2 before this stale form saves.
    storedLocalCfg = {
      ...storedLocalCfg,
      driver_kind: "builtin_api",
      model: "deepseek-from-other-window",
      api_base_url: "https://other.example.com/v1",
      config_version: 2,
    };

    const saveBtn = el.querySelector('[data-testid="sup-cfg-save"]') as HTMLButtonElement;
    await act(async () => {
      saveBtn.click();
    });

    expect(updateSpy).not.toHaveBeenCalled();
    expect(storedLocalCfg.config_version).toBe(2);
    expect(storedLocalCfg.model).toBe("deepseek-from-other-window");
    expect(el.textContent).toContain("已被其他窗口修改");
    expect(el.textContent).toContain("已保留对方改动");
    expect(el.textContent).toContain(
      "本机当前：驱动=直连模型 API，模型=deepseek-from-other-window，API=https://other.example.com/v1",
    );
  });

  it("preserves concurrent save that completes before rollback CAS executes and shows live server state", async () => {
    enableDesktop(true);
    localStorage.setItem(
      `chat_acp_local_host_v1:${encodeURIComponent("http://127.0.0.1:18080")}`,
      "host-1",
    );
    let storedLocalCfg: Record<string, unknown> = {
      driver_kind: "acp_cli",
      agent_id: null,
      model: "claude-old",
      thinking_level: "high",
      profile_md: "",
      allowed_global_mcp_prefixes: [],
      isolate_default_customizations: true,
      warm_ttl_secs: 900,
      warm_max_turns: 20,
      max_parallel_subagents: 3,
      max_blocked_tool_calls: 5,
      approval_timeout_secs: 600,
      api_base_url: "",
      api_key: "",
      config_version: 1,
    };
    const casLog: Array<{ expectedVersion: number; status: string }> = [];
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "host_get_supervisor_config") {
        return { ...storedLocalCfg };
      }
      if (cmd === "host_compare_and_swap_supervisor_config") {
        const expectedVersion = Number(args?.expectedVersion ?? 0);
        if (expectedVersion !== Number(storedLocalCfg.config_version ?? 0)) {
          casLog.push({ expectedVersion, status: "conflict" });
          return { status: "conflict", current: { ...storedLocalCfg } };
        }
        const previous = { ...storedLocalCfg };
        storedLocalCfg = {
          ...((args?.config ?? {}) as Record<string, unknown>),
          config_version: expectedVersion + 1,
        };
        casLog.push({ expectedVersion, status: "updated" });
        return { status: "updated", config: { ...storedLocalCfg }, previous };
      }
      return [];
    });

    let rejectServer!: (e: Error) => void;
    const updateSpy = vi.spyOn(supervisors, "update").mockImplementation(
      () =>
        new Promise((_, reject) => {
          rejectServer = reject;
        }),
    );
    // Simulate server actually committed builtin_api (e.g. by the concurrent save or before response dropped).
    const getSpy = vi.spyOn(supervisors, "get").mockResolvedValue({
      ...baseSup,
      driver_kind: "builtin_api",
      display_name: "14X 主管",
    });
    setState({ acpHosts: [baseHost], supervisors: [baseSup] });

    const el = await mount(<SupervisorConfigModal host={baseHost} onClose={() => {}} />);
    const driverSelect = el.querySelector('select[id$="-driver"]') as HTMLSelectElement;
    const setSelect = Object.getOwnPropertyDescriptor(
      window.HTMLSelectElement.prototype,
      "value",
    )!.set!;
    await act(async () => {
      setSelect.call(driverSelect, "builtin_api");
      driverSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });

    const saveBtn = el.querySelector('[data-testid="sup-cfg-save"]') as HTMLButtonElement;
    await act(async () => {
      saveBtn.click();
    });
    expect(updateSpy).toHaveBeenCalledTimes(1);
    expect(storedLocalCfg.config_version).toBe(2);

    // Simulate another window committing v3 right before rollback CAS runs.
    storedLocalCfg = {
      ...storedLocalCfg,
      driver_kind: "builtin_api",
      model: "deepseek-reasoner-from-other-window",
      api_base_url: "https://other.example.com/v1",
      config_version: 3,
    };

    await act(async () => {
      rejectServer(new Error("server network timeout"));
    });

    expect(casLog).toEqual([
      { expectedVersion: 1, status: "updated" },
      { expectedVersion: 2, status: "conflict" },
    ]);
    expect(getSpy).toHaveBeenCalledWith(baseSup.bot_user_id);
    expect(storedLocalCfg.config_version).toBe(3);
    expect(storedLocalCfg.model).toBe("deepseek-reasoner-from-other-window");
    expect(el.textContent).toContain("server network timeout");
    expect(el.textContent).toContain("已被其他窗口修改");
    expect(el.textContent).toContain(
      "本机当前：驱动=直连模型 API，模型=deepseek-reasoner-from-other-window，API=https://other.example.com/v1",
    );
    expect(el.textContent).toContain("服务端当前：驱动=直连模型 API，名称=14X 主管");
  });

  it("labels server state as pre-save known when re-reading server fails after rollback write error", async () => {
    enableDesktop(true);
    localStorage.setItem(
      `chat_acp_local_host_v1:${encodeURIComponent("http://127.0.0.1:18080")}`,
      "host-1",
    );
    let storedLocalCfg: Record<string, unknown> = {
      driver_kind: "acp_cli",
      agent_id: null,
      model: "claude-old",
      thinking_level: "high",
      profile_md: "",
      allowed_global_mcp_prefixes: [],
      isolate_default_customizations: true,
      warm_ttl_secs: 900,
      warm_max_turns: 20,
      max_parallel_subagents: 3,
      max_blocked_tool_calls: 5,
      approval_timeout_secs: 600,
      api_base_url: "",
      api_key: "",
      config_version: 1,
    };
    let casCalls = 0;
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "host_get_supervisor_config") {
        return { ...storedLocalCfg };
      }
      if (cmd === "host_compare_and_swap_supervisor_config") {
        casCalls += 1;
        if (casCalls === 2) {
          throw new Error("disk full on rollback");
        }
        const previous = { ...storedLocalCfg };
        storedLocalCfg = {
          ...((args?.config ?? {}) as Record<string, unknown>),
          config_version: 2,
        };
        return { status: "updated", config: { ...storedLocalCfg }, previous };
      }
      return [];
    });
    vi.spyOn(supervisors, "update").mockRejectedValue(new Error("server rejected update"));
    vi.spyOn(supervisors, "get").mockRejectedValue(new Error("network unreachable"));
    setState({ acpHosts: [baseHost], supervisors: [baseSup] });

    const el = await mount(<SupervisorConfigModal host={baseHost} onClose={() => {}} />);
    const driverSelect = el.querySelector('select[id$="-driver"]') as HTMLSelectElement;
    const setSelect = Object.getOwnPropertyDescriptor(
      window.HTMLSelectElement.prototype,
      "value",
    )!.set!;
    await act(async () => {
      setSelect.call(driverSelect, "builtin_api");
      driverSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });

    const saveBtn = el.querySelector('[data-testid="sup-cfg-save"]') as HTMLButtonElement;
    await act(async () => {
      saveBtn.click();
    });

    expect(casCalls).toBe(2);
    expect(el.textContent).toContain("server rejected update");
    expect(el.textContent).toContain("disk full on rollback");
    expect(el.textContent).toContain("本机上次写入");
    expect(el.textContent).toContain("服务端（保存前已知状态）：驱动=本地 CLI 常驻热会话，名称=14X 主管");
  });

  it("preserves unset api_timeout_secs and api_max_steps when saving in acp_cli mode", async () => {
    enableDesktop(true);
    localStorage.setItem(
      `chat_acp_local_host_v1:${encodeURIComponent("http://127.0.0.1:18080")}`,
      "host-1",
    );
    const savedLocalCalls: Record<string, unknown>[] = [];
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "host_get_supervisor_config") {
        return {
          driver_kind: "acp_cli",
          agent_id: null,
          model: "",
          thinking_level: "high",
          profile_md: "",
          allowed_global_mcp_prefixes: [],
          isolate_default_customizations: true,
          warm_ttl_secs: 900,
          warm_max_turns: 20,
          max_parallel_subagents: 3,
          max_blocked_tool_calls: 5,
          approval_timeout_secs: 600,
          api_base_url: "",
          api_key: "",
          config_version: 1,
        };
      }
      if (cmd === "host_compare_and_swap_supervisor_config") {
        const cfg = { ...((args?.config ?? {}) as Record<string, unknown>), config_version: 2 };
        savedLocalCalls.push(cfg);
        return { status: "updated", config: cfg, previous: { ...cfg, config_version: 1 } };
      }
      return [];
    });
    vi.spyOn(supervisors, "update").mockResolvedValue({ ...baseSup, driver_kind: "acp_cli" });
    setState({ acpHosts: [baseHost], supervisors: [baseSup] });

    const el = await mount(<SupervisorConfigModal host={baseHost} onClose={() => {}} />);
    const saveBtn = el.querySelector('[data-testid="sup-cfg-save"]') as HTMLButtonElement;
    await act(async () => {
      saveBtn.click();
    });

    expect(savedLocalCalls.length).toBe(1);
    expect(savedLocalCalls[0].driver_kind).toBe("acp_cli");
    expect(savedLocalCalls[0].api_timeout_secs).toBeUndefined();
    expect(savedLocalCalls[0].api_max_steps).toBeUndefined();
  });

  it("unlocks SupervisorConfigModal runtime settings & tabs over live RPC for online remote owner", async () => {
    const remoteHost: AcpHost = {
      id: "host-remote-mac",
      name: "Mac-Studio",
      os: "macOS",
      ip: "10.0.0.8",
      roots: ["/Users/dev/code"],
      online: true,
      latency_ms: 15,
      last_seen: "2026-12-08T00:00:00Z",
      my_role: "owner",
    };
    const sup: SupervisorView = {
      bot_user_id: "sup-remote-1",
      username: "sup_mac",
      display_name: "Mac-Studio 主管",
      has_avatar: false,
      avatar_version: 0,
      host_id: remoteHost.id,
      host_name: remoteHost.name,
      host_online: true,
      created_by_user_id: "u-owner",
      billing_user_id: "u-owner",
      driver_kind: "acp_cli",
      driver_agent_id: null,
      driver_config: {},
      trigger_policy: "owner_only",
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "# Remote",
      profile_version: 1,
      max_parallel_workers: 3,
      max_hop_depth: 3,
      disabled_at: null,
      dm_conversation_id: "conv-dm-1",
      my_role: "owner",
      created_at: "2026-12-08T00:00:00Z",
      updated_at: "2026-12-08T00:00:00Z",
    };
    setState({ supervisors: [sup] });

    const cfgSpy = vi.spyOn(hostControlApi, "getSupervisorConfig").mockResolvedValue({
      driver_kind: "acp_cli",
      agent_id: "ag-1",
      model: "claude-sonnet-4",
      thinking_level: "high",
      profile_md: "# Remote",
      allowed_global_mcp_prefixes: ["ai-memory"],
      isolate_default_customizations: true,
      warm_ttl_secs: 900,
      warm_max_turns: 20,
      max_parallel_subagents: 3,
      max_blocked_tool_calls: 5,
      approval_timeout_secs: 600,
      config_version: 5,
    });
    vi.spyOn(hostControlApi, "listAgents").mockResolvedValue([
      {
        id: "ag-1",
        preset: "claude",
        name: "Claude Code",
        cmd: "claude-acp",
        env: {},
        has_env_secrets: true,
        default_model: "claude-sonnet-4",
        model_options: ["claude-sonnet-4"],
        thinking_probed: true,
        supports_mcp: true,
        supports_supervisor: true,
        created_at: "2026-12-08T00:00:00Z",
        updated_at: "2026-12-08T00:00:00Z",
      },
    ]);
    vi.spyOn(hostControlApi, "listModelProfiles").mockResolvedValue([]);
    vi.spyOn(hostControlApi, "listIdentities").mockResolvedValue([]);
    vi.spyOn(hostControlApi, "listScanRoots").mockResolvedValue([]);
    vi.spyOn(hostControlApi, "listProjects").mockResolvedValue([]);
    vi.spyOn(hostControlApi, "listSchedules").mockResolvedValue([]);
    vi.spyOn(hostControlApi, "listPermissionRules").mockResolvedValue([]);
    const updateSupSpy = vi.spyOn(supervisors, "update").mockResolvedValue(sup);
    const setCfgSpy = vi
      .spyOn(hostControlApi, "setSupervisorConfig")
      .mockImplementation(async (_hid, patch) => ({
        driver_kind: "acp_cli",
        agent_id: "ag-1",
        model: "claude-sonnet-4",
        thinking_level: "high",
        profile_md: "# Remote",
        allowed_global_mcp_prefixes: ["ai-memory"],
        isolate_default_customizations: true,
        warm_ttl_secs: 900,
        warm_max_turns: 20,
        max_parallel_subagents: 3,
        max_blocked_tool_calls: 5,
        approval_timeout_secs: 600,
        ...patch,
        api_timeout_secs: patch.api_timeout_secs ?? undefined,
        api_max_steps: patch.api_max_steps ?? undefined,
        config_version: 6,
      }));

    const el = await mount(<SupervisorConfigModal host={remoteHost} onClose={() => {}} />);
    await vi.waitFor(() => {
      expect(cfgSpy).toHaveBeenCalledWith(remoteHost.id);
    });
    expect(el.textContent).toContain("在线 · 安全 RPC 直连");
    expect(el.textContent).toContain("已直连远端宿主");
    expect(el.textContent).toContain("宿主运行时设置");
    expect(el.textContent).toContain("保存到宿主");

    // Edit profile_md and click save -> sends field-level patch with expected_version
    const profileArea = el.querySelector("textarea") as HTMLTextAreaElement;
    const setTextarea = Object.getOwnPropertyDescriptor(
      window.HTMLTextAreaElement.prototype,
      "value",
    )!.set!;
    await act(async () => {
      setTextarea.call(profileArea, "# Remote Updated");
      profileArea.dispatchEvent(new Event("input", { bubbles: true }));
    });
    const saveBtn = el.querySelector('[data-testid="sup-cfg-save"]') as HTMLButtonElement;
    await act(async () => {
      saveBtn.click();
    });
    await vi.waitFor(() => {
      expect(updateSupSpy).toHaveBeenCalled();
      expect(setCfgSpy).toHaveBeenCalledWith(remoteHost.id, {
        profile_md: "# Remote Updated",
        expected_version: 5,
      });
    });

    // Switch to projects tab -> unlocked editing controls (not read-only summary)
    const projTab = el.querySelector('[data-testid="sup-cfg-tab-projects"]') as HTMLButtonElement;
    await act(async () => {
      projTab.click();
    });
    expect(el.querySelector('[data-testid="sup-remote-summary-projects"]')).toBeNull();
    expect(el.textContent).toContain("添加根目录");
  });

  it("sends only edited remote API limits, including literal defaults and explicit clears", async () => {
    const host = { ...baseHost, id: "remote-limits" };
    const sup: SupervisorView = { ...baseSup, host_id: host.id, driver_kind: "builtin_api" };
    setState({ supervisors: [sup] });
    vi.spyOn(supervisors, "update").mockImplementation(async (_id, patch) => ({
      ...sup, profile_md: patch.profile_md ?? "",
    }));
    let config = {
      driver_kind: "builtin_api",
      profile_md: "",
      api_timeout_secs: null,
      api_max_steps: null,
      config_version: 10,
    };
    const patches: Record<string, unknown>[] = [];
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      if (!String(input).endsWith(`/acp/hosts/${host.id}/local-config`)) return Response.json([]);
      if (init?.method === "PUT") {
        const { expected_version, ...changed } = JSON.parse(String(init.body));
        patches.push({ expected_version, ...changed });
        config = { ...config, ...changed, config_version: config.config_version + 1 };
      }
      return Response.json(config);
    });

    const el = await mount(<SupervisorConfigModal host={host} onClose={() => {}} />);
    const timeout = el.querySelector<HTMLInputElement>('input[id$="-api-timeout"]')!;
    const steps = el.querySelector<HTMLInputElement>('input[id$="-api-steps"]')!;
    const save = el.querySelector<HTMLButtonElement>('[data-testid="sup-cfg-save"]')!;
    const edit = async (field: HTMLInputElement | HTMLTextAreaElement, text: string) => {
      const setter = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(field), "value")!.set!;
      await act(async () => {
        setter.call(field, text);
        field.dispatchEvent(new Event("input", { bubbles: true }));
      });
    };
    const saveForm = () => act(async () => { save.click(); });

    expect([timeout.value, steps.value]).toEqual(["", ""]);
    await edit(timeout, "120");
    await edit(steps, "16");
    await saveForm();
    expect(patches).toEqual([{ api_timeout_secs: 120, api_max_steps: 16, expected_version: 10 }]);

    await edit(timeout, "");
    await saveForm();
    expect(patches[1]).toEqual({ api_timeout_secs: null, expected_version: 11 });
    expect([timeout.value, steps.value]).toEqual(["", "16"]);

    const profile = el.querySelector("textarea")!;
    const text = "# 用户保留这段文字\n第二行";
    await edit(profile, text);
    await saveForm();
    expect(patches[2]).toEqual({ profile_md: text, expected_version: 12 });
    expect(profile.value).toBe(text);

    await edit(steps, "");
    await saveForm();
    expect(patches[3]).toEqual({ api_max_steps: null, expected_version: 13 });
    await saveForm();
    expect(patches).toHaveLength(4);
  });

  it("blocks overwriting host local config with defaults when getSupervisorConfig fails", async () => {
    const remoteHost: AcpHost = {
      id: "host-remote-err",
      name: "Flaky-Box",
      os: "Linux",
      ip: "10.0.0.19",
      roots: [],
      online: true,
      latency_ms: 40,
      last_seen: "2026-12-08T00:00:00Z",
      my_role: "owner",
    };
    const sup: SupervisorView = {
      bot_user_id: "sup-err-1",
      username: "sup_flaky",
      display_name: "Flaky 主管",
      has_avatar: false,
      avatar_version: 0,
      host_id: remoteHost.id,
      host_name: remoteHost.name,
      host_online: true,
      created_by_user_id: "u-owner",
      billing_user_id: "u-owner",
      driver_kind: "acp_cli",
      driver_agent_id: null,
      driver_config: {},
      trigger_policy: "owner_only",
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "# Keep",
      profile_version: 1,
      max_parallel_workers: 3,
      max_hop_depth: 3,
      disabled_at: null,
      dm_conversation_id: "conv-dm-err",
      my_role: "owner",
      created_at: "2026-12-08T00:00:00Z",
      updated_at: "2026-12-08T00:00:00Z",
    };
    setState({ supervisors: [sup] });

    vi.spyOn(hostControlApi, "getSupervisorConfig").mockRejectedValue(new Error("RPC timeout"));
    vi.spyOn(hostControlApi, "listAgents").mockResolvedValue([]);
    vi.spyOn(hostControlApi, "listModelProfiles").mockResolvedValue([]);
    vi.spyOn(hostControlApi, "listIdentities").mockResolvedValue([]);
    vi.spyOn(hostControlApi, "listScanRoots").mockResolvedValue([]);
    vi.spyOn(hostControlApi, "listProjects").mockResolvedValue([]);
    vi.spyOn(hostControlApi, "listSchedules").mockResolvedValue([]);
    vi.spyOn(hostControlApi, "listPermissionRules").mockResolvedValue([]);
    const updateSupSpy = vi.spyOn(supervisors, "update").mockResolvedValue(sup);
    const setCfgSpy = vi.spyOn(hostControlApi, "setSupervisorConfig");

    const el = await mount(<SupervisorConfigModal host={remoteHost} onClose={() => {}} />);
    await vi.waitFor(() => {
      expect(el.querySelector('[data-testid="sup-local-cfg-load-error"]')).not.toBeNull();
    });
    const fieldset = el.querySelector(
      '[data-testid="sup-runtime-fieldset"]',
    ) as HTMLFieldSetElement;
    expect(fieldset.disabled).toBe(true);

    const saveBtn = el.querySelector('[data-testid="sup-cfg-save"]') as HTMLButtonElement;
    await act(async () => {
      saveBtn.click();
    });
    await vi.waitFor(() => {
      expect(updateSupSpy).toHaveBeenCalled();
    });
    expect(setCfgSpy).not.toHaveBeenCalled();
    expect(el.textContent).toContain("已跳过宿主写入");
  });

  it("unlocks remote SubagentDrawer worktree merge/cleanup for Operator even when worktree_path is redacted", async () => {
    const sup: SupervisorView = {
      bot_user_id: "sup-wt-1",
      username: "sup_wt",
      display_name: "WT 主管",
      has_avatar: false,
      avatar_version: 0,
      host_id: "host-wt-1",
      host_name: "Build-Box",
      host_online: true,
      created_by_user_id: "u-owner",
      billing_user_id: "u-owner",
      driver_kind: "acp_cli",
      driver_agent_id: null,
      driver_config: {},
      trigger_policy: "owner_only",
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "",
      profile_version: 1,
      max_parallel_workers: 3,
      max_hop_depth: 3,
      disabled_at: null,
      dm_conversation_id: "conv-wt-1",
      my_role: "operator",
      created_at: "2026-12-08T00:00:00Z",
      updated_at: "2026-12-08T00:00:00Z",
    };
    const run = {
      id: "run-wt-1",
      conversation_id: "conv-wt-1",
      identity_name: "开发",
      agent_name: "Claude Code",
      preset: "claude",
      project_name: "chat",
      cwd: "",
      mode: "write" as const,
      use_worktree: true,
      worktree_path: null,
      worktree_branch: "subagent/fix-1",
      title: "修复 worktree",
      prompt: "fix",
      model: "claude-sonnet-4",
      thinking_requested: "high",
      thinking_actual: "high",
      status: "completed" as const,
      started_at: "2026-12-08T00:00:00Z",
      finished_at: "2026-12-08T00:01:00Z",
      updated_at: "2026-12-08T00:01:00Z",
    };
    setState({ supervisors: [sup], subagentRuns: [run] });
    vi.spyOn(supervisors, "listSubagents").mockResolvedValue({ host_online: true, runs: [run] });
    vi.spyOn(supervisors, "getSubagentDetail").mockResolvedValue({ run, turns: [] });

    const el = await mount(
      <SubagentDrawer supervisor={sup} initialRunId={run.id} onClose={() => {}} />,
    );
    await vi.waitFor(() => {
      expect(el.querySelector('[data-testid="worktree-merge-btn"]')).not.toBeNull();
    });
    const mergeBtn = el.querySelector('[data-testid="worktree-merge-btn"]') as HTMLButtonElement;
    const cleanupBtn = el.querySelector('[data-testid="worktree-cleanup-btn"]') as HTMLButtonElement;
    expect(mergeBtn.disabled).toBe(false);
    expect(cleanupBtn.disabled).toBe(false);
  });

  it("keeps legacy unversioned host without my_role editable as Owner while treating versioned missing my_role as revoked", async () => {
    vi.spyOn(supervisors, "summary").mockResolvedValue({
      host_online: true,
      scan_roots_count: 0,
      agent_count: 0,
      agents: [],
      model_profiles: [],
      identities: [],
      projects: [],
      schedules: [],
      permission_rules: [],
    });

    // 1. Legacy protocol host without my_role or grant metadata -> treated as Owner
    const legacyHost: AcpHost = {
      id: "host-legacy",
      name: "LegacyHost",
      os: "Linux",
      ip: "10.0.0.1",
      roots: [],
      online: true,
      latency_ms: 10,
      last_seen: "2026-12-05T10:00:00Z",
    };
    const legacySup: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-legacy",
      host_id: "host-legacy",
      host_name: "LegacyHost",
    };
    setState({ acpHosts: [legacyHost], supervisors: [legacySup], hostGrants: {}, hostGrantVersions: {} });
    const legacyOnClose = vi.fn();
    const legacyEl = await mount(<SupervisorConfigModal host={legacyHost} onClose={legacyOnClose} />);
    expect(legacyOnClose).not.toHaveBeenCalled();
    expect(legacyEl.querySelector('[data-testid="sup-cfg-save"]')).not.toBeNull();
    expect(legacyEl.textContent).toContain("删除主管");
    const legacyDisplayInput = legacyEl.querySelector('input[placeholder="如 14X 主管"]') as HTMLInputElement;
    expect(legacyDisplayInput.disabled).toBe(false);

    // 2. Versioned snapshot with cleared my_role (revoked) -> never enables Owner controls and closes
    const revokedHost: AcpHost = {
      ...legacyHost,
      id: "host-revoked",
      name: "RevokedHost",
      my_role: undefined,
      owner_count: 1,
      is_team: false,
      grant_version: 5,
    };
    const revokedSup: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-revoked",
      host_id: "host-revoked",
      host_name: "RevokedHost",
      my_role: undefined as unknown as SupervisorView["my_role"],
      grant_version: 5,
    };
    setState({ acpHosts: [revokedHost], supervisors: [revokedSup], hostGrants: {}, hostGrantVersions: {} });
    const revokedOnClose = vi.fn();
    const revokedEl = await mount(<SupervisorConfigModal host={revokedHost} onClose={revokedOnClose} />);
    expect(revokedOnClose).toHaveBeenCalled();
    expect(revokedEl.querySelector('[data-testid="sup-cfg-save"]')).toBeNull();
    expect(revokedEl.textContent).not.toContain("删除主管");
    expect(revokedEl.textContent).toContain("访问权限已被撤销");
    const revokedDisplayInput = revokedEl.querySelector('input[placeholder="如 14X 主管"]') as HTMLInputElement;
    expect(revokedDisplayInput.disabled).toBe(true);
  });

  it("keeps controls read-only and closes an open modal when a Viewer receives an overlaid revoked snapshot or live revocation", async () => {
    vi.spyOn(supervisors, "summary").mockResolvedValue({
      host_online: true,
      scan_roots_count: 0,
      agent_count: 0,
      agents: [],
      model_profiles: [],
      identities: [],
      projects: [],
      schedules: [],
      permission_rules: [],
    });

    const me = { id: "u-viewer", username: "viewer", display_name: "Viewer", role: "user" as const, last_seen_at: null };
    const mate = { id: "u-owner", username: "owner", display_name: "Owner", role: "user" as const, last_seen_at: null };
    const remoteHostV3: AcpHost = {
      ...baseHost,
      id: "host-remote",
      name: "RemoteHost",
      my_role: "viewer",
      owner_count: 1,
      is_team: true,
      grant_version: 3,
    };
    const remoteSupV3: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-remote",
      host_id: "host-remote",
      host_name: "RemoteHost",
      my_role: "viewer",
      grant_version: 3,
    };
    setState({
      me,
      acpHosts: [remoteHostV3],
      supervisors: [remoteSupV3],
      hostGrants: {},
      hostGrantVersions: {},
    });

    const onClose = vi.fn();
    const el = await mount(<SupervisorConfigModal host={remoteHostV3} onClose={onClose} />);
    // Initially Viewer read-only
    expect(onClose).not.toHaveBeenCalled();
    expect(el.textContent).toContain("你当前角色为 viewer");
    expect(el.querySelector('[data-testid="sup-cfg-save"]')).toBeNull();
    expect(el.textContent).not.toContain("删除主管");
    const displayInput = el.querySelector('input[placeholder="如 14X 主管"]') as HTMLInputElement;
    expect(displayInput.disabled).toBe(true);

    // Overlaid v5 grants snapshot omits current user -> clears my_role before delayed v4 host_deleted arrives
    await act(async () => {
      setState((cur) => ({
        ...cur,
        acpHosts: [{ ...remoteHostV3, my_role: undefined, owner_count: 1, is_team: false, grant_version: 5 }],
        supervisors: [{ ...remoteSupV3, my_role: undefined as unknown as SupervisorView["my_role"], grant_version: 5 }],
        hostGrants: { "host-remote": [{ host_id: "host-remote", user: mate, role: "owner", created_at: "2026-12-05T10:00:00Z" }] },
        hostGrantVersions: { "host-remote": 5 },
      }));
    });

    // Must NOT enable Owner controls ("保存设置" / "删除主管") and must close the modal
    expect(el.querySelector('[data-testid="sup-cfg-save"]')).toBeNull();
    expect(el.textContent).not.toContain("删除主管");
    expect(displayInput.disabled).toBe(true);
    expect(el.textContent).toContain("访问权限已被撤销");
    expect(onClose).toHaveBeenCalled();
  });

  it("closes an open Owner modal and disables controls when live host_grants_updated omits me or host_deleted removes the host", async () => {
    vi.spyOn(supervisors, "summary").mockResolvedValue({
      host_online: true,
      scan_roots_count: 0,
      agent_count: 0,
      agents: [],
      model_profiles: [],
      identities: [],
      projects: [],
      schedules: [],
      permission_rules: [],
    });

    const me = { id: "u-me", username: "me", display_name: "Me", role: "user" as const, last_seen_at: null };
    const mate = { id: "u-mate", username: "mate", display_name: "Mate", role: "user" as const, last_seen_at: null };
    const ownerHost: AcpHost = {
      ...baseHost,
      id: "host-team",
      name: "TeamHost",
      my_role: "owner",
      owner_count: 2,
      is_team: true,
      grant_version: 3,
    };
    const ownerSup: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-team",
      host_id: "host-team",
      host_name: "TeamHost",
      my_role: "owner",
      grant_version: 3,
    };

    // Case A: live host_grants_updated omitting current user
    setState({
      me,
      acpHosts: [ownerHost],
      supervisors: [ownerSup],
      hostGrants: {},
      hostGrantVersions: {},
    });
    const onCloseGrants = vi.fn();
    const elGrants = await mount(<SupervisorConfigModal host={ownerHost} onClose={onCloseGrants} />);
    expect(onCloseGrants).not.toHaveBeenCalled();
    expect(elGrants.querySelector('[data-testid="sup-cfg-save"]')).not.toBeNull();
    expect(elGrants.textContent).toContain("删除主管");

    await act(async () => {
      setState((cur) =>
        applyAcpEvent(cur, "host_grants_updated", {
          host_id: "host-team",
          version: 4,
          grants: [{ host_id: "host-team", user: mate, role: "owner", created_at: "2026-12-05T10:00:00Z" }],
        }),
      );
    });
    expect(getState().acpHosts.find((h) => h.id === "host-team")?.my_role).toBeUndefined();
    expect(elGrants.querySelector('[data-testid="sup-cfg-save"]')).toBeNull();
    expect(elGrants.textContent).not.toContain("删除主管");
    expect(onCloseGrants).toHaveBeenCalled();

    // Case B: live host_deleted removing the host from store
    setState({
      me,
      acpHosts: [ownerHost],
      supervisors: [ownerSup],
      hostGrants: {},
      hostGrantVersions: {},
      hostConfirmedRoles: {},
    });
    const onCloseDeleted = vi.fn();
    const elDeleted = await mount(<SupervisorConfigModal host={ownerHost} onClose={onCloseDeleted} />);
    expect(onCloseDeleted).not.toHaveBeenCalled();
    expect(elDeleted.querySelector('[data-testid="sup-cfg-save"]')).not.toBeNull();

    await act(async () => {
      setState((cur) => applyAcpEvent(cur, "host_deleted", { host_id: "host-team", grant_version: 4 }));
    });
    expect(elDeleted.querySelector('[data-testid="sup-cfg-save"]')).toBeNull();
    expect(elDeleted.textContent).not.toContain("删除主管");
    expect(onCloseDeleted).toHaveBeenCalled();
  });

  it("uses the highest grant_version role when only the supervisor summary updates to Viewer while acpHosts is still Owner", async () => {
    vi.spyOn(supervisors, "summary").mockResolvedValue({
      host_online: true,
      scan_roots_count: 0,
      agent_count: 0,
      agents: [],
      model_profiles: [],
      identities: [],
      projects: [],
      schedules: [],
      permission_rules: [],
    });

    const hostV3Owner: AcpHost = {
      ...baseHost,
      id: "host-demote",
      name: "DemoteHost",
      my_role: "owner",
      owner_count: 2,
      is_team: true,
      grant_version: 3,
    };
    const supV3Owner: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-demote",
      host_id: "host-demote",
      host_name: "DemoteHost",
      my_role: "owner",
      grant_version: 3,
    };
    const supV4Viewer: SupervisorView = {
      ...supV3Owner,
      my_role: "viewer",
      grant_version: 4,
    };

    // 1. Open modal while both host and supervisor are v3 Owner -> editable
    setState({
      acpHosts: [hostV3Owner],
      supervisors: [supV3Owner],
      hostGrants: {},
      hostGrantVersions: {},
    });
    const onCloseLive = vi.fn();
    const elLive = await mount(<SupervisorConfigModal host={hostV3Owner} onClose={onCloseLive} />);
    expect(onCloseLive).not.toHaveBeenCalled();
    expect(elLive.querySelector('[data-testid="sup-cfg-save"]')).not.toBeNull();
    expect(elLive.textContent).toContain("删除主管");
    const displayInput = elLive.querySelector('input[placeholder="如 14X 主管"]') as HTMLInputElement;
    expect(displayInput.disabled).toBe(false);

    // 2. Only supervisors summary updates to v4 Viewer (acpHosts remains cached v3 Owner)
    await act(async () => {
      setState({ supervisors: [supV4Viewer] });
    });
    expect(onCloseLive).not.toHaveBeenCalled();
    expect(elLive.querySelector('[data-testid="sup-cfg-save"]')).toBeNull();
    expect(elLive.textContent).not.toContain("删除主管");
    expect(displayInput.disabled).toBe(true);
    expect(elLive.textContent).toContain("你当前角色为 viewer");

    // 3. Opening modal when supervisor summary is already v4 Viewer and host cache is v3 Owner
    const onCloseInitial = vi.fn();
    const elInitial = await mount(
      <SupervisorConfigModal host={hostV3Owner} onClose={onCloseInitial} />,
    );
    expect(onCloseInitial).not.toHaveBeenCalled();
    expect(elInitial.querySelector('[data-testid="sup-cfg-save"]')).toBeNull();
    expect(elInitial.textContent).not.toContain("删除主管");
    expect(elInitial.textContent).toContain("你当前角色为 viewer");

    // 4. Stale lower-version supervisor summary (v2 Owner) must NOT override newer v4 Viewer host
    const hostV4Viewer: AcpHost = {
      ...hostV3Owner,
      my_role: "viewer",
      grant_version: 4,
    };
    const supV2StaleOwner: SupervisorView = {
      ...supV3Owner,
      my_role: "owner",
      grant_version: 2,
    };
    setState({
      acpHosts: [hostV4Viewer],
      supervisors: [supV2StaleOwner],
      hostGrants: {},
      hostGrantVersions: {},
    });
    const onCloseStaleSup = vi.fn();
    const elStaleSup = await mount(
      <SupervisorConfigModal host={hostV4Viewer} onClose={onCloseStaleSup} />,
    );
    expect(onCloseStaleSup).not.toHaveBeenCalled();
    expect(elStaleSup.querySelector('[data-testid="sup-cfg-save"]')).toBeNull();
    expect(elStaleSup.textContent).not.toContain("删除主管");
    expect(elStaleSup.textContent).toContain("你当前角色为 viewer");

    // 5. Only supervisors summary updates to a higher grant_version with my_role: undefined (revoked)
    // while cached acpHosts still holds older v3 Owner -> immediately revokes, disables controls, and closes
    const supV5Revoked: SupervisorView = {
      ...supV3Owner,
      my_role: undefined as unknown as SupervisorView["my_role"],
      grant_version: 5,
    };
    setState({
      acpHosts: [hostV3Owner],
      supervisors: [supV3Owner],
      hostGrants: {},
      hostGrantVersions: {},
      hostConfirmedRoles: {},
    });
    const onCloseRevoked = vi.fn();
    const elRevoked = await mount(
      <SupervisorConfigModal host={hostV3Owner} onClose={onCloseRevoked} />,
    );
    expect(onCloseRevoked).not.toHaveBeenCalled();
    expect(elRevoked.querySelector('[data-testid="sup-cfg-save"]')).not.toBeNull();
    const revokedDisplayInput = elRevoked.querySelector(
      'input[placeholder="如 14X 主管"]',
    ) as HTMLInputElement;
    expect(revokedDisplayInput.disabled).toBe(false);

    await act(async () => {
      setState({ supervisors: [supV5Revoked] });
    });
    expect(elRevoked.querySelector('[data-testid="sup-cfg-save"]')).toBeNull();
    expect(elRevoked.textContent).not.toContain("删除主管");
    expect(revokedDisplayInput.disabled).toBe(true);
    expect(elRevoked.textContent).toContain("访问权限已被撤销");
    expect(onCloseRevoked).toHaveBeenCalled();
  });

  it("keeps demoted Viewer role read-only after supervisor_deleted instead of falling back to stale Owner host cache", async () => {
    vi.spyOn(supervisors, "summary").mockResolvedValue({
      host_online: true,
      scan_roots_count: 0,
      agent_count: 0,
      agents: [],
      model_profiles: [],
      identities: [],
      projects: [],
      schedules: [],
      permission_rules: [],
    });

    const hostV3Owner: AcpHost = {
      ...baseHost,
      id: "host-demote-del",
      name: "DemoteDelHost",
      my_role: "owner",
      owner_count: 2,
      is_team: true,
      grant_version: 3,
      supervisor: {
        bot_user_id: "bot-demote-del",
        username: "sup_demote_del",
        display_name: "DemoteDel 主管",
        driver_kind: "acp_cli",
        disabled: false,
      },
    };
    const supV3Owner: SupervisorView = {
      ...baseSup,
      bot_user_id: "bot-demote-del",
      host_id: "host-demote-del",
      host_name: "DemoteDelHost",
      my_role: "owner",
      grant_version: 3,
    };
    const supV4Viewer: SupervisorView = {
      ...supV3Owner,
      my_role: "viewer",
      grant_version: 4,
    };

    // 1. Start as v3 Owner, then supervisor summary updates to v4 Viewer (host cache stays v3 Owner)
    setState({
      ...resetSessionState(),
      acpHosts: [hostV3Owner],
      supervisors: [supV3Owner],
    });
    const onCloseLive = vi.fn();
    const elLive = await mount(<SupervisorConfigModal host={hostV3Owner} onClose={onCloseLive} />);
    expect(elLive.querySelector('[data-testid="sup-cfg-save"]')).not.toBeNull();
    const displayInput = elLive.querySelector('input[placeholder="如 14X 主管"]') as HTMLInputElement;
    expect(displayInput.disabled).toBe(false);

    await act(async () => {
      setState({ supervisors: [supV4Viewer] });
    });
    expect(onCloseLive).not.toHaveBeenCalled();
    expect(elLive.querySelector('[data-testid="sup-cfg-save"]')).toBeNull();
    expect(elLive.textContent).toContain("你当前角色为 viewer");
    expect(displayInput.disabled).toBe(true);

    // 2. Supervisor is deleted -> supervisors list removes supV4Viewer while acpHosts still caches v3 Owner
    await act(async () => {
      setState((cur) =>
        applyAcpEvent(cur, "supervisor_deleted", {
          bot_user_id: "bot-demote-del",
          host_id: "host-demote-del",
        }),
      );
    });
    expect(getState().supervisors).toHaveLength(0);
    expect(getState().acpHosts.find((h) => h.id === "host-demote-del")?.my_role).toBe("owner");
    expect(getState().hostConfirmedRoles?.["host-demote-del"]).toEqual({
      role: "viewer",
      version: 4,
    });
    // Open modal must stay read-only Viewer and MUST NOT show "创建主管"
    expect(onCloseLive).not.toHaveBeenCalled();
    expect(elLive.querySelector('[data-testid="sup-cfg-save"]')).toBeNull();
    expect(elLive.textContent).not.toContain("创建主管");
    expect(elLive.textContent).toContain("你当前角色为 viewer");
    expect(displayInput.disabled).toBe(true);

    // 3. Re-opening the modal after supervisor_deleted also stays read-only Viewer without "创建主管"
    const onCloseReopen = vi.fn();
    const elReopen = await mount(
      <SupervisorConfigModal host={hostV3Owner} onClose={onCloseReopen} />,
    );
    expect(onCloseReopen).not.toHaveBeenCalled();
    expect(elReopen.querySelector('[data-testid="sup-cfg-save"]')).toBeNull();
    expect(elReopen.textContent).not.toContain("创建主管");
    expect(elReopen.textContent).toContain("你当前角色为 viewer");

    // 4. Subsequent promotion to a higher grant_version (v5 Owner) restores "创建主管"
    await act(async () => {
      setState((cur) =>
        applyAcpEvent(cur, "host_upserted", {
          host: {
            ...hostV3Owner,
            supervisor: null,
            my_role: "owner",
            grant_version: 5,
          },
        }),
      );
    });
    expect(getState().hostConfirmedRoles?.["host-demote-del"]).toEqual({
      role: "owner",
      version: 5,
    });
    expect(elReopen.querySelector('[data-testid="sup-cfg-save"]')).not.toBeNull();
    expect(elReopen.textContent).toContain("创建主管");

    // 5. host_deleted prunes hostConfirmedRoles, hostGrants, and hostGrantVersions so later updates to other hosts cannot resurrect it
    const ownerUser = {
      id: "u-demote-owner",
      username: "owner",
      display_name: "Owner",
      bio: "",
      status: "active" as const,
      created_at: "2026-12-05T10:00:00Z",
    };
    await act(async () => {
      setState((cur) =>
        applyAcpEvent(cur, "host_grants_updated", {
          host_id: "host-demote-del",
          version: 5,
          grants: [{ host_id: "host-demote-del", user: ownerUser, role: "owner", created_at: "2026-12-05T10:00:00Z" }],
        }),
      );
    });
    expect(getState().hostGrants["host-demote-del"]).toBeDefined();
    expect(getState().hostGrantVersions?.["host-demote-del"]).toBe(5);
    await act(async () => {
      setState((cur) => applyAcpEvent(cur, "host_deleted", { host_id: "host-demote-del" }));
    });
    expect(getState().hostConfirmedRoles?.["host-demote-del"]).toBeUndefined();
    expect(getState().hostGrants["host-demote-del"]).toBeUndefined();
    expect(getState().hostGrantVersions?.["host-demote-del"]).toBeUndefined();
  });

  it("enables Owner controls in SupervisorConfigModal when promoted to v4 Owner even if acpHosts still caches stale v3 Viewer (including after supervisor_deleted)", async () => {
    const hostV3Viewer: AcpHost = {
      id: "host-promote-del",
      name: "PromoteDelHost",
      os: "linux",
      ip: "127.0.0.1",
      roots: ["/workspace"],
      online: true,
      latency_ms: 15,
      last_seen: "2026-12-05T10:00:00Z",
      my_role: "viewer",
      owner_count: 2,
      is_team: true,
      grant_version: 3,
      supervisor: {
        bot_user_id: "bot-promote-del",
        username: "sup_promote_del",
        display_name: "PromoteDel 主管",
        driver_kind: "acp_cli",
        disabled: false,
      },
    };
    const supV4Owner: SupervisorView = {
      bot_user_id: "bot-promote-del",
      username: "sup_promote_del",
      display_name: "PromoteDel 主管",
      host_id: "host-promote-del",
      host_name: "PromoteDelHost",
      host_online: true,
      driver_kind: "acp_cli",
      driver_config: {},
      trigger_policy: "owner_only",
      allowed_sender_ids: [],
      notify_conv_ids: [],
      max_hop_depth: 3,
      max_parallel_workers: 3,
      profile_md: "",
      profile_version: 1,
      disabled_at: null,
      created_at: "2026-12-05T10:00:00Z",
      updated_at: "2026-12-05T10:00:00Z",
      my_role: "owner",
      grant_version: 4,
    };

    setState({
      acpHosts: [hostV3Viewer],
      supervisors: [supV4Owner],
    });

    const onCloseLive = vi.fn();
    const elLive = await mount(
      <SupervisorConfigModal host={hostV3Viewer} onClose={onCloseLive} />,
    );
    expect(onCloseLive).not.toHaveBeenCalled();
    expect(elLive.querySelector('[data-testid="sup-cfg-save"]')).not.toBeNull();
    expect(elLive.textContent).not.toContain("你当前角色为 viewer");

    // Delete supervisor while acpHosts still caches stale v3 viewer -> hostConfirmedRoles keeps v4 owner
    await act(async () => {
      setState((cur) =>
        applyAcpEvent(cur, "supervisor_deleted", {
          bot_user_id: "bot-promote-del",
          host_id: "host-promote-del",
        }),
      );
    });
    expect(getState().supervisors).toHaveLength(0);
    expect(getState().acpHosts.find((h) => h.id === "host-promote-del")?.my_role).toBe("viewer");
    expect(getState().hostConfirmedRoles?.["host-promote-del"]).toEqual({
      role: "owner",
      version: 4,
    });
    expect(elLive.querySelector('[data-testid="sup-cfg-save"]')).not.toBeNull();
    expect(elLive.textContent).toContain("创建主管");

    // Re-opening the modal after supervisor_deleted also stays Owner and shows "创建主管"
    const onCloseReopen = vi.fn();
    const elReopen = await mount(
      <SupervisorConfigModal host={hostV3Viewer} onClose={onCloseReopen} />,
    );
    expect(onCloseReopen).not.toHaveBeenCalled();
    expect(elReopen.querySelector('[data-testid="sup-cfg-save"]')).not.toBeNull();
    expect(elReopen.textContent).toContain("创建主管");
    expect(elReopen.textContent).not.toContain("你当前角色为 viewer");
  });

  it("auto-fetches builtin_api models on local desktop load and allows selecting & saving", async () => {
    enableDesktop(true);
    localStorage.setItem(
      `chat_acp_local_host_v1:${encodeURIComponent("http://127.0.0.1:18080")}`,
      "host-1",
    );
    const listModelCalls: Array<Record<string, unknown>> = [];
    const savedLocalCalls: Array<Record<string, unknown>> = [];
    let storedLocalCfg: Record<string, unknown> = {
      driver_kind: "builtin_api",
      agent_id: null,
      model: "",
      thinking_level: "high",
      profile_md: "",
      allowed_global_mcp_prefixes: [],
      isolate_default_customizations: true,
      warm_ttl_secs: 900,
      warm_max_turns: 20,
      max_parallel_subagents: 3,
      max_blocked_tool_calls: 5,
      approval_timeout_secs: 600,
      api_base_url: "https://api.openai.com/v1",
      api_key: "sk-local-auto",
      config_version: 3,
    };
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "host_get_supervisor_config") return { ...storedLocalCfg };
      if (cmd === "host_list_direct_api_models") {
        listModelCalls.push(args ?? {});
        return {
          models: ["claude-sonnet-4", "deepseek-chat", "gpt-4o"],
          default_model: "gpt-4o",
        };
      }
      if (cmd === "host_compare_and_swap_supervisor_config") {
        const previous = { ...storedLocalCfg };
        const nextCfg = {
          ...((args?.config ?? {}) as Record<string, unknown>),
          config_version: Number(args?.expectedVersion ?? 0) + 1,
        };
        savedLocalCalls.push(nextCfg);
        storedLocalCfg = nextCfg;
        return { status: "updated", config: { ...storedLocalCfg }, previous };
      }
      return [];
    });
    const sup: SupervisorView = { ...baseSup, driver_kind: "builtin_api" };
    vi.spyOn(supervisors, "update").mockResolvedValue(sup);
    setState({ acpHosts: [baseHost], supervisors: [sup] });

    const el = await mount(<SupervisorConfigModal host={baseHost} onClose={() => {}} />);

    await vi.waitFor(() => {
      expect(listModelCalls).toHaveLength(1);
      expect(el.querySelector('select[id$="-api-model"]')).toBeTruthy();
    });
    expect(listModelCalls[0]).toEqual({
      apiBaseUrl: "https://api.openai.com/v1",
      apiKey: "sk-local-auto",
    });

    const modelSelect = el.querySelector('select[id$="-api-model"]') as HTMLSelectElement;
    const optionValues = Array.from(modelSelect.options).map((o) => o.value);
    expect(optionValues).toEqual([
      "",
      "claude-sonnet-4",
      "deepseek-chat",
      "gpt-4o",
      "__custom__",
    ]);
    expect(el.querySelector('[data-testid="api-models-hint"]')?.textContent).toContain(
      "已获取 3 个模型（环境变量默认：gpt-4o）",
    );

    const setSelect = Object.getOwnPropertyDescriptor(
      window.HTMLSelectElement.prototype,
      "value",
    )!.set!;
    await act(async () => {
      setSelect.call(modelSelect, "deepseek-chat");
      modelSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });

    const saveBtn = el.querySelector('[data-testid="sup-cfg-save"]') as HTMLButtonElement;
    await act(async () => {
      saveBtn.click();
    });
    await vi.waitFor(() => {
      expect(savedLocalCalls).toHaveLength(1);
    });
    expect(savedLocalCalls[0].model).toBe("deepseek-chat");
  });

  it("auto-fetches local builtin_api models on API key blur with unsaved values, supports custom input, and recovers from errors", async () => {
    enableDesktop(true);
    localStorage.setItem(
      `chat_acp_local_host_v1:${encodeURIComponent("http://127.0.0.1:18080")}`,
      "host-1",
    );
    const listModelCalls: Array<Record<string, unknown>> = [];
    let shouldFail = true;
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "host_get_supervisor_config") {
        return {
          driver_kind: "acp_cli",
          agent_id: null,
          model: "",
          thinking_level: "high",
          profile_md: "",
          allowed_global_mcp_prefixes: [],
          isolate_default_customizations: true,
          warm_ttl_secs: 900,
          warm_max_turns: 20,
          max_parallel_subagents: 3,
          max_blocked_tool_calls: 5,
          approval_timeout_secs: 600,
          api_base_url: "",
          api_key: "",
          config_version: 1,
        };
      }
      if (cmd === "host_list_direct_api_models") {
        listModelCalls.push(args ?? {});
        if (shouldFail) {
          throw new Error("获取模型列表失败（HTTP 401）：Incorrect API key");
        }
        return { models: ["gpt-4o", "gpt-4o-mini"] };
      }
      return [];
    });
    setState({ acpHosts: [baseHost], supervisors: [baseSup] });

    const el = await mount(<SupervisorConfigModal host={baseHost} onClose={() => {}} />);
    const setSelect = Object.getOwnPropertyDescriptor(
      window.HTMLSelectElement.prototype,
      "value",
    )!.set!;
    const setInput = Object.getOwnPropertyDescriptor(
      window.HTMLInputElement.prototype,
      "value",
    )!.set!;

    const driverSelect = el.querySelector('select[id$="-driver"]') as HTMLSelectElement;
    await act(async () => {
      setSelect.call(driverSelect, "builtin_api");
      driverSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });
    // Blank URL & Key must not trigger an unwanted initial fetch.
    expect(listModelCalls).toHaveLength(0);

    const urlInput = el.querySelector('input[id$="-api-url"]') as HTMLInputElement;
    const keyInput = el.querySelector('input[id$="-api-key"]') as HTMLInputElement;
    await act(async () => {
      setInput.call(urlInput, "https://api.example.com/v1");
      urlInput.dispatchEvent(new Event("input", { bubbles: true }));
      setInput.call(keyInput, "sk-bad-key");
      keyInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      keyInput.dispatchEvent(new FocusEvent("focusout", { bubbles: true }));
    });

    await vi.waitFor(() => {
      expect(listModelCalls).toHaveLength(1);
      expect(el.querySelector('[data-testid="api-models-error"]')).toBeTruthy();
    });
    expect(listModelCalls[0]).toEqual({
      apiBaseUrl: "https://api.example.com/v1",
      apiKey: "sk-bad-key",
    });
    expect(el.querySelector('[data-testid="api-models-error"]')?.textContent).toContain("HTTP 401");
    // Input remains editable on failure; focus it to verify focus transfers cleanly when models load.
    const fallbackModelInput = el.querySelector('input[id$="-api-model"]') as HTMLInputElement;
    expect(fallbackModelInput).toBeTruthy();

    // Retry manually after fixing key -> upgrades to select + supports custom option with datalist.
    shouldFail = false;
    await act(async () => {
      setInput.call(keyInput, "sk-good-key");
      keyInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    // Error clears immediately on editing key.
    expect(el.querySelector('[data-testid="api-models-error"]')).toBeNull();

    // Blur API key straight into the empty model input (mirrors user typing URL/Key then clicking model field).
    await act(async () => {
      fallbackModelInput.focus();
      keyInput.dispatchEvent(
        new FocusEvent("focusout", { bubbles: true, relatedTarget: fallbackModelInput }),
      );
    });
    await vi.waitFor(() => {
      expect(el.querySelector('select[id$="-api-model"]')).toBeTruthy();
    });
    expect(listModelCalls[1]).toEqual({
      apiBaseUrl: "https://api.example.com/v1",
      apiKey: "sk-good-key",
    });
    expect(document.activeElement).toBe(el.querySelector('select[id$="-api-model"]'));

    // Manual refresh button forces a fresh request even for the same credentials.
    const fetchBtn = el.querySelector('[data-testid="fetch-api-models-btn"]') as HTMLButtonElement;
    await act(async () => {
      fetchBtn.click();
    });
    await vi.waitFor(() => {
      expect(listModelCalls).toHaveLength(3);
    });

    const modelSelect = el.querySelector('select[id$="-api-model"]') as HTMLSelectElement;
    await act(async () => {
      setSelect.call(modelSelect, "__custom__");
      modelSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });
    const customInput = el.querySelector('input[aria-label="自定义主管模型"]') as HTMLInputElement;
    expect(customInput).toBeTruthy();
    const listId = customInput.getAttribute("list");
    expect(listId).toBeTruthy();
    const datalist = el.querySelector(`datalist#${listId}`);
    expect(datalist?.querySelectorAll("option").length).toBe(2);
  });

  it("auto-fetches remote builtin_api models via host RPC, warns when remote URL is unsaved, and refetches after save", async () => {
    const host = { ...baseHost, id: "remote-models-host" };
    const sup: SupervisorView = { ...baseSup, host_id: host.id, driver_kind: "builtin_api" };
    setState({ acpHosts: [host], supervisors: [sup] });
    vi.spyOn(supervisors, "update").mockResolvedValue(sup);

    let config: Record<string, unknown> = {
      driver_kind: "builtin_api",
      model: "",
      profile_md: "",
      api_base_url: "https://api.openai.com/v1",
      has_api_key: true,
      config_version: 5,
    };
    const modelFetchRequests: Array<{ url: string; method?: string; body?: string }> = [];
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const url = String(input);
      if (url.endsWith(`/acp/hosts/${host.id}/local-config`)) {
        if (init?.method === "PUT") {
          const { expected_version: _v, ...changed } = JSON.parse(String(init.body));
          config = { ...config, ...changed, config_version: Number(config.config_version) + 1 };
        }
        return Response.json(config);
      }
      if (url.endsWith(`/acp/hosts/${host.id}/direct-api/models`)) {
        modelFetchRequests.push({
          url,
          method: init?.method,
          body: typeof init?.body === "string" ? init.body : undefined,
        });
        const models =
          config.api_base_url === "https://api.deepseek.com/v1"
            ? ["deepseek-chat", "deepseek-reasoner"]
            : ["gpt-4o", "gpt-4o-mini"];
        return Response.json({ models });
      }
      return Response.json([]);
    });

    const el = await mount(<SupervisorConfigModal host={host} onClose={() => {}} />);

    await vi.waitFor(() => {
      expect(modelFetchRequests).toHaveLength(1);
      expect(el.querySelector('select[id$="-api-model"]')).toBeTruthy();
    });
    expect(modelFetchRequests[0].method).toBe("POST");
    expect(modelFetchRequests[0].body).toBe("{}");

    // Editing remote URL without saving shows dirty hint and does not call direct-api/models yet.
    const urlInput = el.querySelector('input[id$="-api-url"]') as HTMLInputElement;
    const setInput = Object.getOwnPropertyDescriptor(
      window.HTMLInputElement.prototype,
      "value",
    )!.set!;
    await act(async () => {
      setInput.call(urlInput, "https://api.deepseek.com/v1");
      urlInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(el.querySelector('[data-testid="api-models-hint"]')?.textContent).toContain(
      "保存后将自动获取模型列表",
    );
    expect(modelFetchRequests).toHaveLength(1);

    // Saving persists the new URL and triggers automatic refetch with updated models.
    const saveBtn = el.querySelector('[data-testid="sup-cfg-save"]') as HTMLButtonElement;
    await act(async () => {
      saveBtn.click();
    });
    await vi.waitFor(() => {
      expect(modelFetchRequests).toHaveLength(2);
      const opts = Array.from(
        (el.querySelector('select[id$="-api-model"]') as HTMLSelectElement).options,
      ).map((o) => o.value);
      expect(opts).toContain("deepseek-reasoner");
    });
  });

  it("renders builtin_api reasoning_effort selector defaulting to unset and patches edits on remote host", async () => {
    const host = { ...baseHost, id: "remote-api-think" };
    const sup: SupervisorView = { ...baseSup, host_id: host.id, driver_kind: "builtin_api" };
    setState({ supervisors: [sup] });
    vi.spyOn(supervisors, "update").mockResolvedValue(sup);
    let config: Record<string, unknown> = {
      driver_kind: "builtin_api",
      model: "o3",
      profile_md: "",
      api_base_url: "https://api.openai.com/v1",
      config_version: 5,
    };
    const patches: Array<Record<string, unknown>> = [];
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const url = String(input);
      if (url.endsWith(`/acp/hosts/${host.id}/local-config`)) {
        if (init?.method === "PUT") {
          const body = JSON.parse(String(init.body));
          patches.push(body);
          const { expected_version: _v, ...changed } = body;
          config = { ...config, ...changed, config_version: Number(config.config_version) + 1 };
        }
        return Response.json(config);
      }
      if (url.endsWith(`/acp/hosts/${host.id}/direct-api/models`)) {
        return Response.json({ models: ["o3", "gpt-4o"] });
      }
      return Response.json([]);
    });

    const el = await mount(<SupervisorConfigModal host={host} onClose={() => {}} />);
    const thinkSelect = el.querySelector<HTMLSelectElement>('select[id$="-think"]')!;
    expect(thinkSelect).not.toBeNull();
    // Missing thinking_level for builtin_api defaults to empty ("跟随默认 / 不传").
    expect(thinkSelect.value).toBe("");
    const optionValues = Array.from(thinkSelect.options).map((o) => o.value);
    expect(optionValues).toEqual(["", "none", "minimal", "low", "medium", "high", "xhigh", "__custom__"]);

    const setSelect = Object.getOwnPropertyDescriptor(
      window.HTMLSelectElement.prototype,
      "value",
    )!.set!;
    const saveBtn = el.querySelector<HTMLButtonElement>('[data-testid="sup-cfg-save"]')!;

    // Selecting "high" patches thinking_level="high".
    await act(async () => {
      setSelect.call(thinkSelect, "high");
      thinkSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await act(async () => {
      saveBtn.click();
    });
    expect(patches).toEqual([{ thinking_level: "high", expected_version: 5 }]);

    // Clearing back to default patches thinking_level="".
    await act(async () => {
      setSelect.call(thinkSelect, "");
      thinkSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await act(async () => {
      saveBtn.click();
    });
    expect(patches[1]).toEqual({ thinking_level: "", expected_version: 6 });
    expect(thinkSelect.value).toBe("");
  });

  it("auto-probes local CLI agent thinking options once, switches per-model thinking dynamically, and supports manual refresh", async () => {
    enableDesktop(true);
    (globalThis as { __TAURI_INTERNALS__?: { invoke?: unknown } }).__TAURI_INTERNALS__ = {
      invoke: (...args: unknown[]) => invokeMock(...args),
    };
    localStorage.setItem(
      `chat_acp_local_host_v1:${encodeURIComponent("http://127.0.0.1:18080")}`,
      "host-1",
    );
    let storedAgent: Record<string, unknown> = {
      id: "ag-codex",
      preset: "codex",
      name: "Codex CLI",
      cmd: "codex-acp",
      env: {},
      default_model: "gpt-5.3-codex",
      model_options: ["gpt-5.3-codex"],
      supports_mcp: true,
      supports_supervisor: true,
      created_at: "2026-12-08T00:00:00Z",
      updated_at: "2026-12-08T00:00:00Z",
    };
    const probeCalls: Array<Record<string, unknown>> = [];
    const upsertCalls: Array<Record<string, unknown>> = [];
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "host_get_supervisor_config") {
        return {
          driver_kind: "acp_cli",
          agent_id: "ag-codex",
          model: "",
          thinking_level: "",
          profile_md: "",
          allowed_global_mcp_prefixes: [],
          isolate_default_customizations: true,
          warm_ttl_secs: 900,
          warm_max_turns: 20,
          max_parallel_subagents: 3,
          max_blocked_tool_calls: 5,
          approval_timeout_secs: 600,
          config_version: 1,
        };
      }
      if (cmd === "host_list_agents") return [{ ...storedAgent }];
      if (cmd === "acp_host_probe_agent") {
        probeCalls.push(args ?? {});
        return {
          installed: true,
          default_model: "gpt-5.3-codex",
          models: ["gpt-5.3-codex", "gpt-5-mini", "fast-no-think"],
          default_thinking: "medium",
          thinking_options: ["low", "medium", "high", "xhigh"],
          model_thinking_options: {
            "gpt-5.3-codex": ["low", "medium", "high", "xhigh"],
            "gpt-5-mini": ["minimal", "low", "medium"],
            "fast-no-think": [],
          },
          error: null,
        };
      }
      if (cmd === "host_upsert_agent") {
        const next = { ...storedAgent, ...((args?.agent ?? {}) as Record<string, unknown>) };
        upsertCalls.push(next);
        storedAgent = next;
        return { ...storedAgent };
      }
      return [];
    });
    setState({ acpHosts: [baseHost], supervisors: [baseSup] });

    const el = await mount(<SupervisorConfigModal host={baseHost} onClose={() => {}} />);

    // Auto-probes unprobed CLI agent once on load and persists thinking metadata.
    await vi.waitFor(() => {
      expect(probeCalls).toHaveLength(1);
      expect(upsertCalls).toHaveLength(1);
      const thinkOpts = Array.from(
        (el.querySelector('select[id$="-think"]') as HTMLSelectElement).options,
      ).map((o) => o.value);
      expect(thinkOpts).toEqual(["", "low", "medium", "high", "xhigh", "__custom__"]);
    });
    expect(upsertCalls[0]).toMatchObject({
      thinking_probed: true,
      default_thinking: "medium",
      thinking_options: ["low", "medium", "high", "xhigh"],
    });
    expect(el.querySelector('[data-testid="sup-think-hint"]')?.textContent).toContain(
      "4 个真实思考档位",
    );

    const setSelect = Object.getOwnPropertyDescriptor(
      window.HTMLSelectElement.prototype,
      "value",
    )!.set!;
    const modelSelect = el.querySelector('select[id$="-model"]') as HTMLSelectElement;

    // Switching model to gpt-5-mini updates thinking options to ["minimal", "low", "medium"].
    await act(async () => {
      setSelect.call(modelSelect, "gpt-5-mini");
      modelSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });
    const miniThinkOpts = Array.from(
      (el.querySelector('select[id$="-think"]') as HTMLSelectElement).options,
    ).map((o) => o.value);
    expect(miniThinkOpts).toEqual(["", "minimal", "low", "medium", "__custom__"]);

    // Switching model to fast-no-think shows unsupported hint with no fake levels.
    await act(async () => {
      setSelect.call(modelSelect, "fast-no-think");
      modelSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });
    const noThinkOpts = Array.from(
      (el.querySelector('select[id$="-think"]') as HTMLSelectElement).options,
    ).map((o) => o.value);
    expect(noThinkOpts).toEqual(["", "__custom__"]);
    expect(el.querySelector('[data-testid="sup-think-hint"]')?.textContent).toContain(
      "未提供可调思考档位",
    );

    // Manual probe button triggers a fresh re-probe.
    const probeBtn = el.querySelector('[data-testid="probe-sup-thinking-btn"]') as HTMLButtonElement;
    await act(async () => {
      probeBtn.click();
    });
    await vi.waitFor(() => {
      expect(probeCalls).toHaveLength(2);
    });
  });

  it("skips redundant auto-probe when CLI agent is already thinking_probed and updates ModelProfileForm per model", async () => {
    enableDesktop(true);
    (globalThis as { __TAURI_INTERNALS__?: { invoke?: unknown } }).__TAURI_INTERNALS__ = {
      invoke: (...args: unknown[]) => invokeMock(...args),
    };
    localStorage.setItem(
      `chat_acp_local_host_v1:${encodeURIComponent("http://127.0.0.1:18080")}`,
      "host-1",
    );
    const probedAgent = {
      id: "ag-agy",
      preset: "antigravity",
      name: "Antigravity",
      cmd: "agy acp",
      env: {},
      default_model: "gemini-pro",
      model_options: ["gemini-pro", "gemini-flash"],
      default_thinking: "high",
      thinking_options: ["low", "high"],
      model_thinking_options: {
        "gemini-pro": ["low", "high"],
        "gemini-flash": ["minimal", "low", "medium", "high"],
      },
      thinking_probed: true,
      supports_mcp: true,
      supports_supervisor: true,
      created_at: "2026-12-08T00:00:00Z",
      updated_at: "2026-12-08T00:00:00Z",
    };
    const probeCalls: unknown[] = [];
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "host_get_supervisor_config") {
        return {
          driver_kind: "acp_cli",
          agent_id: "ag-agy",
          model: "",
          thinking_level: "high",
          profile_md: "",
          allowed_global_mcp_prefixes: [],
          isolate_default_customizations: true,
          warm_ttl_secs: 900,
          warm_max_turns: 20,
          max_parallel_subagents: 3,
          max_blocked_tool_calls: 5,
          approval_timeout_secs: 600,
          config_version: 1,
        };
      }
      if (cmd === "host_list_agents") return [probedAgent];
      if (cmd === "acp_host_probe_agent") {
        probeCalls.push(cmd);
        return { installed: true, models: [] };
      }
      return [];
    });
    setState({ acpHosts: [baseHost], supervisors: [baseSup] });

    const el = await mount(<SupervisorConfigModal host={baseHost} onClose={() => {}} />);
    await vi.waitFor(() => {
      const fs = el.querySelector('[data-testid="sup-runtime-fieldset"]') as HTMLFieldSetElement | null;
      expect(fs?.disabled).toBe(false);
    });
    expect(probeCalls).toHaveLength(0);

    // Switch to ModelProfile tab and open new profile form -> thinking options follow chosen model.
    const profilesTab = el.querySelector('[data-testid="sup-cfg-tab-profiles"]') as HTMLButtonElement;
    await act(async () => {
      profilesTab.click();
    });
    const newBtn = el.querySelector('[data-testid="new-model-profile-btn"]') as HTMLButtonElement;
    await act(async () => {
      newBtn.click();
    });

    const pModelSelect = el.querySelector('select[id$="-pmodel"]') as HTMLSelectElement;
    const pThinkSelect = el.querySelector('select[id$="-pthink"]') as HTMLSelectElement;
    expect(Array.from(pThinkSelect.options).map((o) => o.value)).toEqual([
      "",
      "low",
      "high",
      "__custom__",
    ]);

    const setSelect = Object.getOwnPropertyDescriptor(
      window.HTMLSelectElement.prototype,
      "value",
    )!.set!;
    await act(async () => {
      setSelect.call(pModelSelect, "gemini-flash");
      pModelSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });
    expect(Array.from(pThinkSelect.options).map((o) => o.value)).toEqual([
      "",
      "minimal",
      "low",
      "medium",
      "high",
      "__custom__",
    ]);
    expect(probeCalls).toHaveLength(0);
  });
});
