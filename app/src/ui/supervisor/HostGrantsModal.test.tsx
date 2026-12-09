// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { acp, auth } from "../../api";
import { applyAcpEvent, resetSessionState, setState } from "../../store";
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

  it("applies concurrent role edits for Mate (v2) and Carol (v3) out of order when WS is disconnected (#4852791812)", async () => {
    const mate: UserPublic = { ...me, id: "u2", username: "mate", display_name: "Mate" };
    const carol: UserPublic = { ...me, id: "u3", username: "carol", display_name: "Carol" };
    const initialGrants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "viewer", created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "viewer", created_at: "2026-01-01" },
    ];
    ws.stopWs();
    vi.spyOn(ws, "refreshHostGrants")
      .mockImplementationOnce(async (hostId) => {
        setState((cur) => ({
          hostGrants: { ...cur.hostGrants, [hostId]: initialGrants },
          hostGrantVersions: { ...(cur.hostGrantVersions ?? {}), [hostId]: 1 },
        }));
        return initialGrants;
      })
      .mockRejectedValue(new Error("HTTP 500"));

    let resolveMate!: (v: { grant: HostGrantView; version: number | null }) => void;
    let resolveCarol!: (v: { grant: HostGrantView; version: number | null }) => void;
    vi.spyOn(acp, "upsertGrantWithVersion").mockImplementation((_hostId, userId) => {
      if (userId === mate.id) return new Promise((r) => { resolveMate = r; });
      return new Promise((r) => { resolveCarol = r; });
    });

    const el = await mount(<HostGrantsModal host={sampleHost} onClose={() => {}} />);

    const mateSelect = el.querySelector('select[aria-label="mate 角色"]') as HTMLSelectElement;
    const carolSelect = el.querySelector('select[aria-label="carol 角色"]') as HTMLSelectElement;
    expect(mateSelect.value).toBe("viewer");
    expect(carolSelect.value).toBe("viewer");

    // Start both edits concurrently
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")!.set!;
      setter.call(mateSelect, "operator");
      mateSelect.dispatchEvent(new Event("change", { bubbles: true }));
      setter.call(carolSelect, "operator");
      carolSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });

    // Carol (v3) resolves first, then Mate (v2) resolves second
    await act(async () => {
      resolveCarol({
        grant: { host_id: "h1", user: carol, role: "operator", created_at: "2026-01-01" },
        version: 3,
      });
    });
    await act(async () => {
      resolveMate({
        grant: { host_id: "h1", user: mate, role: "operator", created_at: "2026-01-01" },
        version: 2,
      });
    });

    expect((el.querySelector('select[aria-label="carol 角色"]') as HTMLSelectElement).value).toBe("operator");
    expect((el.querySelector('select[aria-label="mate 角色"]') as HTMLSelectElement).value).toBe("operator");
    expect(el.querySelector(".auth-err")).toBeNull();
  });

  it("surfaces fallback sync failure in HostGrantsModal instead of silently swallowing it (#4852791812)", async () => {
    const mate: UserPublic = { ...me, id: "u2", username: "mate", display_name: "Mate" };
    const initialGrants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "viewer", created_at: "2026-01-01" },
    ];
    ws.stopWs();
    vi.spyOn(ws, "refreshHostGrants").mockImplementationOnce(async (hostId) => {
      setState((cur) => ({
        hostGrants: { ...cur.hostGrants, [hostId]: initialGrants },
      }));
      return initialGrants;
    });
    vi.spyOn(acp, "upsertGrantWithVersion").mockResolvedValueOnce({
      grant: { host_id: "h1", user: mate, role: "operator", created_at: "2026-01-01" },
      version: 2,
    });
    vi.spyOn(ws, "applyLocalHostGrantsPatch").mockImplementationOnce((_hostId, _ev, _sess, _up, opts) => {
      opts?.onRefresh?.(Promise.reject(new Error("server unavailable")));
      return false;
    });

    const el = await mount(<HostGrantsModal host={sampleHost} onClose={() => {}} />);

    const mateSelect = el.querySelector('select[aria-label="mate 角色"]') as HTMLSelectElement;
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")!.set!;
      setter.call(mateSelect, "operator");
      mateSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });

    const errBanner = el.querySelector(".auth-err");
    expect(errBanner?.textContent).toContain("同步最新授权列表失败");
    expect(errBanner?.textContent).toContain("server unavailable");
  });

  it("does not show internal error above the v3 member list when WS already delivered v3 before retry GET returns 500 (#4852876925)", async () => {
    const mate: UserPublic = { ...me, id: "u2", username: "mate", display_name: "Mate" };
    const v3Grants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "operator", created_at: "2026-01-01" },
    ];
    ws.stopWs();

    let resolveLoad!: (v: HostGrantView[] | null) => void;
    vi.spyOn(ws, "refreshHostGrants").mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveLoad = resolve;
        }),
    );

    const el = await mount(<HostGrantsModal host={sampleHost} onClose={() => {}} />);

    // WS delivers full v3 list while retry GET is in flight
    await act(async () => {
      setState((cur) => ({
        hostGrants: { ...cur.hostGrants, h1: v3Grants },
        hostGrantVersions: { ...(cur.hostGrantVersions ?? {}), h1: 3 },
      }));
    });
    expect(el.textContent).toContain("Mate");

    // Retry GET fails with 500, suppressed by ws.refreshHostGrants which resolves with the v3 list
    await act(async () => {
      resolveLoad(v3Grants);
    });

    expect(el.textContent).toContain("Alice");
    expect(el.textContent).toContain("Mate");
    expect(el.querySelector(".auth-err")).toBeNull();
  });

  it("detects an unexplained v3 gap between local Mate (v2) and Carol (v4) writes and converges to authoritative v4 list (#4852876917)", async () => {
    const mate: UserPublic = { ...me, id: "u2", username: "mate", display_name: "Mate" };
    const carol: UserPublic = { ...me, id: "u3", username: "carol", display_name: "Carol" };
    const v1Grants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "viewer", created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "viewer", created_at: "2026-01-01" },
    ];
    const v4AuthoritativeGrants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "owner", created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "operator", created_at: "2026-01-01" },
    ];
    ws.stopWs();
    let getCount = 0;
    vi.spyOn(acp, "listGrantsWithVersion").mockImplementation(async () => {
      getCount++;
      if (getCount === 1) return { grants: v1Grants, version: 1 };
      return { grants: v4AuthoritativeGrants, version: 4 };
    });

    let resolveMate!: (v: { grant: HostGrantView; version: number | null }) => void;
    let resolveCarol!: (v: { grant: HostGrantView; version: number | null }) => void;
    vi.spyOn(acp, "upsertGrantWithVersion").mockImplementation((_hostId, userId) => {
      if (userId === mate.id) return new Promise((r) => { resolveMate = r; });
      return new Promise((r) => { resolveCarol = r; });
    });

    const el = await mount(<HostGrantsModal host={sampleHost} onClose={() => {}} />);

    const mateSelect = el.querySelector('select[aria-label="mate 角色"]') as HTMLSelectElement;
    const carolSelect = el.querySelector('select[aria-label="carol 角色"]') as HTMLSelectElement;

    // Start both edits concurrently while WS is disconnected
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")!.set!;
      setter.call(mateSelect, "operator");
      mateSelect.dispatchEvent(new Event("change", { bubbles: true }));
      setter.call(carolSelect, "operator");
      carolSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });

    // Carol (v4, leaving unexplained v3 external edit to Mate->owner) resolves first, then Mate (v2) resolves second
    await act(async () => {
      resolveCarol({
        grant: { host_id: "h1", user: carol, role: "operator", created_at: "2026-01-01" },
        version: 4,
      });
    });
    await act(async () => {
      resolveMate({
        grant: { host_id: "h1", user: mate, role: "operator", created_at: "2026-01-01" },
        version: 2,
      });
    });

    expect(getCount).toBeGreaterThanOrEqual(2);
    expect((el.querySelector('select[aria-label="mate 角色"]') as HTMLSelectElement).value).toBe("owner");
    expect((el.querySelector('select[aria-label="carol 角色"]') as HTMLSelectElement).value).toBe("operator");
    expect(el.querySelector(".auth-err")).toBeNull();
  });

  it("refetches authoritative grants when a concurrent edit fails and uncovers another admin's update (#7540086597)", async () => {
    const mate: UserPublic = { ...me, id: "u2", username: "mate", display_name: "Mate" };
    const carol: UserPublic = { ...me, id: "u3", username: "carol", display_name: "Carol" };
    const v1Grants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "viewer", created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "viewer", created_at: "2026-01-01" },
    ];
    const v3AuthoritativeGrants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "owner", created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "operator", created_at: "2026-01-01" },
    ];
    ws.stopWs();
    let getCount = 0;
    vi.spyOn(acp, "listGrantsWithVersion").mockImplementation(async () => {
      getCount++;
      if (getCount === 1) return { grants: v1Grants, version: 1 };
      return { grants: v3AuthoritativeGrants, version: 3 };
    });

    let rejectMate!: (err: unknown) => void;
    let resolveCarol!: (v: { grant: HostGrantView; version: number | null }) => void;
    vi.spyOn(acp, "upsertGrantWithVersion").mockImplementation((_hostId, userId) => {
      if (userId === mate.id) return new Promise((_r, reject) => { rejectMate = reject; });
      return new Promise((r) => { resolveCarol = r; });
    });

    const el = await mount(<HostGrantsModal host={sampleHost} onClose={() => {}} />);

    const mateSelect = el.querySelector('select[aria-label="mate 角色"]') as HTMLSelectElement;
    const carolSelect = el.querySelector('select[aria-label="carol 角色"]') as HTMLSelectElement;

    // Start both edits concurrently while WS is disconnected
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")!.set!;
      setter.call(mateSelect, "operator");
      mateSelect.dispatchEvent(new Event("change", { bubbles: true }));
      setter.call(carolSelect, "operator");
      carolSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });

    // Carol succeeds with v3 (v2 was another admin setting Mate->owner, temporarily explained by in-flight Mate edit)
    await act(async () => {
      resolveCarol({
        grant: { host_id: "h1", user: carol, role: "operator", created_at: "2026-01-01" },
        version: 3,
      });
    });
    expect(getCount).toBe(1);

    // Mate's edit fails -> must recheck gap and refetch authoritative v3 list so Mate shows "owner"
    await act(async () => {
      rejectMate(new Error("HTTP 500"));
    });

    expect(getCount).toBe(2);
    expect((el.querySelector('select[aria-label="mate 角色"]') as HTMLSelectElement).value).toBe("owner");
    expect((el.querySelector('select[aria-label="carol 角色"]') as HTMLSelectElement).value).toBe("operator");
    expect(el.querySelector(".auth-err")?.textContent).toContain("HTTP 500");
  });

  it("surfaces refresh error when a 3rd in-flight mutation fails and exposes a v3 gap whose fallback GET fails (#4853030876)", async () => {
    const mate: UserPublic = { ...me, id: "u2", username: "mate", display_name: "Mate" };
    const carol: UserPublic = { ...me, id: "u3", username: "carol", display_name: "Carol" };
    const dana: UserPublic = { ...me, id: "u4", username: "dana", display_name: "Dana" };
    const v1Grants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "viewer", created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "viewer", created_at: "2026-01-01" },
      { host_id: "h1", user: dana, role: "viewer", created_at: "2026-01-01" },
    ];
    ws.stopWs();
    let getCount = 0;
    vi.spyOn(acp, "listGrantsWithVersion").mockImplementation(async () => {
      getCount++;
      if (getCount === 1) return { grants: v1Grants, version: 1 };
      throw new Error("sync 500");
    });

    let resolveMate!: (v: { grant: HostGrantView; version: number | null }) => void;
    let resolveCarol!: (v: { grant: HostGrantView; version: number | null }) => void;
    let rejectDana!: (err: unknown) => void;
    vi.spyOn(acp, "upsertGrantWithVersion").mockImplementation((_hostId, userId) => {
      if (userId === mate.id) return new Promise((r) => { resolveMate = r; });
      if (userId === carol.id) return new Promise((r) => { resolveCarol = r; });
      return new Promise((_r, reject) => { rejectDana = reject; });
    });

    const el = await mount(<HostGrantsModal host={sampleHost} onClose={() => {}} />);

    const mateSelect = el.querySelector('select[aria-label="mate 角色"]') as HTMLSelectElement;
    const carolSelect = el.querySelector('select[aria-label="carol 角色"]') as HTMLSelectElement;
    const danaSelect = el.querySelector('select[aria-label="dana 角色"]') as HTMLSelectElement;

    // Start 3 concurrent edits while WS is disconnected
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")!.set!;
      setter.call(mateSelect, "operator");
      mateSelect.dispatchEvent(new Event("change", { bubbles: true }));
      setter.call(carolSelect, "operator");
      carolSelect.dispatchEvent(new Event("change", { bubbles: true }));
      setter.call(danaSelect, "operator");
      danaSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });

    // Carol v4 resolves first, then Mate v2 resolves (v3 external Mate->owner is masked by in-flight Dana)
    await act(async () => {
      resolveCarol({
        grant: { host_id: "h1", user: carol, role: "operator", created_at: "2026-01-01" },
        version: 4,
      });
    });
    await act(async () => {
      resolveMate({
        grant: { host_id: "h1", user: mate, role: "operator", created_at: "2026-01-01" },
        version: 2,
      });
    });
    expect(getCount).toBe(1);

    // 3rd mutation (Dana) fails 500 -> exposes v3 gap -> triggers refreshHostGrants which also fails ("sync 500")
    await act(async () => {
      rejectDana(new Error("write 500"));
    });

    expect(getCount).toBe(2);
    const errText = el.querySelector(".auth-err")?.textContent ?? "";
    expect(errText).toContain("write 500");
    expect(errText).toContain("同步最新授权列表失败");
    expect(errText).toContain("sync 500");
  });

  it("refetches authoritative grants when the last in-flight edit succeeds with a receipt already covered by a full list (#7540086597)", async () => {
    const mate: UserPublic = { ...me, id: "u2", username: "mate", display_name: "Mate" };
    const carol: UserPublic = { ...me, id: "u3", username: "carol", display_name: "Carol" };
    const v1Grants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "viewer", created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "viewer", created_at: "2026-01-01" },
    ];
    const v2Grants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "operator", created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "viewer", created_at: "2026-01-01" },
    ];
    const v4AuthoritativeGrants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "owner", created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "operator", created_at: "2026-01-01" },
    ];
    ws.stopWs();
    let getCount = 0;
    vi.spyOn(acp, "listGrantsWithVersion").mockImplementation(async () => {
      getCount++;
      if (getCount === 1) return { grants: v1Grants, version: 1 };
      if (getCount === 2) return { grants: v2Grants, version: 2 };
      return { grants: v4AuthoritativeGrants, version: 4 };
    });

    let resolveMate!: (v: { grant: HostGrantView; version: number | null }) => void;
    let resolveCarol!: (v: { grant: HostGrantView; version: number | null }) => void;
    vi.spyOn(acp, "upsertGrantWithVersion").mockImplementation((_hostId, userId) => {
      if (userId === mate.id) return new Promise((r) => { resolveMate = r; });
      return new Promise((r) => { resolveCarol = r; });
    });

    const el = await mount(<HostGrantsModal host={sampleHost} onClose={() => {}} />);

    const mateSelect = el.querySelector('select[aria-label="mate 角色"]') as HTMLSelectElement;
    const carolSelect = el.querySelector('select[aria-label="carol 角色"]') as HTMLSelectElement;

    // Start both edits concurrently
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")!.set!;
      setter.call(mateSelect, "operator");
      mateSelect.dispatchEvent(new Event("change", { bubbles: true }));
      setter.call(carolSelect, "operator");
      carolSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });

    // A full v2 list arrives while both mutations are still in flight
    await act(async () => {
      await ws.refreshHostGrants("h1");
    });
    expect(getCount).toBe(2);

    // Carol (v4) resolves first; v3 external edit (Mate->owner) is temporarily explained by in-flight Mate
    await act(async () => {
      resolveCarol({
        grant: { host_id: "h1", user: carol, role: "operator", created_at: "2026-01-01" },
        version: 4,
      });
    });
    expect(getCount).toBe(2);

    // Mate (v2) resolves last -> receipt is already covered by v2 full list, yet must recheck gap and fetch v4
    await act(async () => {
      resolveMate({
        grant: { host_id: "h1", user: mate, role: "operator", created_at: "2026-01-01" },
        version: 2,
      });
    });

    expect(getCount).toBe(3);
    expect((el.querySelector('select[aria-label="mate 角色"]') as HTMLSelectElement).value).toBe("owner");
    expect((el.querySelector('select[aria-label="carol 角色"]') as HTMLSelectElement).value).toBe("operator");
    expect(el.querySelector(".auth-err")).toBeNull();
  });

  it("shows write error immediately and does not restore stale error after a retry succeeds before an older gap refresh settles (#4853216981)", async () => {
    const mate: UserPublic = { ...me, id: "u2", username: "mate", display_name: "Mate" };
    const carol: UserPublic = { ...me, id: "u3", username: "carol", display_name: "Carol" };
    const dana: UserPublic = { ...me, id: "u4", username: "dana", display_name: "Dana" };
    const v1Grants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "viewer", created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "viewer", created_at: "2026-01-01" },
      { host_id: "h1", user: dana, role: "viewer", created_at: "2026-01-01" },
    ];
    const v4AuthoritativeGrants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "owner", created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "operator", created_at: "2026-01-01" },
      { host_id: "h1", user: dana, role: "viewer", created_at: "2026-01-01" },
    ];
    ws.stopWs();

    let getCount = 0;
    let resolveStaleV4Get!: (v: { grants: HostGrantView[]; version: number | null }) => void;
    vi.spyOn(acp, "listGrantsWithVersion").mockImplementation(() => {
      getCount++;
      if (getCount === 1) return Promise.resolve({ grants: v1Grants, version: 1 });
      return new Promise((resolve) => {
        resolveStaleV4Get = resolve;
      });
    });

    let resolveMate!: (v: { grant: HostGrantView; version: number | null }) => void;
    let resolveCarol!: (v: { grant: HostGrantView; version: number | null }) => void;
    let rejectDanaFirst!: (err: unknown) => void;
    let danaAttempts = 0;
    vi.spyOn(acp, "upsertGrantWithVersion").mockImplementation((_hostId, userId) => {
      if (userId === mate.id) return new Promise((r) => { resolveMate = r; });
      if (userId === carol.id) return new Promise((r) => { resolveCarol = r; });
      danaAttempts++;
      if (danaAttempts === 1) {
        return new Promise((_r, reject) => { rejectDanaFirst = reject; });
      }
      return Promise.resolve({
        grant: { host_id: "h1", user: dana, role: "operator", created_at: "2026-01-01" },
        version: 5,
      });
    });

    const el = await mount(<HostGrantsModal host={sampleHost} onClose={() => {}} />);

    const mateSelect = el.querySelector('select[aria-label="mate 角色"]') as HTMLSelectElement;
    const carolSelect = el.querySelector('select[aria-label="carol 角色"]') as HTMLSelectElement;
    const danaSelect = el.querySelector('select[aria-label="dana 角色"]') as HTMLSelectElement;

    // Start 3 concurrent edits so Carol/Mate finish and unlock Dana's select while Dana #1 fails and triggers slow v4 GET
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")!.set!;
      setter.call(danaSelect, "operator");
      danaSelect.dispatchEvent(new Event("change", { bubbles: true }));
      setter.call(mateSelect, "operator");
      mateSelect.dispatchEvent(new Event("change", { bubbles: true }));
      setter.call(carolSelect, "operator");
      carolSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });

    await act(async () => {
      resolveCarol({
        grant: { host_id: "h1", user: carol, role: "operator", created_at: "2026-01-01" },
        version: 4,
      });
      resolveMate({
        grant: { host_id: "h1", user: mate, role: "operator", created_at: "2026-01-01" },
        version: 2,
      });
    });
    expect(getCount).toBe(1);

    // Dana #1 fails 500 -> triggers slow v4 GET AND must show "internal error" immediately
    await act(async () => {
      rejectDanaFirst(new Error("internal error"));
    });
    expect(getCount).toBe(2);
    expect(el.querySelector(".auth-err")?.textContent).toContain("internal error");

    // User retries Dana while v4 GET is still pending -> retry succeeds at v5, clears error, shows operator
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")!.set!;
      setter.call(danaSelect, "operator");
      danaSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });
    expect((el.querySelector('select[aria-label="dana 角色"]') as HTMLSelectElement).value).toBe("operator");
    expect(el.querySelector(".auth-err")).toBeNull();

    // Stale v4 GET finally resolves -> discarded, and MUST NOT restore the old "internal error"
    await act(async () => {
      resolveStaleV4Get({ grants: v4AuthoritativeGrants, version: 4 });
    });
    expect((el.querySelector('select[aria-label="dana 角色"]') as HTMLSelectElement).value).toBe("operator");
    expect(el.querySelector(".auth-err")).toBeNull();
  });

  it("keeps grant sync failure error banner when member search succeeds while gap-reconcile refresh is in-flight (#4853330182)", async () => {
    const mate: UserPublic = { ...me, id: "u2", username: "mate", display_name: "Mate" };
    const carol: UserPublic = { ...me, id: "u3", username: "carol", display_name: "Carol" };
    const dana: UserPublic = { ...me, id: "u4", username: "dana", display_name: "Dana" };
    const eve: UserPublic = { ...me, id: "u5", username: "eve", display_name: "Eve" };
    const v1Grants: HostGrantView[] = [
      { host_id: "h1", user: me, role: "owner", created_at: "2026-01-01" },
      { host_id: "h1", user: mate, role: "viewer", created_at: "2026-01-01" },
      { host_id: "h1", user: carol, role: "viewer", created_at: "2026-01-01" },
      { host_id: "h1", user: dana, role: "viewer", created_at: "2026-01-01" },
    ];
    ws.stopWs();

    let getCount = 0;
    let rejectReconcile!: (err: unknown) => void;
    vi.spyOn(acp, "listGrantsWithVersion").mockImplementation(() => {
      getCount++;
      if (getCount === 1) return Promise.resolve({ grants: v1Grants, version: 1 });
      return new Promise((_resolve, reject) => {
        rejectReconcile = reject;
      });
    });

    let resolveMate!: (v: { grant: HostGrantView; version: number | null }) => void;
    let resolveCarol!: (v: { grant: HostGrantView; version: number | null }) => void;
    let rejectDana!: (err: unknown) => void;
    vi.spyOn(acp, "upsertGrantWithVersion").mockImplementation((_hostId, userId) => {
      if (userId === mate.id) return new Promise((r) => { resolveMate = r; });
      if (userId === carol.id) return new Promise((r) => { resolveCarol = r; });
      return new Promise((_r, reject) => { rejectDana = reject; });
    });

    const searchSpy = vi.spyOn(auth, "searchUser").mockResolvedValueOnce([eve]);

    const el = await mount(<HostGrantsModal host={sampleHost} onClose={() => {}} />);

    const mateSelect = el.querySelector('select[aria-label="mate 角色"]') as HTMLSelectElement;
    const carolSelect = el.querySelector('select[aria-label="carol 角色"]') as HTMLSelectElement;
    const danaSelect = el.querySelector('select[aria-label="dana 角色"]') as HTMLSelectElement;

    // Start 3 concurrent edits while WS is disconnected
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")!.set!;
      setter.call(mateSelect, "operator");
      mateSelect.dispatchEvent(new Event("change", { bubbles: true }));
      setter.call(carolSelect, "operator");
      carolSelect.dispatchEvent(new Event("change", { bubbles: true }));
      setter.call(danaSelect, "operator");
      danaSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });

    // Carol v4 and Mate v2 resolve; unexplained v3 gap is masked by in-flight Dana
    await act(async () => {
      resolveCarol({
        grant: { host_id: "h1", user: carol, role: "operator", created_at: "2026-01-01" },
        version: 4,
      });
      resolveMate({
        grant: { host_id: "h1", user: mate, role: "operator", created_at: "2026-01-01" },
        version: 2,
      });
    });
    expect(getCount).toBe(1);

    // Dana fails (500) -> exposes v3 gap -> triggers pending gap-reconcile refresh
    await act(async () => {
      rejectDana(new Error("write 500"));
    });
    expect(getCount).toBe(2);
    expect(el.querySelector(".auth-err")?.textContent).toContain("write 500");

    // While reconcile refresh is in-flight, user runs a member search that succeeds
    const searchInput = el.querySelector("input.search") as HTMLInputElement;
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
      setter.call(searchInput, "eve");
      searchInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    const searchBtn = Array.from(el.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "搜索",
    );
    expect(searchBtn).toBeTruthy();
    await act(async () => {
      searchBtn!.click();
    });
    expect(searchSpy).toHaveBeenCalledWith("eve");
    expect(el.textContent).toContain("Eve");
    // Member search must not clear the pending grant error
    expect(el.querySelector(".auth-err")?.textContent).toContain("write 500");

    // Reconcile refresh subsequently fails (500) -> grant sync failure banner MUST still be shown
    await act(async () => {
      rejectReconcile(new Error("sync 500"));
    });
    const errText = el.querySelector(".auth-err")?.textContent ?? "";
    expect(errText).toContain("write 500");
    expect(errText).toContain("同步最新授权列表失败");
    expect(errText).toContain("sync 500");
  });

  it("keeps HostGrantsModal read-only after v4 Viewer demotion and supervisor_deleted even when acpHosts still caches v3 Owner", async () => {
    const hostV3Owner: AcpHost = {
      ...sampleHost,
      id: "h-demote-grants",
      my_role: "owner",
      grant_version: 3,
      supervisor: {
        bot_user_id: "bot-demote-grants",
        username: "sup_demote_grants",
        display_name: "Demote Grants 主管",
        driver_kind: "acp_cli",
        disabled: false,
      },
    };
    const supV4Viewer = {
      bot_user_id: "bot-demote-grants",
      username: "sup_demote_grants",
      display_name: "Demote Grants 主管",
      host_id: "h-demote-grants",
      host_name: hostV3Owner.name,
      host_online: true,
      driver_kind: "acp_cli" as const,
      driver_config: {},
      trigger_policy: "owner_only" as const,
      allowed_sender_ids: [],
      notify_conv_ids: [],
      max_hop_depth: 3,
      max_parallel_workers: 3,
      profile_md: "",
      profile_version: 1,
      disabled_at: null,
      created_at: "2026-01-01",
      updated_at: "2026-01-01",
      my_role: "viewer" as const,
      grant_version: 4,
    };

    vi.spyOn(acp, "listGrantsWithVersion").mockRejectedValue(new Error("offline"));

    setState({
      ...resetSessionState(),
      me,
      acpHosts: [hostV3Owner],
      supervisors: [supV4Viewer],
    });
    setState((cur) =>
      applyAcpEvent(cur, "supervisor_deleted", {
        bot_user_id: "bot-demote-grants",
        host_id: "h-demote-grants",
      }),
    );

    const el = await mount(<HostGrantsModal host={hostV3Owner} onClose={() => {}} />);
    // Must not render Owner-only member search/add controls
    expect(el.querySelector("input.search")).toBeNull();

    // Promoting to v5 Owner restores Owner controls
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
    expect(el.querySelector("input.search")).not.toBeNull();
  });

  it("enables Owner controls in HostGrantsModal when promoted to v4 Owner even if acpHosts still caches stale v3 Viewer", async () => {
    const hostV3Viewer: AcpHost = {
      ...sampleHost,
      id: "h-promote-grants",
      my_role: "viewer",
      grant_version: 3,
      supervisor: {
        bot_user_id: "bot-promote-grants",
        username: "sup_promote_grants",
        display_name: "Promote Grants 主管",
        driver_kind: "acp_cli",
        disabled: false,
      },
    };
    const supV4Owner = {
      bot_user_id: "bot-promote-grants",
      username: "sup_promote_grants",
      display_name: "Promote Grants 主管",
      host_id: "h-promote-grants",
      host_name: hostV3Viewer.name,
      host_online: true,
      driver_kind: "acp_cli" as const,
      driver_config: {},
      trigger_policy: "owner_only" as const,
      allowed_sender_ids: [],
      notify_conv_ids: [],
      max_hop_depth: 3,
      max_parallel_workers: 3,
      profile_md: "",
      profile_version: 1,
      disabled_at: null,
      created_at: "2026-01-01",
      updated_at: "2026-01-01",
      my_role: "owner" as const,
      grant_version: 4,
    };

    vi.spyOn(acp, "listGrantsWithVersion").mockRejectedValue(new Error("offline"));

    setState({
      ...resetSessionState(),
      me,
      acpHosts: [hostV3Viewer],
      supervisors: [supV4Owner],
    });
    setState((cur) =>
      applyAcpEvent(cur, "supervisor_deleted", {
        bot_user_id: "bot-promote-grants",
        host_id: "h-promote-grants",
      }),
    );

    const el = await mount(<HostGrantsModal host={hostV3Viewer} onClose={() => {}} />);
    expect(el.querySelector("input.search")).not.toBeNull();
  });

  it("hides management controls and closes HostGrantsModal after v4 Owner promotion + cached supervisor summary when v5 host_deleted revokes access (#4853807206)", async () => {
    const hostV3Viewer: AcpHost = {
      ...sampleHost,
      id: "h-revoke-after-promote",
      my_role: "viewer",
      grant_version: 3,
      supervisor: {
        bot_user_id: "bot-revoke-after-promote",
        username: "sup_revoke_after_promote",
        display_name: "Revoke After Promote 主管",
        driver_kind: "acp_cli",
        disabled: false,
      },
    };
    const supV4Owner = {
      bot_user_id: "bot-revoke-after-promote",
      username: "sup_revoke_after_promote",
      display_name: "Revoke After Promote 主管",
      host_id: "h-revoke-after-promote",
      host_name: hostV3Viewer.name,
      host_online: true,
      driver_kind: "acp_cli" as const,
      driver_config: {},
      trigger_policy: "owner_only" as const,
      allowed_sender_ids: [],
      notify_conv_ids: [],
      max_hop_depth: 3,
      max_parallel_workers: 3,
      profile_md: "",
      profile_version: 1,
      disabled_at: null,
      created_at: "2026-01-01",
      updated_at: "2026-01-01",
      my_role: "owner" as const,
      grant_version: 4,
    };

    vi.spyOn(acp, "listGrantsWithVersion").mockRejectedValue(new Error("offline"));

    // 1. Viewer opens HostGrantsModal while host is present in s.acpHosts at v3 viewer
    setState({
      ...resetSessionState(),
      me,
      acpHosts: [hostV3Viewer],
      supervisors: [],
    });
    const onClose = vi.fn();
    const el = await mount(<HostGrantsModal host={hostV3Viewer} onClose={onClose} />);
    expect(el.querySelector('input[placeholder="搜索用户名或昵称添加成员"]')).toBeNull();
    expect(el.querySelector('select[aria-label="授予角色"]')).toBeNull();
    expect(onClose).not.toHaveBeenCalled();

    // 2. Promoted to v4 Owner and receives v4 supervisor summary cached in s.supervisors
    await act(async () => {
      setState((cur) =>
        applyAcpEvent(cur, "supervisor_upserted", {
          supervisor: supV4Owner,
        }),
      );
    });
    expect(el.querySelector('input[placeholder="搜索用户名或昵称添加成员"]')).not.toBeNull();
    expect(el.querySelector('select[aria-label="授予角色"]')).not.toBeNull();
    expect(onClose).not.toHaveBeenCalled();

    // 3. Another Owner revokes access at v5 via host_deleted
    await act(async () => {
      setState((cur) =>
        applyAcpEvent(cur, "host_deleted", {
          host_id: "h-revoke-after-promote",
          grant_version: 5,
        }),
      );
    });
    expect(el.querySelector('input[placeholder="搜索用户名或昵称添加成员"]')).toBeNull();
    expect(el.querySelector('select[aria-label="授予角色"]')).toBeNull();
    expect(onClose).toHaveBeenCalled();
  });
});
