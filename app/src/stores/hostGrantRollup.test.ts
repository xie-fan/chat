import { afterEach, beforeEach, describe, expect, it } from "vitest";
import {
  applyAcpEvent,
  applyLocalHostEvent,
  applySubagentStreamEvent,
  getState,
  resetSessionState,
  setState,
} from "../store";
import type { AcpHost, HostGrantView, SubagentRunView, UserPublic } from "../types";

const now = "2026-12-01T00:00:00Z";
const host: AcpHost = {
  id: "host-remote",
  name: "Fixture host",
  os: "linux",
  ip: "",
  roots: [],
  online: true,
  latency_ms: 0,
  last_seen: now,
};
const me: UserPublic = {
  id: "me",
  username: "me",
  display_name: "Me",
  role: "user",
  last_seen_at: null,
};
const grant: HostGrantView = {
  host_id: host.id,
  user: me,
  role: "owner",
  created_at: now,
};

describe("Zustand host grant and runtime state integration", () => {
  beforeEach(() => resetSessionState());
  afterEach(() => { resetSessionState(); });

  it("pairs a versioned grant list, removes only its list version on HTTP refresh, and drops host metadata on deletion", () => {
    setState({ me, acpHosts: [host] });
    setState((s) => applyAcpEvent(s, "host_grants_updated", {
      host_id: host.id,
      grants: [grant],
      version: 3,
    }));
    expect(getState().hostGrantVersions).toEqual({ [host.id]: 3 });
    expect(getState().hostConfirmedRoles).toEqual({ [host.id]: { version: 3, role: "owner" } });

    // The independently fetched HTTP list doesn't carry a revision.
    setState({ hostGrants: { [host.id]: [{ ...grant }] } });
    expect(getState().hostGrantVersions).toEqual({});
    expect(getState().hostConfirmedRoles).toEqual({ [host.id]: { version: 3, role: "owner" } });

    setState((s) => applyAcpEvent(s, "host_deleted", { host_id: host.id }));
    expect(getState().hostGrants).toEqual({});
    expect(getState().hostConfirmedRoles).toEqual({});
    expect(getState().acpHosts).toEqual([]);
  });

  it("records source host without rolling back a completed run when an older normal update arrives", () => {
    const completed: SubagentRunView = {
      id: "run-1",
      conversation_id: "conv-1",
      identity_name: "",
      project_name: "",
      agent_name: "",
      preset: "",
      cwd: "",
      mode: "read",
      use_worktree: false,
      title: "Review mock",
      prompt: "",
      model: "",
      thinking_requested: "",
      thinking_actual: "",
      status: "completed",
      status_rev: 3,
      started_at: now,
      updated_at: now,
    };
    setState({ subagentRuns: [completed] });
    const earlier = { ...completed, status: "running" as const, status_rev: 2 };
    setState((s) => applySubagentStreamEvent(s, completed.id, { run: earlier }, "upstream-host"));
    expect(getState().subagentRuns).toEqual([completed]);
    expect(getState().subagentRunHosts).toEqual({ [completed.id]: "upstream-host" });

    setState((s) => applyLocalHostEvent(s, {
      type: "subagent_upserted",
      run: { ...completed, id: "run-local" },
    }, "local-host"));
    expect(getState().subagentRunHosts).toEqual({
      [completed.id]: "upstream-host",
      "run-local": "local-host",
    });
    resetSessionState();
    expect(getState().subagentRunHosts).toEqual({});
  });
});
