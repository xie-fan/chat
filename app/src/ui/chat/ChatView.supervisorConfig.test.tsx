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

describe("ChatView approval arbitration on the local host", () => {
  const approval: SupervisorApprovalView = {
    id: "9b99a1ec-f957-47bc-b57b-fb2a5786ca43", host_id: supView.host_id, conversation_id: supConv.id, message_id: "msg",
    identity_name: "Agent", project_name: "demo", tool_kind: "exec", tool_title: "test",
    command_preview: "pnpm test", status: "pending", created_at: supConv.created_at, can_operate: true,
  };
  const localId = "2096363a-9861-43a9-aab2-a5c4807deff1";
  const hostApproval: SupervisorApprovalView = {
    ...approval, id: localId, local_id: localId, message_id: null, server_approval_id: null,
  };

  async function renderApproval(wsReady: boolean, item = approval) {
    const message: MessageView = {
      id: "msg", conversation_id: supConv.id, seq: 1, sender_id: supPeer.id,
      sender_username: supPeer.username, sender_name: supPeer.display_name, content: "审批",
      kind: "supervisor_approval", attachment: null, mentions: [], created_at: item.created_at,
      supervisor_approval: item,
    };
    setState({
      me, wsReady, conversations: [supConv], activeConv: supConv.id, supervisors: [supView],
      acpLoaded: true, acpHosts: [authorizedHost], historyLoaded: { [supConv.id]: true },
      messages: { [supConv.id]: item.message_id ? [message] : [] },
      localApprovals: { [supConv.id]: item.message_id ? [] : [item] },
    });
    await act(async () => {
      await import("../supervisor/ApprovalInlineBar");
      root!.render(<ChatView />);
    });
    vi.spyOn(acpHost, "isLocalAcpHost").mockReturnValue(true);
    const local = vi.spyOn(hostBridge, "resolveApprovalLocal").mockResolvedValue({ ...item, status: "allow_once" });
    const server = vi.spyOn(supervisors, "resolveApproval");
    const card = container!.querySelector(`[data-testid="approval-pending-${item.id}"]`)!;
    const button = Array.from(card.querySelectorAll("button")).find((b) => b.textContent === "允许一次")!;
    return { local, server, click: () => act(async () => button.click()) };
  }

  const status = () => getState().messages[supConv.id][0].supervisor_approval?.status;

  it("resolves a paired host's unsynced UUID approval offline", async () => {
    const { local, server, click } = await renderApproval(false, hostApproval);
    await click();
    expect(server).not.toHaveBeenCalled();
    expect(local).toHaveBeenCalledWith({ approvalId: localId, decision: "allow_once", decidedByName: "Alice" });
    expect(getState().localApprovals[supConv.id][0].status).toBe("allow_once");
  });

  it("requires server arbitration offline once approval_updated associates the host UUID", async () => {
    const { local, server, click } = await renderApproval(false, hostApproval);
    await act(async () => {
      setState((s) => applyLocalHostEvent(s, {
        type: "approval_updated", conversation_id: supConv.id,
        approval: { ...hostApproval, server_approval_id: approval.id },
      }));
    });
    expect(getState().localApprovals[supConv.id]).toEqual([{ ...hostApproval, server_approval_id: approval.id }]);
    await click();
    expect(local).not.toHaveBeenCalled();
    expect(server).not.toHaveBeenCalled();
    expect(container!.textContent).toContain("已同步审批需等待重连");
  });

  it("applies the server result for a synced approval", async () => {
    const { local, server, click } = await renderApproval(true, { ...approval, id: "local:1", server_approval_id: approval.id });
    server.mockResolvedValue({ ...approval, status: "allow_once" });
    await click();
    expect(server).toHaveBeenCalledWith(approval.id, "allow_once");
    expect(local).not.toHaveBeenCalled();
    expect(status()).toBe("allow_once");
  });

  it("reconciles the winning approval in a real HTTP 409 response immediately", async () => {
    const { local, click } = await renderApproval(true);
    vi.mocked(fetch).mockResolvedValueOnce(Response.json({
      error: "already_resolved", code: "already_resolved", approval: { ...approval, status: "reject_once" },
    }, { status: 409 }));
    await click();
    expect(local).not.toHaveBeenCalled();
    expect(container!.textContent).toContain("该审批已被其他端处理");
    expect(status()).toBe("reject_once");
  });

  it.each(["offline", "503", "500", "network"])("keeps a synced approval pending on %s", async (failure) => {
    const { local, server, click } = await renderApproval(failure !== "offline");
    if (failure === "network") vi.mocked(fetch).mockRejectedValueOnce(new TypeError("network error"));
    else if (failure !== "offline") vi.mocked(fetch).mockResolvedValueOnce(Response.json({ error: "业务失败" }, { status: Number(failure) }));
    await click();
    expect(server).toHaveBeenCalledTimes(failure === "offline" ? 0 : 1);
    expect(local).not.toHaveBeenCalled();
    expect(status()).toBe("pending");
    expect(container!.textContent).toContain(
      failure === "offline" ? "已同步审批" : failure === "network" ? "network error" : "业务失败",
    );
  });

  it.each([
    { id: "local:1", host_id: supView.host_id },
    { id: "unsynced", host_id: undefined },
  ])("resolves an unsynced DM approval locally ($id)", async (item) => {
    const { local, server, click } = await renderApproval(false, { ...approval, ...item });
    await click();
    expect(server).not.toHaveBeenCalled();
    expect(local).toHaveBeenCalledWith({ approvalId: item.id, decision: "allow_once", decidedByName: "Alice" });
    expect(status()).toBe("allow_once");
  });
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
    expect(btn?.getAttribute("title")).toBe("主管与子代理身份配置");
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
    expect(btn?.getAttribute("title")).toBe("主管与子代理身份配置");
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
    expect(btn?.getAttribute("title")).toBe("主管与子代理身份配置");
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
    expect(btn?.getAttribute("title")).toBe("主管与子代理身份配置");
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
    expect(btn?.getAttribute("title")).toBe("主管与子代理身份配置");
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
    expect(btn?.getAttribute("title")).toBe("主管与子代理身份配置");
  });

  it("does not bleed selected supervisor role onto another host's approval cards in a multi-supervisor group chat", async () => {
    const supBotA: UserPublic = {
      id: "sup-bot-a",
      username: "sup_a",
      display_name: "Host A 主管",
      role: "user",
      last_seen_at: null,
      is_bot: true,
      account_kind: "supervisor",
    };
    const supBotB: UserPublic = {
      id: "sup-bot-b",
      username: "sup_b",
      display_name: "Host B 主管",
      role: "user",
      last_seen_at: null,
      is_bot: true,
      account_kind: "supervisor",
    };
    const groupConv: ConversationView = {
      id: "conv-multi-sup-group",
      kind: "group",
      peer: null,
      name: "多主管群聊",
      owner_id: me.id,
      member_count: 3,
      last_seq: 2,
      unread_count: 0,
      has_mention: false,
      last_message: null,
      created_at: "2026-01-01T00:00:00Z",
    };
    const hostAViewer: AcpHost = {
      ...authorizedHost,
      id: "host-a",
      name: "Host A",
      my_role: "viewer",
      grant_version: 3,
      supervisor: null,
    };
    const hostBOwner: AcpHost = {
      ...authorizedHost,
      id: "host-b",
      name: "Host B",
      my_role: "owner",
      grant_version: 5,
      supervisor: {
        bot_user_id: supBotB.id,
        username: supBotB.username,
        display_name: supBotB.display_name,
        driver_kind: "acp_cli",
        disabled: false,
      },
    };
    const supViewB: SupervisorView = {
      ...supView,
      bot_user_id: supBotB.id,
      username: supBotB.username,
      display_name: supBotB.display_name,
      host_id: "host-b",
      host_name: "Host B",
      my_role: "owner",
      grant_version: 5,
    };

    const approvalMsgA: MessageView = {
      id: "msg-appr-a",
      conversation_id: groupConv.id,
      seq: 1,
      sender_id: supBotA.id,
      sender_username: supBotA.username,
      sender_name: supBotA.display_name,
      kind: "supervisor_approval",
      content: "Host A 审批",
      attachment: null,
      mentions: [],
      created_at: "2026-01-01T00:00:01Z",
      supervisor_approval: {
        id: "appr-host-a",
        host_id: "host-a",
        conversation_id: groupConv.id,
        identity_name: "Host A 主管",
        project_name: "demo",
        tool_kind: "exec",
        tool_title: "rm -rf /tmp/demo",
        command_preview: "rm -rf /tmp/demo",
        status: "pending",
        created_at: "2026-01-01T00:00:01Z",
      },
    };
    const approvalMsgB: MessageView = {
      id: "msg-appr-b",
      conversation_id: groupConv.id,
      seq: 2,
      sender_id: supBotB.id,
      sender_username: supBotB.username,
      sender_name: supBotB.display_name,
      kind: "supervisor_approval",
      content: "Host B 审批",
      attachment: null,
      mentions: [],
      created_at: "2026-01-01T00:00:02Z",
      supervisor_approval: {
        id: "appr-host-b",
        host_id: "host-b",
        conversation_id: groupConv.id,
        identity_name: "Host B 主管",
        project_name: "demo",
        tool_kind: "exec",
        tool_title: "ls -la",
        command_preview: "ls -la",
        status: "pending",
        created_at: "2026-01-01T00:00:02Z",
      },
    };

    vi.spyOn(convs, "detail").mockResolvedValue({
      ...groupConv,
      members: [
        {
          user: me,
          role: "owner",
          joined_at: "2026-01-01T00:00:00Z",
        },
        {
          user: supBotA,
          role: "member",
          joined_at: "2026-01-01T00:00:00Z",
        },
        {
          user: supBotB,
          role: "member",
          joined_at: "2026-01-01T00:00:00Z",
        },
      ],
    });

    setState({
      me,
      conversations: [groupConv],
      activeConv: groupConv.id,
      // Only Host B's supervisor is present (and selected as activeSupervisor in the group);
      // Host A is Viewer (v3) in acpHosts without a supervisor entry.
      supervisors: [supViewB],
      acpHosts: [hostAViewer, hostBOwner],
      acpLoaded: true,
      wsReady: true,
      historyLoaded: { [groupConv.id]: true },
      messages: { [groupConv.id]: [approvalMsgA, approvalMsgB] },
      localApprovals: {
        [groupConv.id]: [
          {
            id: "appr-local-host-a",
            host_id: "host-a",
            conversation_id: groupConv.id,
            identity_name: "Host A 主管",
            project_name: "demo",
            tool_kind: "exec",
            tool_title: "cat /etc/hosts",
            command_preview: "cat /etc/hosts",
            status: "pending",
            created_at: "2026-01-01T00:00:03Z",
          },
        ],
      },
    });

    // Direct resolver check: fallbackSup belonging to host-b must never be used for host-a or an unknown host
    expect(resolveEffectiveHostRole(getState(), "host-a", supViewB)).toBe("viewer");
    expect(resolveEffectiveHostRole(getState(), "host-unknown", supViewB)).toBeUndefined();
    expect(resolveEffectiveHostRole(getState(), "host-b", supViewB)).toBe("owner");

    await act(async () => {
      root!.render(<ChatView />);
    });
    await act(async () => {
      await Promise.resolve();
    });

    await act(async () => { await import("../supervisor/ApprovalInlineBar"); });
    const [cardA, localCardA, cardB] = await vi.waitFor(() => {
      const cards = ["host-a", "local-host-a", "host-b"].map((id) =>
        container!.querySelector(`[data-testid="approval-pending-appr-${id}"]`),
      );
      cards.forEach((card) => expect(card).not.toBeNull());
      return cards;
    });

    expect(cardA).not.toBeNull();
    expect(cardA!.querySelector(`.${supervisorStyles["sup-appr-btns"]}`)).toBeNull();
    expect(cardA!.textContent).toContain("等待主机 Operator 确认");

    expect(localCardA).not.toBeNull();
    expect(localCardA!.querySelector(`.${supervisorStyles["sup-appr-btns"]}`)).toBeNull();
    expect(localCardA!.textContent).toContain("等待主机 Operator 确认");

    expect(cardB).not.toBeNull();
    expect(cardB!.querySelector(`.${supervisorStyles["sup-appr-btns"]}`)).not.toBeNull();
    expect(cardB!.textContent).toContain("允许一次");
  });

  it("opens SupervisorConfigModal for the selected task's host in a multi-supervisor group and hides config for unconfirmed target", async () => {
    const supBotA: UserPublic = {
      id: "sup-bot-a",
      username: "sup_host_a",
      display_name: "Host A 主管",
      role: "user",
      last_seen_at: null,
      is_bot: true,
      account_kind: "supervisor",
    };
    const supBotB: UserPublic = {
      id: "sup-bot-b",
      username: "sup_host_b",
      display_name: "Host B 主管",
      role: "user",
      last_seen_at: null,
      is_bot: true,
      account_kind: "supervisor",
    };
    const groupConv: ConversationView = {
      ...supConv,
      id: "conv-dual-sup-cfg",
      kind: "group",
      peer: null,
      name: "双主管配置群",
      member_count: 3,
    };
    const supViewA: SupervisorView = {
      ...supView,
      bot_user_id: supBotA.id,
      username: supBotA.username,
      display_name: supBotA.display_name,
      host_id: "host-a",
      host_name: "Host-Alpha",
      my_role: "owner",
    };
    const supViewB: SupervisorView = {
      ...supView,
      bot_user_id: supBotB.id,
      username: supBotB.username,
      display_name: supBotB.display_name,
      host_id: "host-b",
      host_name: "Host-Beta",
      my_role: "owner",
    };
    const hostA: AcpHost = {
      ...authorizedHost,
      id: "host-a",
      name: "Host-Alpha",
      my_role: "owner",
      supervisor: {
        bot_user_id: supViewA.bot_user_id,
        username: supViewA.username,
        display_name: supViewA.display_name,
        driver_kind: supViewA.driver_kind,
        disabled: false,
      },
    };
    const hostB: AcpHost = {
      ...authorizedHost,
      id: "host-b",
      name: "Host-Beta",
      my_role: "owner",
      supervisor: {
        bot_user_id: supViewB.bot_user_id,
        username: supViewB.username,
        display_name: supViewB.display_name,
        driver_kind: supViewB.driver_kind,
        disabled: false,
      },
    };
    const msgWithRefs: MessageView = {
      id: "msg-dual-refs",
      conversation_id: groupConv.id,
      seq: 1,
      sender_id: supBotB.id,
      sender_username: supBotB.username,
      sender_name: supBotB.display_name,
      kind: "text",
      content: "已完成任务",
      attachment: null,
      mentions: [],
      created_at: "2026-01-01T00:00:01Z",
      subagent_refs: [
        {
          run_id: "run-host-b",
          host_id: "host-b",
          conversation_id: groupConv.id,
          identity_name: "Beta 助手",
          project_name: "chat",
          agent_name: "Codex CLI",
          title: "Beta 任务",
          status: "completed",
          can_drill_down: true,
        },
        {
          run_id: "run-no-host",
          host_id: "",
          conversation_id: groupConv.id,
          identity_name: "未知宿主助手",
          project_name: "chat",
          agent_name: "Codex CLI",
          title: "未确认宿主任务",
          status: "completed",
          can_drill_down: true,
        },
      ],
    };

    vi.spyOn(convs, "detail").mockResolvedValue({
      ...groupConv,
      members: [
        { user: me, role: "owner", joined_at: "2026-01-01T00:00:00Z" },
        { user: supBotA, role: "member", joined_at: "2026-01-01T00:00:00Z" },
        { user: supBotB, role: "member", joined_at: "2026-01-01T00:00:00Z" },
      ],
    });
    vi.spyOn(supervisors, "getSubagentDetail").mockImplementation(async (_botId, runId) => {
      if (runId === "run-no-host") throw new Error("not found");
      return {
        run: {
          id: "run-host-b",
          conversation_id: groupConv.id,
          identity_id: "id-b",
          identity_name: "Beta 助手",
          project_name: "chat",
          cwd: "/repo/chat",
          agent_name: "Codex CLI",
          preset: "fast",
          model: "gpt-5",
          thinking_requested: "medium",
          thinking_actual: "medium",
          mode: "write",
          use_worktree: false,
          title: "Beta 任务",
          prompt: "run",
          status: "completed",
          started_at: "2026-01-01T00:00:00Z",
          updated_at: "2026-01-01T00:00:01Z",
        },
        turns: [],
      };
    });
    vi.spyOn(supervisors, "getBrainHistory").mockResolvedValue({ host_online: true, runs: [] });
    vi.spyOn(supervisors, "listDelegations").mockResolvedValue([]);
    vi.spyOn(acp, "listGrants").mockResolvedValue([]);

    setState({
      me,
      conversations: [groupConv],
      activeConv: groupConv.id,
      // Host A is activeSupervisor (first matching group member)
      supervisors: [supViewA, supViewB],
      acpHosts: [hostA, hostB],
      acpLoaded: true,
      wsReady: true,
      historyLoaded: { [groupConv.id]: true },
      messages: { [groupConv.id]: [msgWithRefs] },
    });

    await act(async () => {
      root!.render(<ChatView />);
    });
    await act(async () => {
      await Promise.resolve();
    });

    // Remote owners load the selected host's editable RPC configuration, not just its summary.
    const configRead = vi.spyOn(hostControlApi, "getSupervisorConfig").mockResolvedValue({
      driver_kind: "acp_cli", agent_id: null, model: "", thinking_level: "",
      profile_md: "", allowed_global_mcp_prefixes: [], isolate_default_customizations: true,
      warm_ttl_secs: 900, warm_max_turns: 20, max_parallel_subagents: 2,
      max_blocked_tool_calls: 5, approval_timeout_secs: 600, config_version: 1,
    });
    for (const method of [
      "listAgents", "listModelProfiles", "listIdentities", "listScanRoots",
      "listProjects", "listSchedules", "listPermissionRules",
    ] as const) vi.spyOn(hostControlApi, method).mockResolvedValue([]);

    // 1. Open Host B's task pill -> click「配置」-> must open SupervisorConfigModal for Host-Beta (not Host-Alpha)
    await act(async () => { await import("../supervisor/SubagentRefPills"); });
    const pillB = await vi.waitFor(() => {
      const pill = container!.querySelector<HTMLButtonElement>('[data-testid="subagent-ref-run-host-b"]');
      expect(pill).not.toBeNull();
      return pill!;
    });
    await act(async () => {
      pillB.click();
      await import("../supervisor/SubagentDrawer");
    });

    const drawerCfgBtn = await vi.waitFor(() => {
      const btn = Array.from(container!.querySelectorAll("button")).find(
        (b) => b.textContent?.trim() === "配置",
      );
      expect(btn).toBeTruthy();
      return btn!;
    });
    await act(async () => {
      drawerCfgBtn.click();
      await import("../supervisor/SupervisorConfigModal");
    });

    await vi.waitFor(() => {
      const modal = container!.querySelector(`.${supervisorStyles["sup-modal-dialog"]}`);
      expect(modal).not.toBeNull();
      expect(modal!.textContent).toContain("Host B 主管");
      expect(modal!.textContent).not.toContain("Host A 主管");
      expect(configRead).toHaveBeenCalledWith("host-b");
      expect(configRead).not.toHaveBeenCalledWith("host-a");
    });

    // Close modal
    const closeModalBtn = container!.querySelector<HTMLButtonElement>(
      `.${supervisorStyles["sup-modal-dialog"]} button[aria-label="关闭"]`,
    );
    expect(closeModalBtn).not.toBeNull();
    await act(async () => {
      closeModalBtn!.click();
    });

    // 2. Open task pill without host_id (unconfirmed target, detail fails) -> must NOT render「配置」button
    const pillNoHost = container!.querySelector<HTMLButtonElement>(
      '[data-testid="subagent-ref-run-no-host"]',
    );
    expect(pillNoHost).not.toBeNull();
    await act(async () => {
      pillNoHost!.click();
    });
    await act(async () => {
      await Promise.resolve();
    });
    const unconfirmedCfgBtn = Array.from(container!.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "配置",
    );
    expect(unconfirmedCfgBtn).toBeUndefined();
  });
});
