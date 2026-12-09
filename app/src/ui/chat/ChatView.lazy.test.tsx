// @vitest-environment happy-dom
import chatStyles from "./ChatView.module.css";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { expect, it, vi } from "vitest";
import { convs, supervisors } from "../../api";
import { resetSessionState, setState } from "../../store";
import type { ConversationView, MessageView, UserPublic } from "../../types";
import ChatView from "./ChatView";

const failedMarkdownImport = vi.hoisted(() => vi.fn());
vi.mock("../acp/AcpMarkdown", () => {
  failedMarkdownImport();
  throw new Error("Offline: markdown chunk not cached");
});

vi.mock("../supervisor/SubagentRefPills", () => {
  throw new Error("Offline: subagent references chunk not cached");
});

it("keeps text, composer, and accessible multi-select when chat chunks fail", async () => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("fetch", vi.fn(async () => Response.json({})));
  vi.spyOn(convs, "pins").mockResolvedValue([]);
  vi.spyOn(supervisors, "getBrainHistory").mockResolvedValue({ host_online: true, runs: [] });
  const log = vi.spyOn(console, "error").mockImplementation(() => {});
  vi.spyOn(console, "warn").mockImplementation(() => {});
  const me: UserPublic = {
    id: "u1", username: "alice", display_name: "Alice", role: "user", last_seen_at: null,
  };
  const bot: UserPublic = {
    ...me, id: "bot", username: "reviewer", display_name: "Reviewer",
    is_bot: true, account_kind: "supervisor",
  };
  const conv: ConversationView = {
    id: "c", kind: "dm", peer: bot, name: null, owner_id: null, member_count: 2, last_seq: 2,
    unread_count: 0, has_mention: false, last_message: null, created_at: "2026-01-01T00:00:00Z",
  };
  const message = (seq: number, sender: UserPublic, content: string): MessageView => ({
    id: `m-${seq}`, seq, conversation_id: conv.id, sender_id: sender.id,
    sender_username: sender.username, sender_name: sender.display_name,
    kind: "text", content, attachment: null, mentions: [], created_at: conv.created_at,
  });
  localStorage.clear();
  setState({
    ...resetSessionState(), me, activeConv: conv.id, conversations: [conv],
    historyLoaded: { c: true }, hasMore: { c: false },
    messages: { c: [{
      ...message(1, bot, "主管消息原文"),
      subagent_refs: [{
        run_id: "run-1", host_id: "mock-host", identity_name: "Reviewer", agent_name: "",
        project_name: "", title: "稍后可打开的记录", status: "completed", can_drill_down: true,
      }],
    }, message(2, me, "另一条聊天消息")] },
  });

  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  try {
    await act(async () => root.render(<ChatView />));
    await vi.waitFor(() => {
      expect(failedMarkdownImport).toHaveBeenCalledTimes(1);
      expect(log.mock.calls.some(([message]) => message === "Chunk load error:")).toBe(true);
    });
    expect(container.querySelector(`.${chatStyles["composer-box"]} textarea`)).not.toBeNull();
    const row = container.querySelector<HTMLElement>('[data-mid="m-1"]')!;
    expect(row.textContent).toContain("主管消息原文");
    await vi.waitFor(() => {
      expect(row.querySelector('[data-testid="lazy-error-inline"] button')?.textContent).toBe("重试");
      expect(row.querySelector('[data-testid="subagent-refs-fallback"]')?.textContent).toContain("稍后可打开的记录");
    });
    await act(async () => {
      row.querySelector<HTMLButtonElement>('button[aria-label="更多"]')!.click();
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="msg-menu-multi"]')!.click();
    });
    expect(row.querySelector('[data-testid="subagent-refs-fallback"]')?.textContent).toContain("稍后可打开的记录");
    expect(row.querySelector('button, a[href], [role="button"]')).toBeNull();
    expect(container.querySelector('[data-mid="m-2"]')?.textContent).toContain("另一条聊天消息");
    expect(container.querySelector(".boot[role=alert]")).toBeNull();
  } finally {
    await act(async () => root.unmount());
    container.remove();
    setState(resetSessionState());
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  }
});
