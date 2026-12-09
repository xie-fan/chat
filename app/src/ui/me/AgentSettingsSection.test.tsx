// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { acp, hostControlApi, setServer, supervisors } from "../../api";
import { resetSessionState, setState } from "../../store";
import AgentSettingsSection from "./AgentSettingsSection";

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
  await act(async () => {
    await new Promise((r) => setTimeout(r, 0));
  });
  return host;
}

function setDesktop(on: boolean) {
  const w = globalThis as { __TAURI_INTERNALS__?: unknown };
  if (on) w.__TAURI_INTERNALS__ = { invoke: (...args: unknown[]) => invokeMock(...args) };
  else delete w.__TAURI_INTERNALS__;
}

beforeEach(() => {
  localStorage.clear();
  sessionStorage.clear();
  setServer("http://127.0.0.1:18080");
  invokeMock.mockReset();
  setState(resetSessionState());
  vi.spyOn(acp, "bootstrap").mockResolvedValue({
    settings: { default_permission: "auto_read" },
    hosts: [],
    agents: [],
    workspaces: [],
    sessions: [],
  });
  vi.spyOn(supervisors, "list").mockResolvedValue([]);
});

afterEach(async () => {
  while (mounted.length) {
    const m = mounted.pop()!;
    await act(async () => m.root.unmount());
    m.host.remove();
  }
  setDesktop(false);
  vi.restoreAllMocks();
});

describe("AgentSettingsSection (Host-First)", () => {
  it("shows desktop local SQLite agents section and toggles cloud control", async () => {
    setDesktop(true);
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "acp_host_local_policy") {
        return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
      }
      if (cmd === "acp_host_pair_status") {
        return { paired: false, host_id: null, server_url: null, host_name: "14X", online: false };
      }
      if (cmd === "host_list_agents") {
        return [
          {
            id: "ag-pi",
            preset: "pi",
            name: "Pi CLI",
            cmd: "pi --mode rpc",
            env: {},
            default_model: null,
            model_options: [],
            supports_mcp: false,
            supports_supervisor: false,
            created_at: "2026-12-05T10:00:00Z",
            updated_at: "2026-12-05T10:00:00Z",
          },
        ];
      }
      if (cmd === "acp_host_set_cloud_control") {
        return {
          allow_all_local: false,
          cloud_control_enabled: Boolean(args?.enabled),
          approved_count: 0,
        };
      }
      return [];
    });

    const el = await mount(<AgentSettingsSection />);
    await vi.waitFor(() => {
      expect(el.textContent).toContain("Pi CLI");
    });
    expect(el.textContent).toContain("本机 ACP / CLI Agent（SQLite）");
    expect(el.textContent).toContain("仅直连（无 MCP）");

    const checkbox = el.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
    await act(async () => {
      checkbox.click();
    });
    expect(invokeMock).toHaveBeenCalledWith("acp_host_set_cloud_control", { enabled: false });
  });

  it("hides local SQLite agent controls on Web", async () => {
    setDesktop(false);
    const el = await mount(<AgentSettingsSection />);
    expect(el.textContent).not.toContain("本机 ACP / CLI Agent（SQLite）");
    expect(el.textContent).not.toContain("配对本机");
  });

  it("unlocks live RPC agent CRUD and probing for owned online hosts on Web", async () => {
    setDesktop(false);
    setState({
      acpLoaded: true,
      acpHosts: [
        {
          id: "host-remote-1",
          name: "Mac-Studio",
          os: "macOS",
          ip: "10.0.0.8",
          roots: ["/Users/dev/code"],
          online: true,
          latency_ms: 12,
          last_seen: "2026-12-08T00:00:00Z",
          my_role: "owner",
        },
      ],
    });
    const listSpy = vi.spyOn(hostControlApi, "listAgents").mockResolvedValue([
      {
        id: "ag-remote-1",
        preset: "claude",
        name: "Claude Code",
        cmd: "claude-acp",
        env: {},
        env_keys: ["ANTHROPIC_API_KEY"],
        has_env_secrets: true,
        default_model: "claude-sonnet-4",
        model_options: ["claude-sonnet-4"],
        supports_mcp: true,
        supports_supervisor: true,
        created_at: "2026-12-08T00:00:00Z",
        updated_at: "2026-12-08T00:00:00Z",
      },
    ]);
    const probeSpy = vi.spyOn(hostControlApi, "probeAgent").mockResolvedValue({
      installed: true,
      default_model: "claude-opus-4",
      models: ["claude-opus-4", "claude-sonnet-4"],
    });
    const upsertSpy = vi.spyOn(hostControlApi, "upsertAgent").mockImplementation(async (_hid, ag) => ({
      id: ag.id ?? "ag-remote-1",
      preset: ag.preset,
      name: ag.name,
      cmd: ag.cmd,
      env: {},
      env_keys: ["ANTHROPIC_API_KEY"],
      has_env_secrets: true,
      default_model: ag.default_model ?? null,
      model_options: ag.model_options ?? [],
      supports_mcp: true,
      supports_supervisor: true,
      created_at: "2026-12-08T00:00:00Z",
      updated_at: "2026-12-08T00:00:00Z",
    }));

    const el = await mount(<AgentSettingsSection />);
    await vi.waitFor(() => {
      expect(el.textContent).toContain("Claude Code");
    });
    expect(listSpy).toHaveBeenCalledWith("host-remote-1");
    expect(el.textContent).toContain("在线 · 安全 RPC 直连");
    expect(el.textContent).toContain("env 1");
    expect(el.textContent).not.toContain("配对本机");

    const probeBtn = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("探测模型"),
    ) as HTMLButtonElement;
    await act(async () => {
      probeBtn.click();
    });
    await vi.waitFor(() => {
      expect(probeSpy).toHaveBeenCalledWith("host-remote-1", "ag-remote-1");
      expect(upsertSpy).toHaveBeenCalled();
    });
  });

  it("disables remote agent mutations when owned host is offline on Web", async () => {
    setDesktop(false);
    setState({
      acpLoaded: true,
      acpHosts: [
        {
          id: "host-off-1",
          name: "Win-Office",
          os: "Windows",
          ip: "10.0.0.9",
          roots: [],
          online: false,
          latency_ms: 0,
          last_seen: "2026-12-08T00:00:00Z",
          my_role: "owner",
        },
      ],
    });
    const el = await mount(<AgentSettingsSection />);
    expect(el.textContent).toContain("离线 · 只读");
    expect(el.textContent).toContain("当前离线");
    const addBtn = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("添加 Agent"),
    ) as HTMLButtonElement;
    expect(addBtn.disabled).toBe(true);
  });

  it("pins agent draft target host so going offline cannot misdirect writes to another online host", async () => {
    setDesktop(false);
    setState({
      acpLoaded: true,
      acpHosts: [
        {
          id: "host-a",
          name: "Host-A",
          os: "macOS",
          ip: "10.0.0.1",
          roots: [],
          online: true,
          latency_ms: 10,
          last_seen: "2026-12-08T00:00:00Z",
          my_role: "owner",
        },
        {
          id: "host-b",
          name: "Host-B",
          os: "Linux",
          ip: "10.0.0.2",
          roots: [],
          online: true,
          latency_ms: 12,
          last_seen: "2026-12-08T00:00:00Z",
          my_role: "owner",
        },
      ],
    });
    vi.spyOn(hostControlApi, "listAgents").mockResolvedValue([]);
    const upsertSpy = vi.spyOn(hostControlApi, "upsertAgent");

    const el = await mount(<AgentSettingsSection />);
    const addBtn = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("添加 Agent"),
    ) as HTMLButtonElement;
    await act(async () => {
      addBtn.click();
    });
    expect(el.textContent).toContain("添加到 @Host-A");

    // Host-A goes offline while Host-B remains online
    await act(async () => {
      setState({
        acpHosts: [
          {
            id: "host-a",
            name: "Host-A",
            os: "macOS",
            ip: "10.0.0.1",
            roots: [],
            online: false,
            latency_ms: 0,
            last_seen: "2026-12-08T00:00:00Z",
            my_role: "owner",
          },
          {
            id: "host-b",
            name: "Host-B",
            os: "Linux",
            ip: "10.0.0.2",
            roots: [],
            online: true,
            latency_ms: 12,
            last_seen: "2026-12-08T00:00:00Z",
            my_role: "owner",
          },
        ],
      });
    });

    // Save button must be disabled and banner shown for pinned Host-A
    const saveBtn = el.querySelector(
      '[data-testid="save-local-agent-btn"]',
    ) as HTMLButtonElement;
    expect(saveBtn.disabled).toBe(true);
    expect(el.textContent).toContain("草稿绑定的目标宿主机");
    expect(el.textContent).toContain("@Host-A");
    expect(upsertSpy).not.toHaveBeenCalled();
  });

  it("isolates stale async listAgents responses when switching hosts", async () => {
    setDesktop(false);
    setState({
      acpLoaded: true,
      acpHosts: [
        {
          id: "host-1",
          name: "Host-1",
          os: "macOS",
          ip: "10.0.0.1",
          roots: [],
          online: true,
          latency_ms: 10,
          last_seen: "2026-12-08T00:00:00Z",
          my_role: "owner",
        },
        {
          id: "host-2",
          name: "Host-2",
          os: "Linux",
          ip: "10.0.0.2",
          roots: [],
          online: true,
          latency_ms: 10,
          last_seen: "2026-12-08T00:00:00Z",
          my_role: "owner",
        },
      ],
    });
    let resolveHost1!: (list: any[]) => void;
    vi.spyOn(hostControlApi, "listAgents").mockImplementation((hostId) => {
      if (hostId === "host-1") {
        return new Promise((resolve) => {
          resolveHost1 = resolve;
        });
      }
      return Promise.resolve([
        {
          id: "ag-2",
          preset: "codex",
          name: "Host2 Codex",
          cmd: "codex-acp",
          env: {},
          default_model: null,
          model_options: [],
          supports_mcp: true,
          supports_supervisor: true,
          created_at: "2026-12-08T00:00:00Z",
          updated_at: "2026-12-08T00:00:00Z",
        },
      ]);
    });

    const el = await mount(<AgentSettingsSection />);
    const select = el.querySelector(
      '[data-testid="agent-target-host-select"]',
    ) as HTMLSelectElement;
    await act(async () => {
      select.value = "host-2";
      select.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await vi.waitFor(() => {
      expect(el.textContent).toContain("Host2 Codex");
    });

    // Now resolve stale host-1 response; Host2 Codex must remain displayed
    await act(async () => {
      resolveHost1([
        {
          id: "ag-1",
          preset: "claude",
          name: "Stale Host1 Claude",
          cmd: "claude-acp",
          env: {},
          default_model: null,
          model_options: [],
          supports_mcp: true,
          supports_supervisor: true,
          created_at: "2026-12-08T00:00:00Z",
          updated_at: "2026-12-08T00:00:00Z",
        },
      ]);
    });
    expect(el.textContent).toContain("Host2 Codex");
    expect(el.textContent).not.toContain("Stale Host1 Claude");
  });

  it("polls getOperation until desktop confirmation completes when upsertAgent returns pending_confirmation", async () => {
    setDesktop(false);
    const { createHostControl } = await import("../../hostBridge");
    vi.spyOn(hostControlApi, "upsertAgent").mockResolvedValue({
      op_id: "op-confirm-1",
      kind: "upsert_agent",
      status: "pending_confirmation",
      message: "等待宿主机桌面端安全确认…",
    });
    const savedAgent = {
      id: "ag-custom-1",
      preset: "custom",
      name: "Custom Agent",
      cmd: "/usr/local/bin/custom-agent",
      env: {},
      env_keys: ["API_KEY"],
      has_env_secrets: true,
      default_model: null,
      model_options: [],
      supports_mcp: true,
      supports_supervisor: true,
      created_at: "2026-12-08T00:00:00Z",
      updated_at: "2026-12-08T00:00:00Z",
    };
    const getOpSpy = vi
      .spyOn(hostControlApi, "getOperation")
      .mockResolvedValueOnce({
        op_id: "op-confirm-1",
        status: "pending_confirmation",
      })
      .mockResolvedValueOnce({
        op_id: "op-confirm-1",
        status: "completed",
        result: savedAgent,
      });

    const onPending = vi.fn();
    const ctrl = createHostControl({ hostId: "host-1", isLocal: false });
    const res = await ctrl.upsertAgent(
      { preset: "custom", name: "Custom Agent", cmd: "/usr/local/bin/custom-agent" },
      { onPending, pollIntervalMs: 5, maxWaitMs: 1000 },
    );
    expect(onPending).toHaveBeenCalledWith("op-confirm-1");
    expect(getOpSpy).toHaveBeenCalledTimes(2);
    expect(res.id).toBe("ag-custom-1");
  });
});
