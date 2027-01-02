// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { acp, setServer, supervisors } from "../../api";
import { hostBridge } from "../../hostBridge";
import * as acpHost from "../../acpHost";
import { resetSessionState, setState } from "../../store";
import type { AcpHost, BrainRunDetailView, SupervisorView } from "../../types";
import SubagentDrawer from "./SubagentDrawer";
import SupervisorConfigModal from "./SupervisorConfigModal";
import SupervisorStepBar from "./SupervisorStepBar";
import {
  brainStatusMeta,
  driverKindLabel,
  formatThinkingBadge,
  isSupervisorUser,
} from "./supervisorMeta";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const mounted: Array<{ root: Root; host: HTMLDivElement }> = [];
async function mount(node: React.ReactNode): Promise<{ host: HTMLDivElement; root: Root }> {
  const host = document.createElement("div");
  document.body.appendChild(host);
  const root = createRoot(host);
  mounted.push({ root, host });
  await act(async () => {
    root.render(node);
  });
  return { host, root };
}

const hostFixture: AcpHost = {
  id: "host-1",
  name: "WorkBox",
  os: "Windows",
  ip: "127.0.0.1",
  roots: ["C:\\repo"],
  online: true,
  latency_ms: 12,
  last_seen: "2026-12-16T10:00:00Z",
  my_role: "owner",
  owner_count: 1,
  is_team: false,
  grant_version: 1,
};

const supFixture: SupervisorView = {
  bot_user_id: "bot-sup-1",
  username: "sup_workbox",
  display_name: "WorkBox 助手",
  host_id: "host-1",
  host_name: "WorkBox",
  host_online: true,
  my_role: "owner",
  grant_version: 1,
  driver_kind: "builtin_api",
  driver_config: { model: "gpt-4o" },
  trigger_policy: "owner_only",
  allowed_sender_ids: [],
  notify_conv_ids: [],
  profile_md: "# WorkBox Persona",
  profile_version: 1,
  max_parallel_workers: 1,
  max_hop_depth: 1,
  disabled_at: null,
  dm_conversation_id: "conv-dm-1",
  created_at: "2026-12-16T09:00:00Z",
  updated_at: "2026-12-16T10:00:00Z",
};

describe("Slim Built-in Supervisor UI", () => {
  beforeEach(() => {
    localStorage.clear();
    setServer("http://127.0.0.1:18080");
    setState(resetSessionState());
    vi.restoreAllMocks();
    vi.spyOn(acp, "listGrantsWithVersion").mockResolvedValue({ grants: [], version: 1 });
  });

  afterEach(async () => {
    while (mounted.length) {
      const m = mounted.pop()!;
      await act(async () => m.root.unmount());
      m.host.remove();
    }
    delete (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    vi.restoreAllMocks();
  });

  it("formats supervisor metadata helpers cleanly", () => {
    expect(formatThinkingBadge("max", "xhigh")).toBe("max → xhigh");
    expect(driverKindLabel("builtin_api")).toBe("直连模型 API");
    expect(brainStatusMeta("completed").label).toBe("已完成");
    expect(isSupervisorUser({ account_kind: "supervisor" })).toBe(true);
    expect(isSupervisorUser({ account_kind: "human" })).toBe(false);
  });

  it("renders SupervisorStepBar with live activity and error role=alert", async () => {
    const { host, root } = await mount(
      <SupervisorStepBar
        supervisorName="WorkBox 助手"
        activity={{
          conversation_id: "conv-1",
          run_id: "br-1",
          phase: "tool",
          label: "读取文件",
          detail: "README.md",
          is_error: false,
          ts: Date.now(),
        }}
      />,
    );
    expect(host.textContent).toContain("读取文件");

    await act(async () => {
      root.render(
        <SupervisorStepBar
          supervisorName="WorkBox 助手"
          activity={{
            conversation_id: "conv-1",
            run_id: "br-1",
            phase: "error",
            label: "请求超时",
            is_error: true,
            ts: Date.now(),
          }}
        />,
      );
    });
    expect(host.querySelector('[role="alert"]')?.textContent).toContain("请求超时");
  });

  it("renders SupervisorConfigModal with 2 tabs, 6 native tools, and saves allow_local_tools locally", async () => {
    vi.spyOn(acpHost, "isLocalAcpHost").mockReturnValue(true);
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    setState({
      acpHosts: [hostFixture],
      supervisors: [supFixture],
    });
    vi.spyOn(hostBridge, "getSupervisorConfig").mockResolvedValue({
      driver_kind: "builtin_api",
      agent_id: null,
      model: "gpt-4o",
      thinking_level: "medium",
      profile_md: "# WorkBox Persona",
      allowed_global_mcp_prefixes: [],
      isolate_default_customizations: true,
      warm_ttl_secs: 900,
      warm_max_turns: 20,
      max_parallel_subagents: 1,
      max_blocked_tool_calls: 5,
      approval_timeout_secs: 600,
      api_base_url: "https://api.openai.com/v1",
      api_key: "sk-local-secret",
      allow_local_tools: false,
      config_version: 2,
    });
    vi.spyOn(hostBridge, "listSchedules").mockResolvedValue([]);
    const setLocalSpy = vi
      .spyOn(hostBridge, "setSupervisorConfig")
      .mockImplementation(async (cfg) => ({ ...cfg, config_version: 3 }));
    const updateSupSpy = vi.spyOn(supervisors, "update").mockResolvedValue({
      ...supFixture,
      profile_version: 2,
    });

    const { host } = await mount(<SupervisorConfigModal host={hostFixture} onClose={() => {}} />);

    const tabs = [...host.querySelectorAll<HTMLButtonElement>('[role="tab"]')];
    expect(tabs.map((t) => t.textContent)).toEqual(["基本与模型", "定时巡检 (0)"]);

    for (const tool of [
      "post_message",
      "schedule_wakeup",
      "list_dir",
      "read_file",
      "write_file",
      "run_command",
    ]) {
      expect(host.textContent).toContain(tool);
    }

    await vi.waitFor(() => {
      const toggle = host.querySelector<HTMLInputElement>('[data-testid="supervisor-allow-local-tools"]')!;
      expect(toggle.disabled).toBe(false);
    });

    await act(async () => {
      host.querySelector<HTMLInputElement>('[data-testid="supervisor-allow-local-tools"]')!.click();
    });
    await act(async () => {
      host.querySelector<HTMLButtonElement>('[data-testid="supervisor-config-save-btn"]')!.click();
    });

    await vi.waitFor(() => {
      expect(updateSupSpy).toHaveBeenCalledTimes(1);
      expect(setLocalSpy).toHaveBeenCalledWith(
        expect.objectContaining({
          driver_kind: "builtin_api",
          allow_local_tools: true,
        }),
      );
    });
    expect(updateSupSpy.mock.calls[0][1].driver_config).not.toHaveProperty("api_key");
  });

  it("renders SubagentDrawer brain run history", async () => {
    vi.spyOn(acpHost, "isLocalAcpHost").mockReturnValue(false);
    const run: BrainRunDetailView = {
      id: "br-100",
      conversation_id: "conv-dm-1",
      trigger_kind: "chat_message",
      status: "completed",
      resumed: false,
      model: "gpt-4o",
      thinking_requested: "medium",
      thinking_actual: "medium",
      started_at: "2026-12-16T10:00:00Z",
      finished_at: "2026-12-16T10:00:04Z",
      events: [
        {
          id: 1,
          run_id: "br-100",
          conversation_id: "conv-dm-1",
          seq: 1,
          kind: "tool",
          payload: { tool: "read_file", detail: "Cargo.toml" },
          created_at: "2026-12-16T10:00:01Z",
        },
      ],
    };
    vi.spyOn(supervisors, "getBrainHistory").mockResolvedValue({
      host_online: true,
      runs: [run],
    });

    const { host } = await mount(
      <SubagentDrawer
        supervisor={supFixture}
        conversationId="conv-dm-1"
        hostId="host-1"
        onClose={() => {}}
      />,
    );

    await vi.waitFor(() => {
      expect(host.textContent).toContain("read_file");
      expect(host.textContent).toContain("Cargo.toml");
    });
  });

  it("clears loaded api_key when api_base_url changes before fetchApiModels on desktop, while preserving explicit new api_key", async () => {
    vi.spyOn(acpHost, "isLocalAcpHost").mockReturnValue(true);
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    setState({
      acpHosts: [hostFixture],
      supervisors: [supFixture],
    });
    vi.spyOn(hostBridge, "getSupervisorConfig").mockResolvedValue({
      driver_kind: "builtin_api",
      agent_id: null,
      model: "gpt-4o",
      thinking_level: "medium",
      profile_md: "# WorkBox Persona",
      allowed_global_mcp_prefixes: [],
      isolate_default_customizations: true,
      warm_ttl_secs: 900,
      warm_max_turns: 20,
      max_parallel_subagents: 1,
      max_blocked_tool_calls: 5,
      approval_timeout_secs: 600,
      api_base_url: "https://api.openai.com/v1",
      api_key: "sk-old-desktop-secret",
      has_api_key: true,
      allow_local_tools: false,
      config_version: 2,
    });
    vi.spyOn(hostBridge, "listSchedules").mockResolvedValue([]);
    const listModelsSpy = vi
      .spyOn(hostBridge, "listDirectApiModels")
      .mockResolvedValue({ models: ["llama3.2"], default_model: null });

    const setInputValue = (el: HTMLInputElement, value: string) => {
      const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
      setter.call(el, value);
      el.dispatchEvent(new Event("input", { bubbles: true }));
      el.dispatchEvent(new Event("change", { bubbles: true }));
    };

    const { host } = await mount(<SupervisorConfigModal host={hostFixture} onClose={() => {}} />);

    const baseUrlInput = () =>
      host.querySelector<HTMLInputElement>('[data-testid="supervisor-api-base-url"]')!;
    const apiKeyInput = () =>
      host.querySelector<HTMLInputElement>('[data-testid="supervisor-api-key"]')!;
    const fetchBtn = () =>
      host.querySelector<HTMLButtonElement>('[data-testid="supervisor-fetch-models-btn"]')!;

    await vi.waitFor(() => {
      expect(baseUrlInput().value).toBe("https://api.openai.com/v1");
      expect(apiKeyInput().value).toBe("sk-old-desktop-secret");
    });

    // 1. Editing only trailing slash / host casing keeps loaded api_key
    await act(async () => {
      setInputValue(baseUrlInput(), "HTTPS://API.OPENAI.COM/v1/");
    });
    expect(apiKeyInput().value).toBe("sk-old-desktop-secret");

    // 2. Changing api_base_url to a different endpoint without editing api_key clears api_key before fetchApiModels runs
    await act(async () => {
      setInputValue(baseUrlInput(), "http://127.0.0.1:11434/v1");
    });
    expect(apiKeyInput().value).toBe("");

    await act(async () => {
      fetchBtn().click();
    });
    await vi.waitFor(() => {
      expect(listModelsSpy).toHaveBeenCalledTimes(1);
    });
    expect(listModelsSpy).toHaveBeenLastCalledWith({
      apiBaseUrl: "http://127.0.0.1:11434/v1",
      apiKey: undefined,
    });

    // 3. Entering an explicit new api_key and changing api_base_url preserves the explicit key
    await act(async () => {
      setInputValue(apiKeyInput(), "sk-new-explicit");
    });
    await act(async () => {
      setInputValue(baseUrlInput(), "https://custom.example.com/v1");
    });
    expect(apiKeyInput().value).toBe("sk-new-explicit");

    await act(async () => {
      fetchBtn().click();
    });
    await vi.waitFor(() => {
      expect(listModelsSpy).toHaveBeenCalledTimes(2);
    });
    expect(listModelsSpy).toHaveBeenLastCalledWith({
      apiBaseUrl: "https://custom.example.com/v1",
      apiKey: "sk-new-explicit",
    });
  });
});
