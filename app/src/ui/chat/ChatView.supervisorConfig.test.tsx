// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { acp, convs, saveSession, supervisors } from "../../api";
import { getState, resetSessionState, setState } from "../../store";
import type { AcpHost, ConversationView, SupervisorView, UserPublic } from "../../types";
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
    expect(btn?.getAttribute("title")).toBe("主管与子代理身份配置");
  });
});
