import type {
  ApprovalStatus,
  HostRole,
  SubagentRunStatus,
  SupervisorDriverKind,
  SupervisorTriggerPolicy,
  UserPublic,
} from "../../types";

export function isSupervisorUser(u?: Pick<UserPublic, "account_kind"> | null): boolean {
  return u?.account_kind === "supervisor";
}

export function isPlainBotUser(u?: Pick<UserPublic, "is_bot" | "account_kind"> | null): boolean {
  return Boolean(u?.is_bot) && u?.account_kind !== "supervisor";
}

export function userRoleBadgeText(u?: Pick<UserPublic, "is_bot" | "account_kind"> | null): string | null {
  if (isSupervisorUser(u)) return "主管";
  if (u?.is_bot) return "机器人";
  return null;
}

export function isSubagentActive(status: SubagentRunStatus | string): boolean {
  return status === "pending" || status === "running" || status === "waiting_approval";
}

export function subagentStateMeta(status: SubagentRunStatus | string): {
  label: string;
  tone: "run" | "warn" | "ok" | "err" | "muted";
} {
  switch (status) {
    case "pending":
      return { label: "排队中", tone: "muted" };
    case "running":
      return { label: "运行中", tone: "run" };
    case "waiting_approval":
      return { label: "待审批", tone: "warn" };
    case "completed":
      return { label: "已完成", tone: "ok" };
    case "failed":
      return { label: "失败", tone: "err" };
    case "cancelled":
      return { label: "已取消", tone: "muted" };
    case "timed_out":
      return { label: "已超时", tone: "err" };
    default:
      return { label: status || "未知", tone: "muted" };
  }
}

export function approvalStatusMeta(status: ApprovalStatus | string): {
  label: string;
  symbol: string;
  tone: "warn" | "ok" | "err" | "muted";
} {
  switch (status) {
    case "pending":
      return { label: "待确认", symbol: "!", tone: "warn" };
    case "allow_once":
      return { label: "已允许一次", symbol: "✓", tone: "ok" };
    case "allow_always":
      return { label: "已始终允许", symbol: "✓", tone: "ok" };
    case "reject_once":
      return { label: "已拒绝", symbol: "✕", tone: "err" };
    case "reject_always":
      return { label: "已始终拒绝", symbol: "✕", tone: "err" };
    case "timed_out":
      return { label: "已超时自动拒绝", symbol: "⏱", tone: "muted" };
    case "cancelled":
      return { label: "已取消", symbol: "—", tone: "muted" };
    default:
      return { label: status, symbol: "·", tone: "muted" };
  }
}

export function approvalShortStatus(status: ApprovalStatus | string): string {
  switch (status) {
    case "pending":
      return "待审批";
    case "allow_once":
    case "allow_always":
      return "已允许";
    case "reject_once":
    case "reject_always":
      return "已拒绝";
    case "timed_out":
      return "已超时";
    case "cancelled":
      return "已取消";
    default:
      return status || "待处理";
  }
}

export function brainTriggerLabel(kind?: string | null): string {
  switch (kind) {
    case "chat":
    case "chat_message":
      return "用户消息";
    case "subagent_done":
      return "子代理汇报";
    case "approval_resolved":
      return "审批结果";
    case "schedule":
    case "cron":
      return "定时巡检";
    case "delegation":
      return "跨机委派";
    case "unknown":
      return "未知触发";
    default:
      return kind || "唤醒";
  }
}

export function brainStatusMeta(status?: string | null): {
  label: string;
  tone: "run" | "ok" | "err" | "muted";
} {
  switch (status) {
    case "completed":
      return { label: "已完成", tone: "ok" };
    case "running":
      return { label: "推理中", tone: "run" };
    case "pending":
      return { label: "排队中", tone: "muted" };
    case "failed":
    case "error":
      return { label: "失败", tone: "err" };
    case "cancelled":
      return { label: "已取消", tone: "muted" };
    case "unknown":
      return { label: "状态未知", tone: "muted" };
    default:
      return { label: status || "未知", tone: "muted" };
  }
}

export function brainEventKindLabel(kind?: string | null): string {
  switch (kind) {
    case "step":
      return "步骤";
    case "thought":
      return "思考";
    case "tool_call":
    case "tool":
      return "工具";
    case "tool_result":
      return "结果";
    case "final_text":
      return "回复";
    case "error":
      return "异常";
    default:
      return kind || "事件";
  }
}

export const THINKING_LEVEL_OPTIONS: ReadonlyArray<{ value: string; label: string }> = [
  { value: "off", label: "off（关闭）" },
  { value: "low", label: "low（低）" },
  { value: "medium", label: "medium（中）" },
  { value: "high", label: "high（高）" },
  { value: "xhigh", label: "xhigh（极高）" },
  { value: "max", label: "max（最大）" },
  { value: "ultra", label: "ultra（超高）" },
];

export function normalizeThinkingDisplay(raw?: string | null): string {
  const s = (raw ?? "").trim();
  if (!s) return "";
  switch (s) {
    case "关":
      return "off";
    case "低":
      return "low";
    case "中":
      return "medium";
    case "高":
      return "high";
    default:
      return s;
  }
}

/** 若请求档位与 CLI 实际生效档位不一致（如 max → xhigh），显式标出降级避免静默吞掉 */
export function formatThinkingBadge(
  requested?: string | null,
  actual?: string | null,
): string {
  const req = normalizeThinkingDisplay(requested);
  const act = normalizeThinkingDisplay(actual);
  if (req && act && req.toLowerCase() !== act.toLowerCase()) {
    return `${req} → ${act}`;
  }
  return act || req || "";
}

export function hostRoleLabel(role?: HostRole | null): string {
  switch (role) {
    case "owner":
      return "Owner";
    case "operator":
      return "Operator";
    case "viewer":
      return "Viewer";
    default:
      return "Viewer";
  }
}

export function hostRoleRank(role?: HostRole | null): number {
  if (role === "owner") return 3;
  if (role === "operator") return 2;
  if (role === "viewer") return 1;
  return 0;
}

export function driverKindLabel(kind: SupervisorDriverKind | string): string {
  switch (kind) {
    case "acp_cli":
      return "本地 CLI 常驻热会话";
    case "builtin_api":
      return "直连模型 API（即将支持）";
    default:
      return kind;
  }
}

export function triggerPolicyLabel(policy: SupervisorTriggerPolicy): string {
  switch (policy) {
    case "owner_only":
      return "仅主机 Owner";
    case "allowlist":
      return "指定白名单";
    case "group_any":
      return "群内所有成员";
  }
}

export function fmtElapsedMs(ms?: number | null): string {
  if (ms == null || !Number.isFinite(ms) || ms < 0) return "";
  const secs = Math.floor(ms / 1000);
  if (secs < 60) return `${secs}s`;
  const mins = Math.floor(secs / 60);
  const rem = secs % 60;
  if (mins < 60) return rem > 0 ? `${mins}m${rem}s` : `${mins}m`;
  const hrs = Math.floor(mins / 60);
  const remM = mins % 60;
  return remM > 0 ? `${hrs}h${remM}m` : `${hrs}h`;
}

export function isPiPreset(preset?: string | null, cmd?: string | null): boolean {
  const p = (preset ?? "").trim().toLowerCase();
  if (p === "pi") return true;
  const c = (cmd ?? "").trim().toLowerCase();
  return c.startsWith("pi ") && c.includes("--mode") && c.includes("rpc");
}

export const LOCAL_PRESET_DEFAULTS: ReadonlyArray<{
  preset: string;
  name: string;
  cmd: string;
  shortTag: string;
  badgeBg: string;
  supportsMcp: boolean;
  supportsSupervisor: boolean;
}> = [
  {
    preset: "codex",
    name: "Codex CLI",
    cmd: "codex-acp",
    shortTag: "CX",
    badgeBg: "#111827",
    supportsMcp: true,
    supportsSupervisor: true,
  },
  {
    preset: "antigravity",
    name: "Antigravity",
    cmd: "agy acp",
    shortTag: "AG",
    badgeBg: "#2563eb",
    supportsMcp: true,
    supportsSupervisor: true,
  },
  {
    preset: "claude",
    name: "Claude Code",
    cmd: "claude-agent-acp",
    shortTag: "CC",
    badgeBg: "#b45309",
    supportsMcp: true,
    supportsSupervisor: true,
  },
  {
    preset: "gemini",
    name: "Gemini CLI",
    cmd: "gemini --experimental-acp",
    shortTag: "GM",
    badgeBg: "#4f46e5",
    supportsMcp: true,
    supportsSupervisor: true,
  },
  {
    preset: "opencode",
    name: "OpenCode",
    cmd: "opencode acp",
    shortTag: "OC",
    badgeBg: "#0f766e",
    supportsMcp: true,
    supportsSupervisor: true,
  },
  {
    preset: "pi",
    name: "Pi (RPC)",
    cmd: "pi --mode rpc",
    shortTag: "PI",
    badgeBg: "#6d28d9",
    supportsMcp: false,
    supportsSupervisor: false,
  },
];

export function presetMeta(preset?: string | null) {
  const found = LOCAL_PRESET_DEFAULTS.find((x) => x.preset === preset);
  return (
    found ?? {
      preset: preset || "custom",
      name: preset || "自定义 Agent",
      cmd: "",
      shortTag: (preset || "AG").slice(0, 2).toUpperCase(),
      badgeBg: "#334155",
      supportsMcp: !isPiPreset(preset),
      supportsSupervisor: !isPiPreset(preset),
    }
  );
}
