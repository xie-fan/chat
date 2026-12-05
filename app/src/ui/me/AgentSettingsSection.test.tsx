// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { acp, setServer, supervisors } from "../../api";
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
});
