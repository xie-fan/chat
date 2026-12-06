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
    expect(el.textContent).toContain("子代理身份");
    expect(el.textContent).toContain("常用项目");
    expect(el.textContent).toContain("定时巡检");
    expect(el.textContent).toContain("审批规则");
    expect(el.textContent).not.toContain("custom_http");
    expect(el.textContent).not.toContain("记忆提议");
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
});
