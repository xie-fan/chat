// @vitest-environment happy-dom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { acp, setServer, supervisors } from "./api";
import {
  hydrateLocalHostState,
  isLocalAcpHost,
  isLocalSupervisorDm,
  pairLocalHost,
  setCloudControlEnabled,
  setLocalAcpHostId,
  startAcpHost,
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
});
