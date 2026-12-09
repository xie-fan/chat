// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { acp, setServer, supervisors } from "../../api";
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

    setState({
      ...resetSessionState(),
      acpHosts: [hostV3Owner],
      supervisors: [supV4Viewer],
    });

    const el = await mount(<AgentSettingsSection />);
    expect(el.textContent).toContain("Viewer");
    expect(el.textContent).not.toContain("重命名");

    // Delete supervisor -> acpHosts still caches v3 owner, but hostConfirmedRoles keeps v4 viewer
    await act(async () => {
      setState((cur) =>
        applyAcpEvent(cur, "supervisor_deleted", {
          bot_user_id: "bot-settings-demote",
          host_id: "host-settings-demote",
        }),
      );
    });
    expect(el.textContent).toContain("Viewer");
    expect(el.textContent).not.toContain("Owner");
    expect(el.textContent).not.toContain("开启主管");
    expect(el.textContent).not.toContain("重命名");
    expect(el.querySelector('button[aria-label="轮换宿主凭据"]')).toBeNull();
    expect(el.querySelector('button[aria-label="解绑节点"]')).toBeNull();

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
    expect(el.textContent).toContain("Owner");
    expect(el.textContent).toContain("开启主管");
    expect(el.textContent).toContain("重命名");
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
    });
    expect(el.querySelector("input.search")).not.toBeNull();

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
