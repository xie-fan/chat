// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { resetSessionState, setState } from "../../store";
import AcpWorkspaceView from "./AcpWorkspaceView";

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
  await act(async () => root.render(node));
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
  invokeMock.mockReset();
  setState(resetSessionState());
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

describe("AcpWorkspaceView (desktop-only direct local SQLite)", () => {
  it("shows desktop-only notice when rendered outside Tauri desktop", async () => {
    setDesktop(false);
    const el = await mount(<AcpWorkspaceView />);
    expect(el.textContent).toContain("直连 Agent 仅支持桌面端");
  });

  it("loads local sessions via hostBridge and offers extended thinking levels including max", async () => {
    setDesktop(true);
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "host_list_agents") {
        return [
          {
            id: "ag-1",
            preset: "codex",
            name: "Codex CLI",
            cmd: "codex-acp",
            env: {},
            default_model: "xy-openai/gpt-6.2-astra",
            model_options: ["xy-openai/gpt-6.2-astra"],
            supports_mcp: true,
            supports_supervisor: true,
            created_at: "2026-12-05T10:00:00Z",
            updated_at: "2026-12-05T10:00:00Z",
          },
        ];
      }
      if (cmd === "host_list_direct_sessions") {
        return [
          {
            id: "ds-1",
            agent_id: "ag-1",
            cwd: "C:\\projects\\chat",
            title: "Codex · chat",
            selected_model: "xy-openai/gpt-6.2-astra",
            thinking_level: "max",
            permission_policy: "auto_read",
            running: false,
            created_at: "2026-12-05T10:00:00Z",
            updated_at: "2026-12-05T10:00:00Z",
          },
        ];
      }
      if (cmd === "host_direct_prompt_start") {
        return {
          id: "t-user-1",
          session_id: "ds-1",
          seq: 1,
          role: "user",
          status: "done",
          payload: { text: "hello" },
          created_at: "2026-12-05T10:00:01Z",
          updated_at: "2026-12-05T10:00:01Z",
        };
      }
      return [];
    });

    const el = await mount(<AcpWorkspaceView />);
    expect(el.querySelector('[data-testid="acp-local-workspace"]')).toBeTruthy();
    await vi.waitFor(() => {
      expect(el.textContent).toContain("Codex · chat");
    });
    const optionValues = Array.from(el.querySelectorAll("option")).map((o) => o.value);
    expect(optionValues).toContain("max");
    expect(optionValues).toContain("xhigh");
    expect(optionValues).toContain("ultra");
  });
});
