// @vitest-environment happy-dom
import { act, type ReactElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { acp, ApiError, auth, supervisors } from "../../api";
import {
  applyAcpEvent,
  getState,
  mergeSessionTurns,
  resetSessionState,
  setState,
} from "../../store";
import type {
  AcpHost,
  AcpSession,
  ConversationView,
  SupervisorCardView,
  SupervisorTaskView,
  SupervisorView,
  UserPublic,
} from "../../types";
import { convPreview } from "../chat/convPreview";
import HostGrantsModal from "./HostGrantsModal";
import SupervisorConfigModal from "./SupervisorConfigModal";
import SupervisorTaskCard from "./SupervisorTaskCard";
import {
  fmtElapsedMs,
  hostRoleLabel,
  hostRoleRank,
  isPlainBotUser,
  isSupervisorUser,
  isTaskActive,
  taskStateMeta,
  userRoleBadgeText,
} from "./supervisorMeta";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let mountedRoot: Root | null = null;
let mountedEl: HTMLDivElement | null = null;

async function mount(el: ReactElement): Promise<HTMLDivElement> {
  if (mountedRoot) {
    await act(async () => {
      mountedRoot?.unmount();
    });
    mountedRoot = null;
  }
  mountedEl?.remove();
  const host = document.createElement("div");
  document.body.appendChild(host);
  const root = createRoot(host);
  await act(async () => {
    root.render(el);
  });
  mountedRoot = root;
  mountedEl = host;
  return host;
}

async function flush(): Promise<void> {
  await act(async () => {
    await Promise.resolve();
    await new Promise((r) => setTimeout(r, 0));
  });
}

afterEach(async () => {
  if (mountedRoot) {
    await act(async () => {
      mountedRoot?.unmount();
    });
    mountedRoot = null;
  }
  mountedEl?.remove();
  mountedEl = null;
});

function makeUser(overrides: Partial<UserPublic> = {}): UserPublic {
  return {
    id: "u1",
    username: "alice",
    display_name: "Alice",
    role: "user",
    last_seen_at: null,
    is_bot: false,
    account_kind: "human",
    ...overrides,
  };
}

function makeHost(overrides: Partial<AcpHost> = {}): AcpHost {
  return {
    id: "h1",
    name: "devbox",
    os: "linux",
    ip: "10.0.0.2",
    roots: ["/srv"],
    online: true,
    latency_ms: 12,
    last_seen: "2026-12-04T00:00:00Z",
    my_role: "owner",
    owner_count: 1,
    is_team: false,
    supervisor: null,
    ...overrides,
  };
}

function makeSupervisor(overrides: Partial<SupervisorView> = {}): SupervisorView {
  return {
    bot_user_id: "sup1",
    username: "sup_devbox",
    display_name: "DevBox 主管",
    host_id: "h1",
    host_name: "devbox",
    host_online: true,
    my_role: "owner",
    driver_kind: "acp_cli",
    driver_agent_id: "ag1",
    driver_config: {},
    trigger_policy: "owner_only",
    allowed_sender_ids: [],
    notify_conv_ids: [],
    profile_md: "# DevBox\n",
    profile_version: 2,
    max_parallel_workers: 2,
    max_hop_depth: 3,
    disabled_at: null,
    dm_conversation_id: "conv_dm",
    created_at: "2026-12-04T00:00:00Z",
    updated_at: "2026-12-04T00:00:00Z",
    ...overrides,
  };
}

function makeTask(overrides: Partial<SupervisorTaskView> = {}): SupervisorTaskView {
  return {
    id: "t1",
    parent_task_id: null,
    root_task_id: "t1",
    hop_depth: 0,
    supervisor_bot_id: "sup1",
    supervisor_username: "sup_devbox",
    supervisor_name: "DevBox 主管",
    host_id: "h1",
    host_name: "devbox",
    conversation_id: "conv1",
    title: "修复登录单测",
    origin_prompt: "请运行 cargo test 并修复失败用例",
    plan: [{ label: "运行测试", state: "active" }],
    state: "running",
    idle_timeout_secs: 600,
    last_activity_at: "2026-12-04T00:01:00Z",
    approval_timeout_secs: 900,
    budget: { max_wakeups: 12, used_wakeups: 2, max_workers: 4, used_workers: 1 },
    progress: [{ kind: "milestone", summary: "已定位 1 处失败" }],
    correlation_id: "corr1",
    visited_hosts: ["h1"],
    child_count: 0,
    created_at: "2026-12-04T00:00:00Z",
    updated_at: "2026-12-04T00:01:00Z",
    ...overrides,
  };
}

describe("supervisorMeta & convPreview", () => {
  it("distinguishes human, webhook bot, and machine supervisor users", () => {
    const human = makeUser();
    const bot = makeUser({ is_bot: true, account_kind: "bot" });
    const sup = makeUser({ is_bot: true, account_kind: "supervisor" });

    expect(isSupervisorUser(sup)).toBe(true);
    expect(isSupervisorUser(bot)).toBe(false);
    expect(isPlainBotUser(bot)).toBe(true);
    expect(isPlainBotUser(sup)).toBe(false);
    expect(userRoleBadgeText(human)).toBeNull();
    expect(userRoleBadgeText(bot)).toBe("机器人");
    expect(userRoleBadgeText(sup)).toBe("主管");
  });

  it("formats task state metadata, elapsed time, and host role ranks", () => {
    expect(isTaskActive("running")).toBe(true);
    expect(isTaskActive("waiting_permission")).toBe(true);
    expect(isTaskActive("completed")).toBe(false);
    expect(taskStateMeta("timed_out")).toEqual({ label: "已超时", tone: "err" });
    expect(fmtElapsedMs(45_000)).toBe("45s");
    expect(fmtElapsedMs(125_000)).toBe("2m 5s");
    expect(fmtElapsedMs(3_660_000)).toBe("1h 1m");
    expect(hostRoleRank("owner")).toBeGreaterThan(hostRoleRank("operator"));
    expect(hostRoleRank("operator")).toBeGreaterThan(hostRoleRank("viewer"));
    expect(hostRoleLabel("operator")).toBe("Operator");
  });

  it("renders supervisor_card preview in conversation list", () => {
    const conv = {
      id: "c1",
      kind: "group",
      name: "研发群",
      owner_id: "u1",
      peer: null,
      last_seq: 1,
      member_count: 3,
      unread_count: 0,
      has_mention: false,
      created_at: "2026-12-04T00:00:00Z",
      last_message: {
        id: "m1",
        conversation_id: "c1",
        seq: 1,
        sender_id: "sup1",
        sender_username: "sup_devbox",
        sender_name: "DevBox 主管",
        kind: "supervisor_card",
        content: "fallback",
        attachment: null,
        mentions: [],
        reply_to_id: null,
        reply_to_preview: null,
        edited_at: null,
        edit_version: 1,
        deleted_at: null,
        reactions: [],
        created_at: "2026-12-04T00:00:00Z",
        supervisor_card: {
          task_id: "t1",
          supervisor_bot_id: "sup1",
          supervisor_name: "DevBox 主管",
          host_id: "h1",
          host_name: "devbox",
          title: "升级依赖并验证",
          state: "running",
          can_drill_down: false,
        },
      },
    } satisfies ConversationView;

    const pv = convPreview(conv, { active: false, typing: false, meId: "u1" });
    expect(pv.text).toContain("[主管任务] 升级依赖并验证");
  });
});

describe("store supervisor & lazy turns reducers", () => {
  beforeEach(() => {
    setState(resetSessionState());
  });

  it("applies host_grants_updated, supervisor_upserted, supervisor_deleted, and supervisor_task_upserted", () => {
    const host = makeHost();
    setState({ acpHosts: [host] });

    const sup = makeSupervisor();
    setState(applyAcpEvent(getState(), "supervisor_upserted", { supervisor: sup }));
    expect(getState().supervisors).toHaveLength(1);
    expect(getState().acpHosts[0].supervisor?.username).toBe("sup_devbox");

    const task = makeTask();
    setState(applyAcpEvent(getState(), "supervisor_task_upserted", { task }));
    expect(getState().supervisorTasks[0].title).toBe("修复登录单测");

    setState(
      applyAcpEvent(getState(), "host_grants_updated", {
        host_id: "h1",
        grants: [
          {
            host_id: "h1",
            user: makeUser(),
            role: "owner",
            created_at: "2026-12-04T00:00:00Z",
          },
        ],
      }),
    );
    expect(getState().hostGrants.h1).toHaveLength(1);

    setState(
      applyAcpEvent(getState(), "supervisor_deleted", {
        bot_user_id: "sup1",
        host_id: "h1",
      }),
    );
    expect(getState().supervisors).toHaveLength(0);
    expect(getState().acpHosts[0].supervisor).toBeNull();
  });

  it("merges paginated session turns deduplicated and sorted by seq", () => {
    const sess: AcpSession = {
      id: "s1",
      workspace_id: "w1",
      agent_id: "ag1",
      title: "Worker",
      selected_model: "m1",
      thinking_level: "中",
      permission_policy: "auto_read",
      acp_session_key: null,
      running: false,
      diffs: [],
      rpc_logs: [],
      created_at: "2026-12-04T00:00:00Z",
      updated_at: "2026-12-04T00:00:00Z",
      turns: [
        {
          id: "turn2",
          session_id: "s1",
          seq: 2,
          role: "agent_text",
          status: "done",
          payload: { text: "old" },
          created_at: "2026-12-04T00:00:02Z",
          updated_at: "2026-12-04T00:00:02Z",
        },
      ],
    };
    setState({ acpSessions: [sess] });
    setState(
      mergeSessionTurns(getState(), {
        session: sess,
        has_more: false,
        turns: [
          {
            id: "turn2",
            session_id: "s1",
            seq: 2,
            role: "agent_text",
            status: "done",
            payload: { text: "updated" },
            created_at: "2026-12-04T00:00:02Z",
            updated_at: "2026-12-04T00:00:03Z",
          },
          {
            id: "turn1",
            session_id: "s1",
            seq: 1,
            role: "user",
            status: "done",
            payload: { text: "hi" },
            created_at: "2026-12-04T00:00:01Z",
            updated_at: "2026-12-04T00:00:01Z",
          },
        ],
      }),
    );
    const merged = getState().acpSessions[0];
    expect(getState().acpTurnsLoaded.s1).toBe(true);
    expect(merged.turns?.map((t) => t.seq)).toEqual([1, 2]);
    expect(merged.turns?.[1].payload.text).toBe("updated");
  });
});

describe("SupervisorTaskCard", () => {
  const baseCard: SupervisorCardView = {
    task_id: "t1",
    supervisor_bot_id: "sup1",
    supervisor_name: "DevBox 主管",
    host_id: "h1",
    host_name: "devbox",
    title: "跑全量 CI 并修复 lint",
    state: "running",
    progress_label: "步骤 2/3",
    agent_name: "Codex CLI",
    elapsed_ms: 65_000,
    can_drill_down: true,
  };

  it("renders drill-down button when can_drill_down is true", async () => {
    const onOpen = vi.fn();
    const el = await mount(<SupervisorTaskCard card={baseCard} onOpenTask={onOpen} />);
    expect(el.textContent).toContain("跑全量 CI 并修复 lint");
    expect(el.textContent).toContain("执行中");
    expect(el.textContent).toContain("1m 5s");
    const btn = el.querySelector<HTMLButtonElement>('[data-testid="supervisor-card-drill"]');
    expect(btn).not.toBeNull();
    await act(async () => {
      btn?.click();
    });
    expect(onOpen).toHaveBeenCalledWith("t1");
  });

  it("hides drill-down button and shows lock hint when can_drill_down is false", async () => {
    const el = await mount(
      <SupervisorTaskCard
        card={{ ...baseCard, can_drill_down: false, acp_session_id: null }}
      />,
    );
    expect(el.querySelector('[data-testid="supervisor-card-drill"]')).toBeNull();
    expect(el.querySelector('[data-testid="supervisor-card-locked"]')).not.toBeNull();
  });
});

describe("HostGrantsModal & SupervisorConfigModal", () => {
  beforeEach(() => {
    vi.restoreAllMocks();
    setState({
      ...resetSessionState(),
      me: makeUser(),
      acpHosts: [makeHost()],
      acpAgents: [
        {
          id: "ag1",
          host_id: "h1",
          preset: "codex",
          name: "Codex CLI",
          adapter: "acp",
          cmd: "codex-acp",
          env: {},
          short_tag: "CX",
          badge_bg: "#111",
          default_model: "gpt-5",
          model_options: ["gpt-5"],
          permission_override: "inherit",
          capabilities: [],
          status: "ready",
          created_at: "2026-12-04T00:00:00Z",
          updated_at: "2026-12-04T00:00:00Z",
        },
      ],
    });
  });

  it("shows friendly message on last_owner 409 conflict in HostGrantsModal", async () => {
    vi.spyOn(acp, "listGrants").mockResolvedValue([
      {
        host_id: "h1",
        user: makeUser(),
        role: "owner",
        created_at: "2026-12-04T00:00:00Z",
      },
    ]);
    vi.spyOn(acp, "deleteGrant").mockRejectedValue(
      new ApiError(409, "cannot remove last owner", { code: "last_owner" }),
    );
    vi.spyOn(auth, "searchUser").mockResolvedValue([]);

    const el = await mount(<HostGrantsModal host={makeHost()} onClose={() => {}} />);
    await flush();
    expect(el.textContent).toContain("@alice");

    const delBtn = el.querySelector<HTMLButtonElement>('button[aria-label="移除 alice"]');
    expect(delBtn).not.toBeNull();
    await act(async () => {
      delBtn?.click();
    });
    await flush();
    expect(el.textContent).toContain("至少需要保留一名 Owner");
  });

  it("switches tabs cleanly and shows masked secret hint in SupervisorConfigModal", async () => {
    const sup = makeSupervisor({
      driver_kind: "builtin_api",
      driver_config: { base_url: "https://api.example/v1", model: "m1", has_api_key: true },
    });
    vi.spyOn(supervisors, "get").mockResolvedValue(sup);
    vi.spyOn(supervisors, "listMemoryProposals").mockResolvedValue([]);
    vi.spyOn(supervisors, "listSchedules").mockResolvedValue([]);

    const host = makeHost({
      supervisor: {
        bot_user_id: "sup1",
        username: "sup_devbox",
        display_name: "DevBox 主管",
        driver_kind: "builtin_api",
        disabled: false,
      },
    });
    const el = await mount(<SupervisorConfigModal host={host} onClose={() => {}} />);
    await flush();
    expect(el.textContent).toContain("已加密保存，留空表示不修改");

    const tabs = Array.from(el.querySelectorAll<HTMLButtonElement>('button[role="tab"]'));
    const profileTab = tabs.find((b) => b.textContent?.includes("机器档案 L0"));
    expect(profileTab).toBeTruthy();
    await act(async () => {
      profileTab?.click();
    });
    await flush();
    expect(el.textContent).toContain("HOST.md（当前版本 v2）");

    const schedTab = tabs.find((b) => b.textContent?.includes("定时巡检"));
    expect(schedTab).toBeTruthy();
    await act(async () => {
      schedTab?.click();
    });
    await flush();
    expect(el.textContent).toContain("尚未配置定时巡检");
  });

  it("shows owner-only redaction hints for non-owners in SupervisorConfigModal", async () => {
    const sup = makeSupervisor({
      my_role: "operator",
      trigger_policy: "allowlist",
      allowed_sender_ids: [],
      notify_conv_ids: [],
      profile_md: "",
    });
    vi.spyOn(supervisors, "get").mockResolvedValue(sup);
    vi.spyOn(supervisors, "listMemoryProposals").mockResolvedValue([]);
    vi.spyOn(supervisors, "listSchedules").mockResolvedValue([]);

    const host = makeHost({
      my_role: "operator",
      supervisor: {
        bot_user_id: "sup1",
        username: "sup_devbox",
        display_name: "DevBox 主管",
        driver_kind: "acp_cli",
        disabled: false,
      },
    });
    const el = await mount(<SupervisorConfigModal host={host} onClose={() => {}} />);
    await flush();

    const tabs = Array.from(el.querySelectorAll<HTMLButtonElement>('button[role="tab"]'));
    const policyTab = tabs.find((b) => b.textContent?.includes("权限"));
    expect(policyTab).toBeTruthy();
    await act(async () => {
      policyTab?.click();
    });
    await flush();
    expect(el.textContent).toContain("仅 Owner 可查看白名单成员");
    expect(el.textContent).toContain("仅 Owner 可查看主动通知会话配置");
    expect(el.textContent).not.toContain("尚未添加白名单成员");

    const profileTab = tabs.find((b) => b.textContent?.includes("机器档案 L0"));
    expect(profileTab).toBeTruthy();
    await act(async () => {
      profileTab?.click();
    });
    await flush();
    expect(el.textContent).toContain("仅 Owner 可查看与编辑 HOST.md");
  });

  it("warns and disables creation when host is Local-Only", async () => {
    const localHost = makeHost({ ip: "Local-Only" });
    const el = await mount(<SupervisorConfigModal host={localHost} onClose={() => {}} />);
    expect(el.textContent).toContain("Local-Only");
    const createBtn = Array.from(el.querySelectorAll<HTMLButtonElement>("button")).find(
      (b) => b.textContent?.trim() === "开启主管",
    );
    expect(createBtn?.disabled).toBe(true);
  });
});
