// @vitest-environment happy-dom
import { act, StrictMode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { acp, setServer, supervisors } from "../../api";
import { hostBridge } from "../../hostBridge";
import {
  applyAcpEvent,
  applyApprovalUpdated,
  applyLiveMessage,
  applyLocalHostEvent,
  applySubagentStreamEvent,
  applySupervisorActivity,
  getState,
  resetSessionState,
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
import IdentityProfileBinder, { reorderBindings } from "./IdentityProfileBinder";
import ModelProfileManager from "./ModelProfileManager";
import SubagentDrawer, { parseDiffLinesWithNumbers } from "./SubagentDrawer";
import { DialogHost } from "../Modal";
import SubagentRefPills from "./SubagentRefPills";
import SupervisorConfigModal from "./SupervisorConfigModal";
import SupervisorStepBar from "./SupervisorStepBar";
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

  it("opens brain drawer by clicking the bar trigger without rendering a separate reasoning button", async () => {
    const onOpenBrain = vi.fn();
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
        onCancel={onCancel}
        onOpenBrain={onOpenBrain}
      />,
    );
    const bar = el.querySelector('[data-testid="supervisor-step-bar"]')!;
    expect(bar.classList.contains("is-clickable")).toBe(true);
    expect(bar.textContent).not.toContain("推理");
    const trigger = el.querySelector<HTMLButtonElement>('[data-testid="supervisor-step-trigger"]')!;
    expect(trigger).toBeTruthy();
    await act(async () => {
      trigger.click();
    });
    expect(onOpenBrain).toHaveBeenCalledTimes(1);
    expect(onCancel).not.toHaveBeenCalled();

    const cancelBtn = el.querySelector<HTMLButtonElement>('[data-testid="supervisor-step-cancel"]')!;
    await act(async () => {
      cancelBtn.click();
    });
    expect(onCancel).toHaveBeenCalledTimes(1);
    expect(onOpenBrain).toHaveBeenCalledTimes(1);

    const onDismiss = vi.fn();
    const errEl = await mount(
      <SupervisorStepBar
        supervisorName="14X 主管"
        activity={{
          conversation_id: "conv-1",
          run_id: "br-4",
          phase: "error",
          label: "执行失败",
          is_error: true,
          ts: Date.now(),
        }}
        onOpenBrain={onOpenBrain}
        onDismissError={onDismiss}
      />,
    );
    expect(errEl.textContent).not.toContain("查看原因");
    await act(async () => {
      errEl.querySelector<HTMLButtonElement>('[data-testid="supervisor-step-trigger"]')!.click();
    });
    expect(onOpenBrain).toHaveBeenCalledTimes(2);
    expect(onDismiss).not.toHaveBeenCalled();
    await act(async () => {
      errEl.querySelector<HTMLButtonElement>('[aria-label="关闭错误提示"]')!.click();
    });
    expect(onDismiss).toHaveBeenCalledTimes(1);
    expect(onOpenBrain).toHaveBeenCalledTimes(2);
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
});

describe("SubagentDrawer", () => {
  it("exposes top-level brain tab even with 0 subagents and shows offline notice when remote host offline", async () => {
    vi.spyOn(supervisors, "listSubagents").mockResolvedValue({ host_online: false, runs: [] });
    vi.spyOn(supervisors, "getBrainHistory").mockResolvedValue({ host_online: false, runs: [] });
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
    expect(el.textContent).toContain("主管推理");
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

  it("localizes brain run enums and hides duplicated final_text step", async () => {
    vi.spyOn(supervisors, "getBrainHistory").mockResolvedValue({
      host_online: true,
      runs: [
        {
          id: "br-1",
          conversation_id: "conv-1",
          trigger_kind: "chat_message",
          status: "completed",
          resumed: false,
          model: "test-model",
          thinking_requested: "high",
          thinking_actual: "high",
          final_text: "审查完毕",
          started_at: "2026-12-06T06:50:00Z",
          events: [
            {
              id: 1,
              run_id: "br-1",
              conversation_id: "conv-1",
              seq: 1,
              kind: "step",
              payload: { label: "调度子代理" },
              created_at: "2026-12-06T06:50:01Z",
            },
            {
              id: 2,
              run_id: "br-1",
              conversation_id: "conv-1",
              seq: 2,
              kind: "final_text",
              payload: { text: "审查完毕" },
              created_at: "2026-12-06T06:50:02Z",
            },
          ],
        },
      ],
    });
    const el = await mount(
      <SubagentDrawer
        supervisor={{ ...baseSup, host_online: true }}
        conversationId="conv-1"
        initialTab="brain"
        onClose={() => {}}
      />,
    );
    await vi.waitFor(() => {
      expect(el.textContent).toContain("用户消息");
    });
    expect(el.textContent).toContain("已完成");
    expect(el.textContent).toContain("执行步骤 (1)");
    expect(el.textContent).not.toContain("chat_message");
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
    expect(el.querySelector(".sup-followup-bar")).toBeNull();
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
    expect(el.querySelector(".sup-offline-banner")).toBeNull();

    // Host A's listSubagents resolves late with host_online: false
    await act(async () => {
      resolveLateList({ host_online: false, runs: [] });
      await Promise.resolve();
    });

    // Host B's online detail view must NOT be marked offline by Host A's late list response
    expect(el.querySelector(".sup-offline-banner")).toBeNull();

    // Returning to Host A's list view should show Host A's offline status
    const backBtn = el.querySelector<HTMLButtonElement>('button[aria-label="返回子代理列表"]');
    expect(backBtn).toBeTruthy();
    await act(async () => {
      backBtn!.click();
    });
    expect(el.querySelector(".sup-offline-banner")).not.toBeNull();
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

    // 3. Switch to brain tab (loaded from local host) -> opens local host config
    const brainTab = el.querySelector<HTMLButtonElement>('[data-testid="drawer-tab-brain"]');
    expect(brainTab).toBeTruthy();
    await act(async () => {
      brainTab!.click();
    });
    await vi.waitFor(() => {
      expect(localBrainSpy).toHaveBeenCalled();
    });
    expect(remoteBrainSpy).not.toHaveBeenCalled();
    await clickConfig();
    expect(onOpenConfig).toHaveBeenLastCalledWith("host-local");

    // 4. Switch to delegations tab (loaded from remote default supervisor) -> opens remote host config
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
});
