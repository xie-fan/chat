// @vitest-environment happy-dom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { auth, getServer, saveSession, serverScope, skipAutoLoginOnce } from "./api";
import { startAcpHost, stopAcpHost } from "./acpHost";
import { draftsKey } from "./drafts";
import { cacheKey, getRecent, writeLocalCache } from "./localCache";
import { getState, isReadonlyDm, resetSessionState, setState } from "./store";
import type { ConversationView, MessageView } from "./types";
import { runBootstrap, startWs } from "./ws";
import App from "./App";

vi.mock("./acpHost", () => ({ startAcpHost: vi.fn(), stopAcpHost: vi.fn() }));
vi.mock("./ws", () => ({ runBootstrap: vi.fn(), startWs: vi.fn(), stopWs: vi.fn(), syncHarnessBinding: vi.fn() }));
vi.mock("./notify", () => ({
  syncWindowTitle: vi.fn(),
  unreadTitle: vi.fn(),
  listenForNotificationClicks: vi.fn(async () => undefined),
  notificationReady: vi.fn(async () => undefined),
}));
const chunks = vi.hoisted(() => ({ chat: undefined as Promise<void> | undefined }));
vi.mock("./ui/ChatScreen", async () => {
  await chunks.chat;
  return { default: () => <div>chat</div> };
});
vi.mock("./ui/AuthScreen", () => ({ default: () => <div>auth</div> }));
vi.mock("./ui/Modal", () => ({ DialogHost: () => null, dismissAllDialogs: vi.fn() }));

const me = { id: "me", username: "me", display_name: "Me", role: "user" as const, last_seen_at: null };
const peer = { ...me, id: "friend" };
const conv: ConversationView = { id: "c", kind: "dm", peer, name: null, owner_id: null, member_count: 2, last_seq: 1, unread_count: 0, has_mention: false, last_message: null, created_at: "2026-01-01" };
const message: MessageView = { id: "m", conversation_id: "c", seq: 1, sender_id: peer.id, sender_name: "Me", sender_username: "me", kind: "text", content: "cached history", attachment: null, mentions: [], created_at: "2026-01-01" };
let root: ReturnType<typeof createRoot>;
beforeEach(() => {
  vi.clearAllMocks();
  vi.useFakeTimers();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  localStorage.clear();
  sessionStorage.clear();
  setState(resetSessionState());
  saveSession({ user: me, access_token: "a", refresh_token: "r", access_expires_in: 900 });
  writeLocalCache(localStorage, cacheKey(serverScope(), me.id), {
    conversations: [conv], recent: ["c"], messages: { c: [message] }, friends: [{ user: peer, since: "2026-01-01" }],
  });
  root = createRoot(document.createElement("div"));
});
afterEach(async () => {
  await act(async () => root.unmount());
  vi.restoreAllMocks();
  vi.clearAllTimers();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("cold-start cache hydration", () => {
  it("hydrates cached state and starts bootstrap + WS while only the ChatScreen chunk is pending", async () => {
    const authMeSpy = vi.spyOn(auth, "me").mockReturnValue(new Promise<typeof me>(() => {}));
    const pendingNetwork = new Promise<void>(() => {});
    vi.mocked(runBootstrap).mockReturnValueOnce(pendingNetwork);
    vi.mocked(startWs).mockReturnValueOnce(pendingNetwork);
    let resolveChunk!: () => void;
    chunks.chat = new Promise<void>((resolve) => { resolveChunk = resolve; });
    localStorage.setItem(draftsKey(serverScope(), me.id), JSON.stringify({ c: { text: "unsent draft" } }));
    const container = document.createElement("div");
    const r = createRoot(container);
    try {
      await act(async () => r.render(<App />));

      expect(authMeSpy).not.toHaveBeenCalled();
      expect(container.querySelector('[role="status"]')?.textContent).toBe("正在加载会话…");
      expect(runBootstrap).toHaveBeenCalledTimes(1);
      expect(startWs).toHaveBeenCalledTimes(1);
      expect(getState().me).toEqual(me);
      expect(getState().drafts.c?.text).toBe("unsent draft");
      expect(getState().conversations).toEqual([conv]);
      expect(getState().messages.c).toEqual([message]);
      expect(getState().friends.map((f) => f.user.id)).toEqual([peer.id]);
      expect(getRecent()).toEqual(["c"]);

      await act(async () => {
        resolveChunk();
        await vi.dynamicImportSettled();
      });
      expect(container.textContent).toBe("chat");
      expect(container.querySelector(".boot")).toBeNull();
      expect(authMeSpy).not.toHaveBeenCalled();
      expect(runBootstrap).toHaveBeenCalledTimes(1);
      expect(startWs).toHaveBeenCalledTimes(1);
    } finally {
      resolveChunk();
      chunks.chat = undefined;
      await act(async () => {
        await vi.dynamicImportSettled();
        r.unmount();
      });
    }
  });

  it.each([true, false])("restores history and keeps cached DMs writable when auth fails=%s", async (offline) => {
    vi.spyOn(auth, "me").mockImplementation(async () => {
      if (offline) throw new TypeError("offline");
      return me;
    });
    await act(async () => root.render(<App />));
    await act(async () => { await vi.dynamicImportSettled(); });
    await act(async () => { await vi.advanceTimersByTimeAsync(600); });
    expect(getState().messages.c).toEqual([message]);
    expect(getState().friends.map((f) => f.user.id)).toEqual([peer.id]);
    expect(isReadonlyDm(conv, getState())).toBe(false);
    expect(JSON.parse(localStorage.getItem(cacheKey(serverScope(), me.id))!).messages.c).toEqual([message]);
  });

  it("renders AuthScreen without starting WS when skipAutoLoginOnce is set", async () => {
    vi.mocked(runBootstrap).mockClear();
    vi.mocked(startWs).mockClear();
    skipAutoLoginOnce();
    const container = document.createElement("div");
    const r = createRoot(container);
    await act(async () => r.render(<App />));
    await act(async () => { await vi.dynamicImportSettled(); });

    expect(container.textContent).toBe("auth");
    expect(getState().me).toBeNull();
    expect(runBootstrap).not.toHaveBeenCalled();
    expect(startWs).not.toHaveBeenCalled();

    await act(async () => r.unmount());
  });

  it("hydrates the switched account synchronously without a blocking loader", async () => {
    vi.mocked(runBootstrap).mockClear();
    vi.mocked(startWs).mockClear();
    const container = document.createElement("div");
    const r = createRoot(container);
    await act(async () => r.render(<App />));
    await act(async () => { await vi.dynamicImportSettled(); });
    expect(container.textContent).toBe("chat");

    const secondUser = { ...me, id: "user2", username: "user2", display_name: "User 2" };
    saveSession({ user: secondUser, access_token: "a2", refresh_token: "r2", access_expires_in: 900 });
    writeLocalCache(localStorage, cacheKey(serverScope(), secondUser.id), {
      conversations: [],
      recent: [],
      messages: {},
      friends: [],
    });

    await act(async () => {
      window.dispatchEvent(new Event("chat:switch-account"));
    });

    expect(container.textContent).toBe("chat");
    expect(container.querySelector(".boot")).toBeNull();
    expect(getState().me?.id).toBe("user2");
    expect(runBootstrap).toHaveBeenCalledTimes(2);
    expect(startWs).toHaveBeenCalledTimes(2);
    expect(startAcpHost).toHaveBeenLastCalledWith(getServer(), "user2");
    expect(stopAcpHost).toHaveBeenCalledWith({ keepPaired: true });

    await act(async () => {
      window.dispatchEvent(new Event("chat:logout"));
    });
    await act(async () => { await vi.dynamicImportSettled(); });
    expect(container.textContent).toBe("auth");
    expect(stopAcpHost).toHaveBeenLastCalledWith({ keepPaired: true });

    await act(async () => r.unmount());
  });

  it("still syncs startAcpHost with the active user when local_mcp_set_account fails on desktop", async () => {
    const tauriInvoke = vi.fn(async (cmd: string) => {
      if (cmd === "local_mcp_set_account") throw new Error("local-mcp.json 损坏");
      return undefined;
    });
    vi.stubGlobal("__TAURI_INTERNALS__", { invoke: tauriInvoke });
    const container = document.createElement("div");
    const r = createRoot(container);
    await act(async () => r.render(<App />));
    await act(async () => { await vi.dynamicImportSettled(); });

    expect(getState().localMcpError).toContain("local-mcp.json 损坏");
    expect(startAcpHost).toHaveBeenCalledWith(getServer(), me.id);

    await act(async () => r.unmount());
  });
});
