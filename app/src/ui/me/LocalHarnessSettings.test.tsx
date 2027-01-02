// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  acp,
  harnessApi,
  personalAgentApi,
  setServer,
  supervisors,
} from "../../api";
import type { HostBridgeEvent } from "../../hostBridge";
import { resetSessionState, setState } from "../../store";
import type {
  AntigravitySidecarStatus,
  HarnessHookStatus,
  HarnessMachineView,
  HostPairStatus,
  LocalMcpState,
  PersonalAgentHostView,
  PersonalAgentLocalSettingsPatch,
  PersonalAgentLocalSettingsView,
  UserPublic,
} from "../../types";
import * as Modal from "../Modal";
import LocalHarnessSettings from "./LocalHarnessSettings";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const invokeMock = vi.fn();
const hostListeners: Array<(ev: { payload: HostBridgeEvent }) => void> = [];

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (_event: string, cb: (ev: { payload: HostBridgeEvent }) => void) => {
    hostListeners.push(cb);
    return () => {
      const idx = hostListeners.indexOf(cb);
      if (idx >= 0) hostListeners.splice(idx, 1);
    };
  }),
}));

const SERVER = "http://127.0.0.1:18080";

const owner: UserPublic = {
  id: "u-owner-1",
  username: "owner",
  display_name: "Owner",
  role: "admin",
  last_seen_at: null,
};

const baseMachine: HarnessMachineView = {
  id: "mach-1",
  name: "Office-PC",
  send_policy: "auto",
  online: true,
  is_present: false,
  host_id: "host-1",
  last_used_at: null,
  last_message_at: null,
  last_message_preview: "",
  last_message_kind: null,
  unread_count: 0,
  message_count: 3,
  created_at: "2027-01-01T00:00:00Z",
};

const remoteHost: PersonalAgentHostView = {
  host_id: "host-1",
  name: "Office-PC",
  os: "windows",
  online: true,
  personal_agent_v1: true,
  my_role: "owner",
  grants_version: 4,
  bound_machine_id: "mach-1",
  bound_machine_name: "Office-PC",
  bound_at: "2027-01-01T00:00:00Z",
  local_tools_enabled: true,
  approval_mode: "auto_read",
  default_harness: "auto",
  allowed_roots: ["D:\\workspace\\nebula"],
  harnesses: [
    {
      id: "antigravity",
      enabled: true,
      capabilities: ["continue_only", "continue_session"],
      installed: true,
      available: true,
      supports_create: false,
    },
    {
      id: "codex",
      enabled: true,
      version: "0.42.0",
      capabilities: ["create_session", "continue_session", "image_attachments"],
      installed: true,
      available: true,
      supports_create: true,
    },
    { id: "pi", enabled: false, capabilities: [] },
    { id: "deepseek", enabled: false, capabilities: [] },
    { id: "claude", enabled: false, capabilities: [] },
  ],
  projects: [
    {
      id: "proj-a",
      name: "晨光登录页",
      aliases: ["登录页"],
      directories: ["D:\\workspace\\nebula"],
      native_harness: "antigravity",
      native_project_id: "proj-aurora",
      preferred_harness: "antigravity",
      source: "manual",
    },
    {
      id: "proj-b",
      name: "星云官网",
      aliases: ["官网"],
      directories: ["D:\\workspace\\nebula"],
      native_harness: "antigravity",
      native_project_id: "proj-web",
      preferred_harness: "codex",
      source: "manual",
    },
  ],
  capabilities: {
    protocol: "personal_agent_v1",
    direct_tools: ["list_dir", "read_file", "write_file", "run_command"],
    authorized_root_count: 1,
    antigravity_sidecar: {
      sidecar_id: "chat-personal-agent",
      detected: true,
      install_status: "installed",
      bridge_running: true,
      connected: true,
      agentapi_available: true,
      agentapi_error: null,
      supports_continue: true,
      supports_create_in_existing_project: false,
    },
  },
  snapshot_updated_at: "2027-01-01T01:00:00Z",
};

const baseHooks: HarnessHookStatus[] = [
  {
    id: "antigravity",
    name: "Antigravity",
    detected: true,
    status: "installed",
    config_path: "C:\\tmp\\.gemini\\config\\hooks.json",
    events: ["Stop"],
    note: null,
  },
  {
    id: "codex",
    name: "Codex",
    detected: true,
    status: "outdated",
    config_path: "C:\\tmp\\.codex\\hooks.json",
    events: ["Stop"],
    note: null,
  },
  {
    id: "pi",
    name: "Pi",
    detected: true,
    status: "not_installed",
    config_path: "C:\\tmp\\.pi\\agent\\extensions\\chat-notify.ts",
    events: ["agent_end", "tool_approval_requested"],
    note: "安装后在 Pi 执行 /reload",
  },
  {
    id: "deepseek",
    name: "DeepSeek Harness",
    detected: false,
    status: "not_installed",
    config_path: "C:\\tmp\\.dsh\\cordis.patch.yml",
    events: ["turn/end", "approval/request"],
    note: null,
  },
  {
    id: "claude",
    name: "Claude Code",
    detected: true,
    status: "installed",
    config_path: "C:\\tmp\\.claude\\settings.json",
    events: ["Stop", "PermissionRequest"],
    note: null,
  },
];

const baseSidecar: AntigravitySidecarStatus = {
  sidecar_id: "chat-personal-agent",
  display_name: "Chat Personal Agent",
  detected: true,
  install_status: "installed",
  sidecar_dir: "C:\\tmp\\.gemini\\config\\sidecars\\chat-personal-agent",
  config_path: "C:\\tmp\\.gemini\\config\\sidecars\\chat-personal-agent\\sidecar.json",
  script_path: "C:\\tmp\\.gemini\\config\\sidecars\\chat-personal-agent\\chat-sidecar.mjs",
  harness_enabled: false,
  bridge_running: true,
  connected: false,
  last_seen_at: null,
  sidecar_version: "1.0.0",
  agentapi_available: false,
  agentapi_mode: null,
  agentapi_error: "等待 Antigravity 桌面端启用 Sidecar",
  supports_continue: false,
  supports_create_in_existing_project: false,
  note: "在 Antigravity 桌面端 Sidecar 列表中启用 Chat Personal Agent",
};

function makeLocalSettings(
  overrides: Partial<PersonalAgentLocalSettingsView> = {},
): PersonalAgentLocalSettingsView {
  return {
    protocol: "personal_agent_v1",
    host_id: "host-1",
    account_user_id: owner.id,
    local_tools_enabled: false,
    local_tools_explicitly_set: false,
    approval_mode: "auto_read",
    allowed_roots: [],
    default_harness: "auto",
    harnesses: [
      { id: "antigravity", enabled: false, capabilities: ["continue_only"] },
      { id: "codex", enabled: false, capabilities: ["create_session", "continue_session"] },
      { id: "pi", enabled: false, capabilities: ["create_session", "continue_session"] },
      { id: "deepseek", enabled: false, capabilities: ["create_session", "continue_session"] },
      { id: "claude", enabled: false, capabilities: ["create_session", "continue_session"] },
    ],
    projects: [
      {
        id: "proj-existing",
        name: "核心仓库",
        aliases: ["主仓"],
        directories: ["D:\\tmp\\core"],
        native_harness: "codex",
        native_project_id: "core-native",
        preferred_harness: "codex",
        source: "manual",
      },
    ],
    capabilities: {
      protocol: "personal_agent_v1",
      direct_tools: ["list_dir", "read_file", "write_file", "run_command"],
      authorized_root_count: 1,
    },
    revision: 1,
    updated_at: "2027-01-01T00:00:00Z",
    discovery_active: true,
    discovered_projects: [
      {
        id: "cand-new",
        name: "sandbox-app",
        directories: ["D:\\tmp\\sandbox-app"],
        harness: "codex",
        harnesses: ["codex"],
        native_harness: "codex",
        native_project_id: "sb-1",
        source: "hook",
        last_seen_at: "2027-01-01T01:00:00Z",
        matched_project_id: null,
      },
      {
        id: "cand-merge",
        name: "核心仓库补充",
        directories: ["D:\\tmp\\core-sub"],
        harness: "codex",
        harnesses: ["codex"],
        native_harness: "codex",
        native_project_id: "core-native",
        source: "hook",
        last_seen_at: "2027-01-01T01:05:00Z",
        matched_project_id: "proj-existing",
      },
    ],
    ...overrides,
  };
}

const mounted: Array<{ root: Root; host: HTMLDivElement }> = [];

async function mount(node: React.ReactNode): Promise<HTMLDivElement> {
  const host = document.createElement("div");
  document.body.appendChild(host);
  const root = createRoot(host);
  mounted.push({ root, host });
  await act(async () => {
    root.render(node);
  });
  await act(async () => {
    await vi.dynamicImportSettled();
    await new Promise((r) => setTimeout(r, 0));
  });
  await act(async () => {
    await new Promise((r) => setTimeout(r, 0));
  });
  return host;
}

function setDesktop(on: boolean) {
  const w = globalThis as { __TAURI_INTERNALS__?: unknown };
  if (on) w.__TAURI_INTERNALS__ = { invoke: (...args: unknown[]) => invokeMock(...args) };
  else delete w.__TAURI_INTERNALS__;
}

function setInput(el: HTMLInputElement | HTMLTextAreaElement, value: string) {
  const proto = el instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
  Object.getOwnPropertyDescriptor(proto, "value")?.set?.call(el, value);
  el.dispatchEvent(new Event("input", { bubbles: true }));
}

beforeEach(() => {
  localStorage.clear();
  sessionStorage.clear();
  hostListeners.length = 0;
  invokeMock.mockReset();
  setServer(SERVER);
  setDesktop(false);
  setState({
    ...resetSessionState(),
    me: owner,
    wsReady: true,
    harnessMachines: [baseMachine],
    harnessLoaded: true,
  });
  vi.spyOn(harnessApi, "listMachines").mockResolvedValue({
    machines: [baseMachine],
    auto_cleanup_days: 7,
    present_token_id: null,
    present_updated_at: null,
  });
  vi.spyOn(acp, "bootstrap").mockResolvedValue({
    settings: { default_permission: "auto_read" },
    hosts: [],
    agents: [],
    workspaces: [],
    sessions: [],
  });
  vi.spyOn(supervisors, "list").mockResolvedValue([]);
});

afterEach(async () => {
  while (mounted.length) {
    const m = mounted.pop()!;
    await act(async () => m.root.unmount());
    m.host.remove();
  }
  setDesktop(false);
  vi.restoreAllMocks();
});

describe("LocalHarnessSettings (Web & Mobile + Desktop)", () => {
  it("renders read-only authorized host details, shared-dir projects, presence policies and legacy history entry on Web", async () => {
    vi.spyOn(personalAgentApi, "hosts").mockResolvedValue([remoteHost]);
    const setPresenceSpy = vi
      .spyOn(harnessApi, "setPresence")
      .mockResolvedValue({ present_token_id: "mach-1", present_updated_at: "2027-01-01T02:00:00Z" });
    const patchMachineSpy = vi
      .spyOn(harnessApi, "patchMachine")
      .mockResolvedValue({ ...baseMachine, send_policy: "muted" });
    const onOpenHistory = vi.fn();

    const el = await mount(<LocalHarnessSettings onOpenHistory={onOpenHistory} />);

    expect(el.textContent).toContain("Office-PC");
    expect(el.textContent).toContain("personal_agent_v1");
    expect(el.textContent).toContain("共享目录");
    expect(el.textContent).toContain("#proj-aurora");
    expect(el.textContent).toContain("#proj-web");
    expect(el.textContent).toContain("暂不支持新建到已有项目");
    expect(el.textContent).toContain("审批需原界面操作");
    // Web 绝不暴露可交互的本机控制开关，也不调桌面 IPC
    expect(el.querySelector('[role="switch"][aria-label="允许个人 Agent 控制本机"]')).toBeNull();
    expect(invokeMock).not.toHaveBeenCalled();

    // 在场切换与三档通知策略走现有 API
    const officePresenceBtn = Array.from(el.querySelectorAll("button")).find(
      (b) => b.textContent === "Office-PC" && b.closest("[data-presence-switcher]"),
    )!;
    await act(async () => officePresenceBtn.click());
    expect(setPresenceSpy).toHaveBeenCalledWith("mach-1");

    const policySelect = el.querySelector<HTMLSelectElement>('select[aria-label="Office-PC 通知策略"]')!;
    await act(async () => {
      policySelect.value = "muted";
      policySelect.dispatchEvent(new Event("change", { bubbles: true }));
    });
    expect(patchMachineSpy).toHaveBeenCalledWith("mach-1", { send_policy: "muted" });

    // 旧机器历史入口清晰可达
    await act(async () => {
      el.querySelector<HTMLButtonElement>('[data-testid="lh-open-legacy-history"]')!.click();
    });
    expect(onOpenHistory).toHaveBeenCalledOnce();
  });

  it("pairs fresh desktop install, reuses host/machine on retry without duplicate machines, and updates live online status via host:event", async () => {
    setDesktop(true);
    let paired = false;
    let online = false;
    vi.spyOn(personalAgentApi, "hosts").mockImplementation(async () =>
      paired ? [{ ...remoteHost, host_id: "host-1", name: "DevBox", online }] : [],
    );
    let mcpState: LocalMcpState = {
      account: { server_url: SERVER, user_id: owner.id },
      hostname: "DevBox",
      config_path: "C:\\tmp\\local-mcp.json",
      port: 17421,
      local_secret: "sec-1",
      running: true,
      error: null,
      binding: null,
    };
    setState({ localMcp: mcpState });

    const pairLocalApiSpy = vi.spyOn(acp, "pairLocal").mockResolvedValue({
      host_id: "host-1",
      host_token: "chost_secret_never_render",
      access_token: "at_secret",
      access_expires_in: 3600,
    });
    const createMachineSpy = vi.spyOn(harnessApi, "createMachine").mockResolvedValue({
      machine: { ...baseMachine, id: "mach-new", name: "DevBox", host_id: null },
      token: "ch_harn_secret_never_render",
    });

    let bindAttempts = 0;
    const settingsObj = makeLocalSettings();

    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "acp_host_local_policy") {
        return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
      }
      if (cmd === "acp_host_pair_status") {
        const st: HostPairStatus = paired
          ? { paired: true, host_id: "host-1", server_url: SERVER, host_name: "DevBox", online }
          : { paired: false, host_id: null, server_url: null, host_name: "", online: false };
        return st;
      }
      if (cmd === "acp_host_info") {
        return { install_id: "inst-1", name: "DevBox", os: "windows", roots: [] };
      }
      if (cmd === "acp_host_pair_local") {
        paired = true;
        online = false; // 模拟刚配对瞬间 WS 尚未就绪
        return { paired: true, host_id: "host-1", server_url: SERVER, host_name: "DevBox", online: false };
      }
      if (cmd === "host_list_pending_replies") return [];
      if (cmd === "local_mcp_get_state") return mcpState;
      if (cmd === "local_mcp_save_binding") {
        const b = args?.binding as { machine_id: string; machine_name: string };
        mcpState = {
          ...mcpState,
          binding: {
            enabled: true,
            machine_id: b.machine_id,
            machine_name: b.machine_name,
            auto_present_on_focus: true,
            auto_away_on_lock: true,
            host_id: null,
          },
        };
        return mcpState;
      }
      if (cmd === "host_bind_personal_agent_machine") {
        bindAttempts++;
        if (bindAttempts === 1) throw new Error("临时网络抖动，绑定失败");
        mcpState = {
          ...mcpState,
          binding: mcpState.binding ? { ...mcpState.binding, host_id: "host-1" } : null,
        };
        return {
          host_id: "host-1",
          machine_id: "mach-new",
          machine_name: "DevBox",
          my_role: "owner",
          bound_at: "2027-01-01T00:00:00Z",
        };
      }
      if (cmd === "host_get_personal_agent_settings") return settingsObj;
      if (cmd === "local_mcp_list_hooks") return baseHooks;
      if (cmd === "local_mcp_antigravity_sidecar_status") return baseSidecar;
      return undefined;
    });

    const el = await mount(<LocalHarnessSettings />);
    expect(el.querySelector('[data-testid="desktop-connection-status"]')?.textContent).toContain("未配对");

    // 首次点击：配对成功、建机器成功、绑定第 1 次失败
    await act(async () => {
      el.querySelector<HTMLButtonElement>('[data-testid="desktop-pair-bind-btn"]')!.click();
    });
    expect(el.querySelector('[data-testid="desktop-lh-error"]')?.textContent).toContain("临时网络抖动");
    expect(pairLocalApiSpy).toHaveBeenCalledTimes(1);
    expect(createMachineSpy).toHaveBeenCalledTimes(1);
    // 配对后尚未上线显示「连接中…」而非假离线
    expect(el.querySelector('[data-testid="desktop-connection-status"]')?.textContent).toContain("连接中");
    // 绝不把令牌渲染到页面
    expect(el.textContent).not.toContain("chost_secret");
    expect(el.textContent).not.toContain("ch_harn_secret");

    // 重试绑定：复用已配对宿主与已建机器，绝不重复建机器
    await act(async () => {
      el.querySelector<HTMLButtonElement>('[data-testid="desktop-pair-bind-btn"]')!.click();
    });
    expect(pairLocalApiSpy).toHaveBeenCalledTimes(1);
    expect(createMachineSpy).toHaveBeenCalledTimes(1);
    expect(bindAttempts).toBe(2);

    // 收到 host_status(online=true) 后状态立即同步为「已连接」
    online = true;
    await act(async () => {
      for (const listener of hostListeners) {
        listener({ payload: { type: "host_status", online: true, host_id: "host-1" } });
      }
      await new Promise((r) => setTimeout(r, 0));
    });
    expect(el.querySelector('[data-testid="desktop-connection-status"]')?.textContent).toContain("已连接");
    // 配对后顶栏应自动选中本机宿主标签并展示 personal_agent_v1 协议与角色徽章
    const activeTab = el.querySelector<HTMLButtonElement>('[role="tab"][aria-selected="true"]');
    expect(activeTab?.textContent).toContain("（本机）");
    expect(el.textContent).toContain("personal_agent_v1");
  });

  it("handles first-harness local opt-in, outdated hook auto-upgrade retry, candidate confirmation merge, and live discovery refresh", async () => {
    setDesktop(true);
    vi.spyOn(personalAgentApi, "hosts").mockResolvedValue([remoteHost]);
    vi.spyOn(Modal, "confirmDialog").mockResolvedValue(true);

    let currentSettings = makeLocalSettings();
    const capturedPatches: PersonalAgentLocalSettingsPatch[] = [];
    let getSettingsCalls: Array<{ rediscover?: boolean }> = [];
    let hooksList = [...baseHooks];

    setState({
      localMcp: {
        account: { server_url: SERVER, user_id: owner.id },
        hostname: "Office-PC",
        config_path: "C:\\tmp\\local-mcp.json",
        port: 17421,
        local_secret: "sec-1",
        running: true,
        error: null,
        binding: {
          enabled: true,
          machine_id: "mach-1",
          machine_name: "Office-PC",
          auto_present_on_focus: true,
          auto_away_on_lock: true,
          host_id: "host-1",
        },
      },
    });

    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "acp_host_local_policy") {
        return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
      }
      if (cmd === "acp_host_pair_status") {
        return { paired: true, host_id: "host-1", server_url: SERVER, host_name: "Office-PC", online: true };
      }
      if (cmd === "host_get_personal_agent_settings") {
        getSettingsCalls.push({ rediscover: Boolean(args?.rediscover) });
        return args?.rediscover
          ? { ...currentSettings, rediscovered_at: "2027-01-01T02:00:00Z" }
          : currentSettings;
      }
      if (cmd === "host_update_personal_agent_settings") {
        const patch = args?.patch as PersonalAgentLocalSettingsPatch;
        capturedPatches.push(patch);
        const nextHarnesses = currentSettings.harnesses.map((h) => {
          const p = patch.harnesses?.find((x) => x.id === h.id);
          return p && p.enabled !== undefined ? { ...h, enabled: p.enabled } : h;
        });
        const nextLocalTools =
          patch.local_tools_enabled !== undefined
            ? patch.local_tools_enabled
            : patch.enable_local_tools_on_first_harness !== undefined &&
                !currentSettings.local_tools_explicitly_set
              ? patch.enable_local_tools_on_first_harness
              : currentSettings.local_tools_enabled;
        const explicitSet =
          currentSettings.local_tools_explicitly_set ||
          patch.local_tools_enabled !== undefined ||
          patch.enable_local_tools_on_first_harness !== undefined;
        currentSettings = {
          ...currentSettings,
          local_tools_enabled: nextLocalTools,
          local_tools_explicitly_set: explicitSet,
          harnesses: nextHarnesses,
          projects: patch.projects ?? currentSettings.projects,
          revision: currentSettings.revision + 1,
        };
        if (patch.harnesses?.some((h) => h.id === "codex" && h.enabled)) {
          return {
            ...currentSettings,
            hook_upgrades: [
              {
                harness: "codex",
                action: "error",
                status: "error",
                error: "hooks.json 存在自定义配置冲突",
              },
            ],
          };
        }
        return currentSettings;
      }
      if (cmd === "local_mcp_list_hooks") return hooksList;
      if (cmd === "local_mcp_install_hook") {
        hooksList = hooksList.map((h) =>
          h.id === args?.harness ? { ...h, status: "installed" } : h,
        );
        return hooksList;
      }
      if (cmd === "local_mcp_antigravity_sidecar_status") return baseSidecar;
      return undefined;
    });

    const el = await mount(<LocalHarnessSettings />);

    // 首次接入勾选框默认勾选，用户可取消，且生效后记住选择
    const optInCheckbox = el.querySelector<HTMLInputElement>(
      '[data-testid="first-harness-local-optin"] input[type="checkbox"]',
    )!;
    expect(optInCheckbox.checked).toBe(true);
    await act(async () => optInCheckbox.click());
    expect(optInCheckbox.checked).toBe(false);

    // 启用 Codex：携带 enable_local_tools_on_first_harness: false，且遇到旧 Hook 升级失败时展示重试按钮
    const codexSwitch = el.querySelector<HTMLInputElement>('input[aria-label="启用 Codex"]')!;
    await act(async () => codexSwitch.click());
    expect(capturedPatches[0]).toEqual({
      harnesses: [{ id: "codex", enabled: true }],
      enable_local_tools_on_first_harness: false,
    });
    expect(el.querySelector('[data-testid="first-harness-local-optin"]')).toBeNull();
    const upgradeErr = el.querySelector('[data-testid="hook-upgrade-err-codex"]');
    expect(upgradeErr?.textContent).toContain("hooks.json 存在自定义配置冲突");

    // 点击重试升级调用 local_mcp_install_hook("codex")
    const retryBtn = upgradeErr!.querySelector<HTMLButtonElement>("button")!;
    await act(async () => retryBtn.click());
    expect(invokeMock).toHaveBeenCalledWith("local_mcp_install_hook", { harness: "codex" });

    // 合并已有项目的自动发现候选：仅追加目录，保留原 name/aliases/preferred_harness
    const mergeCard = el.querySelector('[data-testid="discovered-candidate-cand-merge"]')!;
    await act(async () => mergeCard.querySelector<HTMLButtonElement>("button")!.click());
    const mergePatch = capturedPatches[capturedPatches.length - 1];
    expect(mergePatch.projects?.[0]).toMatchObject({
      id: "proj-existing",
      name: "核心仓库",
      aliases: ["主仓"],
      preferred_harness: "codex",
      native_project_id: "core-native",
      source: "manual",
      directories: ["D:\\tmp\\core", "D:\\tmp\\core-sub"],
    });

    // 确认新候选：以 source="manual" 新增
    const newCandCard = el.querySelector('[data-testid="discovered-candidate-cand-new"]')!;
    await act(async () => newCandCard.querySelector<HTMLButtonElement>("button")!.click());
    const addPatch = capturedPatches[capturedPatches.length - 1];
    expect(addPatch.projects?.some((p) => p.name === "sandbox-app" && p.source === "manual")).toBe(
      true,
    );

    // 收到 pa_discovered_projects_updated 自动触发重拉
    const beforeCalls = getSettingsCalls.length;
    await act(async () => {
      for (const listener of hostListeners) {
        listener({
          payload: {
            type: "pa_discovered_projects_updated",
            host_id: "host-1",
            account_user_id: owner.id,
          },
        });
      }
      await new Promise((r) => setTimeout(r, 0));
    });
    expect(getSettingsCalls.length).toBeGreaterThan(beforeCalls);

    // 手动重新发现传 rediscover: true
    const rediscoverBtn = Array.from(el.querySelectorAll("button")).find(
      (b) => b.textContent?.includes("重新发现"),
    )!;
    await act(async () => rediscoverBtn.click());
    expect(getSettingsCalls.some((c) => c.rediscover)).toBe(true);

    // 确认新增项目表单可保存多目录 + 别名 + 原生项目 ID
    const addBtn = Array.from(el.querySelectorAll("button")).find(
      (b) => b.textContent?.includes("新增项目"),
    )!;
    await act(async () => addBtn.click());
    await act(async () => {
      setInput(el.querySelector<HTMLInputElement>("#lh-proj-name")!, "双目录项目");
      setInput(
        el.querySelector<HTMLTextAreaElement>("#lh-proj-dirs")!,
        "D:\\tmp\\dir-1\nD:\\tmp\\dir-2",
      );
      setInput(el.querySelector<HTMLInputElement>("#lh-proj-aliases")!, "别名甲, 别名乙");
      setInput(el.querySelector<HTMLInputElement>("#lh-proj-native-id")!, "nat-42");
    });
    const saveProjBtn = Array.from(el.querySelectorAll("button")).find(
      (b) => b.textContent === "保存项目",
    )!;
    await act(async () => saveProjBtn.click());
    const manualPatch = capturedPatches[capturedPatches.length - 1];
    expect(
      manualPatch.projects?.find((p) => p.name === "双目录项目"),
    ).toMatchObject({
      name: "双目录项目",
      directories: ["D:\\tmp\\dir-1", "D:\\tmp\\dir-2"],
      aliases: ["别名甲", "别名乙"],
      native_project_id: "nat-42",
      source: "manual",
    });
  });

  it("forces real re-pairing on fatal host error when clicking 重新配对并绑定 (H-25)", async () => {
    setDesktop(true);
    vi.spyOn(personalAgentApi, "hosts").mockResolvedValue([remoteHost]);
    let lastError: string | null = "宿主连接被服务端拒绝，请重新配对";
    let online = false;

    setState({
      localMcp: {
        account: { server_url: SERVER, user_id: owner.id },
        hostname: "Office-PC",
        config_path: "C:\\tmp\\local-mcp.json",
        port: 17421,
        local_secret: "sec-1",
        running: true,
        error: null,
        binding: {
          enabled: true,
          machine_id: "mach-1",
          machine_name: "Office-PC",
          auto_present_on_focus: true,
          auto_away_on_lock: true,
          host_id: "host-1",
        },
      },
    });

    const pairLocalApiSpy = vi.spyOn(acp, "pairLocal").mockResolvedValue({
      host_id: "host-1-repaired",
      host_token: "chost_repaired",
      access_token: "at_repaired",
      access_expires_in: 3600,
    });

    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "acp_host_local_policy") {
        return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
      }
      if (cmd === "acp_host_pair_status") {
        return {
          paired: true,
          host_id: "host-1",
          server_url: SERVER,
          host_name: "Office-PC",
          online,
          last_error: lastError,
        } satisfies HostPairStatus;
      }
      if (cmd === "acp_host_info") {
        return { install_id: "inst-1", name: "Office-PC", os: "windows", roots: [] };
      }
      if (cmd === "acp_host_pair_local") {
        lastError = null;
        online = true;
        return {
          paired: true,
          host_id: "host-1-repaired",
          server_url: SERVER,
          host_name: "Office-PC",
          online: true,
          last_error: null,
        } satisfies HostPairStatus;
      }
      if (cmd === "host_bind_personal_agent_machine") {
        return {
          host_id: "host-1-repaired",
          machine_id: "mach-1",
          machine_name: "Office-PC",
          my_role: "owner",
          bound_at: "2027-01-01T00:00:00Z",
        };
      }
      if (cmd === "host_get_personal_agent_settings") return makeLocalSettings();
      if (cmd === "local_mcp_get_state") return getLocalMcpSnapshot();
      if (cmd === "local_mcp_list_hooks") return baseHooks;
      if (cmd === "local_mcp_antigravity_sidecar_status") return baseSidecar;
      return undefined;
    });

    function getLocalMcpSnapshot(): LocalMcpState {
      return {
        account: { server_url: SERVER, user_id: owner.id },
        hostname: "Office-PC",
        config_path: "C:\\tmp\\local-mcp.json",
        port: 17421,
        local_secret: "sec-1",
        running: true,
        error: null,
        binding: {
          enabled: true,
          machine_id: "mach-1",
          machine_name: "Office-PC",
          auto_present_on_focus: true,
          auto_away_on_lock: true,
          host_id: "host-1",
        },
      };
    }

    const el = await mount(<LocalHarnessSettings />);
    expect(el.querySelector('[data-testid="desktop-connection-status"]')?.textContent).toContain("连接已断开");
    const repairBtn = el.querySelector<HTMLButtonElement>('[data-testid="desktop-pair-bind-btn"]')!;
    expect(repairBtn.textContent).toBe("重新配对并绑定");

    await act(async () => {
      repairBtn.click();
    });

    expect(pairLocalApiSpy).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith(
      "acp_host_pair_local",
      expect.objectContaining({ hostId: "host-1-repaired" }),
    );
    expect(invokeMock).toHaveBeenCalledWith(
      "host_bind_personal_agent_machine",
      expect.objectContaining({ machineId: "mach-1" }),
    );
    expect(el.querySelector('[data-testid="desktop-lh-info"]')?.textContent).toContain(
      "本机已完成配对并绑定通知身份",
    );
  });

  it("catches project save rejections on delete, promote, and candidate confirm without unhandled rejections (M-40)", async () => {
    setDesktop(true);
    vi.spyOn(personalAgentApi, "hosts").mockResolvedValue([remoteHost]);

    const settingsWithUnconfirmed = makeLocalSettings({
      projects: [
        {
          id: "proj-existing",
          name: "核心仓库",
          aliases: ["主仓"],
          directories: ["D:\\tmp\\core"],
          native_harness: "codex",
          native_project_id: "core-native",
          preferred_harness: "codex",
          source: "manual",
        },
        {
          id: "proj-unconfirmed",
          name: "待确认项目",
          aliases: [],
          directories: ["D:\\tmp\\unconfirmed"],
          native_harness: null,
          native_project_id: null,
          preferred_harness: null,
          source: "hook",
        },
      ],
    });

    setState({
      localMcp: {
        account: { server_url: SERVER, user_id: owner.id },
        hostname: "Office-PC",
        config_path: "C:\\tmp\\local-mcp.json",
        port: 17421,
        local_secret: "sec-1",
        running: true,
        error: null,
        binding: {
          enabled: true,
          machine_id: "mach-1",
          machine_name: "Office-PC",
          auto_present_on_focus: true,
          auto_away_on_lock: true,
          host_id: "host-1",
        },
      },
    });

    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "acp_host_local_policy") {
        return { allow_all_local: false, cloud_control_enabled: true, approved_count: 0 };
      }
      if (cmd === "acp_host_pair_status") {
        return { paired: true, host_id: "host-1", server_url: SERVER, host_name: "Office-PC", online: true };
      }
      if (cmd === "host_get_personal_agent_settings") return settingsWithUnconfirmed;
      if (cmd === "host_update_personal_agent_settings") {
        throw new Error("保存项目失败");
      }
      if (cmd === "local_mcp_list_hooks") return baseHooks;
      if (cmd === "local_mcp_antigravity_sidecar_status") return baseSidecar;
      return undefined;
    });

    const unhandled: unknown[] = [];
    const onUnhandled = (ev: PromiseRejectionEvent) => {
      unhandled.push(ev.reason);
      ev.preventDefault();
    };
    window.addEventListener("unhandledrejection", onUnhandled);

    try {
      const el = await mount(<LocalHarnessSettings />);

      // 1. 删除已授权项目失败
      const removeBtn = el.querySelector<HTMLButtonElement>('button[aria-label="移除项目 核心仓库"]')!;
      await act(async () => {
        removeBtn.click();
        await new Promise((r) => setTimeout(r, 0));
      });
      expect(el.querySelector('[data-testid="desktop-lh-error"]')?.textContent).toContain("保存项目失败");

      // 2. 确认待授权旧项目失败
      const promoteBtn = Array.from(el.querySelectorAll<HTMLButtonElement>("button")).find(
        (b) => b.textContent === "确认授权" && !b.closest('[data-testid^="discovered-candidate-"]'),
      )!;
      await act(async () => {
        promoteBtn.click();
        await new Promise((r) => setTimeout(r, 0));
      });
      expect(el.querySelector('[data-testid="desktop-lh-error"]')?.textContent).toContain("保存项目失败");

      // 3. 确认自动发现候选失败
      const confirmCandBtn = el.querySelector<HTMLButtonElement>(
        '[data-testid="discovered-candidate-cand-new"] button',
      )!;
      await act(async () => {
        confirmCandBtn.click();
        await new Promise((r) => setTimeout(r, 0));
      });
      expect(el.querySelector('[data-testid="desktop-lh-error"]')?.textContent).toContain("保存项目失败");

      expect(unhandled).toEqual([]);
    } finally {
      window.removeEventListener("unhandledrejection", onUnhandled);
    }
  });
});
