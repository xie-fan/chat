import {
  acp,
  hostControlApi,
  isDesktopShell,
  supervisors,
  type HostOperationStatus,
} from "./api";
import type {
  AcpDirListing,
  AcpHostFileContent,
  AcpPermissionPolicy,
  AcpTurn,
  ApprovalDecision,
  BrainEventView,
  BrainRunDetailView,
  BrainRunView,
  DirectApiModelsResult,
  DirectSessionView,
  HostPairStatus,
  IdentityProfileBinding,
  LocalAgent,
  LocalProject,
  LocalScheduleView,
  ModelProfile,
  PendingReplyView,
  PermissionRuleView,
  ProjectCandidate,
  ReplyPreview,
  ScanRoot,
  SubagentDetailView,
  SubagentIdentity,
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

export interface ExecConfirmPayload {
  req_id: string;
  session_id?: string | null;
  cwd: string;
  command: string;
  env: Record<string, unknown>;
}

export interface ProbedAgentResult {
  installed: boolean;
  installable?: boolean;
  default_model?: string | null;
  models: string[];
  default_thinking?: string | null;
  thinking_options?: string[];
  model_thinking_options?: Record<string, string[]>;
  error?: string | null;
}

export type HostBridgeEvent =
  | { type: "host_status"; online: boolean; host_id: string | null }
  | { type: "exec_confirm_request" } & ExecConfirmPayload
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
  | { type: "direct_turn"; session_id: string; turn: AcpTurn };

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

  pairLocal: (args: {
    serverUrl: string;
    hostId: string;
    hostToken: string;
    accessToken: string;
    hostName: string;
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
  confirmExec: (reqId: string, allow: boolean) =>
    invoke<void>("acp_host_confirm_exec", { reqId, allow }),

  // ---- Filesystem & probe ----
  listDir: (path = "") => invoke<AcpDirListing>("acp_host_list_dir", { path }),
  readFile: (path: string, cwd?: string) =>
    invoke<AcpHostFileContent>("acp_host_read_file", { path, cwd: cwd ?? null }),
  probeWorkspace: (cwd: string) =>
    invoke<{ name: string; cwd: string; branch: string; branches: string[]; is_git?: boolean }>(
      "acp_host_probe_workspace",
      { cwd },
    ),
  gitCheckout: (cwd: string, branch: string) =>
    invoke<{ branch: string; branches: string[] }>("acp_host_git_checkout", { cwd, branch }),
  probeAgent: (args: { preset: string; cmd: string; env?: Record<string, string> }) =>
    invoke<ProbedAgentResult>("acp_host_probe_agent", {
      preset: args.preset,
      cmd: args.cmd,
      env: args.env ?? {},
    }),

  // ---- Local SQLite config ----
  listAgents: () => invoke<LocalAgent[]>("host_list_agents"),
  upsertAgent: (agent: Partial<LocalAgent> & { preset: string; name: string; cmd: string }) =>
    invoke<LocalAgent>("host_upsert_agent", { agent }),
  deleteAgent: (id: string) => invoke<void>("host_delete_agent", { id }),

  listScanRoots: () => invoke<ScanRoot[]>("host_list_scan_roots"),
  upsertScanRoot: (root: { id?: string; path: string; label?: string }) =>
    invoke<ScanRoot>("host_upsert_scan_root", { root }),
  deleteScanRoot: (id: string) => invoke<void>("host_delete_scan_root", { id }),

  listProjects: () => invoke<LocalProject[]>("host_list_projects"),
  upsertProject: (project: {
    id?: string;
    name: string;
    path: string;
    description?: string;
    is_favorite?: boolean;
  }) => invoke<LocalProject>("host_upsert_project", { project }),
  deleteProject: (id: string) => invoke<void>("host_delete_project", { id }),
  findProjects: (query: string, allowScanRoots = true) =>
    invoke<ProjectCandidate[]>("host_find_projects", { query, allowScanRoots }),

  listModelProfiles: () => invoke<ModelProfile[]>("host_list_model_profiles"),
  upsertModelProfile: (profile: {
    id?: string;
    name: string;
    description?: string;
    agent_id: string;
    model: string;
    thinking_level: string;
  }) => invoke<ModelProfile>("host_upsert_model_profile", { profile }),
  deleteModelProfile: (id: string) => invoke<void>("host_delete_model_profile", { id }),

  listIdentities: () => invoke<SubagentIdentity[]>("host_list_identities"),
  upsertIdentity: (
    identity: Partial<SubagentIdentity> & {
      name: string;
      profiles: IdentityProfileBinding[];
      permission_policy: AcpPermissionPolicy;
      mode: "read" | "write";
    },
  ) => invoke<SubagentIdentity>("host_upsert_identity", { identity }),
  deleteIdentity: (id: string) => invoke<void>("host_delete_identity", { id }),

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

  listPermissionRules: () => invoke<PermissionRuleView[]>("host_list_permission_rules"),
  deletePermissionRule: (id: string) => invoke<void>("host_delete_permission_rule", { id }),

  // ---- Local supervisor execution & subagents ----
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

  listSubagents: (conversationId?: string | null, limit = 80) =>
    invoke<SubagentRunView[]>("host_list_subagents", {
      conversationId: conversationId ?? null,
      limit,
    }),

  getSubagentDetail: (runId: string) =>
    invoke<SubagentDetailView>("host_get_subagent_detail", { runId }),

  cancelBrainRun: (opts: {
    runId?: string | null;
    conversationId?: string | null;
    cancelSubagents?: boolean;
    reason?: string;
  }) =>
    invoke<{ cancelled?: boolean; cancelled_subagents?: number }>("host_cancel_brain_run", {
      runId: opts.runId ?? null,
      conversationId: opts.conversationId ?? null,
      cancelSubagents: Boolean(opts.cancelSubagents),
      reason: opts.reason ?? null,
    }),

  cancelSubagent: (runId: string, reason?: string) =>
    invoke<void>("host_cancel_subagent", { runId, reason: reason ?? null }),

  followupSubagent: (runId: string, prompt: string) =>
    invoke<void>("host_followup_subagent", { runId, prompt }),

  listBrainRuns: (conversationId?: string | null, limit = 40) =>
    invoke<BrainRunDetailView[]>("host_list_brain_runs", {
      conversationId: conversationId ?? null,
      limit,
    }),

  listPendingReplies: (conversationId?: string | null) =>
    invoke<PendingReplyView[]>("host_list_pending_replies", {
      conversationId: conversationId ?? null,
    }),

  listPendingApprovals: (conversationId?: string | null) =>
    invoke<SupervisorApprovalView[]>("host_list_pending_approvals", {
      conversationId: conversationId ?? null,
    }),

  resolveApprovalLocal: (args: {
    approvalId: string;
    decision: ApprovalDecision;
    decidedByName?: string;
  }) => invoke<SupervisorApprovalView>("host_resolve_approval_local", args),

  mergeWorktree: (runId: string) =>
    invoke<{ ok: boolean; message: string }>("host_merge_worktree", { runId }),

  cleanupWorktree: (runId: string) =>
    invoke<void>("host_cleanup_worktree", { runId }),

  // ---- Desktop-only direct Agent tab ----
  listDirectSessions: () => invoke<DirectSessionView[]>("host_list_direct_sessions"),
  createDirectSession: (args: {
    agentId: string;
    cwd: string;
    title?: string;
    model?: string;
    thinkingLevel?: string;
    permissionPolicy?: AcpPermissionPolicy;
  }) => invoke<DirectSessionView>("host_create_direct_session", args),
  deleteDirectSession: (sessionId: string) =>
    invoke<void>("host_delete_direct_session", { sessionId }),
  getDirectTurns: (sessionId: string) =>
    invoke<AcpTurn[]>("host_get_direct_turns", { sessionId }),
  startDirectPrompt: (args: {
    sessionId: string;
    text: string;
    model?: string;
    thinkingLevel?: string;
    permissionPolicy?: AcpPermissionPolicy;
  }) => invoke<AcpTurn>("host_direct_prompt_start", args),
  cancelDirectPrompt: (sessionId: string) =>
    invoke<void>("host_direct_prompt_cancel", { sessionId }),
  replyDirectPermission: (reqId: string, optionId: string) =>
    invoke<void>("host_direct_permission_reply", { reqId, optionId }),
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

export interface RemoteOpWaitOptions {
  onPending?: (opId: string) => void;
  pollIntervalMs?: number;
  maxWaitMs?: number;
}

function isPendingHostOp<T>(value: unknown): value is HostOperationStatus<T> {
  return (
    typeof value === "object" &&
    value !== null &&
    (value as Record<string, unknown>).status === "pending_confirmation" &&
    typeof (value as Record<string, unknown>).op_id === "string"
  );
}

async function awaitRemoteOperation<T>(
  hostId: string,
  initial: T | HostOperationStatus<T>,
  opts?: RemoteOpWaitOptions,
): Promise<T> {
  if (!isPendingHostOp<T>(initial)) {
    return initial as T;
  }
  const opId = initial.op_id;
  opts?.onPending?.(opId);
  const pollIntervalMs = opts?.pollIntervalMs ?? 1000;
  const maxWaitMs = opts?.maxWaitMs ?? 65_000;
  const deadline = Date.now() + maxWaitMs;
  while (Date.now() < deadline) {
    await new Promise((r) => setTimeout(r, pollIntervalMs));
    const status = await hostControlApi.getOperation<T>(hostId, opId);
    if (status.status === "completed") {
      if (status.result != null) return status.result;
      throw new Error("宿主机操作已完成，但未返回结果");
    }
    if (status.status === "rejected" || status.status === "failed") {
      throw new Error(status.error || "宿主机拒绝或未能完成配置变更");
    }
  }
  throw new Error("等待宿主机桌面端确认超时，请稍后刷新查看最新状态");
}

/**
 * 统一的宿主控制面传输适配器：
 * - 当目标宿主就是当前桌面端本机宿主（`isLocal === true` 且处于桌面壳）时，直走 Tauri IPC (`hostBridge`)；
 * - 否则（Web / Android / 跨机控制其它在线宿主），走服务端 REST -> WebSocket Live RPC (`hostControlApi` / `acp` / `supervisors`)。
 */
export function createHostControl(target: HostControlTarget) {
  const useLocal = target.isLocal && isDesktopShell();
  const { hostId, supervisorBotId } = target;

  return {
    isLocal: useLocal,
    hostId,

    listDir: (path = ""): Promise<AcpDirListing> =>
      useLocal ? hostBridge.listDir(path) : acp.listDirs(hostId, path),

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

    listAgents: (): Promise<LocalAgent[]> =>
      useLocal ? hostBridge.listAgents() : hostControlApi.listAgents(hostId),
    upsertAgent: async (
      agent: Partial<LocalAgent> & { preset: string; name: string; cmd: string },
      opts?: RemoteOpWaitOptions,
    ): Promise<LocalAgent> => {
      if (useLocal) return hostBridge.upsertAgent(agent);
      const res = await hostControlApi.upsertAgent(hostId, agent);
      return awaitRemoteOperation<LocalAgent>(hostId, res, opts);
    },
    deleteAgent: (id: string): Promise<void> =>
      useLocal ? hostBridge.deleteAgent(id) : hostControlApi.deleteAgent(hostId, id),
    probeAgent: (args: {
      agentId?: string;
      preset: string;
      cmd: string;
      env?: Record<string, string>;
    }): Promise<ProbedAgentResult> => {
      if (useLocal) {
        return hostBridge.probeAgent({
          preset: args.preset,
          cmd: args.cmd,
          env: args.env,
        });
      }
      if (!args.agentId) {
        return Promise.reject(new Error("远端探测需要先保存 Agent 后再点击探测模型"));
      }
      return hostControlApi.probeAgent(hostId, args.agentId);
    },

    listModelProfiles: (): Promise<ModelProfile[]> =>
      useLocal ? hostBridge.listModelProfiles() : hostControlApi.listModelProfiles(hostId),
    upsertModelProfile: (profile: {
      id?: string;
      name: string;
      description?: string;
      agent_id: string;
      model: string;
      thinking_level: string;
    }): Promise<ModelProfile> =>
      useLocal
        ? hostBridge.upsertModelProfile(profile)
        : hostControlApi.upsertModelProfile(hostId, profile),
    deleteModelProfile: (id: string): Promise<void> =>
      useLocal
        ? hostBridge.deleteModelProfile(id)
        : hostControlApi.deleteModelProfile(hostId, id),

    listIdentities: (): Promise<SubagentIdentity[]> =>
      useLocal ? hostBridge.listIdentities() : hostControlApi.listIdentities(hostId),
    upsertIdentity: async (
      identity: Partial<SubagentIdentity> & {
        name: string;
        profiles: IdentityProfileBinding[];
        permission_policy: AcpPermissionPolicy;
        mode: "read" | "write";
      },
      opts?: RemoteOpWaitOptions,
    ): Promise<SubagentIdentity> => {
      if (useLocal) return hostBridge.upsertIdentity(identity);
      const res = await hostControlApi.upsertIdentity(hostId, identity);
      return awaitRemoteOperation<SubagentIdentity>(hostId, res, opts);
    },
    deleteIdentity: (id: string): Promise<void> =>
      useLocal ? hostBridge.deleteIdentity(id) : hostControlApi.deleteIdentity(hostId, id),

    listScanRoots: (): Promise<ScanRoot[]> =>
      useLocal ? hostBridge.listScanRoots() : hostControlApi.listScanRoots(hostId),
    upsertScanRoot: (root: { id?: string; path: string; label?: string }): Promise<ScanRoot> =>
      useLocal ? hostBridge.upsertScanRoot(root) : hostControlApi.upsertScanRoot(hostId, root),
    deleteScanRoot: (id: string): Promise<void> =>
      useLocal ? hostBridge.deleteScanRoot(id) : hostControlApi.deleteScanRoot(hostId, id),

    listProjects: (): Promise<LocalProject[]> =>
      useLocal ? hostBridge.listProjects() : hostControlApi.listProjects(hostId),
    upsertProject: (project: {
      id?: string;
      name: string;
      path: string;
      description?: string;
      is_favorite?: boolean;
    }): Promise<LocalProject> =>
      useLocal ? hostBridge.upsertProject(project) : hostControlApi.upsertProject(hostId, project),
    deleteProject: (id: string): Promise<void> =>
      useLocal ? hostBridge.deleteProject(id) : hostControlApi.deleteProject(hostId, id),
    findProjects: (query: string, allowScanRoots = true): Promise<ProjectCandidate[]> =>
      useLocal
        ? hostBridge.findProjects(query, allowScanRoots)
        : hostControlApi.findProjects(hostId, query),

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

    listPermissionRules: (): Promise<PermissionRuleView[]> =>
      useLocal
        ? hostBridge.listPermissionRules()
        : hostControlApi.listPermissionRules(hostId),
    deletePermissionRule: (id: string): Promise<void> =>
      useLocal
        ? hostBridge.deletePermissionRule(id)
        : hostControlApi.deletePermissionRule(hostId, id),

    mergeWorktree: (
      runId: string,
      opts?: { target_branch?: string; cleanup?: boolean },
    ): Promise<{ ok: boolean; message?: string; merged?: boolean }> => {
      if (useLocal) return hostBridge.mergeWorktree(runId);
      if (!supervisorBotId) {
        return Promise.reject(new Error("缺少主管标识，无法执行远端合并"));
      }
      return supervisors.mergeWorktree(supervisorBotId, runId, opts);
    },
    cleanupWorktree: (runId: string): Promise<void> => {
      if (useLocal) return hostBridge.cleanupWorktree(runId);
      if (!supervisorBotId) {
        return Promise.reject(new Error("缺少主管标识，无法执行远端清理"));
      }
      return supervisors.cleanupWorktree(supervisorBotId, runId).then(() => undefined);
    },
  };
}
