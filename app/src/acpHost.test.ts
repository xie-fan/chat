// @vitest-environment happy-dom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { acp, saveSession, setServer, supervisors } from "./api";
import {
  getLocalAcpHostId,
  hydrateLocalHostState,
  isLocalAcpHost,
  isLocalSupervisorDm,
  pairLocalHost,
  setCloudControlEnabled,
  setLocalAcpHostId,
  startAcpHost,
  stopAcpHost,
  unpairLocalHost,
} from "./acpHost";
import { getState, resetSessionState, setState } from "./store";

const invokeMock = vi.fn();
const listenMock = vi.fn(async (..._args: unknown[]) => () => {});

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: (...args: unknown[]) => listenMock(...args),
}));

function setDesktop(on: boolean) {
  const w = globalThis as { __TAURI_INTERNALS__?: unknown };
  if (on) w.__TAURI_INTERNALS__ = { invoke: (...args: unknown[]) => invokeMock(...args) };
  else delete w.__TAURI_INTERNALS__;
}

beforeEach(() => {
  localStorage.clear();
  sessionStorage.clear();
  setServer("http://127.0.0.1:18080");
  setDesktop(true);
  setLocalAcpHostId(null);
  invokeMock.mockReset();
  listenMock.mockClear();
  setState(resetSessionState());
});

afterEach(() => {
  setLocalAcpHostId(null);
  setDesktop(false);
  vi.restoreAllMocks();
});

describe("Host-First acpHost bridge", () => {
  it("recognizes local host and local supervisor DM only on desktop", () => {
    setLocalAcpHostId("host-local");
    setState({
      conversations: [
        {
          id: "conv-dm",
          kind: "dm",
          name: null,
          owner_id: null,
          peer: {
            id: "bot-1",
            username: "sup_14x",
            display_name: "14X 主管",
            role: "user",
            last_seen_at: null,
            is_bot: true,
            account_kind: "supervisor",
          },
          member_count: 2,
          last_seq: 1,
          unread_count: 0,
          has_mention: false,
          last_message: null,
          created_at: "2026-12-05T10:00:00Z",
        },
      ],
      supervisors: [
        {
          bot_user_id: "bot-1",
          username: "sup_14x",
          display_name: "14X 主管",
          host_id: "host-local",
          host_name: "14X",
          host_online: true,
          my_role: "owner",
          driver_kind: "acp_cli",
          driver_config: {},
          trigger_policy: "owner_only",
          allowed_sender_ids: [],
          notify_conv_ids: [],
          profile_md: "",
          profile_version: 1,
          max_parallel_workers: 3,
          max_hop_depth: 3,
          disabled_at: null,
          created_at: "2026-12-05T10:00:00Z",
          updated_at: "2026-12-05T10:00:00Z",
        },
      ],
    });
    expect(isLocalAcpHost("host-local")).toBe(true);
    expect(isLocalAcpHost("host-remote")).toBe(false);
    expect(isLocalSupervisorDm("conv-dm")).toBe(true);

    setDesktop(false);
    expect(isLocalAcpHost("host-local")).toBe(false);
    expect(isLocalSupervisorDm("conv-dm")).toBe(false);
  });

  it("toggles cloud control directly without snapshot migration", async () => {
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "acp_host_set_cloud_control") {
        return {
          allow_all_local: false,
          cloud_control_enabled: Boolean(args?.enabled),
          approved_count: 0,
        };
      }
      if (cmd === "acp_host_pair_status") {
        return {
          paired: true,
          host_id: "host-local",
          server_url: "http://127.0.0.1:18080",
          host_name: "14X",
          online: false,
        };
      }
      return { paired: true, host_id: "host-local", server_url: "http://127.0.0.1:18080", host_name: "14X", online: true };
    });

    const off = await setCloudControlEnabled(false);
    expect(off.cloud_control_enabled).toBe(false);
    expect(invokeMock).toHaveBeenCalledWith("acp_host_set_cloud_control", { enabled: false });

    const on = await setCloudControlEnabled(true);
    expect(on.cloud_control_enabled).toBe(true);
    expect(invokeMock).toHaveBeenCalledWith("acp_host_start_embedded", undefined);
  });

  it("pairs and unpairs local host and hydrates unsynced replies only", async () => {
    vi.spyOn(acp, "pairLocal").mockResolvedValue({
      host_id: "host-1",
      host_token: "ht_secret",
      access_token: "at_secret",
      access_expires_in: 3600,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "acp_host_info") {
        return { install_id: "inst-1", name: "14X", os: "Windows", roots: ["C:\\"] };
      }
      if (cmd === "acp_host_pair_local") {
        return {
          paired: true,
          host_id: "host-1",
          server_url: "http://127.0.0.1:18080",
          host_name: "14X",
          online: true,
        };
      }
      if (cmd === "acp_host_unpair_local") {
        return { paired: false, host_id: null, server_url: null, host_name: "", online: false };
      }
      if (cmd === "host_list_pending_replies") {
        return [
          {
            id: "r1",
            conversation_id: "c1",
            source_client_msg_id: "cm1",
            reply_client_msg_id: "rc1",
            content: "pending",
            subagent_refs: [],
            status: "waiting_echo",
            attempts: 0,
            created_at: "2026-12-05T10:00:00Z",
            updated_at: "2026-12-05T10:00:00Z",
          },
          {
            id: "r2",
            conversation_id: "c1",
            source_client_msg_id: "cm2",
            reply_client_msg_id: "rc2",
            content: "already synced",
            subagent_refs: [],
            status: "synced",
            attempts: 1,
            created_at: "2026-12-05T10:00:00Z",
            updated_at: "2026-12-05T10:00:00Z",
          },
        ];
      }
      return [];
    });

    const paired = await pairLocalHost("14X");
    expect(paired.paired).toBe(true);
    expect(isLocalAcpHost("host-1")).toBe(true);

    await hydrateLocalHostState();
    expect(getState().localPendingReplies["c1"]?.map((x) => x.id)).toEqual(["r1"]);

    const unpaired = await unpairLocalHost();
    expect(unpaired.paired).toBe(false);
    expect(isLocalAcpHost("host-1")).toBe(false);
  });

  it("does not issue an independent supervisors.list() request in startAcpHost", async () => {
    const supSpy = vi.spyOn(supervisors, "list").mockResolvedValue([]);
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "acp_host_info") {
        return { install_id: "inst-1", name: "14X", os: "Windows", roots: [] };
      }
      if (cmd === "acp_host_pair_status") {
        return { paired: false, host_id: null, server_url: null, host_name: "", online: false };
      }
      if (cmd === "acp_host_local_policy") {
        return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
      }
      return [];
    });

    await startAcpHost("http://127.0.0.1:18080");
    expect(supSpy).not.toHaveBeenCalled();
  });

  it("isolates local host identity across account switches, syncs active account first, and drops stale completions", async () => {
    const userA = { id: "user-a", username: "alice", display_name: "Alice", role: "user" as const, last_seen_at: null };
    const userB = { id: "user-b", username: "bob", display_name: "Bob", role: "user" as const, last_seen_at: null };
    const srv = "http://127.0.0.1:18080";

    await saveSession({ user: userA, access_token: "jwt-a", refresh_token: "ref-a", access_expires_in: 900 });
    setState({ me: userA });

    const callOrder: string[] = [];
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      callOrder.push(cmd);
      if (cmd === "host_set_active_account") {
        if (args?.accountUserId === "user-a") {
          return { paired: true, host_id: "host-a", server_url: srv, host_name: "A-PC", online: false };
        }
        return { paired: false, host_id: null, server_url: args?.serverUrl ?? null, host_name: "", online: false };
      }
      if (cmd === "host_list_pending_replies") {
        return [{
          id: "r-a", conversation_id: "c-a", source_client_msg_id: "cm-a", reply_client_msg_id: "rc-a",
          content: "pending for A", subagent_refs: [], status: "ready", attempts: 0,
          created_at: "2026-12-30T00:00:00Z", updated_at: "2026-12-30T00:00:00Z",
        }];
      }
      if (cmd === "acp_host_local_policy") {
        return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
      }
      if (cmd === "acp_host_start_embedded") {
        return { paired: true, host_id: "host-a", server_url: srv, host_name: "A-PC", online: true };
      }
      return undefined;
    });

    await startAcpHost(srv, userA.id);
    expect(callOrder[0]).toBe("host_set_active_account");
    expect(invokeMock).toHaveBeenCalledWith("host_set_active_account", {
      serverUrl: srv,
      accountUserId: "user-a",
      accessToken: "jwt-a",
    });
    expect(isLocalAcpHost("host-a")).toBe(true);
    expect(getState().localPendingReplies["c-a"]?.map((x) => x.id)).toEqual(["r-a"]);

    // Switching to User B immediately hides User A's local host and clears pending replies
    await stopAcpHost({ keepPaired: true });
    expect(isLocalAcpHost("host-a")).toBe(false);
    expect(getState().localPendingReplies).toEqual({});
    expect(invokeMock).toHaveBeenCalledWith("host_set_active_account", {
      serverUrl: null,
      accountUserId: null,
      accessToken: null,
    });

    await saveSession({ user: userB, access_token: "jwt-b", refresh_token: "ref-b", access_expires_in: 900 });
    setState({ me: userB });
    expect(getLocalAcpHostId()).toBeNull();
    expect(isLocalAcpHost("host-a")).toBe(false);

    // Late startAcpHost response from an earlier session must not hijack User B's local host
    let resolveSlowA!: (v: unknown) => void;
    const slowA = new Promise((resolve) => { resolveSlowA = resolve; });
    invokeMock.mockReset().mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "host_set_active_account") {
        if (args?.accountUserId === "user-a") return slowA;
        return { paired: false, host_id: null, server_url: srv, host_name: "", online: false };
      }
      return undefined;
    });
    const staleStart = startAcpHost(srv, userA.id);
    const activeStart = startAcpHost(srv, userB.id);
    resolveSlowA({ paired: true, host_id: "host-a", server_url: srv, host_name: "A-PC", online: true });
    await Promise.all([staleStart, activeStart]);
    expect(getLocalAcpHostId()).toBeNull();
    expect(isLocalAcpHost("host-a")).toBe(false);
  });

  it("refuses pairStatus fallback when setActiveAccount fails on login and never starts previous user's host", async () => {
    const userB = { id: "user-b", username: "bob", display_name: "Bob", role: "user" as const, last_seen_at: null };
    const srv = "http://127.0.0.1:18080";
    await saveSession({ user: userB, access_token: "jwt-b", refresh_token: "ref-b", access_expires_in: 900 });
    setState({ me: userB });
    setLocalAcpHostId("host-stale-b", userB.id);

    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "host_set_active_account") {
        throw new Error("active account sync rejected");
      }
      if (cmd === "acp_host_pair_status") {
        // Simulates old User A's paired host still present on the same server
        return { paired: true, host_id: "host-old-user-a", server_url: srv, host_name: "A-PC", online: false };
      }
      if (cmd === "acp_host_local_policy") {
        return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
      }
      if (cmd === "acp_host_set_cloud_control") {
        return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
      }
      return undefined;
    });

    await startAcpHost(srv, userB.id);
    expect(invokeMock).toHaveBeenCalledWith("host_set_active_account", {
      serverUrl: srv,
      accountUserId: "user-b",
      accessToken: "jwt-b",
    });
    expect(invokeMock).not.toHaveBeenCalledWith("acp_host_pair_status", undefined);
    expect(invokeMock).not.toHaveBeenCalledWith("acp_host_start_embedded", undefined);
    expect(invokeMock).not.toHaveBeenCalledWith("host_list_pending_replies", { conversationId: null });
    expect(getLocalAcpHostId()).toBeNull();
    expect(isLocalAcpHost("host-old-user-a")).toBe(false);
    expect(isLocalAcpHost("host-stale-b")).toBe(false);

    // Toggling cloud control while active account is unconfirmed must not start old host either
    await setCloudControlEnabled(true);
    expect(invokeMock).not.toHaveBeenCalledWith("acp_host_start_embedded", undefined);
  });

  it("discards stale hydrateLocalHostState responses after stopAcpHost or newer hydrate within the same session", async () => {
    const userA = { id: "user-a", username: "alice", display_name: "Alice", role: "user" as const, last_seen_at: null };
    const srv = "http://127.0.0.1:18080";
    await saveSession({ user: userA, access_token: "jwt-a", refresh_token: "ref-a", access_expires_in: 900 });
    setState({ me: userA });
    setLocalAcpHostId("host-a", userA.id);

    let resolveFirstHydrate!: (rows: unknown[]) => void;
    let hydrateCalls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "host_list_pending_replies") {
        hydrateCalls++;
        if (hydrateCalls === 1) {
          return new Promise((resolve) => { resolveFirstHydrate = resolve; });
        }
        return [];
      }
      return undefined;
    });

    // Stale first hydrate resolves AFTER a newer hydrate finished -> newer result wins
    const slowHydrate = hydrateLocalHostState();
    const freshHydrate = hydrateLocalHostState();
    await freshHydrate;
    resolveFirstHydrate([{
      id: "stale-r1", conversation_id: "c1", source_client_msg_id: "cm1", reply_client_msg_id: "rc1",
      content: "stale", subagent_refs: [], status: "ready", attempts: 0,
      created_at: "2026-12-30T00:00:00Z", updated_at: "2026-12-30T00:00:00Z",
    }]);
    await slowHydrate;
    expect(getState().localPendingReplies).toEqual({});

    // In-flight hydrate resolves AFTER stopAcpHost() (even before session() bumps) -> must be ignored
    let resolveBeforeLogout!: (rows: unknown[]) => void;
    let markInvoked!: () => void;
    const invoked = new Promise<void>((resolve) => { markInvoked = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "host_list_pending_replies") {
        markInvoked();
        return new Promise((resolve) => { resolveBeforeLogout = resolve; });
      }
      return undefined;
    });
    const pendingBeforeStop = hydrateLocalHostState();
    await invoked;
    const stopDone = stopAcpHost({ keepPaired: true });
    resolveBeforeLogout([{
      id: "leaked-r2", conversation_id: "c2", source_client_msg_id: "cm2", reply_client_msg_id: "rc2",
      content: "must not leak", subagent_refs: [], status: "ready", attempts: 0,
      created_at: "2026-12-30T00:00:00Z", updated_at: "2026-12-30T00:00:00Z",
    }]);
    await Promise.all([pendingBeforeStop, stopDone]);
    expect(getState().localPendingReplies).toEqual({});
    expect(getLocalAcpHostId()).toBeNull();
  });

  it("serializes setCloudControlEnabled(false) against startAcpHost so stale disable never clears User B startedIdentity or drops host_status events", async () => {
    const userA = { id: "user-a", username: "alice", display_name: "Alice", role: "user" as const, last_seen_at: null };
    const userB = { id: "user-b", username: "bob", display_name: "Bob", role: "user" as const, last_seen_at: null };
    const srv = "http://127.0.0.1:18080";

    await stopAcpHost({ keepPaired: true });
    await saveSession({ user: userA, access_token: "jwt-a", refresh_token: "ref-a", access_expires_in: 900 });
    setState({ me: userA });

    let eventHandler: ((ev: { payload: unknown }) => void) | null = null;
    listenMock.mockImplementation(async (_event, cb) => {
      eventHandler = cb as (ev: { payload: unknown }) => void;
      return () => {
        eventHandler = null;
      };
    });

    let resolveDisable!: (v: unknown) => void;
    const disablePending = new Promise((resolve) => {
      resolveDisable = resolve;
    });
    let markDisableInvoked!: () => void;
    const disableInvoked = new Promise<void>((resolve) => {
      markDisableInvoked = resolve;
    });
    const order: string[] = [];

    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      order.push(cmd);
      if (cmd === "acp_host_set_cloud_control") {
        markDisableInvoked();
        return disablePending;
      }
      if (cmd === "host_set_active_account") {
        if (args?.accountUserId === "user-b") {
          return { paired: true, host_id: "host-b", server_url: srv, host_name: "B-PC", online: false };
        }
        return { paired: false, host_id: null, server_url: srv, host_name: "", online: false };
      }
      if (cmd === "host_list_pending_replies") {
        return [];
      }
      if (cmd === "acp_host_local_policy") {
        return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
      }
      if (cmd === "acp_host_start_embedded") {
        return { paired: true, host_id: "host-b", server_url: srv, host_name: "B-PC", online: true };
      }
      return undefined;
    });

    const disablePromise = setCloudControlEnabled(false);
    await disableInvoked;

    await saveSession({ user: userB, access_token: "jwt-b", refresh_token: "ref-b", access_expires_in: 900 });
    setState({
      me: userB,
      acpHosts: [
        {
          id: "host-b",
          name: "B-PC",
          os: "Windows",
          ip: "127.0.0.1",
          roots: [],
          online: false,
          latency_ms: 0,
          last_seen: "2026-12-30T00:00:00Z",
          my_role: "owner",
        },
      ],
    });

    const startPromise = startAcpHost(srv, userB.id);
    // Serialization via enqueueLifecycle: User B's host_set_active_account must not run until disable completes.
    await Promise.resolve();
    await Promise.resolve();
    expect(order).toEqual(["acp_host_set_cloud_control"]);

    resolveDisable({ allow_all_local: false, cloud_control_enabled: false, approved_count: 0 });
    await Promise.all([disablePromise, startPromise]);

    expect(order).toContain("host_set_active_account");
    expect(isLocalAcpHost("host-b")).toBe(true);
    expect(eventHandler).not.toBeNull();
    eventHandler!({ payload: { type: "host_status", online: true, host_id: "host-b" } });
    expect(getState().acpHosts[0]?.online).toBe(true);

    await stopAcpHost({ keepPaired: true });
  });

  it("pre-arms startedIdentity and host event listener before startEmbedded in setCloudControlEnabled(true)", async () => {
    const userB = { id: "user-b", username: "bob", display_name: "Bob", role: "user" as const, last_seen_at: null };
    const srv = "http://127.0.0.1:18080";

    await stopAcpHost({ keepPaired: true });
    await saveSession({ user: userB, access_token: "jwt-b", refresh_token: "ref-b", access_expires_in: 900 });
    setState({
      me: userB,
      acpHosts: [
        {
          id: "host-b",
          name: "B-PC",
          os: "Windows",
          ip: "127.0.0.1",
          roots: [],
          online: false,
          latency_ms: 0,
          last_seen: "2026-12-30T00:00:00Z",
          my_role: "owner",
        },
      ],
    });
    setLocalAcpHostId("host-b", userB.id);

    let eventHandler: ((ev: { payload: unknown }) => void) | null = null;
    listenMock.mockImplementation(async (_event, cb) => {
      eventHandler = cb as (ev: { payload: unknown }) => void;
      return () => {
        eventHandler = null;
      };
    });

    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "acp_host_set_cloud_control") {
        return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
      }
      if (cmd === "acp_host_pair_status") {
        return { paired: true, host_id: "host-b", server_url: srv, host_name: "B-PC", online: false };
      }
      if (cmd === "acp_host_start_embedded") {
        // Emit host_status synchronously inside startEmbedded before it resolves.
        eventHandler?.({ payload: { type: "host_status", online: true, host_id: "host-b" } });
        return { paired: true, host_id: "host-b", server_url: srv, host_name: "B-PC", online: true };
      }
      return undefined;
    });

    const policy = await setCloudControlEnabled(true);
    expect(policy.cloud_control_enabled).toBe(true);
    expect(getState().acpHosts[0]?.online).toBe(true);

    await stopAcpHost({ keepPaired: true });
  });
});
