// @vitest-environment happy-dom
import { act, StrictMode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { acp, hostControlApi, setServer, supervisors } from "../../api";
import {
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
  SupervisorApprovalView,
  SupervisorView,
} from "../../types";
import { convPreview, stripMarkdownPreview } from "../chat/convPreview";
import { canForward, copyTextFor, isPending } from "../chat/msgMenu";
import ApprovalInlineBar from "./ApprovalInlineBar";
import IdentityProfileBinder, { reorderBindings } from "./IdentityProfileBinder";
import ModelProfileManager from "./ModelProfileManager";
import SubagentDrawer, { parseDiffLinesWithNumbers } from "./SubagentDrawer";
import SubagentRefPills from "./SubagentRefPills";
import SupervisorConfigModal from "./SupervisorConfigModal";
import SupervisorStepBar from "./SupervisorStepBar";
import { buildNormalizedSteps, matchBrainRunsToMessages } from "./supervisorSteps";
import { useLightDismissDialog } from "./useLightDismissDialog";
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
    expect(bar.classList.contains("is-clickable")).toBe(true);
    expect(bar.classList.contains("is-expanded")).toBe(false);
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
    expect(el.querySelector(".sup-appr-cmd-full")?.textContent).toBe(longCmd);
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
    expect(el.querySelector(".sup-appr-cwd")?.textContent).toBe("C:\\repo\\demo-repo");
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

    const trigger = el.querySelector(".sup-step-trigger") as HTMLButtonElement;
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
        };
      }
      if (cmd === "host_set_supervisor_config") {
        savedLocalCalls.push(args?.config);
        return args?.config;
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
        };
      }
      if (cmd === "host_set_supervisor_config") {
        savedLocalCalls.push(args?.config);
        return args?.config;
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
});
