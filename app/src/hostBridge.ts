import { hostControlApi, isDesktopShell } from "./api";
import type {
  AcpTurn,
  BrainEventView,
  BrainRunDetailView,
  BrainRunView,
  DirectApiModelsResult,
  DirectSessionView,
  HostHarnessBindingView,
  HostPairStatus,
  LocalBinding,
  LocalScheduleView,
  PendingReplyView,
  PersonalAgentLocalSettingsPatch,
  PersonalAgentLocalSettingsUpdateResult,
  PersonalAgentLocalSettingsView,
  ReplyPreview,
  SubagentRunView,
  SupervisorActivityState,
  SupervisorApprovalView,
  SupervisorConfigCasResult,
  SupervisorLocalConfig,
  SupervisorLocalConfigPatch,
} from "./types";

export interface StagedAttachmentPayload {
  attachment_id?: string | null;
  file_name: string;
  mime: string;
  size: number;
  width?: number | null;
  height?: number | null;
  duration_ms?: number | null;
  local_path?: string | null;
}

export interface LocalPolicyView {
  allow_all_local: boolean;
  cloud_control_enabled: boolean;
  approved_count: number;
}

export type HostBridgeEvent =
  | { type: "host_status"; online: boolean; host_id: string | null }
  | { type: "supervisor_step" } & SupervisorActivityState
  | { type: "supervisor_local_reply" } & PendingReplyView
  | {
      type: "reply_status_updated";
      id: string;
      conversation_id: string;
      reply_client_msg_id: string;
      status: PendingReplyView["status"];
      server_msg_id?: string | null;
      error_text?: string | null;
    }
  | {
      type: "message_id_bound";
      conversation_id: string;
      client_msg_id: string;
      server_msg_id: string;
      server_seq: number;
    }
  | { type: "subagent_upserted"; run: SubagentRunView }
  | { type: "subagent_turn"; run_id: string; turn: AcpTurn }
  | { type: "brain_run_upserted"; run: BrainRunView }
  | { type: "brain_event"; run_id: string; conversation_id: string; event: BrainEventView }
  | { type: "approval_created"; conversation_id: string; approval: SupervisorApprovalView }
  | { type: "approval_updated"; conversation_id: string; approval: SupervisorApprovalView }
  | { type: "direct_session_upserted"; session: DirectSessionView }
  | { type: "direct_turn"; session_id: string; turn: AcpTurn }
  | { type: "pa_discovered_projects_updated"; host_id: string; account_user_id: string };

async function invoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  if (__IS_DESKTOP_TARGET__ && isDesktopShell()) {
    const core = await import("@tauri-apps/api/core");
    return core.invoke<T>(cmd, args);
  }
  throw new Error("仅桌面客户端支持本机宿主直连操作");
}

export async function listenHostEvents(
  handler: (event: HostBridgeEvent) => void,
): Promise<() => void> {
  if (__IS_DESKTOP_TARGET__ && isDesktopShell()) {
    const { listen } = await import("@tauri-apps/api/event");
    return listen<HostBridgeEvent>("host:event", (ev) => {
      if (ev.payload && typeof ev.payload.type === "string") {
        handler(ev.payload);
      }
    });
  }
  return () => {};
}

const desktopHostBridge = {
  // ---- Pairing & lifecycle ----
  pairStatus: (): Promise<HostPairStatus> =>
    isDesktopShell()
      ? invoke<HostPairStatus>("acp_host_pair_status").catch(() => ({
          paired: false,
          host_id: null,
          server_url: null,
          host_name: "",
          online: false,
        }))
      : Promise.resolve({
          paired: false,
          host_id: null,
          server_url: null,
          host_name: "",
          online: false,
        }),

  setActiveAccount: (args: {
    serverUrl: string | null;
    accountUserId: string | null;
    accessToken?: string | null;
  }) => invoke<HostPairStatus>("host_set_active_account", args),

  pairLocal: (args: {
    serverUrl: string;
    hostId: string;
    hostToken: string;
    accessToken: string;
    hostName: string;
    accountUserId?: string | null;
  }) => invoke<HostPairStatus>("acp_host_pair_local", args),

  unpairLocal: () => invoke<HostPairStatus>("acp_host_unpair_local"),
  startEmbedded: () => invoke<HostPairStatus>("acp_host_start_embedded"),
  stop: (keepPaired = true) => invoke<void>("acp_host_stop", { keepPaired }),
  info: () =>
    invoke<{
      host_id?: string | null;
      install_id: string;
      name: string;
      os: string;
      roots: string[];
    }>("acp_host_info"),

  localPolicy: () => invoke<LocalPolicyView>("acp_host_local_policy"),
  setLocalAllowAll: (enabled: boolean) =>
    invoke<LocalPolicyView>("acp_host_set_local_allow_all", { enabled }),
  setCloudControl: (enabled: boolean) =>
    invoke<LocalPolicyView>("acp_host_set_cloud_control", { enabled }),

  // ---- Personal Agent local desktop settings & host-machine binding ----
  getPersonalAgentSettings: (args?: {
    serverUrl?: string | null;
    accountUserId?: string | null;
    rediscover?: boolean;
  }) =>
    invoke<PersonalAgentLocalSettingsView>("host_get_personal_agent_settings", {
      serverUrl: args?.serverUrl ?? null,
      accountUserId: args?.accountUserId ?? null,
      rediscover: args?.rediscover ?? false,
    }),

  updatePersonalAgentSettings: (args: {
    patch: PersonalAgentLocalSettingsPatch;
    serverUrl?: string | null;
    accountUserId?: string | null;
  }) =>
    invoke<PersonalAgentLocalSettingsUpdateResult>("host_update_personal_agent_settings", {
      patch: args.patch,
      serverUrl: args.serverUrl ?? null,
      accountUserId: args.accountUserId ?? null,
    }),

  bindPersonalAgentMachine: (args: {
    accessToken?: string | null;
    machineId?: string | null;
  }) =>
    invoke<HostHarnessBindingView>("host_bind_personal_agent_machine", {
      accessToken: args.accessToken ?? null,
      machineId: args.machineId ?? null,
    }),

  unbindPersonalAgentMachine: (args?: { accessToken?: string | null }) =>
    invoke<{ unbound_host_id: string | null; binding: LocalBinding | null }>(
      "host_unbind_personal_agent_machine",
      { accessToken: args?.accessToken ?? null },
    ),

  // ---- Built-in Supervisor SQLite config ----
  getSupervisorConfig: () => invoke<SupervisorLocalConfig>("host_get_supervisor_config"),
  setSupervisorConfig: (config: SupervisorLocalConfig) =>
    invoke<SupervisorLocalConfig>("host_set_supervisor_config", { config }),
  compareAndSwapSupervisorConfig: (
    expectedVersion: number,
    config: SupervisorLocalConfig,
  ) =>
    invoke<SupervisorConfigCasResult>("host_compare_and_swap_supervisor_config", {
      expectedVersion,
      config,
    }),
  listDirectApiModels: (args?: { apiBaseUrl?: string; apiKey?: string }) =>
    invoke<DirectApiModelsResult>("host_list_direct_api_models", {
      apiBaseUrl: args?.apiBaseUrl ?? null,
      apiKey: args?.apiKey ?? null,
    }),

  listSchedules: (conversationId?: string) =>
    invoke<LocalScheduleView[]>("host_list_schedules", {
      conversationId: conversationId ?? null,
    }),
  upsertSchedule: (
    schedule: Partial<LocalScheduleView> & {
      conversation_id: string;
      name: string;
      schedule_kind: "once" | "interval" | "cron";
      prompt: string;
    },
  ) => invoke<LocalScheduleView>("host_upsert_schedule", { schedule }),
  deleteSchedule: (id: string) => invoke<void>("host_delete_schedule", { id }),

  // ---- Local supervisor execution & brain history ----
  sendLocalSupervisorMessage: (args: {
    conversationId: string;
    clientMsgId: string;
    content: string;
    senderUserId: string;
    senderName: string;
    replyToId?: string | null;
    attachment?: StagedAttachmentPayload | null;
    replyToPreview?: ReplyPreview | null;
    aiContext?: import("./types").AiContext | null;
  }) => invoke<{ brain_run_id: string }>("host_supervisor_send_local", args),

  stageLocalAttachment: (args: {
    fileName: string;
    mime: string;
    dataBase64: string;
  }) => invoke<StagedAttachmentPayload>("host_stage_local_attachment", args),

  readStagedAttachment: (localPath: string) =>
    invoke<string>("host_read_staged_attachment", { localPath }),

  discardLocalSupervisorMessage: (clientMsgId: string) =>
    invoke<void>("host_supervisor_discard_local", { clientMsgId }),

  cancelBrainRun: (opts: {
    runId?: string | null;
    conversationId?: string | null;
    reason?: string;
  }) =>
    invoke<{ cancelled?: boolean }>("host_cancel_brain_run", {
      runId: opts.runId ?? null,
      conversationId: opts.conversationId ?? null,
      reason: opts.reason ?? null,
    }),

  listBrainRuns: (conversationId?: string | null, limit = 40) =>
    invoke<BrainRunDetailView[]>("host_list_brain_runs", {
      conversationId: conversationId ?? null,
      limit,
    }),

  listPendingReplies: (conversationId?: string | null) =>
    invoke<PendingReplyView[]>("host_list_pending_replies", {
      conversationId: conversationId ?? null,
    }),
};

const WEB_HOST_BRIDGE_STUB = new Proxy({} as typeof desktopHostBridge, {
  get() {
    return () => Promise.reject(new Error("仅桌面客户端支持本机宿主直连"));
  },
});

export const hostBridge: typeof desktopHostBridge = __IS_DESKTOP_TARGET__
  ? desktopHostBridge
  : WEB_HOST_BRIDGE_STUB;

export interface HostControlTarget {
  hostId: string;
  isLocal: boolean;
  supervisorBotId?: string;
}

/**
 * 统一的宿主控制面传输适配器（精简内置 Agent 版）：
 * - 当目标宿主就是当前桌面端本机宿主时，直走 Tauri IPC (`hostBridge`)；
 * - 否则（Web / Android / 跨机控制其它在线宿主），走服务端 REST -> WebSocket Live RPC (`hostControlApi`)。
 */
export function createHostControl(target: HostControlTarget) {
  const useLocal = target.isLocal && isDesktopShell();
  const { hostId } = target;

  return {
    isLocal: useLocal,
    hostId,

    getSupervisorConfig: (): Promise<SupervisorLocalConfig> =>
      useLocal
        ? hostBridge.getSupervisorConfig()
        : hostControlApi.getSupervisorConfig(hostId),
    setSupervisorConfig: (
      config: SupervisorLocalConfig | SupervisorLocalConfigPatch,
    ): Promise<SupervisorLocalConfig> =>
      useLocal
        ? hostBridge.setSupervisorConfig(config as SupervisorLocalConfig)
        : hostControlApi.setSupervisorConfig(hostId, config),
    listDirectApiModels: (args?: {
      apiBaseUrl?: string;
      apiKey?: string;
    }): Promise<DirectApiModelsResult> =>
      useLocal
        ? hostBridge.listDirectApiModels(args)
        : hostControlApi.listDirectApiModels(hostId),

    listSchedules: (conversationId?: string): Promise<LocalScheduleView[]> =>
      useLocal
        ? hostBridge.listSchedules(conversationId)
        : hostControlApi.listSchedules(hostId),
    upsertSchedule: (
      schedule: Partial<LocalScheduleView> & {
        conversation_id: string;
        name: string;
        schedule_kind: "once" | "interval" | "cron";
        prompt: string;
      },
    ): Promise<LocalScheduleView> =>
      useLocal
        ? hostBridge.upsertSchedule(schedule)
        : hostControlApi.upsertSchedule(hostId, schedule),
    deleteSchedule: (id: string): Promise<void> =>
      useLocal ? hostBridge.deleteSchedule(id) : hostControlApi.deleteSchedule(hostId, id),
  };
}
