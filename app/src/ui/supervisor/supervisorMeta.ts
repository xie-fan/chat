import type {
  HostRole,
  SupervisorDriverKind,
  SupervisorTaskState,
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

export function isTaskActive(state: SupervisorTaskState): boolean {
  return (
    state === "pending" ||
    state === "planning" ||
    state === "running" ||
    state === "waiting_permission" ||
    state === "waiting_delegation"
  );
}

export function taskStateMeta(state: SupervisorTaskState): {
  label: string;
  tone: "run" | "warn" | "ok" | "err" | "muted";
} {
  switch (state) {
    case "pending":
      return { label: "排队中", tone: "muted" };
    case "planning":
      return { label: "规划中", tone: "run" };
    case "running":
      return { label: "执行中", tone: "run" };
    case "waiting_permission":
      return { label: "等待审批", tone: "warn" };
    case "waiting_delegation":
      return { label: "等待跨机协同", tone: "run" };
    case "completed":
      return { label: "已完成", tone: "ok" };
    case "failed":
      return { label: "失败", tone: "err" };
    case "cancelled":
      return { label: "已取消", tone: "muted" };
    case "timed_out":
      return { label: "已超时", tone: "err" };
  }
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
      return "Owner";
  }
}

export function hostRoleRank(role?: HostRole | null): number {
  if (role === "owner") return 3;
  if (role === "operator") return 2;
  if (role === "viewer") return 1;
  return 3; // 兼容旧服务端未返回 my_role
}

export function driverKindLabel(kind: SupervisorDriverKind): string {
  switch (kind) {
    case "acp_cli":
      return "ACP CLI";
    case "builtin_api":
      return "内置 API 循环";
    case "custom_http":
      return "自定义 HTTP Agent";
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
  if (mins < 60) return rem > 0 ? `${mins}m ${rem}s` : `${mins}m`;
  const hrs = Math.floor(mins / 60);
  const remM = mins % 60;
  return remM > 0 ? `${hrs}h ${remM}m` : `${hrs}h`;
}

export function progressKindLabel(kind: string): { label: string; tone: "ok" | "warn" | "err" | "muted" } {
  switch (kind) {
    case "milestone":
      return { label: "里程碑", tone: "ok" };
    case "question":
      return { label: "待确认", tone: "warn" };
    case "blocker":
      return { label: "阻塞", tone: "err" };
    default:
      return { label: "进度", tone: "muted" };
  }
}
