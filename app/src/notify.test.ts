import { initialHarnessState } from "./stores/harnessSlice";
import { initialPersonalAgentState } from "./stores/personalAgentSlice";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { clearSession, getServer, normalizeServerUrl, saveSession, session, setServer } from "./api";
import { accountIdOf } from "./servers";
import {
  listenForNotificationClicks,
  messageLine,
  notificationBody,
  notifyEnabled,
  notifyIncoming,
  notifyPermission,
  notificationReady,
  notifyPreview,
  setNotifyClaim,
  setNotifyEnabled,
  setNotifyPreview,
  showSystemNotification,
  shouldSystemNotify,
  unreadTitle,
  unreadLabel,
} from "./notify";
import type { AppState } from "./store";
import type { ConversationView, MessageView } from "./types";

const { invoke, listen } = vi.hoisted(() => ({ invoke: vi.fn(), listen: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({
  invoke,
  Channel: class {
    constructor(public onmessage: (msg: string) => void) {}
  },
}));
vi.mock("@tauri-apps/api/event", () => ({ listen }));

// ===== V2 P1-1 系统通知 =====

const me = {
  id: "me",
  username: "me",
  display_name: "Me",
  role: "user" as const,
  last_seen_at: null,
};

function msg(patch: Partial<MessageView> = {}): MessageView {
  return {
    id: "m1",
    conversation_id: "c",
    seq: 1,
    sender_id: "other",
    sender_username: "other",
    sender_name: "Other",
    content: "hello",
    kind: "text",
    attachment: null,
    mentions: [],
    created_at: "2026-01-01T00:00:00Z",
    ...patch,
  };
}

const MUTED = {
  pinned_at: null,
  archived_at: null,
  muted_until: null,
  mute_forever: true,
  updated_at: null,
};

function conv(patch: Partial<ConversationView> = {}): ConversationView {
  return {
    id: "c",
    kind: "group",
    name: "C",
    owner_id: "me",
    member_count: 2,
    peer: null,
    last_seq: 0,
    unread_count: 0,
    has_mention: false,
    last_message: null,
    created_at: "2026-01-01T00:00:00Z",
    ...patch,
  };
}

function state(patch: Partial<AppState> = {}): AppState {
  return {
    me,
    ...initialHarnessState(),
    ...initialPersonalAgentState(),
    drafts: {},
    conversations: [conv()],
    messages: {},
    hasMore: {},
    historyLoaded: {},
    activeConv: null,
    online: {},
    typing: {},
    friends: [],
    requests: { incoming: [], outgoing: [] },
    wsReady: false,
    tab: "chats",
    replyingTo: null,
    editingMessage: null,
    reactionPending: {},
    toasts: [],
    avatars: {},
    pendingJump: null,
    acpSettings: { default_permission: "auto_read" },
    acpHosts: [],
    acpAgents: [],
    acpWorkspaces: [],
    acpSessions: [],
    acpLoaded: false,
    acpActivity: {},
    activeAcpHostId: null,
    activeAcpWorkspaceId: null,
    activeAcpSessionId: null,
    supervisors: [],
    hostGrants: {},
    localAgents: [],
    modelProfiles: [],
    subagentIdentities: [],
    localProjects: [],
    scanRoots: [],
    subagentRuns: [],
    subagentTurns: {},
    brainRuns: [],
    brainEvents: {},
    supervisorActivity: {},
    supervisorStepTrails: {},
    localPendingReplies: {},
    localApprovals: {},
    directSessions: [],
    directTurns: {},
    acpTurnsLoaded: {},
    ...patch,
  };
}

/** 后台 + 本设备已开启 */
const BG = { foreground: false, enabled: true };

beforeEach(() => {
  invoke.mockReset();
  listen.mockReset();
  setNotifyClaim(null);
  const storage = new Map<string, string>();
  vi.stubGlobal("localStorage", {
    getItem: (k: string) => storage.get(k) ?? null,
    setItem: (k: string, v: string) => storage.set(k, v),
    removeItem: (k: string) => storage.delete(k),
  });
});

afterEach(() => {
  setNotifyClaim(null);
  vi.unstubAllGlobals();
});

describe("shouldSystemNotify", () => {
  it("窗口在前台不弹", () => {
    expect(shouldSystemNotify(state(), msg(), { foreground: true, enabled: true })).toBe(false);
  });

  it("本人消息不弹", () => {
    expect(shouldSystemNotify(state(), msg({ sender_id: "me" }), BG)).toBe(false);
  });

  it("静音会话普通消息不弹、@我弹", () => {
    const s = state({ conversations: [conv({ preference: MUTED })] });
    expect(shouldSystemNotify(s, msg(), BG)).toBe(false);
    expect(shouldSystemNotify(s, msg({ mentions: ["me"] }), BG)).toBe(true);
  });

  it("本设备未开启通知不弹", () => {
    expect(shouldSystemNotify(state(), msg(), { foreground: false, enabled: false })).toBe(false);
  });

  it("当前打开的会话：前台不弹、窗口在后台时弹", () => {
    const s = state({ activeConv: "c" });
    expect(shouldSystemNotify(s, msg(), { foreground: true, enabled: true })).toBe(false);
    expect(shouldSystemNotify(s, msg(), BG)).toBe(true);
  });

  it("后台 + 非当前会话 + 已开启 → 弹", () => {
    const s = state({ activeConv: "other" });
    expect(shouldSystemNotify(s, msg(), BG)).toBe(true);
  });

  it("服务端 notify_silent=true 恒不弹（即使后台或 @我）", () => {
    const s = state({ activeConv: "other" });
    expect(shouldSystemNotify(s, msg({ notify_silent: true }), BG)).toBe(false);
    expect(shouldSystemNotify(s, msg({ notify_silent: true, mentions: ["me"] }), BG)).toBe(false);
  });
});

describe("unreadTitle", () => {
  it("无未读 → Chat", () => {
    expect(unreadTitle([])).toBe("Chat");
    expect(unreadTitle([conv()])).toBe("Chat");
  });

  it("未静音会话未读计入总数", () => {
    expect(unreadTitle([conv({ unread_count: 3 }), conv({ id: "d", unread_count: 2 })])).toBe(
      "(5) Chat",
    );
  });

  it("静音会话不计数、静音但 @我 计数", () => {
    const muted = conv({ unread_count: 5, preference: MUTED });
    expect(unreadTitle([muted])).toBe("Chat");
    expect(unreadTitle([{ ...muted, has_mention: true, unread_count: 2 }])).toBe("(2) Chat");
  });

  it("总数 > 99 显示 99+", () => {
    expect(unreadTitle([conv({ unread_count: 150 })])).toBe("(99+) Chat");
  });

  it("Dock badge uses the same count and clears when read", () => {
    expect(unreadLabel([conv({ unread_count: 150 })])).toBe("99+");
    expect(unreadLabel([conv({ unread_count: 0 })])).toBeNull();
  });

  it("keeps official Chat title even when Windows Native Core is active", async () => {
    vi.stubGlobal("__CHAT_NATIVE__", true);
    try {
      vi.resetModules();
      const mod = await import("./notify");
      expect(mod.unreadTitle([])).toBe("Chat");
      expect(mod.unreadTitle([conv({ unread_count: 3 })])).toBe("(3) Chat");
    } finally {
      delete (globalThis as Record<string, unknown>).__CHAT_NATIVE__;
      vi.resetModules();
    }
  });
});

describe("notificationBody", () => {
  it("预览开：正文为 发送者: 摘要", () => {
    expect(notificationBody(msg({ content: "hi" }), { preview: true, mentioned: false })).toBe(
      "Other: hi",
    );
  });

  it("图片 / 文件 / 投票摘要", () => {
    const img = msg({
      kind: "image",
      attachment: { id: "a", file_name: "x.png", mime: "image/png", size: 1 },
    });
    expect(notificationBody(img, { preview: true, mentioned: false })).toBe("Other: [图片]");
    const file = msg({
      kind: "file",
      attachment: { id: "a", file_name: "x.zip", mime: "application/zip", size: 1 },
    });
    expect(notificationBody(file, { preview: true, mentioned: false })).toBe(
      "Other: [文件] x.zip",
    );
    expect(notificationBody(msg({ kind: "poll" }), { preview: true, mentioned: false })).toBe(
      "Other: [投票]",
    );
    const voice = msg({
      kind: "audio",
      attachment: { id: "a", file_name: "v.webm", mime: "audio/webm", size: 1, duration_ms: 3000 },
    });
    expect(notificationBody(voice, { preview: true, mentioned: false })).toBe("Other: [语音]");
  });

  it("@我 时正文加 [有人@我] 前缀", () => {
    expect(
      notificationBody(msg({ mentions: ["me"] }), { preview: true, mentioned: true }),
    ).toBe("[有人@我] Other: hello");
  });

  it("预览关闭时正文不含消息内容", () => {
    const plain = notificationBody(msg({ content: "secret-content" }), {
      preview: false,
      mentioned: false,
    });
    expect(plain).toBe("你收到一条新消息");
    expect(plain).not.toContain("secret-content");
    expect(plain).not.toContain("Other");
    expect(notificationBody(msg(), { preview: false, mentioned: true })).toBe("有人@了你");
  });
});

describe("本机通知设置", () => {
  it("默认：桌面通知关、显示消息内容开", () => {
    expect(notifyEnabled()).toBe(false);
    expect(notifyPreview()).toBe(true);
  });

  it("开关读写 roundtrip", () => {
    setNotifyEnabled(true);
    setNotifyPreview(false);
    expect(notifyEnabled()).toBe(true);
    expect(notifyPreview()).toBe(false);
    setNotifyEnabled(false);
    setNotifyPreview(true);
    expect(notifyEnabled()).toBe(false);
    expect(notifyPreview()).toBe(true);
  });

  it("defaults on in the native app and remembers an explicit opt-out", () => {
    const dispatchEvent = vi.fn();
    vi.stubGlobal("window", { __TAURI_INTERNALS__: {}, dispatchEvent });
    expect(notifyEnabled()).toBe(true);
    setNotifyEnabled(false);
    expect(localStorage.getItem("chat_notify_enabled")).toBe("0");
    expect(notifyEnabled()).toBe(false);
    expect(dispatchEvent).toHaveBeenCalledWith(expect.objectContaining({ type: "chat:android-push-settings" }));
  });

  it("localStorage 异常时读写不抛、回落默认值", () => {
    vi.stubGlobal("localStorage", {
      getItem: () => {
        throw new Error("denied");
      },
      setItem: () => {
        throw new Error("denied");
      },
      removeItem: () => {},
    });
    expect(() => setNotifyEnabled(true)).not.toThrow();
    expect(() => setNotifyPreview(false)).not.toThrow();
    expect(notifyEnabled()).toBe(false);
    expect(notifyPreview()).toBe(true);
  });
});
describe("messageLine", () => {
  it("renders group system JSON as copy without sender prefix", () => {
    const content = JSON.stringify({ code: "group_invited", actor_name: "A", invitee_names: ["B"] });
    expect(messageLine(msg({ kind: "system", content }))).toBe("A 邀请 B 加入了群聊");
    expect(
      notificationBody(msg({ kind: "system", content: JSON.stringify({ code: "group_created", actor_name: "A" }) }), {
        preview: true,
        mentioned: false,
      }),
    ).toBe("A 创建了群聊");
  });
});

describe("native notifications", () => {
  beforeEach(() => {
    vi.stubGlobal("window", { __TAURI_INTERNALS__: {} });
  });

  it("releases pending Windows activation after the notification listener is ready", async () => {
    vi.stubGlobal("navigator", { userAgent: "Windows NT 10.0" });
    invoke.mockResolvedValueOnce(undefined);
    await notificationReady();
    expect(invoke).toHaveBeenCalledExactlyOnceWith("notification_ready", { session: session() });
  });

  it("does not change activation startup on other platforms or the web", async () => {
    vi.stubGlobal("navigator", { userAgent: "Macintosh" });
    await notificationReady();
    vi.stubGlobal("window", {});
    vi.stubGlobal("navigator", { userAgent: "Windows NT 10.0" });
    await notificationReady();
    expect(invoke).not.toHaveBeenCalled();
  });

  it("queries current OS permission rather than the WebView's cached permission", async () => {
    invoke.mockResolvedValueOnce("denied").mockResolvedValueOnce("granted");
    await expect(notifyPermission()).resolves.toBe("denied");
    await expect(notifyPermission()).resolves.toBe("granted");
    expect(invoke).toHaveBeenCalledWith("notification_permission", undefined);
  });

  it("asks Android to use the activity's foreground state, not document focus", async () => {
    vi.stubGlobal("navigator", { userAgent: "Android" });
    vi.stubGlobal("document", { hidden: false, hasFocus: () => true });
    invoke.mockResolvedValue(true);
    await notifyIncoming(state(), msg());
    expect(invoke).toHaveBeenCalledWith("show_chat_notification", {
      title: "C",
      body: "Other: hello",
      target: { convId: "c", session: session() },
      androidAccount: accountIdOf(getServer(), me.id),
      androidMessageId: "m1",
    });
  });

  it("routes Android notification targets for the current account until disposed", async () => {
    vi.stubGlobal("navigator", { userAgent: "Android" });
    const open = vi.fn();
    invoke.mockImplementationOnce((_command, { channel }) => {
      channel.onmessage("cold");
    });
    const stop = await listenForNotificationClicks(open, me.id);
    const [command, { account, channel }] = invoke.mock.calls[0];
    expect(command).toBe("listen_for_android_notification_open");
    expect(account).toBe(accountIdOf(getServer(), me.id));
    channel.onmessage("warm");
    stop?.();
    channel.onmessage("after-disposal");
    expect(open.mock.calls).toEqual([["cold"], ["warm"]]);
  });

  it("test notifications carry no conversation target and report send failures", async () => {
    invoke.mockRejectedValueOnce(new Error("notification unavailable"));
    await expect(showSystemNotification({ title: "Chat", body: "Test" })).resolves.toBe(false);
    expect(invoke).toHaveBeenCalledWith("show_chat_notification", {
      title: "Chat",
      body: "Test",
      target: null,
    });
  });

  it("opens the clicked conversation only in the original login session", async () => {
    vi.stubGlobal("__TAURI_INTERNALS__", {});
    const open = vi.fn();
    const stop = vi.fn();
    listen.mockResolvedValue(stop);
    await expect(listenForNotificationClicks(open)).resolves.toBe(stop);
    const [event, clicked] = listen.mock.calls[0];
    expect(event).toBe("chat-notification-open");
    clicked({ payload: { convId: "old", session: session() + 1 } });
    clicked({ payload: { convId: "c", session: session() } });
    clicked({ payload: { convId: "pa-dm", session: session(), messageId: "m-rem", messageSeq: 9 } });
    expect(open.mock.calls).toEqual([["c"], ["pa-dm", { messageId: "m-rem", seq: 9 }]]);
  });

  it("routes Android reminder object payload with messageId and ignores stale web notification click after logout", async () => {
    vi.stubGlobal("navigator", { userAgent: "Android" });
    const open = vi.fn();
    invoke.mockImplementationOnce((_command, { channel }) => {
      channel.onmessage({ convId: "pa-dm", messageId: "m-rem" });
    });
    const stop = await listenForNotificationClicks(open, me.id);
    expect(open).toHaveBeenCalledExactlyOnceWith("pa-dm", { messageId: "m-rem", seq: undefined });
    stop?.();

    const instances: Array<{ onclick?: () => void }> = [];
    class FakeNotification {
      static permission = "granted";
      onclick?: () => void;
      constructor(public title: string, public opts?: { body?: string; tag?: string }) {
        instances.push(this);
      }
    }
    vi.stubGlobal("window", { focus: vi.fn(), Notification: FakeNotification });
    vi.stubGlobal("Notification", FakeNotification);
    const onWebOpen = vi.fn();
    const shown = await showSystemNotification({
      title: "青岚",
      body: "待审批提醒：确认执行",
      convId: "pa-dm",
      messageId: "m-rem",
      messageSeq: 12,
      onOpen: onWebOpen,
    });
    expect(shown).toBe(true);
    instances[0].onclick?.();
    expect(onWebOpen).toHaveBeenCalledExactlyOnceWith("pa-dm", { messageId: "m-rem", seq: 12 });

    // 登出/切号使 session() 换代后，旧浏览器通知点击必须被丢弃
    clearSession();
    instances[0].onclick?.();
    expect(onWebOpen).toHaveBeenCalledTimes(1);
  });

  it("attaches and verifies serverUrl and userId for desktop notifications (H-22)", async () => {
    const origServer = getServer();
    try {
      setServer("https://chat.example.com:8443/");
      vi.stubGlobal("__TAURI_INTERNALS__", {});
      vi.stubGlobal("navigator", { userAgent: "Windows NT 10.0" });
      vi.stubGlobal("document", { hidden: true, hasFocus: () => false });
      invoke.mockResolvedValue(true);

      await notifyIncoming(state(), msg());
      expect(invoke).toHaveBeenCalledWith("show_chat_notification", {
        title: "C",
        body: "Other: hello",
        target: {
          convId: "c",
          session: session(),
          serverUrl: "https://chat.example.com:8443",
          userId: me.id,
        },
      });

      invoke.mockClear();
      invoke.mockResolvedValueOnce(undefined);
      await notificationReady(me.id);
      expect(invoke).toHaveBeenCalledExactlyOnceWith("notification_ready", {
        session: session(),
        serverUrl: "https://chat.example.com:8443",
        userId: me.id,
      });

      const open = vi.fn();
      const stop = vi.fn();
      listen.mockResolvedValue(stop);
      await listenForNotificationClicks(open, me.id);
      const [, clicked] = listen.mock.calls[0];
      // Mismatched userId or serverUrl must be rejected even if session matches
      clicked({ payload: { convId: "c", session: session(), userId: "other-user", serverUrl: "https://chat.example.com:8443" } });
      clicked({ payload: { convId: "c", session: session(), userId: me.id, serverUrl: "https://evil.example.com" } });
      // Matching userId and normalized equivalent serverUrl must open
      clicked({ payload: { convId: "c", session: session(), userId: me.id, serverUrl: "https://CHAT.EXAMPLE.COM:8443/" } });
      expect(open.mock.calls).toEqual([["c"]]);
    } finally {
      setServer(origServer);
    }
  });

  it("dispatches chat:session-updated on same-user renewal and re-binds Android click listener (H-24)", async () => {
    const events = new EventTarget();
    const dispatched: string[] = [];
    const dispatchEvent = vi.fn((ev: Event) => {
      dispatched.push(ev.type);
      return events.dispatchEvent(ev);
    });
    vi.stubGlobal("window", {
      __TAURI_INTERNALS__: {},
      dispatchEvent,
      addEventListener: events.addEventListener.bind(events),
      removeEventListener: events.removeEventListener.bind(events),
    });
    vi.stubGlobal("navigator", { userAgent: "Android" });

    try {
      // Initial login (prev === "") should NOT dispatch chat:session-updated
      await saveSession({
        user: me,
        access_token: "a1",
        refresh_token: "r1",
        access_expires_in: 900,
      });
      expect(dispatched).not.toContain("chat:session-updated");

      const channels: Array<{ onmessage: (msg: unknown) => void }> = [];
      invoke.mockImplementation((_cmd: string, { channel }: { channel: { onmessage: (msg: unknown) => void } }) => {
        channels.push(channel);
        return Promise.resolve();
      });

      const open = vi.fn();
      const stopOld = await listenForNotificationClicks(open, me.id);
      expect(channels).toHaveLength(1);
      channels[0].onmessage("before-pw-change");
      expect(open.mock.calls).toEqual([["before-pw-change"]]);

      // Password change: saveSession with same user.id bumps session() and dispatches chat:session-updated
      dispatched.length = 0;
      await saveSession({
        user: me,
        access_token: "a2",
        refresh_token: "r2",
        access_expires_in: 900,
      });
      expect(dispatched).toContain("chat:session-updated");

      // Old listener channel ignores clicks after session() changed
      channels[0].onmessage("stale-channel");
      expect(open.mock.calls).toEqual([["before-pw-change"]]);

      // Re-registering listener (as App.tsx does on chat:session-updated) binds new session()
      stopOld?.();
      const stopNew = await listenForNotificationClicks(open, me.id);
      expect(channels).toHaveLength(2);
      channels[1].onmessage("after-pw-change");
      expect(open.mock.calls).toEqual([["before-pw-change"], ["after-pw-change"]]);
      expect(normalizeServerUrl(getServer())).toBeTruthy();
      stopNew?.();
    } finally {
      clearSession();
    }
  });
});
