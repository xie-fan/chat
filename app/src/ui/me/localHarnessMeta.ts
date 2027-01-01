import type {
  AntigravitySidecarSnapshot,
  DiscoveredProjectView,
  HarnessHookStatus,
  HarnessPolicy,
  HostPairStatus,
  PersonalAgentApprovalMode,
  PersonalAgentDefaultHarness,
  PersonalAgentHarnessId,
  PersonalAgentHarnessView,
  PersonalAgentProject,
} from "../../types";

export const LOCAL_DIRECT_TOOLS = [
  "list_dir",
  "read_file",
  "write_file",
  "run_command",
] as const;

export const HARNESS_ORDER: readonly PersonalAgentHarnessId[] = [
  "antigravity",
  "codex",
  "pi",
  "deepseek",
  "claude",
];

export const HARNESS_META: Record<
  PersonalAgentHarnessId,
  { label: string; shortLabel: string; nativeApprovalNote: string }
> = {
  antigravity: {
    label: "Antigravity 桌面 App",
    shortLabel: "Antigravity",
    nativeApprovalNote: "仅支持通过 Sidecar 接续已有会话，暂不支持新建到已有项目；审批需在原界面操作",
  },
  codex: {
    label: "Codex",
    shortLabel: "Codex",
    nativeApprovalNote: "CLI 审批与权限提示需在原界面处理",
  },
  pi: {
    label: "Pi",
    shortLabel: "Pi",
    nativeApprovalNote: "工具审批需在 Pi 原界面处理",
  },
  deepseek: {
    label: "DeepSeek Harness (DSH)",
    shortLabel: "DSH",
    nativeApprovalNote: "审批请求需在 DeepSeek Harness 原界面处理",
  },
  claude: {
    label: "Claude Code",
    shortLabel: "Claude Code",
    nativeApprovalNote: "权限审批需在 Claude Code 原界面处理",
  },
};

export const APPROVAL_MODE_OPTIONS: ReadonlyArray<{
  value: PersonalAgentApprovalMode;
  label: string;
  desc: string;
}> = [
  {
    value: "auto_read",
    label: "只读自动放行（默认）",
    desc: "list_dir、read_file 自动执行；write_file、run_command 需主人审批",
  },
  {
    value: "ask",
    label: "每次审批",
    desc: "四个直接工具每次执行前均需主人审批",
  },
  {
    value: "allow_all",
    label: "已授权目录免审批",
    desc: "允许目录内的直接工具自动执行（仍受敏感路径与超时限制）",
  },
];

export const DEFAULT_HARNESS_OPTIONS: ReadonlyArray<{
  value: PersonalAgentDefaultHarness;
  label: string;
}> = [
  { value: "auto", label: "智能调度（默认）" },
  { value: "antigravity", label: "Antigravity 桌面 App" },
  { value: "codex", label: "Codex" },
  { value: "pi", label: "Pi" },
  { value: "deepseek", label: "DeepSeek Harness (DSH)" },
  { value: "claude", label: "Claude Code" },
];

export const SEND_POLICY_OPTIONS: ReadonlyArray<{
  value: HarnessPolicy;
  label: string;
}> = [
  { value: "auto", label: "自动判断（跟随在场）" },
  { value: "always", label: "始终通知" },
  { value: "muted", label: "始终静默" },
];

export const HOOK_STATUS_LABELS: Record<HarnessHookStatus["status"], string> = {
  installed: "Hook 已配置",
  outdated: "旧版 Hook 需升级",
  not_installed: "Hook 未配置",
  error: "Hook 配置异常",
};

export const SIDECAR_STATUS_LABELS: Record<string, string> = {
  installed: "Sidecar 已安装",
  outdated: "Sidecar 需更新",
  not_installed: "Sidecar 未安装",
  error: "Sidecar 异常",
};

const CAPABILITY_LABELS: Record<string, string> = {
  create_session: "新建会话",
  continue_session: "接续原会话",
  continue_only: "仅接续原会话",
  image_attachments: "原图附件",
  file_attachments: "文件附件",
  cancel_process_tree: "可中止进程",
};

export function approvalModeLabel(mode: string): string {
  return APPROVAL_MODE_OPTIONS.find((x) => x.value === mode)?.label ?? mode;
}

export function defaultHarnessLabel(value: string | null | undefined): string {
  if (!value) return "跟随机器默认";
  return DEFAULT_HARNESS_OPTIONS.find((x) => x.value === value)?.label ?? value;
}

export function harnessShortLabel(id: string): string {
  return (HARNESS_META as Record<string, { shortLabel: string }>)[id]?.shortLabel ?? id;
}

export function hostRoleBadge(role: string): string {
  if (role === "owner") return "Owner";
  if (role === "operator") return "Operator";
  if (role === "viewer") return "Viewer";
  return role;
}

export function normalizeDirKey(raw: string): string {
  let s = raw.trim().replace(/\\/g, "/");
  if (s.startsWith("//?/")) s = s.slice(4);
  while (s.length > 1 && s.endsWith("/")) {
    if (s.length === 3 && /^[A-Za-z]:\/$/.test(s)) break;
    s = s.slice(0, -1);
  }
  if (/^[A-Za-z]:/.test(s)) return s.toLowerCase();
  return s;
}

export function dedupeDirList(dirs: string[]): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  for (const raw of dirs) {
    const trimmed = raw.trim();
    if (!trimmed) continue;
    const key = normalizeDirKey(trimmed);
    if (seen.has(key)) continue;
    seen.add(key);
    out.push(trimmed);
  }
  return out;
}

export function parseMultilineDirs(text: string): string[] {
  return dedupeDirList(text.split(/\r?\n/));
}

export function parseAliasesInput(text: string): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  for (const raw of text.split(/[,，\r\n]+/)) {
    const t = raw.trim();
    if (!t) continue;
    const low = t.toLowerCase();
    if (seen.has(low)) continue;
    seen.add(low);
    out.push(t);
  }
  return out;
}

export interface HarnessAccessSummary {
  statusTone: "ok" | "warn" | "muted" | "err";
  statusLabel: string;
  dispatchLabel: string;
  chips: string[];
  limitNote: string;
  unavailableReason: string | null;
}

export function describeHarnessAccess(
  id: PersonalAgentHarnessId,
  harness: PersonalAgentHarnessView | undefined,
  sidecar?: AntigravitySidecarSnapshot | null,
  hook?: HarnessHookStatus | null,
): HarnessAccessSummary {
  const enabled = Boolean(harness?.enabled);
  const hookInstalled = hook?.status === "installed" || hook?.status === "outdated";

  if (id === "antigravity") {
    const canContinue = Boolean(
      enabled && (sidecar ? sidecar.supports_continue : harness?.available),
    );
    const chips: string[] = [];
    if (canContinue) chips.push("接续原会话");
    else if (hookInstalled) chips.push("仅 Hook 回报");
    chips.push("暂不支持新建到已有项目");
    chips.push("审批需原界面操作");

    const unavailableReason =
      sidecar?.agentapi_error || harness?.unavailable_reason || null;

    if (!enabled) {
      return {
        statusTone: hookInstalled ? "warn" : "muted",
        statusLabel: hookInstalled ? "仅 Hook 回报" : "未启用",
        dispatchLabel: "未开启派发",
        chips: hookInstalled ? ["仅 Hook 回报", "暂不支持新建到已有项目"] : [],
        limitNote: "新建到已有项目暂未获支持；开启后仅接续 Antigravity 已有会话。",
        unavailableReason: null,
      };
    }
    if (canContinue) {
      return {
        statusTone: "ok",
        statusLabel: "可接续派发",
        dispatchLabel: "Sidecar 已连接",
        chips,
        limitNote: "支持接续已有会话；新建到已有项目仍未获支持，权限审批需在原界面操作。",
        unavailableReason: null,
      };
    }
    return {
      statusTone: "warn",
      statusLabel: sidecar?.install_status === "error" ? "Sidecar 异常" : "Sidecar 未就绪",
      dispatchLabel: hookInstalled ? "当前仅 Hook 回报" : "等待 Sidecar 就绪",
      chips,
      limitNote: "Sidecar 未连接或 agentapi 不可用时无法派发，仅可通过 Hook 回报结果。",
      unavailableReason,
    };
  }

  const rawCaps = harness?.capabilities ?? [];
  const capLabels = rawCaps
    .map((c) => CAPABILITY_LABELS[c])
    .filter((v): v is string => Boolean(v));

  if (!enabled) {
    const chips = hookInstalled ? ["仅 Hook 回报"] : [];
    return {
      statusTone: hookInstalled ? "warn" : "muted",
      statusLabel: hookInstalled ? "仅 Hook 回报" : hook?.detected ? "已检测到目录" : "未启用",
      dispatchLabel: "未开启派发",
      chips,
      limitNote: HARNESS_META[id].nativeApprovalNote,
      unavailableReason: null,
    };
  }

  if (harness?.available === false) {
    const chips = hookInstalled
      ? ["仅 Hook 回报", "审批需原界面操作"]
      : ["CLI 不可用", "审批需原界面操作"];
    return {
      statusTone: "err",
      statusLabel: harness.installed === false ? "未检测到 CLI" : "CLI 不可用",
      dispatchLabel: hookInstalled ? "仅 Hook 回报" : "暂不可派发",
      chips,
      limitNote: HARNESS_META[id].nativeApprovalNote,
      unavailableReason: harness.unavailable_reason ?? null,
    };
  }

  if (harness?.available === true) {
    const chips = [...capLabels, "审批需原界面操作"];
    return {
      statusTone: "ok",
      statusLabel: "可派发",
      dispatchLabel: "支持新建与接续",
      chips,
      limitNote: HARNESS_META[id].nativeApprovalNote,
      unavailableReason: null,
    };
  }

  const chips = [...(capLabels.length ? capLabels : ["已启用"]), "审批需原界面操作"];
  return {
    statusTone: "ok",
    statusLabel: "已启用",
    dispatchLabel: "待本机探测",
    chips,
    limitNote: HARNESS_META[id].nativeApprovalNote,
    unavailableReason: null,
  };
}

export function normalizeHarnessList(
  harnesses: PersonalAgentHarnessView[] | undefined,
): PersonalAgentHarnessView[] {
  const byId = new Map<string, PersonalAgentHarnessView>();
  for (const h of harnesses ?? []) {
    if (h?.id) byId.set(h.id, h);
  }
  return HARNESS_ORDER.map(
    (id) =>
      byId.get(id) ?? {
        id,
        enabled: false,
        capabilities: [],
      },
  );
}

export interface SharedDirProjectGroup {
  kind: "shared";
  dirKey: string;
  dirDisplay: string;
  projects: PersonalAgentProject[];
}

export interface SingleProjectItem {
  kind: "single";
  project: PersonalAgentProject;
}

export type ProjectDisplayEntry = SharedDirProjectGroup | SingleProjectItem;

/**
 * 将已确认（manual）项目按共享单目录聚合展示，直观体现「同一目录多个原生项目 ID」，
 * 同时将未确认（source != manual）条目拆分保留，避免混淆为已授权目录。
 */
export function partitionProjectsForDisplay(projects: PersonalAgentProject[] | undefined): {
  confirmedEntries: ProjectDisplayEntry[];
  unconfirmedProjects: PersonalAgentProject[];
} {
  const confirmed: PersonalAgentProject[] = [];
  const unconfirmed: PersonalAgentProject[] = [];
  for (const p of projects ?? []) {
    if (p.source === "manual") confirmed.push(p);
    else unconfirmed.push(p);
  }

  const singleDirBuckets = new Map<string, { display: string; list: PersonalAgentProject[] }>();
  for (const p of confirmed) {
    if (p.directories.length === 1) {
      const display = p.directories[0];
      const key = normalizeDirKey(display);
      const bucket = singleDirBuckets.get(key);
      if (bucket) bucket.list.push(p);
      else singleDirBuckets.set(key, { display, list: [p] });
    }
  }

  const emittedSharedKeys = new Set<string>();
  const confirmedEntries: ProjectDisplayEntry[] = [];
  for (const p of confirmed) {
    if (p.directories.length === 1) {
      const key = normalizeDirKey(p.directories[0]);
      const bucket = singleDirBuckets.get(key);
      if (bucket && bucket.list.length > 1) {
        if (!emittedSharedKeys.has(key)) {
          emittedSharedKeys.add(key);
          confirmedEntries.push({
            kind: "shared",
            dirKey: key,
            dirDisplay: bucket.display,
            projects: bucket.list,
          });
        }
        continue;
      }
    }
    confirmedEntries.push({ kind: "single", project: p });
  }

  return { confirmedEntries, unconfirmedProjects: unconfirmed };
}

/**
 * T12b1 确认候选契约：
 * - 命中 matched_project_id 时仅向原项目追加去重目录，保留原 name / aliases / preferred_harness / native_*；
 * - 未命中时作为新的 source="manual" 项目追加。
 */
export function confirmDiscoveredCandidate(
  projects: PersonalAgentProject[],
  candidate: DiscoveredProjectView,
): PersonalAgentProject[] {
  if (candidate.matched_project_id) {
    const idx = projects.findIndex((p) => p.id === candidate.matched_project_id);
    if (idx >= 0) {
      const target = projects[idx];
      const merged: PersonalAgentProject = {
        ...target,
        directories: dedupeDirList([...target.directories, ...candidate.directories]),
        source: "manual",
      };
      return projects.map((p, i) => (i === idx ? merged : p));
    }
  }
  const added: PersonalAgentProject = {
    id: "",
    name: candidate.name,
    aliases: [],
    directories: dedupeDirList(candidate.directories),
    native_harness: candidate.native_harness ?? null,
    native_project_id: candidate.native_project_id ?? null,
    preferred_harness: null,
    source: "manual",
  };
  return [...projects, added];
}

export type LocalHostConnectionState =
  | "unpaired"
  | "paused"
  | "online"
  | "reconnecting"
  | "error";

export function isFatalHostError(errorText: string | null | undefined): boolean {
  if (!errorText) return false;
  return (
    errorText.includes("被服务端拒绝") ||
    errorText.includes("已被新连接接管") ||
    errorText.includes("已终止") ||
    errorText.includes("请重新配对")
  );
}

export function resolveLocalHostConnection(
  pairStatus: HostPairStatus | null,
  cloudControlEnabled: boolean,
): { state: LocalHostConnectionState; label: string; detail: string | null } {
  if (!pairStatus?.paired || !pairStatus.host_id) {
    return {
      state: "unpaired",
      label: "未配对",
      detail: pairStatus?.last_error ?? null,
    };
  }
  if (!cloudControlEnabled) {
    return {
      state: "paused",
      label: "已暂停云端控制",
      detail: "已断开与服务器的长连接，仅保留本机配置",
    };
  }
  if (pairStatus.online) {
    return {
      state: "online",
      label: "已连接",
      detail: null,
    };
  }
  if (isFatalHostError(pairStatus.last_error)) {
    return {
      state: "error",
      label: "连接已断开",
      detail: pairStatus.last_error ?? null,
    };
  }
  return {
    state: "reconnecting",
    label: pairStatus.last_error ? "重连中…" : "连接中…",
    detail: pairStatus.last_error ?? null,
  };
}
