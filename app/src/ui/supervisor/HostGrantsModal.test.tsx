// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { resetSessionState, setState } from "../../store";
import type { AcpHost, HostGrantView, UserPublic } from "../../types";
import * as ws from "../../ws";
import HostGrantsModal from "./HostGrantsModal";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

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

const me: UserPublic = {
  id: "u1",
  username: "alice",
  display_name: "Alice",
  avatar_version: 0,
  has_avatar: false,
  is_bot: false,
  role: "user",
  last_seen_at: null,
  account_kind: "human",
};

const sampleHost: AcpHost = {
  id: "h1",
  name: "dev-box",
  os: "macos",
  ip: "127.0.0.1",
  roots: [],
  online: true,
  latency_ms: 1,
  last_seen: "2026-01-01",
  my_role: "owner",
  owner_count: 1,
  is_team: true,
  grant_version: 3,
};

describe("HostGrantsModal", () => {
  beforeEach(() => {
    setState({ ...resetSessionState(), me, hostGrants: {}, hostGrantVersions: {} });
  });

  afterEach(async () => {
    vi.restoreAllMocks();
    for (const m of mounted.splice(0)) {
      await act(async () => {
        m.root.unmount();
      });
      m.host.remove();
    }
  });

  it("shows load-failed retry state instead of 暂无授权记录 when refreshHostGrants returns null while unloaded (#4852612077)", async () => {
    const loadedGrants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01" },
    ];
    const spy = vi
      .spyOn(ws, "refreshHostGrants")
      .mockResolvedValueOnce(null)
      .mockImplementationOnce(async (hostId) => {
        setState((cur) => ({
          hostGrants: { ...cur.hostGrants, [hostId]: loadedGrants },
        }));
        return loadedGrants;
      });

    const el = await mount(<HostGrantsModal host={sampleHost} onClose={() => {}} />);

    expect(spy).toHaveBeenCalledTimes(1);
    expect(el.textContent).not.toContain("暂无授权记录");
    expect(el.textContent).toContain("未能加载授权列表");
    expect(el.textContent).toContain("未能同步到最新授权列表，请重试");

    const retryBtn = Array.from(el.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "重试",
    );
    expect(retryBtn).toBeTruthy();

    await act(async () => {
      retryBtn!.click();
    });

    expect(spy).toHaveBeenCalledTimes(2);
    expect(el.textContent).toContain("Alice");
    expect(el.textContent).not.toContain("未能加载授权列表");
  });

  it("shows 暂无授权记录 when grants are loaded and empty", async () => {
    vi.spyOn(ws, "refreshHostGrants").mockImplementationOnce(async (hostId) => {
      setState((cur) => ({
        hostGrants: { ...cur.hostGrants, [hostId]: [] },
      }));
      return [];
    });

    const el = await mount(<HostGrantsModal host={sampleHost} onClose={() => {}} />);

    expect(el.textContent).toContain("暂无授权记录");
    expect(el.textContent).not.toContain("未能加载授权列表");
  });
});
