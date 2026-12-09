// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { acp, hostControlApi, setServer, supervisors } from "../../api";
import { applyAcpEvent, resetSessionState, setState } from "../../store";
import type { AcpHost, SupervisorView } from "../../types";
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

  it("keeps demoted Viewer role in host card after supervisor_deleted instead of falling back to stale Owner cache", async () => {
    setDesktop(false);
    const hostV3Owner: AcpHost = {
      id: "host-settings-demote",
      name: "SettingsHost",
      os: "linux",
      ip: "127.0.0.1",
      roots: ["/workspace"],
      online: true,
      latency_ms: 15,
      last_seen: "2026-12-05T10:00:00Z",
      my_role: "owner",
      owner_count: 2,
      is_team: true,
      grant_version: 3,
      supervisor: {
        bot_user_id: "bot-settings-demote",
        username: "sup_settings",
        display_name: "Settings 主管",
        driver_kind: "acp_cli",
        disabled: false,
      },
    };
    const supV4Viewer: SupervisorView = {
      bot_user_id: "bot-settings-demote",
      username: "sup_settings",
      display_name: "Settings 主管",
      host_id: "host-settings-demote",
      host_name: "SettingsHost",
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
      my_role: "viewer",
      grant_version: 4,
    };

    // Mock mount-time refreshes to preserve the seeded state
    vi.spyOn(acp, "bootstrap").mockRejectedValue(new Error("skip"));
    vi.spyOn(supervisors, "list").mockRejectedValue(new Error("skip"));
    const listAgents = vi.spyOn(hostControlApi, "listAgents").mockResolvedValue([]);

    setState({
      ...resetSessionState(),
      acpHosts: [hostV3Owner],
      supervisors: [supV4Viewer],
    });

    const el = await mount(<AgentSettingsSection />);
    const disclosure = () =>
      [...el.querySelectorAll<HTMLButtonElement>("button[aria-expanded]")]
        .find((button) => button.textContent?.includes("@SettingsHost"))!;
    expect(disclosure().textContent).toContain("Viewer");
    expect(disclosure().getAttribute("aria-expanded")).toBe("true");
    expect(el.textContent).not.toContain("重命名");
    expect(el.textContent).not.toContain("宿主 ACP / CLI Agent（Live RPC）");
    expect(listAgents).not.toHaveBeenCalled();

    // Delete supervisor -> acpHosts still caches v3 owner, but hostConfirmedRoles keeps v4 viewer
    await act(async () => {
      setState((cur) =>
        applyAcpEvent(cur, "supervisor_deleted", {
          bot_user_id: "bot-settings-demote",
          host_id: "host-settings-demote",
        }),
      );
    });
    expect(disclosure().textContent).toContain("Viewer");
    expect(disclosure().textContent).not.toContain("Owner");
    await act(async () => disclosure().click());
    expect(disclosure().getAttribute("aria-expanded")).toBe("false");
    await act(async () => disclosure().click());
    expect(disclosure().getAttribute("aria-expanded")).toBe("true");
    expect(el.textContent).not.toContain("开启主管");
    expect(el.textContent).not.toContain("重命名");
    expect(el.querySelector('button[aria-label="轮换宿主凭据"]')).toBeNull();
    expect(el.querySelector('button[aria-label="解绑节点"]')).toBeNull();
    expect(listAgents).not.toHaveBeenCalled();

    // Subsequent v5 Owner promotion restores Owner badge & actions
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
    expect(disclosure().textContent).toContain("Owner");
    expect(el.textContent).toContain("开启主管");
    const rename = [...el.querySelectorAll<HTMLButtonElement>("button")]
      .find((button) => button.textContent?.trim() === "重命名")!;
    expect(disclosure().contains(rename)).toBe(false);
    expect(listAgents).toHaveBeenCalledWith(hostV3Owner.id);
  });

  it("shows Owner actions on host card when promoted to v4 Owner even if acpHosts still caches stale v3 Viewer", async () => {
    setDesktop(false);
    const hostV3Viewer: AcpHost = {
      id: "host-settings-promote",
      name: "PromoteHost",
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
        bot_user_id: "bot-settings-promote",
        username: "sup_promote",
        display_name: "Promote 主管",
        driver_kind: "acp_cli",
        disabled: false,
      },
    };
    const supV4Owner: SupervisorView = {
      bot_user_id: "bot-settings-promote",
      username: "sup_promote",
      display_name: "Promote 主管",
      host_id: "host-settings-promote",
      host_name: "PromoteHost",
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

    vi.spyOn(acp, "bootstrap").mockRejectedValue(new Error("skip"));
    vi.spyOn(supervisors, "list").mockRejectedValue(new Error("skip"));
    const listAgents = vi.spyOn(hostControlApi, "listAgents").mockResolvedValue([]);

    setState({
      ...resetSessionState(),
      acpHosts: [hostV3Viewer],
      supervisors: [supV4Owner],
    });
    // Even after supervisor_deleted clears the supervisor entry, acpHosts still caches v3 viewer
    // while hostConfirmedRoles retains v4 owner, so Owner controls (including 开启主管) must appear
    setState((cur) =>
      applyAcpEvent(cur, "supervisor_deleted", {
        bot_user_id: "bot-settings-promote",
        host_id: "host-settings-promote",
      }),
    );

    const el = await mount(<AgentSettingsSection />);
    expect(el.textContent).toContain("Owner");
    expect(el.textContent).not.toContain("Viewer");
    expect(el.textContent).toContain("开启主管");
    expect(el.textContent).toContain("重命名");
    expect(listAgents).toHaveBeenCalledWith(hostV3Viewer.id);
    expect(el.querySelector('button[aria-label="轮换宿主凭据"]')).not.toBeNull();
    expect(el.querySelector('button[aria-label="解绑节点"]')).not.toBeNull();
  });

  it("closes opened HostGrantsModal immediately when host_deleted removes the host instead of falling back to stale open-time host", async () => {
    setDesktop(false);
    const ownerHost: AcpHost = {
      id: "host-settings-revoke-modal",
      name: "RevokeModalHost",
      os: "linux",
      ip: "127.0.0.1",
      roots: ["/workspace"],
      online: true,
      latency_ms: 10,
      last_seen: "2026-12-05T10:00:00Z",
      my_role: "owner",
      owner_count: 2,
      is_team: true,
      grant_version: 3,
      supervisor: null,
    };

    const ownerGrant = {
      host_id: ownerHost.id,
      user: {
        id: "u-owner",
        username: "owner",
        display_name: "Owner",
        role: "user" as const,
        last_seen_at: null,
      },
      role: "owner" as const,
      created_at: "2026-12-05T10:00:00Z",
    };

    vi.spyOn(acp, "bootstrap").mockRejectedValue(new Error("skip"));
    vi.spyOn(supervisors, "list").mockRejectedValue(new Error("skip"));
    vi.spyOn(hostControlApi, "listAgents").mockResolvedValue([]);
    vi.spyOn(acp, "listGrantsWithVersion").mockResolvedValue({
      grants: [ownerGrant],
      version: 3,
    });

    setState({
      ...resetSessionState(),
      me: ownerGrant.user,
      acpHosts: [ownerHost],
      hostGrants: {
        [ownerHost.id]: [ownerGrant],
      },
      hostGrantVersions: { [ownerHost.id]: 3 },
    });

    const el = await mount(<AgentSettingsSection />);
    const grantsBtn = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("团队授权"),
    );
    expect(grantsBtn).toBeDefined();
    await act(async () => {
      grantsBtn!.click();
      await import("../supervisor/HostGrantsModal");
    });
    await vi.waitFor(() => expect(el.querySelector("input.search")).not.toBeNull());

    // Host removed from list -> modal must immediately unmount rather than render stale open-time ownerHost
    await act(async () => {
      setState((cur) => applyAcpEvent(cur, "host_deleted", { host_id: ownerHost.id }));
    });
    expect(el.querySelector("input.search")).toBeNull();
    expect(el.textContent).not.toContain("团队授权 ·");

    // Re-adding the host later must not spuriously reopen the closed modal
    await act(async () => {
      setState((cur) =>
        applyAcpEvent(cur, "host_upserted", {
          host: { ...ownerHost, my_role: "viewer", grant_version: 5 },
        }),
      );
    });
    expect(el.querySelector("input.search")).toBeNull();
    expect(el.textContent).not.toContain("团队授权 ·");
  });
});
