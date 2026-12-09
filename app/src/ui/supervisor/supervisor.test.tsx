// @vitest-environment happy-dom
import { act, StrictMode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { acp, setServer, supervisors } from "../../api";
import {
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
});
