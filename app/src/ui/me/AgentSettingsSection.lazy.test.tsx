// @vitest-environment happy-dom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { expect, it, vi } from "vitest";
import { acp, hostControlApi, supervisors } from "../../api";
import { applyAcpEvent, resetSessionState, setState } from "../../store";
import type { AcpHost, UserPublic } from "../../types";
import AgentSettingsSection from "./AgentSettingsSection";
import meStyles from "./MePanel.module.css";

const grantsChunk = vi.hoisted(() => {
  let complete!: () => void;
  const pending = new Promise<void>((resolve) => { complete = resolve; });
  return { pending, complete: () => complete() };
});

vi.mock("../supervisor/HostGrantsModal", async (original) => {
  await grantsChunk.pending;
  return original();
});

it("does not mount or fetch revoked grants when the real lazy dialog first opens, and keeps another host isolated", async () => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  const me: UserPublic = {
    id: "fixture-owner", username: "fixture", display_name: "Fixture", role: "user", last_seen_at: null,
  };
  const host = (id: string, name: string): AcpHost => ({
    id, name, os: "linux", ip: "127.0.0.1", roots: [], online: true, latency_ms: 1,
    last_seen: "2026-01-01T00:00:00Z", my_role: "owner", owner_count: 1,
    is_team: true, grant_version: 3, supervisor: null,
  });
  const a = host("a", "Alpha");
  const b = host("b", "Beta");
  const grants = vi.spyOn(acp, "listGrantsWithVersion").mockImplementation(async (hostId) => ({
    version: 3,
    grants: [{ host_id: hostId, user: me, role: "owner", created_at: "2026-01-01T00:00:00Z" }],
  }));
  vi.spyOn(supervisors, "list").mockResolvedValue([]);
  vi.spyOn(hostControlApi, "listAgents").mockResolvedValue([]);
  setState(resetSessionState());
  setState({ me, acpLoaded: true, acpHosts: [a, b] });

  const container = document.createElement("div");
  document.body.append(container);
  const root = createRoot(container);
  const grantsButton = (name: string) => {
    const button = [...container.querySelectorAll<HTMLButtonElement>(`.${meStyles["host-group-card"]} button`)].find(
      (btn) => btn.textContent?.includes("团队授权") && btn.closest(`.${meStyles["host-group-card"]}`)?.textContent?.includes(name),
    );
    expect(button).toBeDefined();
    return button!;
  };
  const removeAlpha = () => setState((s) => applyAcpEvent(s, "host_deleted", { host_id: a.id }));
  const modals = () => [...container.querySelectorAll<HTMLDialogElement>(
    'dialog[open][data-testid="host-grants-modal"]',
  )];
  try {
    await act(async () => root.render(<AgentSettingsSection />));
    await act(async () => grantsButton(a.name).click());
    expect(container.textContent).toContain("正在加载权限配置…");
    await act(async () => removeAlpha());
    await act(async () => {
      grantsChunk.complete();
      await import("../supervisor/HostGrantsModal");
    });
    expect(container.textContent).not.toContain("正在加载权限配置…");
    expect(modals()).toHaveLength(0);
    expect(grants).not.toHaveBeenCalled();

    const betaTrigger = grantsButton(b.name);
    await act(async () => {
      betaTrigger.focus();
      betaTrigger.click();
    });
    expect(modals()).toHaveLength(1);
    const [modal] = modals();
    const labelId = modal.getAttribute("aria-labelledby");
    expect(labelId).toBeTruthy();
    expect(document.getElementById(labelId!)?.textContent).toBe("团队授权 · @Beta");
    expect(modal.querySelector("input.search")).not.toBeNull();
    expect(grants.mock.calls.map(([hostId]) => hostId)).toEqual([b.id]);
    await act(async () => {
      modal.querySelector<HTMLButtonElement>('button[aria-label="关闭"]')!.focus();
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(modals()).toHaveLength(0);
    expect(document.activeElement).toBe(betaTrigger);

    await act(async () => setState((s) => applyAcpEvent(s, "host_upserted", { host: a })));
    // Warm chunk: opening and losing the host in the same render must never
    // fall back to the host snapshot captured by the clicking handler.
    await act(async () => {
      grantsButton(a.name).click();
      removeAlpha();
    });
    expect(modals()).toHaveLength(0);
    expect(grants.mock.calls.map(([hostId]) => hostId)).toEqual([b.id]);
  } finally {
    grantsChunk.complete();
    await act(async () => root.unmount());
    container.remove();
    setState(resetSessionState());
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  }
});
