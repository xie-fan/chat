// @vitest-environment happy-dom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  clearSession,
  getServer,
  saveSession,
  setServer,
} from "../api";
import {
  installPaTaskWsBridge,
  reminderNotificationBody,
  resetPaTaskWsState,
} from "../personalAgentTaskSync";
import { setNotifyEnabled, setNotifyPreview } from "../notify";
import { accountIdOf } from "../servers";
import {
  getState,
  personalAgentAccountKeyOf,
  resetSessionState,
  setState,
} from "../store";
import type {
  ConversationView,
  HarnessMachineView,
  MessageView,
  PersonalAgentView,
  SupervisorView,
  UserPublic,
} from "../types";
import {
  applyPersonalAgentView,
  openHarnessMachine,
  startWs,
  stopWs,
} from "../ws";
import ChatScreen from "./ChatScreen";
import ChatHeader from "./chat/ChatHeader";
import GroupInfo from "./chat/GroupInfo";

const { tauriInvoke } = vi.hoisted(() => ({ tauriInvoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({
  invoke: tauriInvoke,
  Channel: class {
    constructor(public onmessage: (msg: unknown) => void) {}
  },
}));

const owner: UserPublic = {
  id: "u-owner",
  username: "owner",
  display_name: "主人",
  role: "user",
  last_seen_at: null,
};

const otherOwner: UserPublic = {
  id: "u-other",
  username: "other",
  display_name: "另一账号",
  role: "user",
  last_seen_at: null,
};

const paUser: UserPublic = {
  id: "u-pa",
  username: "pa_owner",
  display_name: "青岚",
  role: "user",
  last_seen_at: null,
  is_bot: true,
  account_kind: "bot",
};

const regularBot: UserPublic = {
  id: "u-bot",
  username: "alert_bot",
  display_name: "个人 Agent", // 同名普通 Bot，严禁误判为个人 Agent
  role: "user",
  last_seen_at: null,
  is_bot: true,
  account_kind: "bot",
};

const supUser: UserPublic = {
  id: "u-sup",
  username: "sup_host",
  display_name: "旧机器主管",
  role: "user",
  last_seen_at: null,
  is_bot: true,
  account_kind: "supervisor",
};

const paDm: ConversationView = {
  id: "dm-pa",
  kind: "dm",
  name: null,
  owner_id: null,
  peer: paUser,
  member_count: 2,
  last_seq: 1,
  unread_count: 0,
  has_mention: false,
  last_message: null,
  created_at: "2027-01-01T00:00:00Z",
};

const botDm: ConversationView = {
  id: "dm-bot",
  kind: "dm",
  name: null,
  owner_id: null,
  peer: regularBot,
  member_count: 2,
  last_seq: 1,
  unread_count: 0,
  has_mention: false,
  last_message: null,
  created_at: "2027-01-01T00:00:00Z",
};

const supDm: ConversationView = {
  id: "dm-sup",
  kind: "dm",
  name: null,
  owner_id: null,
  peer: supUser,
  member_count: 2,
  last_seq: 1,
  unread_count: 0,
  has_mention: false,
  last_message: null,
  created_at: "2027-01-01T00:00:00Z",
};

const supView: SupervisorView = {
  bot_user_id: supUser.id,
  username: supUser.username,
  display_name: supUser.display_name,
  host_id: "host-1",
  host_name: "Win-Studio",
  host_online: true,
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
  my_role: "owner",
  dm_conversation_id: supDm.id,
  created_at: "2027-01-01T00:00:00Z",
  updated_at: "2027-01-01T00:00:00Z",
};

const machine: HarnessMachineView = {
  id: "mac-1",
  name: "办公室台式机",
  host_id: "host-1",
  send_policy: "auto",
  online: true,
  is_present: false,
  last_used_at: null,
  unread_count: 3,
  message_count: 5,
  last_message_preview: "旧通知",
  last_message_kind: null,
  last_message_at: "2027-01-01T00:00:00Z",
  created_at: "2027-01-01T00:00:00Z",
};

function makePaView(overrides: Partial<PersonalAgentView> = {}): PersonalAgentView {
  return {
    enabled: true,
    agent_user_id: paUser.id,
    dm_id: paDm.id,
    username: paUser.username,
    display_name: "青岚",
    persona: "",
    default_harness: "auto",
    has_avatar: false,
    avatar_version: 0,
    primary_model_id: null,
    summary_model_id: null,
    summary_follows_primary: true,
    effective_summary_model_id: null,
    stt_model_id: null,
    updated_at: "2027-01-01T00:00:01Z",
    ...overrides,
  };
}

function makeMsg(overrides: Partial<MessageView> = {}): MessageView {
  return {
    id: "m-1",
    conversation_id: paDm.id,
    seq: 2,
    sender_id: paUser.id,
    sender_username: paUser.username,
    sender_name: paUser.display_name,
    content: "任务已完成",
    kind: "text",
    attachment: null,
    mentions: [],
    created_at: "2027-01-01T00:01:00Z",
    ...overrides,
  };
}

class FakeSocket {
  static CONNECTING = 0;
  static OPEN = 1;
  static all: FakeSocket[] = [];
  readyState = FakeSocket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  sent: Record<string, unknown>[] = [];
  constructor() {
    FakeSocket.all.push(this);
  }
  send(data: string) {
    this.sent.push(JSON.parse(data));
  }
  close() {
    this.readyState = 3;
  }
  frame(obj: unknown) {
    this.onmessage?.({ data: JSON.stringify(obj) });
  }
}

interface MockAlert {
  title: string;
  body?: string;
  tag?: string;
  onclick?: () => void;
}

let alerts: MockAlert[] = [];

beforeEach(async () => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  localStorage.clear();
  sessionStorage.clear();
  FakeSocket.all = [];
  alerts = [];
  tauriInvoke.mockReset();
  resetPaTaskWsState();
  setServer("https://pa-nav.example");
  await saveSession({
    access_token: "tok-owner",
    refresh_token: "ref-owner",
    access_expires_in: 3600,
    user: owner,
  });
  setState(resetSessionState());
  setState({
    me: owner,
    conversations: [paDm, botDm, supDm],
    harnessMachines: [machine],
    supervisors: [supView],
    tab: "chats",
    activeConv: null,
    wsReady: true,
    historyLoaded: { [paDm.id]: true, [botDm.id]: true, [supDm.id]: true },
  });

  class FakeNotification {
    static permission = "granted";
    static requestPermission = vi.fn(async () => "granted");
    title: string;
    body?: string;
    tag?: string;
    onclick?: () => void;
    constructor(title: string, opts?: { body?: string; tag?: string }) {
      this.title = title;
      this.body = opts?.body;
      this.tag = opts?.tag;
      alerts.push(this);
    }
  }
  vi.stubGlobal("Notification", FakeNotification);
  vi.stubGlobal("WebSocket", FakeSocket);
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string) => {
      if (url.endsWith("/ws/ticket")) return Response.json({ ticket: "tk" });
      if (url.includes("/v1/bootstrap")) {
        return Response.json({
          me: getState().me,
          conversations: getState().conversations,
          friends: [],
          requests: { incoming: [], outgoing: [] },
          supervisors: getState().supervisors,
        });
      }
      if (url.endsWith("/v1/harness/machines")) {
        return Response.json({
          machines: [machine],
          present_token_id: null,
          present_updated_at: null,
          auto_cleanup_days: 7,
        });
      }
      if (url.endsWith("/v1/personal-agent")) {
        const curMe = getState().me;
        if (curMe?.id === otherOwner.id) {
          return Response.json(
            makePaView({ enabled: false, agent_user_id: null, dm_id: null }),
          );
        }
        return Response.json(getState().personalAgent ?? makePaView({ enabled: false }));
      }
      if (url.endsWith("/pins")) return Response.json([]);
      if (url.endsWith("/server-info")) return Response.json({ registration_mode: "open" });
      return Response.json([]);
    }),
  );
  setNotifyEnabled(true);
  setNotifyPreview(true);
});

afterEach(() => {
  stopWs();
  clearSession();
  resetPaTaskWsState();
  setState(resetSessionState());
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("T13c navigation convergence, strict identity and settings jump", () => {
  it("hides rail-tasks when enabled, redirects from tasks tab to PA DM, and restores on disable/old server/account switch", async () => {
    const container = document.createElement("div");
    const root = createRoot(container);
    try {
      // 未启用个人 Agent：保留独立「任务」入口与任务页
      setState({
        tab: "tasks",
        activeHarnessMachineId: machine.id,
        personalAgent: makePaView({ enabled: false }),
        personalAgentAccountKey: personalAgentAccountKeyOf(getServer(), owner.id),
        personalAgentStatus: "ready",
      });
      await act(async () => root.render(<ChatScreen />));
      expect(container.querySelector('[data-testid="rail-tasks"]')).not.toBeNull();

      // 启用个人 Agent（模拟托盘恢复仍在 tasks 页或他端开启）：隐藏任务栏并自动切回个人 Agent 唯一私聊
      await act(async () => {
        applyPersonalAgentView(makePaView({ enabled: true }), { broadcast: false });
      });
      expect(container.querySelector('[data-testid="rail-tasks"]')).toBeNull();
      expect(getState().tab).toBe("chats");
      expect(getState().activeConv).toBe(paDm.id);

      // 启用后点击旧机器通知 toast / openHarnessMachine 不进入隐藏 tasks 页，而是跳「设置 → 旧机器历史」
      await act(async () => {
        openHarnessMachine(machine.id);
      });
      expect(getState().tab).toBe("me");
      expect(getState().activeHarnessMachineId).toBe(machine.id);

      // 切到未启用个人 Agent 的另一账号：清空前账号状态、拉取新账号未启用态并恢复「任务」入口
      await act(async () => {
        setState({
          me: otherOwner,
          tab: "chats",
          activeConv: null,
        });
      });
      expect(getState().personalAgent?.enabled ?? false).toBe(false);
      expect(getState().personalAgent?.dm_id ?? null).toBeNull();
      expect(container.querySelector('[data-testid="rail-tasks"]')).not.toBeNull();

      // 旧服务（unsupported）兼容：保留「任务」入口
      await act(async () => {
        setState({
          personalAgentStatus: "unsupported",
          personalAgentAccountKey: personalAgentAccountKeyOf(getServer(), otherOwner.id),
        });
      });
      expect(container.querySelector('[data-testid="rail-tasks"]')).not.toBeNull();
    } finally {
      await act(async () => root.unmount());
    }
  });

  it("identifies only owner PA DM (never regular bot with same name), hides in-chat task drawer when enabled, and jumps to PA settings", async () => {
    const container = document.createElement("div");
    const root = createRoot(container);
    const paKey = personalAgentAccountKeyOf(getServer(), owner.id);
    const headerProps = {
      readonly: false,
      isLocalSupDm: false,
      activeSupervisor: null,
      activeSupervisorHost: null,
      activeConvHasSupervisor: false,
      meetingBase: "https://meet.example",
      pins: [],
      onStartMeeting: vi.fn(),
      onToggleInfo: vi.fn(),
      onOpenSupDrawer: vi.fn(),
      onOpenSupConfig: vi.fn(),
      onUnpin: vi.fn(async () => {}),
      onJump: vi.fn(),
    };
    try {
      setState({
        personalAgent: makePaView({ enabled: true }),
        personalAgentAccountKey: paKey,
        personalAgentStatus: "ready",
      });

      // 1. 个人 Agent 私聊头：显示「个人 Agent」徽标（含窄屏可折前缀）、已连机器状态、便捷设置入口，无会议/任务列表按钮
      await act(async () => root.render(<ChatHeader {...headerProps} conv={paDm} />));
      const badge = container.querySelector('[data-testid="pa-header-badge"]');
      expect(badge?.textContent).toBe("个人 Agent");
      expect(badge?.querySelector(":scope > span > span")?.textContent).toBe("个人 ");
      expect(container.textContent).toContain("办公室台式机已连");
      const settingsBtn = container.querySelector<HTMLButtonElement>('[data-testid="chat-pa-settings-btn"]');
      expect(settingsBtn).not.toBeNull();
      expect(
        settingsBtn!.parentElement?.querySelectorAll("button").length,
      ).toBe(3);
      expect(container.querySelector('[data-testid="chat-subagents-btn"]')).toBeNull();
      await act(async () => settingsBtn!.click());
      expect(getState().tab).toBe("me");
      expect(getState().personalAgentSettingsJump).toBe(1);

      // 2. 同名普通 Bot 私聊：绝不误判为个人 Agent，不展示个人 Agent 徽标与设置入口
      await act(async () => root.render(<ChatHeader {...headerProps} conv={botDm} />));
      expect(container.querySelector('[data-testid="pa-header-badge"]')).toBeNull();
      expect(container.querySelector('[data-testid="chat-pa-settings-btn"]')).toBeNull();
      expect(container.textContent).toContain("机器人");

      // 3. 启用个人 Agent 时隐藏旧主管聊天内「推理记录」任务列表入口；停用后恢复
      await act(async () =>
        root.render(
          <ChatHeader
            {...headerProps}
            conv={supDm}
            activeSupervisor={supView}
            activeConvHasSupervisor
          />,
        ),
      );
      expect(container.querySelector('[data-testid="chat-subagents-btn"]')).toBeNull();

      await act(async () => {
        setState({ personalAgent: makePaView({ enabled: false }) });
      });
      expect(container.querySelector('[data-testid="chat-subagents-btn"]')).not.toBeNull();

      // 4. 会话详情抽屉中同样支持个人 Agent 便捷设置入口，且普通 Bot 不显示
      const closeInfo = vi.fn();
      await act(async () => {
        setState({ personalAgent: makePaView({ enabled: true }), tab: "chats" });
        root.render(<GroupInfo conv={paDm} onClose={closeInfo} />);
      });
      const giBtn = container.querySelector<HTMLButtonElement>('[data-testid="gi-pa-settings-btn"]');
      expect(giBtn).not.toBeNull();
      await act(async () => giBtn!.click());
      expect(closeInfo).toHaveBeenCalledTimes(1);
      expect(getState().tab).toBe("me");
      expect(getState().personalAgentSettingsJump).toBe(2);

      await act(async () => root.render(<GroupInfo conv={botDm} onClose={closeInfo} />));
      expect(container.querySelector('[data-testid="gi-pa-settings-btn"]')).toBeNull();
    } finally {
      await act(async () => root.unmount());
    }
  });
});

describe("T13c notify_silent and personal_agent_reminder matrix", () => {
  async function connectWs() {
    installPaTaskWsBridge();
    await startWs();
    const sock = FakeSocket.all[FakeSocket.all.length - 1];
    sock.onopen?.();
    await vi.waitFor(() => expect(getState().wsReady).toBe(true));
    return sock;
  }

  it("keeps silent messages/attachments in history & unread sync with zero alerts, then delivers deferred reminder once with jump", async () => {
    vi.spyOn(document, "hasFocus").mockReturnValue(false);
    setState({
      personalAgent: makePaView({ enabled: true }),
      personalAgentAccountKey: personalAgentAccountKeyOf(getServer(), owner.id),
      personalAgentStatus: "ready",
    });
    const sock = await connectWs();

    // 1. 静默审批消息与静默产物附件入库、更新会话与未读，但 0 toast、0 系统通知
    const silentApproval = makeMsg({
      id: "m-apr-1",
      seq: 2,
      content: "允许执行 pnpm test？",
      notify_silent: true,
    });
    const silentArtifact = makeMsg({
      id: "m-art-1",
      seq: 3,
      kind: "image",
      content: "",
      attachment: { id: "att-1", file_name: "after.png", mime: "image/png", size: 1200 },
      notify_silent: true,
    });
    sock.frame({ type: "message", message: silentApproval });
    sock.frame({ type: "message", message: silentArtifact });

    expect(getState().messages[paDm.id].map((m) => m.id)).toEqual(["m-apr-1", "m-art-1"]);
    expect(getState().conversations.find((c) => c.id === paDm.id)?.unread_count).toBe(2);
    expect(getState().toasts).toHaveLength(0);
    expect(alerts).toHaveLength(0);

    // 2. 普通显式消息仍正常提醒一次（重放不重复）
    const loudMsg = makeMsg({ id: "m-loud-1", seq: 4, content: "任务需要人工确认" });
    sock.frame({ type: "message", message: loudMsg });
    sock.frame({ type: "message", message: loudMsg });
    expect(alerts).toHaveLength(1);
    expect(alerts[0].body).toContain("任务需要人工确认");

    // 3. 离开本机补提醒：原消息曾静默不被吞掉，不新增气泡，重复帧只提醒一次，点击精准跳到原消息
    const reminderFrame = {
      type: "personal_agent_reminder" as const,
      conversation_id: paDm.id,
      message_id: silentApproval.id,
      message_seq: silentApproval.seq,
      task_id: "task-1",
      operation_id: "op-1",
      event_id: "ev-apr-1",
      host_id: "host-1",
      machine_id: machine.id,
      title: "青岚",
      summary: "允许执行 pnpm test？",
      reason: "away_pending_approval",
      reminded_at: "2027-01-01T00:02:00Z",
    };
    sock.frame(reminderFrame);
    sock.frame(reminderFrame);
    expect(alerts).toHaveLength(2);
    expect(alerts[1].title).toBe("青岚");
    expect(alerts[1].body).toBe("待审批提醒：允许执行 pnpm test？");
    // 补提醒绝不新增聊天气泡
    expect(getState().messages[paDm.id].map((m) => m.id)).toEqual(["m-apr-1", "m-art-1", "m-loud-1"]);

    // 点击补提醒通知：打开唯一私聊并定位到原消息
    alerts[1].onclick?.();
    expect(getState().tab).toBe("chats");
    expect(getState().activeConv).toBe(paDm.id);
    expect(getState().pendingJump).toEqual({
      convId: paDm.id,
      messageId: silentApproval.id,
      seq: silentApproval.seq,
    });
  });

  it("respects privacy preview, active reading, conversation mute, cross-tab dedup and discards resolved/recalled/disabled reminders", async () => {
    const focusSpy = vi.spyOn(document, "hasFocus").mockReturnValue(false);
    setState({
      personalAgent: makePaView({ enabled: true }),
      personalAgentAccountKey: personalAgentAccountKeyOf(getServer(), owner.id),
      personalAgentStatus: "ready",
    });
    const sock = await connectWs();

    // 隐私预览关闭：系统通知不含消息内容
    setNotifyPreview(false);
    expect(reminderNotificationBody("机密命令 rm -rf", false)).toBe("有待审批任务需要你处理");
    sock.frame({
      type: "personal_agent_reminder",
      conversation_id: paDm.id,
      message_id: "m-priv",
      message_seq: 10,
      task_id: "t-priv",
      event_id: "ev-priv",
      host_id: "host-1",
      machine_id: machine.id,
      title: "青岚",
      summary: "机密审批细节",
      reason: "away_pending_approval",
      reminded_at: "2027-01-01T00:03:00Z",
    });
    expect(alerts).toHaveLength(1);
    expect(alerts[0].body).toBe("有待审批任务需要你处理");
    expect(alerts[0].body).not.toContain("机密");

    // 模拟另一个标签页已消费同一 event_id（仅清空本页内存，保留 localStorage 跨页记录）
    resetPaTaskWsState();
    sock.frame({
      type: "personal_agent_reminder",
      conversation_id: paDm.id,
      message_id: "m-priv",
      message_seq: 10,
      task_id: "t-priv",
      event_id: "ev-priv",
      host_id: "host-1",
      machine_id: machine.id,
      title: "青岚",
      summary: "机密审批细节",
      reason: "away_pending_approval",
      reminded_at: "2027-01-01T00:03:00Z",
    });
    expect(alerts).toHaveLength(1);

    // 已撤回 / 已处理任务更新后的过期补提醒必须丢弃
    setState({
      messages: {
        [paDm.id]: [
          makeMsg({ id: "m-del", seq: 11, deleted_at: "2027-01-01T00:04:00Z" }),
        ],
      },
    });
    sock.frame({
      type: "personal_agent_task_updated",
      conversation_id: paDm.id,
      task_id: "t-done",
      task_status: "completed",
      cancel_requested: false,
      message_ids: ["m-done"],
      artifact_count: 0,
      updated_at: "2027-01-01T00:04:01Z",
    });
    for (const [mid, ev] of [["m-del", "ev-del"], ["m-done", "ev-done"]]) {
      sock.frame({
        type: "personal_agent_reminder",
        conversation_id: paDm.id,
        message_id: mid,
        message_seq: 12,
        task_id: "t-done",
        event_id: ev,
        host_id: "host-1",
        machine_id: machine.id,
        title: "青岚",
        summary: "已过期",
        reason: "away_pending_approval",
        reminded_at: "2027-01-01T00:04:02Z",
      });
    }
    expect(alerts).toHaveLength(1);

    // 当前正在前台阅读该私聊：不弹系统通知也不弹 toast
    focusSpy.mockReturnValue(true);
    setState({ tab: "chats", activeConv: paDm.id, toasts: [] });
    sock.frame({
      type: "personal_agent_reminder",
      conversation_id: paDm.id,
      message_id: "m-reading",
      message_seq: 13,
      task_id: "t-reading",
      event_id: "ev-reading",
      host_id: "host-1",
      machine_id: machine.id,
      title: "青岚",
      summary: "正在阅读中",
      reason: "away_pending_approval",
      reminded_at: "2027-01-01T00:04:03Z",
    });
    expect(alerts).toHaveLength(1);
    expect(getState().toasts).toHaveLength(0);

    // 前台在其它会话：弹应用内 toast 且不弹系统通知，toast 带精确 messageId/messageSeq
    setState({ activeConv: botDm.id });
    sock.frame({
      type: "personal_agent_reminder",
      conversation_id: paDm.id,
      message_id: "m-fg-toast",
      message_seq: 14,
      task_id: "t-fg",
      event_id: "ev-fg",
      host_id: "host-1",
      machine_id: machine.id,
      title: "青岚",
      summary: "请审批构建命令",
      reason: "away_pending_approval",
      reminded_at: "2027-01-01T00:04:04Z",
    });
    expect(alerts).toHaveLength(1);
    expect(getState().toasts).toHaveLength(1);
    expect(getState().toasts[0]).toMatchObject({
      convId: paDm.id,
      messageId: "m-fg-toast",
      messageSeq: 14,
    });

    // 会话静音时尊重原静音策略
    focusSpy.mockReturnValue(false);
    setState({
      conversations: [
        {
          ...paDm,
          preference: {
            pinned_at: null,
            archived_at: null,
            muted_until: null,
            mute_forever: true,
            updated_at: "2027-01-01T00:00:00Z",
          },
        },
      ],
    });
    sock.frame({
      type: "personal_agent_reminder",
      conversation_id: paDm.id,
      message_id: "m-muted",
      message_seq: 15,
      task_id: "t-muted",
      event_id: "ev-muted",
      host_id: "host-1",
      machine_id: machine.id,
      title: "青岚",
      summary: "静音会话",
      reason: "away_pending_approval",
      reminded_at: "2027-01-01T00:04:05Z",
    });
    expect(alerts).toHaveLength(1);
  });

  it("does not swallow Android native notifications via document focus when app is on another tab or viewing PA DM", async () => {
    vi.spyOn(document, "hasFocus").mockReturnValue(true);
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(
      "Mozilla/5.0 (Linux; Android 16) AppleWebKit/537.36 Mobile Safari/537.36",
    );
    const win = window as unknown as Record<string, unknown>;
    win.__TAURI_INTERNALS__ = {};
    tauriInvoke.mockResolvedValue(true);
    try {
      setState({
        tab: "me",
        activeConv: null,
        personalAgent: makePaView({ enabled: true }),
        personalAgentAccountKey: personalAgentAccountKeyOf(getServer(), owner.id),
        personalAgentStatus: "ready",
      });
      const sock = await connectWs();
      const expectedAccount = accountIdOf(getServer(), owner.id);

      // 1. Android 后台（WebView 仍报 document.hasFocus=true）且停在设置页：WS 新消息必须调用原生通知（不被 markFg 提前吞掉）
      const bgMsg = makeMsg({ id: "m-and-bg", seq: 20, content: "安卓后台消息通知" });
      sock.frame({ type: "message", message: bgMsg });
      await vi.waitFor(() =>
        expect(tauriInvoke).toHaveBeenCalledWith(
          "show_chat_notification",
          expect.objectContaining({
            title: "青岚",
            androidAccount: expectedAccount,
            androidMessageId: "m-and-bg",
          }),
        ),
      );
      // 同一消息重放仍去重
      sock.frame({ type: "message", message: bgMsg });
      expect(tauriInvoke).toHaveBeenCalledTimes(1);

      // 2. Android 后台且切后台前正停在个人 Agent 私聊：补提醒必须交给原生侧按 Activity 前后台判定，不被 JS windowForeground 吞掉
      setState({ tab: "chats", activeConv: paDm.id, toasts: [] });
      const remFrame = {
        type: "personal_agent_reminder" as const,
        conversation_id: paDm.id,
        message_id: "m-and-rem",
        message_seq: 21,
        task_id: "t-and-rem",
        event_id: "ev-and-rem",
        host_id: "host-1",
        machine_id: machine.id,
        title: "青岚",
        summary: "请确认执行命令",
        reason: "away_pending_approval",
        reminded_at: "2027-01-01T00:05:00Z",
      };
      sock.frame(remFrame);
      await vi.waitFor(() =>
        expect(tauriInvoke).toHaveBeenCalledWith(
          "show_chat_notification",
          expect.objectContaining({
            title: "青岚",
            body: "待审批提醒：请确认执行命令",
            androidAccount: expectedAccount,
            androidMessageId: "m-and-rem",
            target: expect.objectContaining({ convId: paDm.id, messageId: "m-and-rem" }),
          }),
        ),
      );
      // 正在该会话上时不额外叠加重复 toast，且重放补提醒保持去重
      expect(getState().toasts).toHaveLength(0);
      sock.frame(remFrame);
      expect(tauriInvoke).toHaveBeenCalledTimes(2);
    } finally {
      delete win.__TAURI_INTERNALS__;
    }
  });

  it("attaches account-scoped serverUrl and userId to desktop personal_agent_reminder notifications (H-22)", async () => {
    vi.spyOn(document, "hasFocus").mockReturnValue(false);
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(
      "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/130.0.0.0 Safari/537.36",
    );
    const win = window as unknown as Record<string, unknown>;
    win.__TAURI_INTERNALS__ = {};
    tauriInvoke.mockResolvedValue(true);
    try {
      setState({
        tab: "me",
        activeConv: null,
        personalAgent: makePaView({ enabled: true }),
        personalAgentAccountKey: personalAgentAccountKeyOf(getServer(), owner.id),
        personalAgentStatus: "ready",
      });
      const sock = await connectWs();
      sock.frame({
        type: "personal_agent_reminder",
        conversation_id: paDm.id,
        message_id: "m-win-rem",
        message_seq: 22,
        task_id: "t-win-rem",
        event_id: "ev-win-rem",
        host_id: "host-1",
        machine_id: machine.id,
        title: "青岚",
        summary: "请确认执行命令",
        reason: "away_pending_approval",
        reminded_at: "2027-01-01T00:06:00Z",
      });
      await vi.waitFor(() =>
        expect(tauriInvoke).toHaveBeenCalledWith(
          "show_chat_notification",
          expect.objectContaining({
            title: "青岚",
            target: expect.objectContaining({
              convId: paDm.id,
              messageId: "m-win-rem",
              messageSeq: 22,
              serverUrl: getServer(),
              userId: owner.id,
            }),
          }),
        ),
      );
    } finally {
      delete win.__TAURI_INTERNALS__;
    }
  });
});
