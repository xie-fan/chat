// @vitest-environment happy-dom
import supervisorStyles from "../supervisor/supervisor.module.css";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { acp, convs, hostControlApi, saveSession, supervisors } from "../../api";
import * as acpHost from "../../acpHost";
import { hostBridge } from "../../hostBridge";
import { applyLocalHostEvent, getState, resetSessionState, resolveEffectiveHostRole, setState } from "../../store";
import type { AcpHost, ConversationView, MessageView, SupervisorApprovalView, SupervisorView, UserPublic } from "../../types";
import { refreshAcpBootstrap } from "../../ws";
import ChatView from "./ChatView";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const me: UserPublic = {
  id: "u1",
  username: "alice",
  display_name: "Alice",
  role: "user",
  last_seen_at: null,
};

const supPeer: UserPublic = {
  id: "sup-bot-1",
  username: "sup_mac",
  display_name: "Mac 主管",
  role: "user",
  last_seen_at: null,
  is_bot: true,
  account_kind: "supervisor",
};

const supConv: ConversationView = {
  id: "conv-sup-dm",
  kind: "dm",
  peer: supPeer,
  name: null,
  owner_id: null,
  member_count: 2,
  last_seq: 0,
  unread_count: 0,
  has_mention: false,
  last_message: null,
  created_at: "2026-01-01T00:00:00Z",
};

const supView: SupervisorView = {
  bot_user_id: "sup-bot-1",
  username: "sup_mac",
  display_name: "Mac 主管",
  host_id: "host-1",
  host_name: "MacBook",
  host_online: true,
  my_role: "owner",
  driver_kind: "acp_cli",
  driver_config: {},
  trigger_policy: "owner_only",
  allowed_sender_ids: [],
  notify_conv_ids: [],
  profile_md: "",
  profile_version: 1,
  max_parallel_workers: 2,
  max_hop_depth: 2,
  disabled_at: null,
  created_at: "2026-01-01T00:00:00Z",
  updated_at: "2026-01-01T00:00:00Z",
};

const authorizedHost: AcpHost = {
  id: "host-1",
  name: "MacBook",
  os: "macos",
  ip: "127.0.0.1",
  roots: ["/workspace"],
  online: true,
  latency_ms: 12,
  last_seen: "2026-01-01T00:00:00Z",
  my_role: "owner",
  supervisor: {
    bot_user_id: supView.bot_user_id,
    username: supView.username,
    display_name: supView.display_name,
    driver_kind: supView.driver_kind,
    disabled: false,
  },
};

let root: Root | null = null;
let container: HTMLDivElement | null = null;

beforeEach(() => {
  localStorage.clear();
  sessionStorage.clear();
  setState(resetSessionState());
  saveSession({ user: me, access_token: "a", refresh_token: "r", access_expires_in: 900 });
  vi.stubGlobal("fetch", vi.fn(async () => Response.json({})));
  vi.spyOn(convs, "pins").mockResolvedValue([]);
  vi.spyOn(supervisors, "listSubagents").mockResolvedValue({ host_online: true, runs: [] });
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(async () => {
  if (root) {
    await act(async () => root!.unmount());
    root = null;
  }
  container?.remove();
  container = null;
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("ChatView supervisor DM config button on Web/Android", () => {
  it("loads acp.bootstrap on demand when acpLoaded is false and renders the supervisor config button", async () => {
    const acpSpy = vi.spyOn(acp, "bootstrap").mockResolvedValue({
      settings: { default_permission: "ask" },
      hosts: [authorizedHost],
      agents: [],
      workspaces: [],
      sessions: [],
    });

    setState({
      me,
      conversations: [supConv],
      activeConv: supConv.id,
      supervisors: [supView],
      acpHosts: [],
      acpLoaded: false,
      historyLoaded: { [supConv.id]: true },
      messages: { [supConv.id]: [] },
    });

    await act(async () => {
      root!.render(<ChatView />);
    });

    expect(acpSpy).toHaveBeenCalledTimes(1);
    expect(acpSpy).toHaveBeenCalledWith({ includeTurns: false });
    expect(getState().acpLoaded).toBe(true);
    expect(getState().acpHosts.map((h) => h.id)).toEqual(["host-1"]);

    const btn = container!.querySelector('[data-testid="chat-supervisor-config-btn"]');
    expect(btn).not.toBeNull();
    expect(btn?.getAttribute("title")).toBe("内置 Agent 配置");
  });

  it("loads acp.bootstrap on demand when acpLoaded is already true with only host h1 and user opens supervisor B on host h2", async () => {
    const supPeerB: UserPublic = {
      id: "sup-bot-2",
      username: "sup_linux",
      display_name: "Linux 主管",
      role: "user",
      last_seen_at: null,
      is_bot: true,
      account_kind: "supervisor",
    };
    const supConvB: ConversationView = {
      ...supConv,
      id: "conv-sup-dm-b",
      peer: supPeerB,
    };
    const supViewB: SupervisorView = {
      ...supView,
      bot_user_id: "sup-bot-2",
      username: "sup_linux",
      display_name: "Linux 主管",
      host_id: "host-2",
      host_name: "LinuxBox",
    };
    const authorizedHostB: AcpHost = {
      ...authorizedHost,
      id: "host-2",
      name: "LinuxBox",
      os: "linux",
      supervisor: {
        bot_user_id: supViewB.bot_user_id,
        username: supViewB.username,
        display_name: supViewB.display_name,
        driver_kind: supViewB.driver_kind,
        disabled: false,
      },
    };

    const acpSpy = vi.spyOn(acp, "bootstrap").mockResolvedValue({
      settings: { default_permission: "ask" },
      hosts: [authorizedHost, authorizedHostB],
      agents: [],
      workspaces: [],
      sessions: [],
    });

    setState({
      me,
      conversations: [supConv, supConvB],
      activeConv: supConvB.id,
      supervisors: [supView, supViewB],
      acpHosts: [authorizedHost],
      acpLoaded: true,
      wsReady: true,
      historyLoaded: { [supConvB.id]: true },
      messages: { [supConvB.id]: [] },
    });

    await act(async () => {
      root!.render(<ChatView />);
    });

    expect(acpSpy).toHaveBeenCalledTimes(1);
    expect(acpSpy).toHaveBeenCalledWith({ includeTurns: false });
    expect(getState().acpHosts.map((h) => h.id)).toEqual(["host-1", "host-2"]);

    const btn = container!.querySelector('[data-testid="chat-supervisor-config-btn"]');
    expect(btn).not.toBeNull();
    expect(btn?.getAttribute("title")).toBe("内置 Agent 配置");
  });

  it("does not infinitely retry acp.bootstrap when a supervisor host remains absent, and retries once after reconnect", async () => {
    const supPeerB: UserPublic = {
      id: "sup-bot-2",
      username: "sup_linux",
      display_name: "Linux 主管",
      role: "user",
      last_seen_at: null,
      is_bot: true,
      account_kind: "supervisor",
    };
    const supConvB: ConversationView = {
      ...supConv,
      id: "conv-sup-dm-b",
      peer: supPeerB,
    };
    const supViewB: SupervisorView = {
      ...supView,
      bot_user_id: "sup-bot-2",
      username: "sup_linux",
      display_name: "Linux 主管",
      host_id: "host-2",
      host_name: "LinuxBox",
    };
    const authorizedHostB: AcpHost = {
      ...authorizedHost,
      id: "host-2",
      name: "LinuxBox",
      os: "linux",
      supervisor: {
        bot_user_id: supViewB.bot_user_id,
        username: supViewB.username,
        display_name: supViewB.display_name,
        driver_kind: supViewB.driver_kind,
        disabled: false,
      },
    };

    const acpSpy = vi
      .spyOn(acp, "bootstrap")
      .mockResolvedValueOnce({
        settings: { default_permission: "ask" },
        hosts: [authorizedHost],
        agents: [],
        workspaces: [],
        sessions: [],
      })
      .mockResolvedValueOnce({
        settings: { default_permission: "ask" },
        hosts: [authorizedHost, authorizedHostB],
        agents: [],
        workspaces: [],
        sessions: [],
      });

    setState({
      me,
      conversations: [supConv, supConvB],
      activeConv: supConvB.id,
      supervisors: [supView, supViewB],
      acpHosts: [authorizedHost],
      acpLoaded: true,
      wsReady: true,
      historyLoaded: { [supConv.id]: true, [supConvB.id]: true },
      messages: { [supConv.id]: [], [supConvB.id]: [] },
    });

    await act(async () => {
      root!.render(<ChatView />);
    });
    expect(acpSpy).toHaveBeenCalledTimes(1);
    expect(container!.querySelector('[data-testid="chat-supervisor-config-btn"]')).toBeNull();

    // Switching away and back within the same connected session does not retry the same missing host
    await act(async () => {
      setState({ activeConv: supConv.id });
    });
    await act(async () => {
      setState({ activeConv: supConvB.id });
    });
    expect(acpSpy).toHaveBeenCalledTimes(1);

    // After WS disconnects and reconnects, missing host can be fetched again
    await act(async () => {
      setState({ wsReady: false });
    });
    await act(async () => {
      setState({ wsReady: true });
    });
    expect(acpSpy).toHaveBeenCalledTimes(2);
    expect(container!.querySelector('[data-testid="chat-supervisor-config-btn"]')).not.toBeNull();
  });

  it("retries on-demand acp.bootstrap on reopen after an HTTP 500 failure on the same WS connection", async () => {
    const normalPeer: UserPublic = {
      id: "u2",
      username: "bob",
      display_name: "Bob",
      role: "user",
      last_seen_at: null,
    };
    const normalConv: ConversationView = {
      ...supConv,
      id: "conv-normal-dm",
      peer: normalPeer,
    };

    const acpSpy = vi
      .spyOn(acp, "bootstrap")
      .mockRejectedValueOnce(new Error("HTTP 500"))
      .mockResolvedValueOnce({
        settings: { default_permission: "ask" },
        hosts: [authorizedHost],
        agents: [],
        workspaces: [],
        sessions: [],
      });

    setState({
      me,
      conversations: [supConv, normalConv],
      activeConv: supConv.id,
      supervisors: [supView],
      acpHosts: [],
      acpLoaded: false,
      wsReady: true,
      historyLoaded: { [supConv.id]: true, [normalConv.id]: true },
      messages: { [supConv.id]: [], [normalConv.id]: [] },
    });

    await act(async () => {
      root!.render(<ChatView />);
    });
    expect(acpSpy).toHaveBeenCalledTimes(1);
    expect(container!.querySelector('[data-testid="chat-supervisor-config-btn"]')).toBeNull();

    // Switch to a normal conversation and back on the same WS connection -> retries and succeeds
    await act(async () => {
      setState({ activeConv: normalConv.id });
    });
    await act(async () => {
      setState({ activeConv: supConv.id });
    });

    expect(acpSpy).toHaveBeenCalledTimes(2);
    expect(getState().acpHosts.map((h) => h.id)).toEqual(["host-1"]);
    const btn = container!.querySelector('[data-testid="chat-supervisor-config-btn"]');
    expect(btn).not.toBeNull();
    expect(btn?.getAttribute("title")).toBe("内置 Agent 配置");
  });

  it("ignores delayed out-of-order acp.bootstrap responses so a newer snapshot is not overwritten", async () => {
    const supPeerB: UserPublic = {
      id: "sup-bot-2",
      username: "sup_linux",
      display_name: "Linux 主管",
      role: "user",
      last_seen_at: null,
      is_bot: true,
      account_kind: "supervisor",
    };
    const supConvB: ConversationView = {
      ...supConv,
      id: "conv-sup-dm-b",
      peer: supPeerB,
    };
    const supViewB: SupervisorView = {
      ...supView,
      bot_user_id: "sup-bot-2",
      username: "sup_linux",
      display_name: "Linux 主管",
      host_id: "host-2",
      host_name: "LinuxBox",
    };
    const authorizedHostB: AcpHost = {
      ...authorizedHost,
      id: "host-2",
      name: "LinuxBox",
      os: "linux",
      supervisor: {
        bot_user_id: supViewB.bot_user_id,
        username: supViewB.username,
        display_name: supViewB.display_name,
        driver_kind: supViewB.driver_kind,
        disabled: false,
      },
    };

    let resolveReq1!: (val: {
      settings: { default_permission: "ask" };
      hosts: AcpHost[];
      agents: [];
      workspaces: [];
      sessions: [];
    }) => void;
    let resolveReq2!: (val: {
      settings: { default_permission: "ask" };
      hosts: AcpHost[];
      agents: [];
      workspaces: [];
      sessions: [];
    }) => void;

    const acpSpy = vi
      .spyOn(acp, "bootstrap")
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveReq1 = resolve;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveReq2 = resolve;
          }),
      );

    setState({
      me,
      conversations: [supConv, supConvB],
      activeConv: supConv.id,
      supervisors: [supView, supViewB],
      acpHosts: [],
      acpLoaded: false,
      wsReady: true,
      historyLoaded: { [supConv.id]: true, [supConvB.id]: true },
      messages: { [supConv.id]: [], [supConvB.id]: [] },
    });

    // 1. Open supervisor A (host-1) -> triggers request #1 (delayed)
    await act(async () => {
      root!.render(<ChatView />);
    });
    expect(acpSpy).toHaveBeenCalledTimes(1);

    // 2. Switch to supervisor B (host-2) -> triggers request #2
    await act(async () => {
      setState({ activeConv: supConvB.id });
    });
    expect(acpSpy).toHaveBeenCalledTimes(2);

    // 3. Request #2 resolves first with both host-1 and host-2
    await act(async () => {
      resolveReq2({
        settings: { default_permission: "ask" },
        hosts: [authorizedHost, authorizedHostB],
        agents: [],
        workspaces: [],
        sessions: [],
      });
    });
    expect(getState().acpHosts.map((h) => h.id)).toEqual(["host-1", "host-2"]);
    expect(container!.querySelector('[data-testid="chat-supervisor-config-btn"]')).not.toBeNull();

    // 4. Delayed request #1 resolves later with only host-1 -> must be ignored
    await act(async () => {
      resolveReq1({
        settings: { default_permission: "ask" },
        hosts: [authorizedHost],
        agents: [],
        workspaces: [],
        sessions: [],
      });
    });
    expect(getState().acpHosts.map((h) => h.id)).toEqual(["host-1", "host-2"]);
    const btn = container!.querySelector('[data-testid="chat-supervisor-config-btn"]');
    expect(btn).not.toBeNull();
    expect(btn?.getAttribute("title")).toBe("内置 Agent 配置");
  });

  it("discards pre-reconnect in-flight acp.bootstrap resolving with empty hosts after reconnect so reopening supervisor DM fetches again", async () => {
    const normalPeer: UserPublic = {
      id: "u2",
      username: "bob",
      display_name: "Bob",
      role: "user",
      last_seen_at: null,
    };
    const normalConv: ConversationView = {
      ...supConv,
      id: "conv-normal-dm",
      peer: normalPeer,
    };

    let resolveReq1!: (val: {
      settings: { default_permission: "ask" };
      hosts: AcpHost[];
      agents: [];
      workspaces: [];
      sessions: [];
    }) => void;

    const acpSpy = vi
      .spyOn(acp, "bootstrap")
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveReq1 = resolve;
          }),
      )
      .mockResolvedValueOnce({
        settings: { default_permission: "ask" },
        hosts: [authorizedHost],
        agents: [],
        workspaces: [],
        sessions: [],
      });

    setState({
      me,
      conversations: [supConv, normalConv],
      activeConv: supConv.id,
      supervisors: [supView],
      acpHosts: [],
      acpLoaded: false,
      wsReady: true,
      historyLoaded: { [supConv.id]: true, [normalConv.id]: true },
      messages: { [supConv.id]: [], [normalConv.id]: [] },
    });

    // 1. Open supervisor DM -> request #1 is in flight
    await act(async () => {
      root!.render(<ChatView />);
    });
    expect(acpSpy).toHaveBeenCalledTimes(1);

    // 2. Switch to normal conversation while request #1 is still in flight
    await act(async () => {
      setState({ activeConv: normalConv.id });
    });

    // 3. WS disconnects and reconnects (wsReady: false -> true)
    await act(async () => {
      setState({ wsReady: false });
    });
    await act(async () => {
      setState({ wsReady: true });
    });

    // 4. Pre-reconnect request #1 resolves with empty hosts -> must be discarded (must NOT populate resolvedMissing)
    await act(async () => {
      resolveReq1({
        settings: { default_permission: "ask" },
        hosts: [],
        agents: [],
        workspaces: [],
        sessions: [],
      });
    });

    // 5. Switch back to supervisor DM -> request #2 must fire and render the supervisor config button
    await act(async () => {
      setState({ activeConv: supConv.id });
    });
    expect(acpSpy).toHaveBeenCalledTimes(2);
    expect(getState().acpHosts.map((h) => h.id)).toEqual(["host-1"]);
    const btn = container!.querySelector('[data-testid="chat-supervisor-config-btn"]');
    expect(btn).not.toBeNull();
    expect(btn?.getAttribute("title")).toBe("内置 Agent 配置");
  });

  it("shares monotonic ACP generation between ws.ts refreshAcpBootstrap and ChatView on-demand acp.bootstrap", async () => {
    const supPeerB: UserPublic = {
      id: "sup-bot-2",
      username: "sup_linux",
      display_name: "Linux 主管",
      role: "user",
      last_seen_at: null,
      is_bot: true,
      account_kind: "supervisor",
    };
    const supConvB: ConversationView = {
      ...supConv,
      id: "conv-sup-dm-b",
      peer: supPeerB,
    };
    const supViewB: SupervisorView = {
      ...supView,
      bot_user_id: "sup-bot-2",
      username: "sup_linux",
      display_name: "Linux 主管",
      host_id: "host-2",
      host_name: "LinuxBox",
    };
    const authorizedHostB: AcpHost = {
      ...authorizedHost,
      id: "host-2",
      name: "LinuxBox",
      os: "linux",
      supervisor: {
        bot_user_id: supViewB.bot_user_id,
        username: supViewB.username,
        display_name: supViewB.display_name,
        driver_kind: supViewB.driver_kind,
        disabled: false,
      },
    };

    let resolveChatViewReq!: (val: {
      settings: { default_permission: "ask" };
      hosts: AcpHost[];
      agents: [];
      workspaces: [];
      sessions: [];
    }) => void;
    let resolveWsReq!: (val: {
      settings: { default_permission: "ask" };
      hosts: AcpHost[];
      agents: [];
      workspaces: [];
      sessions: [];
    }) => void;

    const acpSpy = vi
      .spyOn(acp, "bootstrap")
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveChatViewReq = resolve;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveWsReq = resolve;
          }),
      );

    setState({
      me,
      conversations: [supConv, supConvB],
      activeConv: supConv.id,
      supervisors: [supView, supViewB],
      acpHosts: [],
      acpLoaded: false,
      wsReady: true,
      historyLoaded: { [supConv.id]: true, [supConvB.id]: true },
      messages: { [supConv.id]: [], [supConvB.id]: [] },
    });

    // 1. ChatView starts on-demand acp.bootstrap (#1, delayed)
    await act(async () => {
      root!.render(<ChatView />);
    });
    expect(acpSpy).toHaveBeenCalledTimes(1);

    // 2. ws.ts starts a newer refreshAcpBootstrap (#2) and resolves first with [host-1, host-2]
    const wsRefreshP = refreshAcpBootstrap();
    expect(acpSpy).toHaveBeenCalledTimes(2);
    await act(async () => {
      resolveWsReq({
        settings: { default_permission: "ask" },
        hosts: [authorizedHost, authorizedHostB],
        agents: [],
        workspaces: [],
        sessions: [],
      });
      const res = await wsRefreshP;
      expect(res.applied).toBe(true);
    });
    expect(getState().acpHosts.map((h) => h.id)).toEqual(["host-1", "host-2"]);

    // 3. Delayed earlier ChatView request (#1) resolves later with only [host-1] -> must NOT overwrite #2
    await act(async () => {
      resolveChatViewReq({
        settings: { default_permission: "ask" },
        hosts: [authorizedHost],
        agents: [],
        workspaces: [],
        sessions: [],
      });
    });
    expect(getState().acpHosts.map((h) => h.id)).toEqual(["host-1", "host-2"]);

    // Switching to supervisor B still shows config button because host-2 was preserved
    await act(async () => {
      setState({ activeConv: supConvB.id });
    });
    const btn = container!.querySelector('[data-testid="chat-supervisor-config-btn"]');
    expect(btn).not.toBeNull();
    expect(btn?.getAttribute("title")).toBe("内置 Agent 配置");
  });
});
