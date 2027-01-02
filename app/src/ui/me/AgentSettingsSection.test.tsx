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
const eventListeners: Array<(ev: { payload: unknown }) => void> = [];
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (_name: string, cb: (ev: { payload: unknown }) => void) => {
    eventListeners.push(cb);
    return () => {
      const i = eventListeners.indexOf(cb);
      if (i >= 0) eventListeners.splice(i, 1);
    };
  }),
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
  eventListeners.length = 0;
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
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("AgentSettingsSection (Slim Built-in Agent)", () => {
  it("shows desktop embedded host pairing and toggles cloud control", async () => {
    setDesktop(true);
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "acp_host_local_policy") {
        return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
      }
      if (cmd === "acp_host_pair_status") {
        return { paired: false, host_id: null, server_url: null, host_name: "14X", online: false };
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
    expect(el.textContent).toContain("本机内置 Agent 宿主");
    expect(el.textContent).toContain("配对本机");

    const checkbox = el.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
    await act(async () => {
      checkbox.click();
    });
    expect(invokeMock).toHaveBeenCalledWith("acp_host_set_cloud_control", { enabled: false });
  });

  it("hides desktop local pairing controls on Web", async () => {
    setDesktop(false);
    const el = await mount(<AgentSettingsSection />);
    expect(el.textContent).not.toContain("本机内置 Agent 宿主");
    expect(el.textContent).toContain("配对无头机器");
  });

  it("keeps demoted Viewer role in host card after supervisor_deleted and restores Owner actions on v5 promotion", async () => {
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
        display_name: "Settings 助手",
        driver_kind: "builtin_api",
        disabled: false,
      },
    };
    const supV4Viewer: SupervisorView = {
      bot_user_id: "bot-settings-demote",
      username: "sup_settings",
      display_name: "Settings 助手",
      host_id: "host-settings-demote",
      host_name: "SettingsHost",
      host_online: true,
      driver_kind: "builtin_api",
      driver_config: {},
      trigger_policy: "owner_only",
      allowed_sender_ids: [],
      notify_conv_ids: [],
      max_hop_depth: 3,
      max_parallel_workers: 1,
      profile_md: "",
      profile_version: 1,
      disabled_at: null,
      created_at: "2026-12-05T10:00:00Z",
      updated_at: "2026-12-05T10:00:00Z",
      my_role: "viewer",
      grant_version: 4,
    };

    vi.spyOn(acp, "bootstrap").mockRejectedValue(new Error("skip"));
    vi.spyOn(supervisors, "list").mockRejectedValue(new Error("skip"));

    setState({
      ...resetSessionState(),
      acpHosts: [hostV3Owner],
      supervisors: [supV4Viewer],
    });

    const el = await mount(<AgentSettingsSection />);
    const card = () => el.querySelector<HTMLElement>('[data-testid="host-card-host-settings-demote"]')!;
    expect(card().textContent).toContain("Viewer");
    expect(card().querySelector('button[aria-label="重命名宿主机"]')).toBeNull();

    await act(async () => {
      setState((cur) =>
        applyAcpEvent(cur, "supervisor_deleted", {
          bot_user_id: "bot-settings-demote",
          host_id: "host-settings-demote",
        }),
      );
    });
    expect(card().textContent).toContain("Viewer");
    expect(card().querySelector('button[aria-label="重命名宿主机"]')).toBeNull();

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
    expect(card().textContent).toContain("Owner");
    expect(card().querySelector('button[aria-label="重命名宿主机"]')).not.toBeNull();
  });

  it("closes opened HostGrantsModal immediately when host_deleted removes the host", async () => {
    setDesktop(false);
    const host: AcpHost = {
      id: "host-del",
      name: "DelBox",
      os: "linux",
      ip: "127.0.0.1",
      roots: [],
      online: true,
      latency_ms: 10,
      last_seen: "2026-12-05T10:00:00Z",
      my_role: "owner",
      owner_count: 1,
      is_team: false,
      grant_version: 1,
    };
    vi.spyOn(acp, "bootstrap").mockRejectedValue(new Error("skip"));
    vi.spyOn(supervisors, "list").mockRejectedValue(new Error("skip"));
    vi.spyOn(acp, "listGrantsWithVersion").mockResolvedValue({ grants: [], version: 1 });

    setState({
      ...resetSessionState(),
      acpHosts: [host],
    });

    const el = await mount(<AgentSettingsSection />);
    const grantBtn = [...el.querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent?.includes("团队授权"),
    )!;
    await act(async () => {
      grantBtn.click();
    });
    await vi.waitFor(() => {
      expect(el.querySelector("dialog")).not.toBeNull();
    });

    await act(async () => {
      setState((cur) => applyAcpEvent(cur, "host_deleted", { host_id: "host-del" }));
    });
    await vi.waitFor(() => {
      expect(el.querySelector("dialog")).toBeNull();
    });
  });

  it("syncs local host pairStatus from connecting to connected when host_status event fires", async () => {
    setDesktop(true);
    let online = false;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "acp_host_local_policy") {
        return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
      }
      if (cmd === "acp_host_pair_status") {
        return {
          paired: true,
          host_id: "host-sync",
          server_url: "http://127.0.0.1:18080",
          host_name: "14X",
          online,
        };
      }
      return [];
    });

    const el = await mount(<AgentSettingsSection />);
    expect(el.textContent).toContain("14X · 连接中");

    online = true;
    await act(async () => {
      for (const cb of eventListeners) {
        cb({ payload: { type: "host_status", online: true, host_id: "host-sync" } });
      }
      await new Promise((r) => setTimeout(r, 0));
    });
    expect(el.textContent).toContain("14X · 已连接");
  });

  it("uses active API server instead of tauri://localhost in headless pair CLI command (M-38)", async () => {
    setDesktop(true);
    vi.stubGlobal("location", { origin: "tauri://localhost" });
    setServer("https://chat.lan:8443/");
    vi.spyOn(acp, "createPairCode").mockResolvedValue({
      code: "PAIR-1234",
      expires_in: 600,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "acp_host_local_policy") {
        return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
      }
      if (cmd === "acp_host_pair_status") {
        return { paired: false, host_id: null, server_url: null, host_name: "14X", online: false };
      }
      return [];
    });

    const el = await mount(<AgentSettingsSection />);
    const genBtn = Array.from(el.querySelectorAll<HTMLButtonElement>("button")).find((b) =>
      b.textContent?.includes("配对无头机器"),
    )!;
    await act(async () => {
      genBtn.click();
    });

    expect(el.textContent).toContain(
      'chat-host pair --server "https://chat.lan:8443" --code "PAIR-1234"',
    );
  });
});
